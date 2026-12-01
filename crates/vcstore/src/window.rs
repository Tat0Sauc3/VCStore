//! The title's window: made on the main thread, which then pumps its messages until the
//! title ends or the player closes it.
//!
//! The swap chain (`vcs_gpu_back::d3d12::SwapChain`) presents into it. Keyboard, mouse
//! and pad input reach the title through the HLE's input modules, which read the devices
//! themselves; the menu's mouse wheel is handed to the HLE here.

use std::sync::atomic::{AtomicIsize, Ordering};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GetMessageW, IDC_ARROW, LoadCursorW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, SW_SHOW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_MOUSEWHEEL, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::w;

/// Asks the window to close (from any thread).
const WM_END: u32 = WM_APP + 1;

static WINDOW: AtomicIsize = AtomicIsize::new(0);

/// What a close message to our window does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Close {
    /// The player (or another program) closed it while the title runs: the title ends as
    /// when its own window is closed (suspended, the run's summaries logged, the process
    /// ended), not under the title's live threads by the C runtime's exit.
    EndTitle,
    /// The title has ended ([`close`]): the window goes and the run returns.
    Window,
}

const fn close_of(msg: u32) -> Option<Close> {
    match msg {
        WM_CLOSE => Some(Close::EndTitle),
        WM_END => Some(Close::Window),
        _ => None,
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match (msg, close_of(msg)) {
        (WM_MOUSEWHEEL, _) => {
            vcs_hle::seam::ui::push_settings_menu_wheel(((wparam.0 >> 16) & 0xffff) as u16 as i16);
            LRESULT(0)
        }
        (_, Some(Close::EndTitle)) => {
            vcs_hle::modules::lifecycle::close_requested("VCStore's window closed");
            LRESULT(0)
        }
        (_, Some(Close::Window)) => {
            // SAFETY: our own window, on its thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        (WM_DESTROY, _) => {
            WINDOW.store(0, Ordering::Release);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the system's default handling of a message of our window.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Makes the window, its client area `width` x `height`.
pub fn open(title: &str, width: u32, height: u32) -> Result<HWND> {
    // SAFETY: plain window class and window creation on this thread.
    unsafe {
        let instance = GetModuleHandleW(None).context("GetModuleHandleW")?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("VCStoreTitle"),
            ..Default::default()
        };
        RegisterClassW(&raw const class);
        let mut rect = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        let _ = AdjustWindowRect(&raw mut rect, WS_OVERLAPPEDWINDOW, false);
        let name: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("VCStoreTitle"),
            windows::core::PCWSTR(name.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .context("CreateWindowExW")?;
        let _ = ShowWindow(hwnd, SW_SHOW);
        WINDOW.store(hwnd.0 as isize, Ordering::Release);
        Ok(hwnd)
    }
}

/// Pumps the window's messages until it is closed (by the player, or by [`close`]).
pub fn pump() {
    let mut msg = MSG::default();
    // SAFETY: this thread's own message loop.
    unsafe {
        while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

/// Closes the window from any thread (the title ended).
pub fn close() {
    let hwnd = WINDOW.load(Ordering::Acquire);
    if hwnd != 0 {
        // SAFETY: a message to our own window; ignored if it is gone.
        let _ = unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_END, WPARAM(0), LPARAM(0)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_our_window_ends_the_title_and_the_titles_end_closes_it() {
        assert_eq!(close_of(WM_CLOSE), Some(Close::EndTitle));
        assert_eq!(close_of(WM_END), Some(Close::Window));
        assert_eq!(close_of(WM_DESTROY), None);
        assert_eq!(close_of(WM_MOUSEWHEEL), None);
    }
}
