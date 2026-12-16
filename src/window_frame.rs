//! Win32 tweaks for the borderless main window (custom title bar): the DWM drop shadow and
//! rounded corners Windows 11 gives undecorated windows.

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
use windows::Win32::UI::Controls::MARGINS;

/// Window handle recorded by `install`, for the debug harness.
static HANDLE: AtomicIsize = AtomicIsize::new(0);

/// Give the undecorated window its shadow (a 1px glass frame, the same trick winit uses for
/// `with_undecorated_shadow`).
pub fn install(hwnd: isize) {
    HANDLE.store(hwnd, Ordering::Relaxed);
    let margins = MARGINS { cxLeftWidth: 1, cxRightWidth: 1, cyTopHeight: 1, cyBottomHeight: 1 };
    // SAFETY: plain DWM call on our own window; a stale handle just makes it fail.
    if let Err(e) = unsafe { DwmExtendFrameIntoClientArea(HWND(hwnd as *mut c_void), &margins) } {
        log::warn!("cannot enable the window shadow: {e}");
    }
}

/// Debug harness only: make the window refuse activation, so that scripted maximize/restore
/// of the off-screen test window can never take the keyboard focus from the user.
#[cfg(debug_assertions)]
pub fn never_activate() {
    use windows::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_EX_NOACTIVATE};
    let h = HANDLE.load(Ordering::Relaxed);
    if h == 0 {
        return;
    }
    let hwnd = HWND(h as *mut c_void);
    // SAFETY: style read/modify/write on our own window.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_NOACTIVATE.0 as isize);
    }
}
