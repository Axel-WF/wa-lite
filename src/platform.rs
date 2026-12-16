//! Win32 helpers: single instance, window show/hide, autostart. Owner: shell agent.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use anyhow::Context as _;
use eframe::egui;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND as WinHwnd, RECT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowPlacement, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SW_HIDE, SW_RESTORE,
    SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SW_SHOWNORMAL, SetForegroundWindow,
    SetWindowPlacement, ShowWindow, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
};
use windows::core::w;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "WA Lite";
const APP_KEY: &str = r"Software\WALite";
const INIT_MARKER: &str = "AutostartInitialized";
/// HWND of the running instance's main window, for the single-instance handoff.
const HWND_VALUE: &str = "MainWindow";
/// Saved window placement: "left,top,right,bottom,maximized" (restore rect in workspace
/// coordinates, as Get/SetWindowPlacement use them).
const PLACEMENT_VALUE: &str = "WindowPlacement";
/// The user's own GIPHY API key (REG_SZ).
const GIPHY_KEY_VALUE: &str = "GiphyApiKey";

/// Main window HWND, set once in the eframe creation closure via `set_hwnd`.
static HWND: AtomicIsize = AtomicIsize::new(0);

/// Remember the main window handle, in-process and in the registry so a second launch can
/// find it. (Title lookup with FindWindowW does not find the eframe window.)
pub fn set_hwnd(h: isize) {
    HWND.store(h, Ordering::Relaxed);
    let saved = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(APP_KEY)
        .and_then(|(key, _)| key.set_value(HWND_VALUE, &(h as u64)));
    if let Err(e) = saved {
        log::warn!("cannot record the window handle: {e}");
    }
}

/// Set by the tray "Quit" item; the App runs the quit sequence on its next frame.
pub static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// egui context, for repaint requests from tray/toast callbacks.
pub static EGUI_CTX: OnceLock<egui::Context> = OnceLock::new();

fn show(h: WinHwnd) {
    // SAFETY: plain Win32 calls on a window handle; a stale handle just makes them fail.
    unsafe {
        let cmd = if IsIconic(h).as_bool() {
            SW_RESTORE
        } else if !IsWindowVisible(h).as_bool()
            && !IsZoomed(h).as_bool()
            && load_placement().is_some_and(|p| p.maximized)
        {
            // Started hidden (autostart): the saved maximize was not applied yet.
            SW_SHOWMAXIMIZED
        } else {
            // A window hidden to the tray keeps its maximized state through SW_SHOW.
            SW_SHOW
        };
        let _ = ShowWindow(h, cmd);
        let _ = SetForegroundWindow(h);
    }
}

struct Placement {
    rect: RECT,
    maximized: bool,
}

fn load_placement() -> Option<Placement> {
    let s: String = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(APP_KEY)
        .and_then(|k| k.get_value(PLACEMENT_VALUE))
        .ok()?;
    let mut it = s.split(',').map(|v| v.trim().parse::<i32>());
    let mut next = || it.next()?.ok();
    let rect = RECT { left: next()?, top: next()?, right: next()?, bottom: next()? };
    let maximized = next()? != 0;
    (rect.right - rect.left >= 200 && rect.bottom - rect.top >= 150).then_some(Placement { rect, maximized })
}

/// Persist the main window's restore rectangle and maximized state. Called when the
/// geometry settles, when hiding to the tray, and on quit.
pub fn save_placement() {
    let Some(h) = main_hwnd() else { return };
    let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: valid out-pointer with `length` set, as GetWindowPlacement requires.
    let (ok, zoomed, iconic, visible) = unsafe {
        (
            GetWindowPlacement(h, &mut wp).is_ok(),
            IsZoomed(h).as_bool(),
            IsIconic(h).as_bool(),
            IsWindowVisible(h).as_bool(),
        )
    };
    if !ok {
        return;
    }
    let maximized = zoomed
        || (iconic && wp.flags.contains(WPF_RESTORETOMAXIMIZED))
        || (wp.showCmd == SW_SHOWMINIMIZED.0 as u32 && wp.flags.contains(WPF_RESTORETOMAXIMIZED))
        // Never shown since a hidden start: keep the saved state instead of losing it.
        || (!visible && load_placement().is_some_and(|p| p.maximized));
    let r = wp.rcNormalPosition;
    let value = format!("{},{},{},{},{}", r.left, r.top, r.right, r.bottom, u8::from(maximized));
    let saved = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(APP_KEY)
        .and_then(|(key, _)| key.set_value(PLACEMENT_VALUE, &value));
    if let Err(e) = saved {
        log::warn!("cannot save the window placement: {e}");
    }
}

/// Apply the saved placement to the freshly created window. Skipped when the saved rectangle
/// is on no connected monitor (e.g. a monitor was unplugged), so the window stays reachable.
pub fn restore_placement(background: bool) {
    let (Some(h), Some(p)) = (main_hwnd(), load_placement()) else { return };
    // SAFETY: valid RECT pointer; a null HMONITOR means no intersecting monitor.
    if unsafe { MonitorFromRect(&p.rect, MONITOR_DEFAULTTONULL) }.is_invalid() {
        return;
    }
    let cmd = if background {
        SW_HIDE
    } else if p.maximized {
        SW_SHOWMAXIMIZED
    } else {
        SW_SHOWNORMAL
    };
    let wp = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        showCmd: cmd.0 as u32,
        rcNormalPosition: p.rect,
        ..Default::default()
    };
    // SAFETY: valid in-pointer with `length` set.
    if let Err(e) = unsafe { SetWindowPlacement(h, &wp) } {
        log::warn!("cannot restore the window placement: {e}");
    }
}

fn main_hwnd() -> Option<WinHwnd> {
    match HWND.load(Ordering::Relaxed) {
        0 => None,
        h => Some(WinHwnd(h as *mut c_void)),
    }
}

/// Returns false if another instance is running (after bringing its window to front).
pub fn acquire_single_instance() -> bool {
    // SAFETY: plain Win32 calls with static wide-string literals.
    unsafe {
        // The handle is deliberately never closed: the mutex must live as long as the process.
        match CreateMutexW(None, true, w!("Local\\WALite.SingleInstance")) {
            Ok(_) if GetLastError() != ERROR_ALREADY_EXISTS => true,
            Ok(_) => {
                let saved = RegKey::predef(HKEY_CURRENT_USER)
                    .open_subkey(APP_KEY)
                    .and_then(|key| key.get_value::<u64, _>(HWND_VALUE));
                if let Ok(h) = saved {
                    let h = WinHwnd(h as isize as *mut c_void);
                    if IsWindow(Some(h)).as_bool() {
                        show(h);
                    }
                }
                false
            }
            Err(e) => {
                log::warn!("single-instance mutex failed: {e}");
                true
            }
        }
    }
}

/// SW_HIDE on the main window.
pub fn hide_window() {
    if let Some(h) = main_hwnd() {
        // SAFETY: see `show`.
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// SW_SHOW + SW_RESTORE + SetForegroundWindow, then request a repaint.
pub fn show_window() {
    if let Some(h) = main_hwnd() {
        show(h);
    }
    if let Some(ctx) = EGUI_CTX.get() {
        // eframe may not service a window it considers hidden; ask for visibility explicitly too.
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.request_repaint();
    }
}

fn run_key(access: u32) -> std::io::Result<RegKey> {
    RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, access)
}

fn run_command() -> anyhow::Result<String> {
    let exe = std::env::current_exe().context("cannot resolve current exe")?;
    Ok(format!("\"{}\" --background", exe.display()))
}

pub fn autostart_enabled() -> bool {
    run_key(KEY_READ).is_ok_and(|k| k.get_value::<String, _>(RUN_VALUE).is_ok())
}

/// Write/delete `HKCU\...\Run\"WA Lite"` = `"<exe>" --background`.
pub fn set_autostart(enabled: bool) -> anyhow::Result<()> {
    let key = run_key(KEY_SET_VALUE)?;
    if enabled {
        key.set_value(RUN_VALUE, &run_command()?)?;
    } else if let Err(e) = key.delete_value(RUN_VALUE)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(())
}

/// Startup: rewrite the Run value if it points at a different exe path.
pub fn fix_autostart_path() {
    let Ok(key) = run_key(KEY_READ | KEY_SET_VALUE) else { return };
    let Ok(current) = key.get_value::<String, _>(RUN_VALUE) else { return };
    let want = match run_command() {
        Ok(w) => w,
        Err(e) => return log::warn!("autostart path fix: {e:#}"),
    };
    if current != want
        && let Err(e) = key.set_value(RUN_VALUE, &want)
    {
        log::warn!("autostart path fix: {e}");
    }
}

/// The GIPHY API key from `HKCU\Software\WALite\GiphyApiKey`; None when unset or blank.
pub fn giphy_key() -> Option<String> {
    let app = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(APP_KEY, KEY_READ).ok()?;
    let key: String = app.get_value(GIPHY_KEY_VALUE).ok()?;
    let key = key.trim();
    (!key.is_empty()).then(|| key.to_owned())
}

/// Store the GIPHY API key; None or a blank string removes it.
pub fn set_giphy_key(key: Option<&str>) -> anyhow::Result<()> {
    let (app, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(APP_KEY)?;
    match key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(key) => app.set_value(GIPHY_KEY_VALUE, &key)?,
        None => {
            if let Err(e) = app.delete_value(GIPHY_KEY_VALUE)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
    }
    Ok(())
}

/// On first successful pairing: enable autostart unless it was ever initialized before
/// (marker `HKCU\Software\WALite\AutostartInitialized`).
pub fn autostart_on_first_pair() {
    let result = (|| -> anyhow::Result<()> {
        let (app, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(APP_KEY)?;
        if app.get_value::<u32, _>(INIT_MARKER).is_ok() {
            return Ok(());
        }
        app.set_value(INIT_MARKER, &1u32)?;
        set_autostart(true)
    })();
    if let Err(e) = result {
        log::warn!("autostart on first pair: {e:#}");
    }
}
