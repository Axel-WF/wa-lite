//! Tray icon + menu. Owner: shell agent.

use anyhow::Context as _;
use tokio::sync::mpsc::UnboundedSender;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::backend::Command;
use crate::platform;

/// Create the tray (main thread). Keep the returned handle alive for the process lifetime.
pub fn create(cmd_tx: UnboundedSender<Command>) -> anyhow::Result<TrayIcon> {
    let open = MenuItem::new("Open", true, None);
    let autostart = CheckMenuItem::new("Start with Windows", true, platform::autostart_enabled(), None);
    let logout = MenuItem::new("Log out", true, None);
    let quit = MenuItem::new("Quit", true, None);

    let menu = Menu::new();
    menu.append_items(&[&open, &autostart, &PredefinedMenuItem::separator(), &logout, &quit])?;

    let (open_id, autostart_id, logout_id, quit_id) =
        (open.id().clone(), autostart.id().clone(), logout.id().clone(), quit.id().clone());

    TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            platform::show_window();
        }
    }));

    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        if event.id == open_id {
            platform::show_window();
        } else if event.id == autostart_id {
            // The native menu already flipped the check mark; mirror it in the registry.
            let enable = !platform::autostart_enabled();
            if let Err(e) = platform::set_autostart(enable) {
                log::warn!("toggling autostart failed: {e:#}");
            }
        } else if event.id == logout_id {
            let _ = cmd_tx.send(Command::Logout);
            platform::show_window();
        } else if event.id == quit_id {
            platform::QUIT_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
            platform::show_window();
        }
    })));

    TrayIconBuilder::new()
        .with_icon(crate::icon::tray_icon())
        .with_tooltip("WA Lite")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .context("creating tray icon")
}
