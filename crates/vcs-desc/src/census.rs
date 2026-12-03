//! `VCSTORE_VIEW_CENSUS=1` (off by default; a diagnostic): the views the host could not
//! make, by reason, each reason with its first [`SAMPLES`] views as they came: where in
//! the heap (a direct slot, or an entry of a table and the heap slot it starts at), the
//! usage, the descriptor's words and their decoded fields. What #79 asks to tell apart:
//! views the title really writes so, and views our decoding gets wrong.
//!
//! The words are the canonical ones the view cache keys on (the decoded view encoded
//! again), which drop only bits the decoder ignores. Every view not made is counted,
//! including each time the same one is asked for again (a view not made is not cached).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::decode::View;
use crate::host::Usage;

/// Views kept per reason.
pub const SAMPLES: usize = 4;

/// Where in the heap a view not made was asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum From {
    /// A slot of the direct region.
    Direct(u32),
    /// Entry `entry` of a table whose entries start at heap slot `first` (`None`: a
    /// table the caller read the words of itself, for a list recorded before its
    /// submission).
    Table { first: Option<u32>, entry: u32 },
}

/// One view not made.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Sample {
    pub from: From,
    pub usage: Usage,
    pub words: [u32; 8],
    pub view: View,
}

/// A reason: how many views were not made for it, the first ones, and how many of
/// those were told ([`Census::take_new`]).
#[derive(Default)]
struct Reason {
    why: &'static str,
    count: u64,
    samples: Vec<Sample>,
    told: usize,
}

/// The views not made, by reason in the order first met.
#[derive(Default)]
pub struct Census {
    reasons: Vec<Reason>,
}

impl Census {
    /// Counts a view not made for `why`; keeps it if its reason has fewer than
    /// [`SAMPLES`].
    pub fn note(&mut self, why: &'static str, sample: Sample) {
        let found = self.reasons.iter().position(|r| r.why == why);
        let i = found.unwrap_or_else(|| {
            self.reasons.push(Reason { why, ..Reason::default() });
            self.reasons.len() - 1
        });
        let r = &mut self.reasons[i];
        r.count += 1;
        if r.samples.len() < SAMPLES {
            r.samples.push(sample);
        }
    }

    /// The views kept since the last call, one line each, with their reason.
    pub fn take_new(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        for r in &mut self.reasons {
            for s in &r.samples[r.told..] {
                let words: Vec<String> = s.words.iter().map(|w| format!("{w:08x}")).collect();
                lines.push(format!("{}: {:?}, {:?}, words {}, {:?}", r.why, s.from, s.usage, words.join(" "), s.view));
            }
            r.told = r.samples.len();
        }
        lines
    }

    /// Views not made so far, by reason.
    #[must_use]
    pub fn counts(&self) -> Vec<(&'static str, u64)> {
        self.reasons.iter().map(|r| (r.why, r.count)).collect()
    }
}

static CENSUS: Mutex<Census> = Mutex::new(Census { reasons: Vec::new() });
static FORCED: AtomicBool = AtomicBool::new(false);

/// Whether the census runs (`VCSTORE_VIEW_CENSUS=1`).
#[must_use]
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    FORCED.load(Ordering::Relaxed)
        || *ON.get_or_init(|| std::env::var_os("VCSTORE_VIEW_CENSUS").is_some_and(|v| v == "1"))
}

/// Notes a view the host did not make for `why`, if the census runs.
pub fn note(why: &'static str, from: From, usage: Usage, words: [u32; 8], view: &View) {
    if on() {
        let sample = Sample { from, usage, words, view: *view };
        CENSUS.lock().unwrap_or_else(PoisonError::into_inner).note(why, sample);
    }
}

/// The views noted since the last call, one line each, with their reason (for the
/// run's log; this crate logs nothing itself).
#[must_use]
pub fn take_new() -> Vec<String> {
    CENSUS.lock().unwrap_or_else(PoisonError::into_inner).take_new()
}

/// Views not made so far, by reason, in the order first met.
#[must_use]
pub fn counts() -> Vec<(&'static str, u64)> {
    CENSUS.lock().unwrap_or_else(PoisonError::into_inner).counts()
}

/// Runs the census in this process whatever the switch says (tests).
#[cfg(test)]
pub(crate) fn force_on() {
    FORCED.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{decode_view, BufferView, Sel};

    fn sample(from: From, address: u64) -> Sample {
        let b = BufferView { address, stride: 16, records: 4, swizzle: Sel::XYZW, format: 77, index_stride: 0, add_tid: false, swizzle_enable: 0, oob_select: 0 };
        let w = b.encode();
        let words = [w[0], w[1], w[2], w[3], 0, 0, 0, 0];
        Sample { from, usage: Usage::SrvRaw, words, view: decode_view(words).unwrap() }
    }

    /// Every view is counted under its reason; the first [`SAMPLES`] of each are kept and
    /// told once, with where they came from, their words and their decoded fields.
    #[test]
    fn views_are_counted_and_the_first_of_each_reason_told_once() {
        let mut c = Census::default();
        for i in 0..6 {
            c.note("a reason", sample(From::Direct(i), 0x1000 + u64::from(i) * 0x100));
        }
        c.note("another", sample(From::Table { first: Some(40), entry: 2 }, 0x9000));
        assert_eq!(c.counts(), vec![("a reason", 6), ("another", 1)]);
        let lines = c.take_new();
        assert_eq!(lines.len(), SAMPLES + 1, "{lines:#?}");
        assert!(lines[0].starts_with("a reason: Direct(0), SrvRaw, words "), "{}", lines[0]);
        assert!(lines[0].contains("address: 4096"), "decoded fields: {}", lines[0]);
        assert!(lines[SAMPLES].starts_with("another: Table { first: Some(40), entry: 2 }"), "{}", lines[SAMPLES]);
        assert!(c.take_new().is_empty(), "told once");
        c.note("another", sample(From::Direct(9), 0xa000));
        assert_eq!(c.take_new().len(), 1, "a new sample of a reason with room is told");
    }
}
