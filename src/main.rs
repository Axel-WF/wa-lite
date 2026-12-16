//! WA Lite entry point. Owner: shell agent (see plan Step 1).
#![windows_subsystem = "windows"]

mod backend;
mod icon;
mod media;
mod notify;
mod paths;
mod platform;
mod store;
mod tray;
mod ui;
mod video;
mod window_frame;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::backend::{Shared, UiSink};

/// Window title; single-instance lookup (`FindWindowW`) depends on it never changing.
const WINDOW_TITLE: &str = "WA Lite";
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

fn main() -> eframe::Result {
    let background = std::env::args().any(|a| a == "--background");
    // Browse the stored chats without connecting (no tray, no backend, nothing is sent).
    // Runs alongside a normal instance; used for offline reading and UI checks.
    let offline = std::env::args().any(|a| a == "--offline");

    if !offline && !platform::acquire_single_instance() {
        return Ok(());
    }
    if let Err(e) = paths::init() {
        return Err(eframe::Error::AppCreation(e.into()));
    }
    init_logging();

    if let Err(e) = icon::write_png() {
        log::warn!("writing icon png failed: {e:#}");
    }
    if !offline {
        platform::fix_autostart_path();
    }

    // Create chats.db up front so the UI's read-only connection can open it.
    if let Err(e) = store::Store::open(&paths::chats_db()) {
        return Err(eframe::Error::AppCreation(e.into()));
    }
    let has_session = offline || paths::session_db().exists();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| eframe::Error::AppCreation(e.into()))?;

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ui_tx, ui_rx) = mpsc::channel();
    let shared = Arc::new(Shared::default());
    let pending_open = Arc::new(Mutex::new(None));
    notify::init(pending_open.clone());

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(if offline { "WA Lite (offline)" } else { WINDOW_TITLE })
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([600.0, 400.0])
            // Custom title bar and resize handles are drawn by `ui::window`.
            .with_decorations(false)
            .with_drag_and_drop(true)
            .with_icon(icon::icon_data())
            .with_visible(!background),
        renderer: eframe::Renderer::Glow,
        // Ctrl+C/X/V are translated by the UI itself: egui-winit ignores copied files.
        clipboard_shortcuts: false,
        ..Default::default()
    };

    let rt = runtime.handle().clone();
    let result = eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            if let Ok(RawWindowHandle::Win32(h)) = cc.window_handle().map(|h| h.as_raw()) {
                window_frame::install(h.hwnd.get());
                if !offline {
                    platform::set_hwnd(h.hwnd.get());
                    platform::restore_placement(background);
                }
            }
            let ctx = cc.egui_ctx.clone();
            let _ = platform::EGUI_CTX.set(ctx.clone());
            egui_extras::install_image_loaders(&ctx);

            let tray = if offline {
                None
            } else {
                match tray::create(cmd_tx.clone()) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        log::error!("tray creation failed: {e:#}");
                        None
                    }
                }
            };

            if offline {
                drop(ui_tx);
                let mut cmd_rx = cmd_rx;
                rt.spawn(async move { while cmd_rx.recv().await.is_some() {} });
            } else {
                rt.spawn(backend::run(cmd_rx, UiSink::new(ui_tx, ctx), shared.clone()));
            }

            Ok(Box::new(ui::App::new(
                cc,
                ui::AppInit {
                    ui_rx,
                    cmd_tx,
                    shared,
                    tray,
                    pending_open,
                    has_session,
                    start_hidden: background,
                    offline,
                },
            )))
        }),
    );
    // Don't let a stuck blocking task (file I/O, decode) hold the process open on quit.
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

fn init_logging() {
    let path = paths::log_file();
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    // Without a console (windows subsystem) a log file is the only diagnostic channel.
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,wa_lite=info"))
        .target(env_logger::Target::Pipe(Box::new(file)))
        .init();
    std::panic::set_hook(Box::new(|info| log::error!("panic: {info}")));
}
