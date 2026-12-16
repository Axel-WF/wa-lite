//! Windows toast notifications. Owner: shell agent.

use std::sync::{Arc, Mutex, OnceLock};

use tauri_winrt_notification::{IconCrop, Sound, Toast};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use crate::{paths, platform};

const AUMID: &str = "WALite.Desktop";

static PENDING_OPEN: OnceLock<Arc<Mutex<Option<String>>>> = OnceLock::new();

/// Register the AUMID (HKCU) and remember where toast clicks put the chat to open.
pub fn init(pending_open: Arc<Mutex<Option<String>>>) {
    let _ = PENDING_OPEN.set(pending_open);
    if let Err(e) = register_aumid() {
        log::warn!("AUMID registration failed: {e}");
    }
}

fn register_aumid() -> std::io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(format!(r"Software\Classes\AppUserModelId\{AUMID}"))?;
    key.set_value("DisplayName", &"WA Lite")?;
    key.set_value("IconUri", &paths::icon_png().to_string_lossy().into_owned())
}

/// Toast for one message; clicking it shows the window and opens `chat`.
pub fn message(chat: &str, title: &str, body: &str) {
    spawn_toast(title.to_owned(), body.to_owned(), Some(chat.to_owned()));
}

/// "N new messages in M chats"; clicking shows the window.
pub fn summary(messages: usize, chats: usize) {
    let chats_word = if chats == 1 { "chat" } else { "chats" };
    let body = format!("{messages} new messages in {chats} {chats_word}");
    spawn_toast("WA Lite".to_owned(), body, None);
}

struct ToastJob {
    title: String,
    body: String,
    open_chat: Option<String>,
}

static TOAST_TX: OnceLock<std::sync::mpsc::Sender<ToastJob>> = OnceLock::new();

/// `show()` talks to WinRT synchronously, so toasts are shown from a dedicated thread. It lives
/// for the whole process: the WinRT activation callback needs the thread's (implicit MTA)
/// apartment to outlive the toast, and a per-toast thread would tear it down on exit.
fn spawn_toast(title: String, body: String, open_chat: Option<String>) {
    let tx = TOAST_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<ToastJob>();
        let spawned = std::thread::Builder::new().name("toast".into()).spawn(move || {
            for job in rx {
                show(job);
            }
        });
        if let Err(e) = spawned {
            log::warn!("spawning toast thread failed: {e}");
        }
        tx
    });
    let _ = tx.send(ToastJob { title, body, open_chat });
}

fn show(ToastJob { title, body, open_chat }: ToastJob) {
    let toast = Toast::new(AUMID)
        .title(&title)
        .text1(&body)
        .icon(&paths::icon_png(), IconCrop::Circular, "WA Lite")
        .sound(Some(Sound::Default))
        .on_activated(move |_| {
            if let (Some(chat), Some(pending)) = (&open_chat, PENDING_OPEN.get()) {
                *pending.lock().unwrap() = Some(chat.clone());
            }
            platform::show_window();
            Ok(())
        });
    if let Err(e) = toast.show() {
        log::warn!("showing toast failed: {e}");
    }
}
