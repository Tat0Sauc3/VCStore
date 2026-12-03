// VCStore: places of the console's CPU instructions rewritten in place, so they stop faulting.
// Copyright (C) 2026 the VCStore contributors
//
// This program is free software: you can redistribute it and/or modify it under the terms of
// the GNU General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version.
//
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along with this program.
// If not, see <https://www.gnu.org/licenses/>.
//
// Clean-room implementation from AMD's public manuals; written without reading VIctory's or XCL's console_insn

//! The first time an instruction of the console's CPU faults at a place, the place is
//! rewritten, when it can be, so it no longer faults; a title's spin-wait or clearing loop
//! then runs without exceptions. Each place is tried once, and what became of it is counted
//! by kind ([`summary`], for the run's 5-second line).
//!
//! **Wait sites.** A plain `MONITORX` (`0F 01 FA`) or `MWAITX` (`0F 01 FB`). Why that keeps
//! the console's behaviour (APM vol. 3, "MONITORX", "MWAITX"): `MWAITX` may end at once for
//! reasons of the implementation's own, so not waiting is a valid `MWAITX`; and a `MONITORX`
//! with no `MWAITX` waiting on it changes nothing a program can see. Both change no register
//! or flag. What goes in their place, three bytes for three, so no other instruction moves:
//! - `MWAITX` becomes `PAUSE; NOP` (`F3 90 90`) when its bytes lie inside one aligned
//!   quadword: one atomic store then, so another thread fetching them sees the old bytes or
//!   the new, never a mix. `PAUSE` keeps the spin gentle on the shared line.
//! - Otherwise (and for `MONITORX`) only the second byte changes, `01` to `1F`: `0F 1F /r`
//!   with a register operand is a multi-byte NOP (`NOP Ev`) that reads and writes nothing.
//!   One byte is one atomic store too.
//!
//! **Clearing loops.** `CLZERO` (APM vol. 3, "CLZERO": zeroes the naturally aligned 64-byte
//! line holding rAX, changes no register or flag) is three bytes, and nothing of three bytes
//! zeroes 64; a lone one stays emulated. But compilers put it in a loop (`clzero; add rax,
//! step; cmp rax, limit; jb top`, see `console_insn::ClzeroLoop`), often several in a row; the
//! loop's first five bytes become a `jmp rel32` to code of ours, within reach of the place,
//! that runs the same loop with plain stores:
//!
//! ```text
//! top: push rax ; and rax, -64 ; mov qword [rax+0..56], 0 (8 stores) ; pop rax
//!      add rax, step ; cmp rax, limit (the loop's own two instructions, copied)
//!      jb top ; jmp <after the loop's jb>
//! ```
//!
//! Registers, memory and the status flags after it are those of the loop: `and` changes
//! flags the copied `cmp` writes again, all six of them, before anything reads them. The jump
//! covers `clzero` and the first bytes of `add`, which no thread runs on a host without
//! `CLZERO` (the handler takes each pass of such a loop as a whole, see
//! `console_insn::run_clzero_loop`); the `cmp` and `jb` stay where they were, so code that
//! enters the loop at its `cmp` lands on a `jb` to the jump. The five bytes are written as one
//! atomic store of their aligned quadword, so they must lie inside one: a place where they do
//! not stays emulated. A line that cannot be written faults in our code as it would at
//! `clzero` on the console.
//!
//! **SSE4a field instructions.** `EXTRQ` and `INSERTQ` with immediate fields (APM vol. 4,
//! "EXTRQ", "INSERTQ") are six bytes or more (`66`/`F2`, an optional REX, `0F 78`, ModRM, two
//! immediates), room for a `jmp rel32` to code of ours that does the same with plain
//! instructions, the field's mask known when the place is rewritten:
//!
//! ```text
//! pushfq ; push rax ; push rcx ; push rdx
//! movq rax, xmm(dst)                       ; INSERTQ: movq rcx, xmm(src) ; shl rcx, idx
//! INSERTQ: mov rdx, mask<<idx ; and rcx, rdx ; not rdx ; and rax, rdx ; or rax, rcx
//! EXTRQ:   shr rax, idx ; mov rdx, mask ; and rax, rdx
//! push rax ; movlpd xmm(dst), [rsp] ; add rsp, 8   (the upper quadword kept)
//! pop rdx ; pop rcx ; pop rax ; popfq ; jmp <after the instruction>
//! ```
//!
//! The result is what `console_insn` computes for them, flags and every other register as
//! they were. The jump and filler bytes are written as one atomic store, so the instruction
//! must lie inside one aligned quadword; the register forms (four bytes) stay emulated.
//!
//! The page is made writable for the store and given its protection back, and the processor's
//! instruction cache is flushed for the bytes. Another thread that fetched the old bytes
//! before the store faults on them once more: [`was_patched`] tells the handler to let it
//! run the place again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// What became of a place, decided the first time it faults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A wait site, rewritten ([`Patched`]).
    Wait,
    /// A clearing loop, now a jump to our loop.
    ClzeroLoop,
    /// An SSE4a field instruction, now a jump to our code for it.
    Sse4a,
    /// No form that fits: a lone `CLZERO`, an SSE4a instruction, a wait with a prefix.
    NoShortForm,
    /// A clearing loop whose first five bytes cross an aligned quadword.
    CrossesQuadword,
    /// A clearing loop with no free memory for our loop within `rel32` reach.
    NoRoomInReach,
    /// The page could not be made writable.
    NotWritable,
    /// The bytes were not the instruction's, or changed while being rewritten.
    BytesChanged,
}

impl Outcome {
    const ALL: [Outcome; 8] = [
        Outcome::Wait,
        Outcome::ClzeroLoop,
        Outcome::Sse4a,
        Outcome::NoShortForm,
        Outcome::CrossesQuadword,
        Outcome::NoRoomInReach,
        Outcome::NotWritable,
        Outcome::BytesChanged,
    ];

    fn patched(self) -> bool {
        matches!(self, Outcome::Wait | Outcome::ClzeroLoop | Outcome::Sse4a)
    }

    fn name(self) -> &'static str {
        match self {
            Outcome::Wait => "wait",
            Outcome::ClzeroLoop => "clzero_loop",
            Outcome::Sse4a => "sse4a",
            Outcome::NoShortForm => "no_short_form",
            Outcome::CrossesQuadword => "crosses_quadword",
            Outcome::NoRoomInReach => "no_room_in_reach",
            Outcome::NotWritable => "not_writable",
            Outcome::BytesChanged => "bytes_changed",
        }
    }
}

/// Places tried so far, and what became of each (tried once only).
static SITES: LazyLock<Mutex<HashMap<u64, Outcome>>> = LazyLock::new(Default::default);

/// Places by [`Outcome`] (in [`Outcome::ALL`]'s order), since the start.
static COUNTS: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

fn sites() -> std::sync::MutexGuard<'static, HashMap<u64, Outcome>> {
    SITES.lock().unwrap_or_else(|e| e.into_inner())
}

fn record(sites: &mut HashMap<u64, Outcome>, at: u64, outcome: Outcome) {
    sites.insert(at, outcome);
    let i = Outcome::ALL.iter().position(|&o| o == outcome).unwrap_or(0);
    COUNTS[i].fetch_add(1, Ordering::Relaxed);
}

/// The places tried since the start, by what became of them, for a log line:
/// `patched clzero_loop 5, wait 2; skipped no_short_form 1`, or empty when none was.
pub fn summary() -> String {
    let part = |patched: bool| {
        Outcome::ALL
            .iter()
            .zip(&COUNTS)
            .filter(|(o, _)| o.patched() == patched)
            .filter_map(|(o, n)| {
                let n = n.load(Ordering::Relaxed);
                (n > 0).then(|| format!("{} {n}", o.name()))
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (done, skipped) = (part(true), part(false));
    match (done.is_empty(), skipped.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("patched {done}"),
        (true, false) => format!("skipped {skipped}"),
        (false, false) => format!("patched {done}; skipped {skipped}"),
    }
}

/// What became of the place `at`, if it was tried.
#[cfg(test)]
pub(crate) fn outcome(at: u64) -> Option<Outcome> {
    sites().get(&at).copied()
}

/// What a wait site became.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Patched {
    /// `F3 90 90`.
    Pause,
    /// `0F 1F` + the old ModRM.
    Nop,
}

/// Whether the page holding `at` is committed code: only the title's code is rewritten (a
/// fault is always raised from code; the module's tests also hand the handler plain data).
fn is_code(at: u64) -> bool {
    // SAFETY: a zeroed MEMORY_BASIC_INFORMATION is valid and VirtualQuery only writes it.
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: VirtualQuery accepts any address and fills at most `size` bytes.
    let got = unsafe { VirtualQuery(at as *const _, &mut m, size) };
    got == size
        && m.State == MEM_COMMIT
        && matches!(
            m.Protect & 0xff,
            PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
        )
}

/// Patches the `MONITORX` or `MWAITX` (`mwaitx`) whose three bytes, with no prefix, start at
/// `at`, once per place; logs it. Returns whether the place is patched now.
pub(crate) fn patch_once(at: u64, mwaitx: bool) -> bool {
    let mut sites = sites();
    if let Some(&o) = sites.get(&at) {
        return o.patched();
    }
    let name = if mwaitx { "MWAITX" } else { "MONITORX" };
    // SAFETY: the faulting instruction's own bytes, which the handler just decoded.
    let result = unsafe { patch(at, mwaitx) };
    record(&mut sites, at, result.err().unwrap_or(Outcome::Wait));
    drop(sites);
    let place = crate::crash::locate(at as usize);
    match result {
        Ok(p) => tracing::info!("wait site patched: {name} at {place} is now {p:?}"),
        Err(why) => tracing::warn!("wait site not patched: {name} at {place}: {why:?}"),
    }
    result.is_ok()
}

/// Counts the place `at` of an instruction no rewrite fits (once per place).
pub(crate) fn no_short_form(at: u64) {
    let mut sites = sites();
    if !sites.contains_key(&at) && is_code(at) {
        record(&mut sites, at, Outcome::NoShortForm);
    }
}

/// Whether `at`, whose bytes are now `now`, is a place patched here and still holds the
/// patch (a thread that fetched the old bytes may fault there once more).
pub(crate) fn was_patched(at: u64, now: [Option<u8>; 3]) -> bool {
    let Some(o) = sites().get(&at).copied() else {
        return false;
    };
    match o {
        Outcome::Wait => matches!(
            now,
            [Some(0xf3), Some(0x90), Some(0x90)] | [Some(0x0f), Some(0x1f), Some(_)]
        ),
        Outcome::ClzeroLoop | Outcome::Sse4a => now[0] == Some(0xe9),
        _ => false,
    }
}

/// Rewrites the instruction at `at` as the module says.
///
/// # Safety
/// `at..at + 3` is code of this process, readable.
pub(crate) unsafe fn patch(at: u64, mwaitx: bool) -> Result<Patched, Outcome> {
    let expected = [0x0f, 0x01, if mwaitx { 0xfb } else { 0xfa }];
    let mut old = 0u32;
    // SAFETY: changes the protection of the three bytes' page(s) only, given back below.
    if unsafe { VirtualProtect(at as *const _, 3, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return Err(Outcome::NotWritable);
    }
    let shift = (at & 7) * 8;
    let result = if mwaitx && at & 7 <= 5 {
        // SAFETY: an aligned quadword holding the three bytes, writable now.
        let word = unsafe { AtomicU64::from_ptr((at & !7) as *mut u64) };
        let now = word.load(Ordering::Acquire);
        let mask = 0xff_ffff_u64 << shift;
        let want = u64::from_le_bytes([expected[0], expected[1], expected[2], 0, 0, 0, 0, 0]);
        let pause = u64::from_le_bytes([0xf3, 0x90, 0x90, 0, 0, 0, 0, 0]);
        if now & mask != want << shift {
            Err(Outcome::BytesChanged)
        } else {
            word.compare_exchange(
                now,
                now & !mask | pause << shift,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| Patched::Pause)
            .map_err(|_| Outcome::BytesChanged)
        }
    } else {
        // SAFETY: the instruction's bytes, writable now.
        let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, 3) };
        if bytes != expected {
            Err(Outcome::BytesChanged)
        } else {
            // SAFETY: the second byte, writable now.
            let second = unsafe { std::sync::atomic::AtomicU8::from_ptr((at + 1) as *mut u8) };
            second
                .compare_exchange(0x01, 0x1f, Ordering::AcqRel, Ordering::Acquire)
                .map(|_| Patched::Nop)
                .map_err(|_| Outcome::BytesChanged)
        }
    };
    let mut was = 0u32;
    // SAFETY: gives the page(s) the protection they had; flushes our own code's bytes.
    unsafe {
        VirtualProtect(at as *const _, 3, old, &mut was);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, 3);
    }
    result
}

/// Bytes our loop for one clearing loop takes in a block (84, rounded up).
const LOOP_STUB: usize = 96;

/// Blocks of code memory handed out by `code_place::near`: start, bytes used.
static BLOCKS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// [`LOOP_STUB`] bytes of code memory from which a jump reaches `back` and to which one from
/// `at` reaches.
fn stub_room(at: usize, back: usize) -> Option<usize> {
    room(at, back, LOOP_STUB)
}

/// `bytes` of code memory from which a jump reaches `back` and to which one from `at`
/// reaches.
fn room(at: usize, back: usize, bytes: usize) -> Option<usize> {
    use crate::code_place::{STUBS_LEN, jump, near};
    let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
    let fits = |&(start, used): &(usize, usize)| {
        used + bytes <= STUBS_LEN
            && jump(at, start).is_some()
            && jump(start + STUBS_LEN, back).is_some()
    };
    let i = match blocks.iter().position(fits) {
        Some(i) => i,
        None => {
            blocks.push((near(at)?, 0));
            blocks.len() - 1
        }
    };
    let (start, used) = &mut blocks[i];
    let to = *start + *used;
    *used += bytes;
    Some(to)
}

/// Bytes our code for one SSE4a instruction takes in a block (at most 61, rounded up).
const SSE4A_STUB: usize = 64;

/// An SSE4a field instruction with immediate fields (APM vol. 4, "EXTRQ", "INSERTQ"): XMM
/// register numbers and the length and index bytes as encoded (bits 5:0 used, length 0
/// meaning 64).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sse4a {
    /// `EXTRQ xmm(dst), len, idx`.
    Extrq { dst: u8, len: u8, idx: u8 },
    /// `INSERTQ xmm(dst), xmm(src), len, idx`.
    Insertq { dst: u8, src: u8, len: u8, idx: u8 },
}

/// The field mask for an SSE4a length: bits 5:0, 0 meaning 64.
const fn field_mask(len: u8) -> u64 {
    match len & 63 {
        0 => u64::MAX,
        n => (1u64 << n) - 1,
    }
}

/// `movq r64(gpr), xmm(x)` (`66 REX.W 0F 7E /r`).
fn movq_from(gpr: u8, x: u8) -> [u8; 5] {
    [0x66, 0x48 | (x >> 3) << 2, 0x0f, 0x7e, 0xc0 | (x & 7) << 3 | gpr]
}

/// Our code, at `to`, for `insn`, ending in a jump to `back`.
fn sse4a_stub(insn: Sse4a, to: usize, back: usize) -> Option<Vec<u8>> {
    let mut out = vec![0x9c, 0x50, 0x51, 0x52]; // pushfq; push rax; push rcx; push rdx
    let dst = match insn {
        Sse4a::Extrq { dst, len, idx } => {
            out.extend(movq_from(0, dst)); // movq rax, xmm(dst)
            if idx & 63 != 0 {
                out.extend([0x48, 0xc1, 0xe8, idx & 63]); // shr rax, idx
            }
            out.extend([0x48, 0xba]); // mov rdx, mask
            out.extend(field_mask(len).to_le_bytes());
            out.extend([0x48, 0x21, 0xd0]); // and rax, rdx
            dst
        }
        Sse4a::Insertq { dst, src, len, idx } => {
            out.extend(movq_from(0, dst)); // movq rax, xmm(dst)
            out.extend(movq_from(1, src)); // movq rcx, xmm(src)
            if idx & 63 != 0 {
                out.extend([0x48, 0xc1, 0xe1, idx & 63]); // shl rcx, idx
            }
            out.extend([0x48, 0xba]); // mov rdx, mask << idx
            out.extend((field_mask(len) << (idx & 63)).to_le_bytes());
            out.extend([0x48, 0x21, 0xd1]); // and rcx, rdx
            out.extend([0x48, 0xf7, 0xd2]); // not rdx
            out.extend([0x48, 0x21, 0xd0]); // and rax, rdx
            out.extend([0x48, 0x09, 0xc8]); // or rax, rcx
            dst
        }
    };
    out.push(0x50); // push rax
    out.push(0x66); // movlpd xmm(dst), [rsp]
    if dst >= 8 {
        out.push(0x44);
    }
    out.extend([0x0f, 0x12, 0x04 | (dst & 7) << 3, 0x24]);
    out.extend([0x48, 0x83, 0xc4, 0x08]); // add rsp, 8
    out.extend([0x5a, 0x59, 0x58, 0x9d]); // pop rdx; pop rcx; pop rax; popfq
    out.extend(crate::code_place::jump(to + out.len(), back)?);
    debug_assert!(out.len() <= SSE4A_STUB);
    Some(out)
}

/// Rewrites the SSE4a instruction `code` (its bytes, prefixes included) at `at` once per
/// place, as the module says; logs it. Returns whether the place is a jump to our code now.
pub(crate) fn patch_sse4a_once(at: u64, code: &[u8], insn: Sse4a) -> bool {
    let mut sites = sites();
    if let Some(&o) = sites.get(&at) {
        return o.patched();
    }
    if !is_code(at) {
        return false;
    }
    // SAFETY: the faulting instruction's own bytes, which the handler just decoded.
    let result = unsafe { patch_sse4a(at, code, insn) };
    record(&mut sites, at, result.err().unwrap_or(Outcome::Sse4a));
    drop(sites);
    let place = crate::crash::locate(at as usize);
    match result {
        Ok(to) => tracing::info!("SSE4a site patched: {insn:?} at {place} now runs at {to:#x}"),
        Err(why) => tracing::warn!("SSE4a site not patched: {insn:?} at {place}: {why:?}"),
    }
    result.is_ok()
}

/// Rewrites the SSE4a instruction at `at` (see [`patch_sse4a_once`]); returns where our code
/// is.
///
/// # Safety
/// `at..at + code.len()` is code of this process, readable.
unsafe fn patch_sse4a(at: u64, code: &[u8], insn: Sse4a) -> Result<usize, Outcome> {
    if code.len() < 5 {
        return Err(Outcome::NoShortForm);
    }
    if (at & 7) as usize + code.len() > 8 {
        return Err(Outcome::CrossesQuadword);
    }
    let a = at as usize;
    let back = a + code.len();
    let to = room(a, back, SSE4A_STUB).ok_or(Outcome::NoRoomInReach)?;
    let stub = sse4a_stub(insn, to, back).ok_or(Outcome::NoRoomInReach)?;
    let mut patch = crate::code_place::jump(a, to).ok_or(Outcome::NoRoomInReach)?.to_vec();
    patch.resize(code.len(), 0x90); // never run: the jump goes past them
    // SAFETY: our own code memory (read, write, execute), which nothing runs yet.
    unsafe {
        std::ptr::copy_nonoverlapping(stub.as_ptr(), to as *mut u8, stub.len());
        FlushInstructionCache(GetCurrentProcess(), to as *const _, stub.len());
    }
    // SAFETY: the instruction's bytes, inside one aligned quadword.
    unsafe { store_in_quadword(at, code, &patch) }.map(|()| to)
}

/// Replaces `old` at `at` with `new` (as long) by one atomic store of the aligned quadword
/// holding them, if the bytes there are still `old`.
///
/// # Safety
/// `at..at + old.len()` is code of this process, inside one aligned quadword.
unsafe fn store_in_quadword(at: u64, old: &[u8], new: &[u8]) -> Result<(), Outcome> {
    let n = old.len();
    let mut old_protect = 0u32;
    // SAFETY: changes the protection of the bytes' page only (inside one quadword).
    if unsafe { VirtualProtect(at as *const _, n, PAGE_EXECUTE_READWRITE, &mut old_protect) } == 0 {
        return Err(Outcome::NotWritable);
    }
    let shift = (at & 7) * 8;
    let mask = (if n == 8 { u64::MAX } else { (1u64 << (n * 8)) - 1 }) << shift;
    let word_of = |b: &[u8]| {
        let mut q = [0u8; 8];
        q[..n].copy_from_slice(b);
        u64::from_le_bytes(q) << shift
    };
    // SAFETY: the aligned quadword holding the bytes, writable now.
    let word = unsafe { AtomicU64::from_ptr((at & !7) as *mut u64) };
    let now = word.load(Ordering::Acquire);
    let result = if now & mask != word_of(old) {
        Err(Outcome::BytesChanged)
    } else {
        word.compare_exchange(now, now & !mask | word_of(new), Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| Outcome::BytesChanged)
    };
    let mut was = 0u32;
    // SAFETY: gives the page the protection it had; flushes our own code's bytes.
    unsafe {
        VirtualProtect(at as *const _, n, old_protect, &mut was);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, n);
    }
    result
}

/// Our loop, at `to`, for the clearing loop `code` (its bytes from `clzero` to the end of
/// `jb`; `clzero` takes `clzero_len` of them) at `at`.
fn loop_stub(code: &[u8], clzero_len: usize, at: usize, to: usize) -> Option<Vec<u8>> {
    let mut out = vec![0x50, 0x48, 0x83, 0xe0, 0xc0]; // push rax; and rax, -64
    for i in 0..8u8 {
        out.extend([0x48, 0xc7, 0x40, i * 8, 0, 0, 0, 0]); // mov qword [rax+8i], 0
    }
    out.push(0x58); // pop rax
    out.extend(&code[clzero_len..clzero_len + 7]); // add rax, step; cmp rax, limit
    let back = i8::try_from(-(out.len() as isize + 2)).ok()?;
    out.extend([0x72, back as u8]); // jb top
    out.extend(crate::code_place::jump(to + out.len(), at + code.len())?);
    debug_assert!(out.len() <= LOOP_STUB);
    Some(out)
}

/// Rewrites the clearing loop at `at` once per place, as the module says; logs it. `code`:
/// its bytes from `clzero` to the end of `jb`, as the handler decoded them (`clzero` takes
/// `clzero_len` of them). Returns whether the place is a jump to our loop now: the thread
/// may then run it again.
pub(crate) fn patch_clzero_loop_once(at: u64, code: &[u8], clzero_len: usize) -> bool {
    let mut sites = sites();
    if let Some(&o) = sites.get(&at) {
        // The caller decoded the loop there: the jump is gone (other code mapped there) unless
        // another thread's rewrite landed meanwhile.
        // SAFETY: the faulting instruction's first byte, readable.
        return o.patched() && unsafe { (at as *const u8).read_volatile() } == 0xe9;
    }
    if !is_code(at) {
        return false;
    }
    // SAFETY: the faulting loop's own bytes, which the handler just decoded.
    let result = unsafe { patch_clzero_loop(at, code, clzero_len) };
    record(&mut sites, at, result.err().unwrap_or(Outcome::ClzeroLoop));
    drop(sites);
    let place = crate::crash::locate(at as usize);
    match result {
        Ok(to) => tracing::info!("clearing loop patched: CLZERO loop at {place} now runs at {to:#x}"),
        Err(why) => tracing::warn!("clearing loop not patched: CLZERO loop at {place}: {why:?}"),
    }
    result.is_ok()
}

/// Rewrites the clearing loop at `at` (see [`patch_clzero_loop_once`]); returns where our loop
/// is.
///
/// # Safety
/// `at..at + code.len()` is code of this process, readable.
unsafe fn patch_clzero_loop(at: u64, code: &[u8], clzero_len: usize) -> Result<usize, Outcome> {
    if at & 7 > 3 {
        return Err(Outcome::CrossesQuadword);
    }
    let a = at as usize;
    let to = stub_room(a, a + code.len()).ok_or(Outcome::NoRoomInReach)?;
    let stub = loop_stub(code, clzero_len, a, to).ok_or(Outcome::NoRoomInReach)?;
    let jump = crate::code_place::jump(a, to).ok_or(Outcome::NoRoomInReach)?;
    // SAFETY: our own code memory (read, write, execute), which nothing runs yet.
    unsafe {
        std::ptr::copy_nonoverlapping(stub.as_ptr(), to as *mut u8, stub.len());
        FlushInstructionCache(GetCurrentProcess(), to as *const _, stub.len());
    }
    let mut old = 0u32;
    // SAFETY: changes the protection of the five bytes' page only (inside one quadword).
    if unsafe { VirtualProtect(at as *const _, 5, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return Err(Outcome::NotWritable);
    }
    let shift = (at & 7) * 8;
    let mask = 0xff_ffff_ffff_u64 << shift;
    let five = |b: &[u8]| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], 0, 0, 0]) << shift;
    // SAFETY: the aligned quadword holding the five bytes, writable now.
    let word = unsafe { AtomicU64::from_ptr((at & !7) as *mut u64) };
    let now = word.load(Ordering::Acquire);
    let result = if now & mask != five(code) {
        Err(Outcome::BytesChanged)
    } else {
        word.compare_exchange(now, now & !mask | five(&jump), Ordering::AcqRel, Ordering::Acquire)
            .map(|_| to)
            .map_err(|_| Outcome::BytesChanged)
    };
    let mut was = 0u32;
    // SAFETY: gives the page the protection it had; flushes our own code's bytes.
    unsafe {
        VirtualProtect(at as *const _, 5, old, &mut was);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, 5);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, VirtualAlloc, VirtualFree,
    };

    /// A scratch code page holding `code` at `offset`, made execute-read like a title's code.
    struct CodePage(*mut u8);
    impl CodePage {
        fn new(offset: usize, code: &[u8]) -> Self {
            // SAFETY: a fresh page of ours.
            unsafe {
                let p = VirtualAlloc(
                    std::ptr::null(),
                    4096,
                    MEM_RESERVE | MEM_COMMIT,
                    PAGE_EXECUTE_READWRITE,
                ) as *mut u8;
                assert!(!p.is_null());
                p.write_bytes(0xcc, 4096);
                p.add(offset)
                    .copy_from_nonoverlapping(code.as_ptr(), code.len());
                let mut old = 0;
                assert_eq!(
                    VirtualProtect(p.cast(), 4096, PAGE_EXECUTE_READ, &mut old),
                    1
                );
                CodePage(p)
            }
        }
        fn at(&self, offset: usize) -> u64 {
            self.0 as u64 + offset as u64
        }
        fn bytes(&self, offset: usize, n: usize) -> Vec<u8> {
            // SAFETY: our page, readable.
            unsafe { std::slice::from_raw_parts(self.0.add(offset), n).to_vec() }
        }
        fn protection(&self) -> u32 {
            use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
            // SAFETY: a query about our page.
            unsafe {
                let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
                VirtualQuery(self.0.cast(), &mut m, size_of::<MEMORY_BASIC_INFORMATION>());
                m.Protect
            }
        }
    }
    impl Drop for CodePage {
        fn drop(&mut self) {
            // SAFETY: ours.
            unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn mwaitx_inside_a_quadword_becomes_pause_nop() {
        let page = CodePage::new(16 + 2, &[0x0f, 0x01, 0xfb]);
        // SAFETY: our page.
        assert_eq!(unsafe { patch(page.at(18), true) }, Ok(Patched::Pause));
        assert_eq!(
            page.bytes(16, 8),
            [0xcc, 0xcc, 0xf3, 0x90, 0x90, 0xcc, 0xcc, 0xcc]
        );
        assert_eq!(
            page.protection(),
            PAGE_EXECUTE_READ,
            "protection given back"
        );
    }

    #[test]
    fn a_site_across_a_quadword_or_monitorx_changes_one_byte() {
        let page = CodePage::new(7, &[0x0f, 0x01, 0xfa, 0x0f, 0x01, 0xfb]);
        // SAFETY: our page.
        unsafe {
            assert_eq!(patch(page.at(7), false), Ok(Patched::Nop));
            assert_eq!(patch(page.at(10), true), Ok(Patched::Pause));
        }
        assert_eq!(page.bytes(7, 6), [0x0f, 0x1f, 0xfa, 0xf3, 0x90, 0x90]);
        let page = CodePage::new(6, &[0x0f, 0x01, 0xfb]);
        // SAFETY: our page.
        assert_eq!(unsafe { patch(page.at(6), true) }, Ok(Patched::Nop));
        assert_eq!(page.bytes(6, 3), [0x0f, 0x1f, 0xfb]);
    }

    #[test]
    fn other_bytes_are_left_alone() {
        let page = CodePage::new(0, &[0x0f, 0x01, 0xfc, 0x0f, 0x01, 0xfa]);
        // SAFETY: our page.
        unsafe {
            assert!(patch(page.at(0), false).is_err());
            assert!(patch(page.at(0), true).is_err());
            assert!(
                patch(page.at(3), true).is_err(),
                "a MONITORX is not an MWAITX"
            );
        }
        assert_eq!(page.bytes(0, 6), [0x0f, 0x01, 0xfc, 0x0f, 0x01, 0xfa]);
    }

    /// The patched forms run on this host as the no-ops they are said to be.
    #[test]
    fn the_patched_code_runs() {
        // monitorx; mwaitx (across a quadword); mwaitx (inside one); ret
        let code = [
            0x0f, 0x01, 0xfa, 0x0f, 0x01, 0xfb, 0x90, 0x90, 0x0f, 0x01, 0xfb, 0xc3,
        ];
        let page = CodePage::new(3, &code);
        // SAFETY: our page.
        unsafe {
            assert_eq!(patch(page.at(3), false), Ok(Patched::Nop));
            assert_eq!(patch(page.at(6), true), Ok(Patched::Nop));
            assert_eq!(patch(page.at(11), true), Ok(Patched::Pause));
            let f: extern "C" fn() = std::mem::transmute(page.at(3) as *const ());
            f();
        }
    }

    /// Runs `site` (an SSE4a instruction on xmm0 and xmm1) patched, in a function that loads
    /// xmm0 and xmm1 from `regs`, sets the carry flag, runs the place, and stores xmm0, the
    /// carry flag and rcx; returns them.
    fn run_patched(site: &[u8], insn: Sse4a, regs: [u64; 4]) -> ([u64; 2], u8, u64) {
        let mut code = vec![
            0xf3, 0x0f, 0x6f, 0x01, // movdqu xmm0, [rcx]
            0xf3, 0x0f, 0x6f, 0x49, 0x10, // movdqu xmm1, [rcx+16]
            0x49, 0x89, 0xc8, // mov r8, rcx
            0xf9, // stc
        ];
        let at = 3 + code.len();
        code.extend(site);
        code.extend([
            0x0f, 0x92, 0xc0, // setc al
            0x41, 0x88, 0x40, 0x20, // mov [r8+32], al
            0x49, 0x89, 0x48, 0x28, // mov [r8+40], rcx
            0xf3, 0x41, 0x0f, 0x7f, 0x00, // movdqu [r8], xmm0
            0xc3, // ret
        ]);
        let page = CodePage::new(3, &code);
        // SAFETY: our page; the place is the instruction just written.
        let to = unsafe { patch_sse4a(page.at(at), site, insn) }.expect("patched");
        assert_eq!(page.bytes(at, 1), [0xe9], "a jump to our code at {to:#x}");
        let mut buf = [0u64; 6];
        buf[..4].copy_from_slice(&regs);
        // SAFETY: the function above, which writes 48 bytes at its argument.
        unsafe {
            let f: extern "C" fn(*mut u64) = std::mem::transmute(page.at(3) as *const ());
            f(buf.as_mut_ptr());
        }
        ([buf[0], buf[1]], buf[4] as u8, buf[5])
    }

    /// #135: an `INSERTQ` or `EXTRQ` with immediate fields becomes a jump to our code, which
    /// gives what the emulator gives (the upper quadword kept), the flags and the general
    /// registers as they were.
    #[test]
    fn sse4a_sites_run_as_our_code_and_match_the_emulator() {
        let (dst, dst_hi, src, src_hi) = (0x0123_4567_89ab_cdefu64, 0xfedc_ba98_7654_3210u64, 0xa5a5_5a5a_dead_beefu64, 0x1111_2222_3333_4444u64);
        for (len, idx) in [(0u8, 0u8), (1, 0), (8, 8), (16, 48), (63, 1), (32, 40), (5, 63), (4, 60), (0x48, 0x43)] {
            let ins = [0xf2, 0x0f, 0x78, 0xc1, len, idx]; // insertq xmm0, xmm1, len, idx
            let (x, cf, rcx) = run_patched(&ins, Sse4a::Insertq { dst: 0, src: 1, len, idx }, [dst, dst_hi, src, src_hi]);
            assert_eq!(x, [crate::console_insn::insertq(dst, src, len, idx), dst_hi], "insertq {len} {idx}");
            assert_eq!(cf, 1, "flags as they were");
            assert_ne!(rcx, 0, "rcx as it was");
            let ext = [0x66, 0x0f, 0x78, 0xc0, len, idx]; // extrq xmm0, len, idx
            let (x, cf, _) = run_patched(&ext, Sse4a::Extrq { dst: 0, len, idx }, [dst, dst_hi, src, src_hi]);
            assert_eq!(x, [crate::console_insn::extrq(dst, len, idx), dst_hi], "extrq {len} {idx}");
            assert_eq!(cf, 1);
        }
    }

    /// Registers past xmm7 take REX.R in our code; a place across a quadword or too short is
    /// left alone.
    #[test]
    fn sse4a_registers_past_xmm7_and_places_left_alone() {
        assert_eq!(movq_from(0, 9), [0x66, 0x4c, 0x0f, 0x7e, 0xc8], "movq rax, xmm9");
        assert_eq!(movq_from(1, 2), [0x66, 0x48, 0x0f, 0x7e, 0xd1], "movq rcx, xmm2");
        let stub = sse4a_stub(Sse4a::Extrq { dst: 12, len: 8, idx: 0 }, 0x1000, 0x2000).expect("in reach");
        let movlpd = [0x66, 0x44, 0x0f, 0x12, 0x24, 0x24];
        assert!(stub.windows(6).any(|w| w == movlpd), "movlpd xmm12, [rsp]: {stub:02x?}");
        let ins = [0xf2, 0x0f, 0x78, 0xc1, 8, 8];
        let page = CodePage::new(5, &ins);
        // SAFETY: our page.
        unsafe {
            assert_eq!(patch_sse4a(page.at(5), &ins, Sse4a::Insertq { dst: 0, src: 1, len: 8, idx: 8 }), Err(Outcome::CrossesQuadword));
            assert_eq!(patch_sse4a(page.at(5), &ins[..4], Sse4a::Insertq { dst: 0, src: 1, len: 8, idx: 8 }), Err(Outcome::NoShortForm));
        }
        assert_eq!(page.bytes(5, 6), ins, "left as it was");
    }

    #[test]
    fn a_place_is_tried_once() {
        let page = CodePage::new(32, &[0x0f, 0x01, 0xfb]);
        let now = |p: &CodePage| {
            let b = p.bytes(32, 3);
            [Some(b[0]), Some(b[1]), Some(b[2])]
        };
        assert!(!was_patched(page.at(32), now(&page)));
        assert!(patch_once(page.at(32), true));
        assert!(was_patched(page.at(32), now(&page)));
        assert!(patch_once(page.at(32), true), "known: not patched again");
        assert_eq!(page.bytes(32, 3), [0xf3, 0x90, 0x90]);
        // The place no longer holds the patch (other code mapped there): not ours.
        assert!(!was_patched(
            page.at(32),
            [Some(0x0f), Some(0x0b), Some(0xcc)]
        ));
        let other = CodePage::new(32, &[0x90, 0x90, 0x90]);
        assert!(!patch_once(other.at(32), true));
        assert!(!was_patched(other.at(32), now(&other)));
    }
}
