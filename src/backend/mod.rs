//! WhatsApp connection: owns the whatsapp-rust Bot, the chat store writer, and translates
//! protocol events into store writes + `UiEvent`s, and UI `Command`s into protocol calls.
//!
//! CONTRACT FILE: `Command`, `UiEvent`, `Shared`, `UiSink`, `Backend`, `run` are shared with
//! the UI / shell. Owner of the bodies (`run` lifecycle loop): backend-core agent.

pub mod actions;
pub mod avatars;
pub mod downloads;
pub mod ingest;
pub mod jid;
pub mod gif;
pub mod presence;
pub mod stickers;

pub use gif::{GifItem, GifQuery};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use tokio::sync::{mpsc, oneshot};
use whatsapp_rust::prelude::{
    Bot, BotHandle, Event, EventHandler, EventInterest, EventKind, SqliteStore, StoreRelease,
};
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::waproto::whatsapp::device_props::PlatformType;
use whatsapp_rust::{Client, WAPatchName};

use crate::paths;
use crate::store::Store;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// UI → backend. All chat/id strings are canonical JIDs / message ids as stored in chats.db.
#[derive(Debug)]
pub enum Command {
    /// Chat shown in the conversation pane; drives read receipts + presence subscribe.
    OpenChat(String),
    SendText { chat: String, text: String, reply_to: Option<String> },
    SendFile { chat: String, path: PathBuf, caption: Option<String>, reply_to: Option<String> },
    /// Resend a failed own message (same id, stored raw).
    Retry { chat: String, id: String },
    Edit { chat: String, id: String, text: String },
    /// Delete for everyone.
    Revoke { chat: String, id: String },
    /// Empty emoji removes the own reaction.
    React { chat: String, id: String, emoji: String },
    /// UI requests are fire-and-forget; the backend dedupes in-flight downloads and limits
    /// concurrency (the UI sends this for every image/sticker that scrolls into view).
    Download { chat: String, id: String, then_open: bool },
    /// Send a sticker of the picker (`StickerItem::key`) by re-using its stored CDN
    /// reference; no re-upload. Bumps its recents position.
    SendSticker { chat: String, key: String, reply_to: Option<String> },
    /// Download the webp of a picker sticker that has no local file (`StickerItem::path` is
    /// None). Deduplicated and bounded; failures are silent. Answered by
    /// `UiEvent::StickersChanged`.
    FetchSticker(String),
    /// Turn an image file (png/jpg/webp/gif first frame) into a 512×512 WebP sticker, upload
    /// and send it; it also joins the recents.
    CreateSticker { chat: String, path: PathBuf, reply_to: Option<String> },
    /// Search GIPHY (needs `platform::giphy_key`). `req` is echoed in the answer so the UI can
    /// drop stale replies; `offset` pages (see `UiEvent::GifResults::next_offset`).
    GifSearch { req: u64, query: GifQuery, offset: u32 },
    /// Download the GIF's mp4 and send it as a looping GIF video (GIPHY attribution).
    SendGif { chat: String, item: GifItem, caption: Option<String>, reply_to: Option<String> },
    /// Fetch/refresh the profile picture of a chat or contact JID (canonical). Sent by the UI
    /// for visible avatars; the backend dedupes, throttles and skips fresh entries.
    FetchAvatar(String),
    /// Sent on every composer text change; the backend throttles.
    Typing { chat: String },
    /// Window focused/visible (true) or hidden/unfocused (false).
    WindowActive(bool),
    Logout,
    /// Restart the connection after StreamReplaced, keeping data.
    Reconnect,
    /// Graceful stop; the backend replies on the channel when done.
    Shutdown(oneshot::Sender<()>),
}

/// Backend → UI.
#[derive(Debug)]
pub enum UiEvent {
    /// QR code payload to render.
    Qr(String),
    Paired,
    /// History sync progress 0..=100.
    SyncProgress(u32),
    Connected,
    Disconnected,
    LoggedOut,
    Replaced,
    TemporaryBan(String),
    ChatsChanged,
    MessagesChanged(String),
    /// Profile picture file for this JID changed (downloaded, updated or removed).
    AvatarChanged(String),
    /// The sticker list changed (favorites synced, sticker seen/sent, file downloaded):
    /// re-read `ReadStore::stickers`.
    StickersChanged,
    /// Answer to `Command::GifSearch`; always sent once per request (empty `items` on
    /// failure, with an `Error` event alongside).
    GifResults { req: u64, offset: u32, items: Vec<GifItem>, next_offset: Option<u32> },
    /// Subtitle text for a DM header: "online", "last seen …", or "".
    Presence { chat: String, text: String },
    /// Typing/recording shown until `until` (`until <= now` clears it).
    Typing { chat: String, until: Instant },
    Error(String),
}

/// The CDN reference of a finished upload (`whatsapp_rust::upload::UploadResponse`, which is
/// not constructible outside the library, so message builders take this).
#[derive(Clone, Debug)]
pub struct Uploaded {
    pub url: String,
    pub direct_path: String,
    pub media_key: [u8; 32],
    pub file_enc_sha256: [u8; 32],
    pub file_sha256: [u8; 32],
    pub file_length: u64,
    pub media_key_timestamp: i64,
    pub streaming_sidecar: Option<Vec<u8>>,
}

impl From<whatsapp_rust::upload::UploadResponse> for Uploaded {
    fn from(u: whatsapp_rust::upload::UploadResponse) -> Self {
        Self {
            url: u.url,
            direct_path: u.direct_path,
            media_key: u.media_key,
            file_enc_sha256: u.file_enc_sha256,
            file_sha256: u.file_sha256,
            file_length: u.file_length,
            media_key_timestamp: u.media_key_timestamp,
            streaming_sidecar: u.streaming_sidecar,
        }
    }
}

/// State the UI writes and the backend reads.
#[derive(Default)]
pub struct Shared {
    /// Window visible and focused.
    pub active: AtomicBool,
    /// Canonical JID of the chat open in the UI.
    pub open_chat: Mutex<Option<String>>,
}

/// Sends `UiEvent`s and wakes the egui event loop.
#[derive(Clone)]
pub struct UiSink {
    tx: std::sync::mpsc::Sender<UiEvent>,
    ctx: egui::Context,
}

impl UiSink {
    pub fn new(tx: std::sync::mpsc::Sender<UiEvent>, ctx: egui::Context) -> Self {
        Self { tx, ctx }
    }

    pub fn send(&self, ev: UiEvent) {
        let _ = self.tx.send(ev);
        self.ctx.request_repaint();
    }
}

/// Everything an ingest/action handler needs for one connected session.
pub struct Backend {
    pub client: Arc<Client>,
    pub store: Arc<Store>,
    pub ui: UiSink,
    pub shared: Arc<Shared>,
    pub avatars: avatars::Avatars,
    pub downloads: downloads::Downloads,
}

impl Backend {
    /// Own canonical PN JID string (non-AD), once paired.
    pub fn own_jid(&self) -> Option<String> {
        self.client.pn().map(|j| j.to_non_ad().to_string())
    }
}

/// Lifecycle loop; runs for the life of the process on the tokio runtime. Builds the Bot,
/// forwards events to `ingest::handle_event`, commands to `actions::handle_command`, and
/// handles LoggedOut / StreamReplaced / Logout / Reconnect / Shutdown (see the plan, Step 3).
pub async fn run(mut cmd_rx: mpsc::UnboundedReceiver<Command>, ui: UiSink, shared: Arc<Shared>) {
    let Some(store) = open_store(&ui, &mut cmd_rx).await else { return };
    backfill_content(&store, &ui).await;
    backfill_stickers(&store, &ui).await;
    // Process-wide: group names only need syncing once, but again after a re-link.
    let groups_synced = Arc::new(AtomicBool::new(false));

    loop {
        let Session { handle, mut events } = match start_session(&ui).await {
            Ok(session) => session,
            Err(e) => {
                log::error!("could not start the WhatsApp session: {e:#}");
                ui.send(UiEvent::Error(format!("Could not start the WhatsApp connection: {e:#}")));
                if wait_or_shutdown(&mut cmd_rx, &ui, RETRY_DELAY).await {
                    return;
                }
                continue;
            }
        };
        let b = Arc::new(Backend {
            client: handle.client(),
            store: store.clone(),
            ui: ui.clone(),
            shared: shared.clone(),
            avatars: avatars::Avatars::default(),
            downloads: downloads::Downloads::default(),
        });
        b.avatars.start(&b);
        b.downloads.start(&b);

        let end = pump(&b, &mut events, &mut cmd_rx, &groups_synced).await;

        let unlinking = matches!(end, End::LoggedOut | End::Logout);
        if matches!(end, End::Logout) {
            let report = b.client.logout().await;
            log::info!("logout: deregistration {:?}", report.deregistration);
        }
        let released = b.client.store_release();
        stop_session(handle, b, unlinking.then_some(released)).await;

        let end = match end {
            End::Replaced => wait_for_restart(&mut cmd_rx, &ui).await,
            other => other,
        };
        match end {
            End::Shutdown(done) => {
                let _ = done.send(());
                return;
            }
            End::Closed => return,
            End::Reconnect => {}
            End::Dead => {
                log::error!("the WhatsApp event stream ended unexpectedly; restarting");
                if wait_or_shutdown(&mut cmd_rx, &ui, RETRY_DELAY).await {
                    return;
                }
            }
            End::LoggedOut | End::Logout => {
                wipe_session(&store, &ui).await;
                groups_synced.store(false, Ordering::Release);
            }
            End::Replaced => unreachable!("wait_for_restart never returns Replaced"),
        }
    }
}

/// Why a session's event/command loop ended.
enum End {
    /// The server unlinked this device.
    LoggedOut,
    /// The user asked to unlink.
    Logout,
    /// Another client took over the stream.
    Replaced,
    Reconnect,
    Shutdown(oneshot::Sender<()>),
    /// The UI dropped its command sender: the process is exiting.
    Closed,
    /// The bot stopped delivering events.
    Dead,
}

struct Session {
    handle: BotHandle,
    events: mpsc::UnboundedReceiver<Arc<Event>>,
}

/// Forwards bot events into an unbounded channel. The bus calls `handle_event` inline in
/// dispatch order, so the channel preserves that order and never drops an event.
struct Forwarder(mpsc::UnboundedSender<Arc<Event>>);

impl EventHandler for Forwarder {
    fn handle_event(&self, event: Arc<Event>) {
        let _ = self.0.send(event);
    }

    fn interest(&self) -> EventInterest {
        EventInterest::of(&[
            EventKind::Connected,
            EventKind::Disconnected,
            EventKind::PairSuccess,
            EventKind::PairError,
            EventKind::LoggedOut,
            EventKind::ClientOutdated,
            EventKind::StreamReplaced,
            EventKind::TemporaryBan,
            EventKind::Messages,
            EventKind::Receipt,
            EventKind::ChatPresence,
            EventKind::Presence,
            EventKind::GroupUpdate,
            EventKind::ContactUpdate,
            EventKind::PinUpdate,
            EventKind::MuteUpdate,
            EventKind::ArchiveUpdate,
            EventKind::MarkChatAsReadUpdate,
            EventKind::HistorySync,
            EventKind::PictureUpdate,
            EventKind::SelfPushNameUpdated,
            EventKind::FavoriteStickerUpdate,
            EventKind::RemoveRecentStickerUpdate,
        ])
    }
}

async fn open_store(
    ui: &UiSink,
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
) -> Option<Arc<Store>> {
    loop {
        match Store::open(&paths::chats_db()) {
            Ok(store) => return Some(Arc::new(store)),
            Err(e) => {
                log::error!("could not open the chat database: {e:#}");
                ui.send(UiEvent::Error(format!("Could not open the chat database: {e:#}")));
                if wait_or_shutdown(cmd_rx, ui, RETRY_DELAY).await {
                    return None;
                }
            }
        }
    }
}

/// One-time re-derivation of `forwarded` and descriptive labels for rows stored by older
/// versions; the UI is refreshed when anything changed.
async fn backfill_content(store: &Arc<Store>, ui: &UiSink) {
    let store = store.clone();
    match tokio::task::spawn_blocking(move || ingest::backfill_content(&store)).await {
        Ok(Ok(true)) => ui.send(UiEvent::ChatsChanged),
        Ok(Ok(false)) => {}
        Ok(Err(e)) => log::warn!("content backfill failed: {e:#}"),
        Err(e) => log::warn!("content backfill task failed: {e}"),
    }
}

/// One-time sticker table fill from the stored sticker messages.
async fn backfill_stickers(store: &Arc<Store>, ui: &UiSink) {
    let store = store.clone();
    match tokio::task::spawn_blocking(move || ingest::backfill_stickers(&store)).await {
        Ok(Ok(true)) => ui.send(UiEvent::StickersChanged),
        Ok(Ok(false)) => {}
        Ok(Err(e)) => log::warn!("sticker backfill failed: {e:#}"),
        Err(e) => log::warn!("sticker backfill task failed: {e}"),
    }
}

async fn start_session(ui: &UiSink) -> anyhow::Result<Session> {
    let backend = SqliteStore::open(&paths::session_db().to_string_lossy()).await?;
    let (tx, events) = mpsc::unbounded_channel();
    let qr_ui = ui.clone();
    let bot = Bot::builder()
        .with_backend(backend)
        .on_qr_code(move |code, _timeout| {
            let ui = qr_ui.clone();
            async move { ui.send(UiEvent::Qr(code)) }
        })
        .with_device_props(
            DevicePropsOverride::new()
                .with_os("Windows")
                .with_platform_type(PlatformType::DESKTOP),
        )
        .with_event_handler(Forwarder(tx))
        .build()
        .await?;
    Ok(Session { handle: bot.spawn(), events })
}

/// Event/command loop of one session. Events are handled sequentially so ingest stays ordered;
/// commands run on their own tasks so a slow upload never blocks events.
async fn pump(
    b: &Arc<Backend>,
    events: &mut mpsc::UnboundedReceiver<Arc<Event>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    groups_synced: &Arc<AtomicBool>,
) -> End {
    loop {
        tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else { return End::Dead };
                match &*ev {
                    Event::LoggedOut(_) => return End::LoggedOut,
                    Event::StreamReplaced(_) => {
                        b.ui.send(UiEvent::Replaced);
                        return End::Replaced;
                    }
                    Event::PairSuccess(_) => {
                        b.ui.send(UiEvent::Paired);
                        crate::platform::autostart_on_first_pair();
                    }
                    Event::PairError(e) => {
                        log::warn!("pairing failed: {e:?}");
                        b.ui.send(UiEvent::Error("Pairing failed. Try scanning the code again.".into()));
                    }
                    Event::ClientOutdated(_) => {
                        b.ui.send(UiEvent::Error(
                            "WhatsApp no longer accepts this version of WA Lite. Please update it.".into(),
                        ));
                    }
                    Event::Connected(_) => on_connected(b, groups_synced),
                    Event::Disconnected(_) => b.ui.send(UiEvent::Disconnected),
                    Event::TemporaryBan(ban) => {
                        b.ui.send(UiEvent::TemporaryBan(format!("{:?}", ban.code)));
                    }
                    _ => ingest::handle_event(b, ev).await,
                }
            }
            cmd = cmd_rx.recv() => match cmd {
                None => return End::Closed,
                Some(Command::Logout) => return End::Logout,
                Some(Command::Reconnect) => return End::Reconnect,
                Some(Command::Shutdown(done)) => return End::Shutdown(done),
                Some(cmd) => {
                    tokio::spawn(actions::handle_command(b.clone(), cmd));
                }
            },
        }
    }
}

/// v2: v1 ran with a filehash decoder that rejected the phone's favorites, so replay once more.
const RESYNC_FLAG: &str = "regular_low_resync_v2";
static RESYNC_RUNNING: AtomicBool = AtomicBool::new(false);

/// Once per account: replay the server's `regular_low` app-state snapshot so favorite
/// stickers (and the pin/archive/read state, applied replay-safely by ingest) that were
/// synced before this build listened for them reach the store. A normal app-state fetch,
/// no write. The flag is only set when the collection came back fully synced, so a failed
/// attempt is retried on the next connection.
async fn resync_regular_low(b: Arc<Backend>) {
    if RESYNC_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let done = b.store.with(|w| w.get_meta(RESYNC_FLAG)).is_ok_and(|v| v.is_some());
    if !done {
        match b.client.resync_app_state_collection(WAPatchName::RegularLow).await {
            Ok(report) if report.all_synced() => {
                log::info!("regular_low resync: synced {:?}", report.synced);
                if let Err(e) = b.store.with(|w| w.set_meta(RESYNC_FLAG, "1")) {
                    log::warn!("could not record the regular_low resync: {e:#}");
                }
            }
            Ok(report) => log::info!(
                "regular_low resync incomplete: synced {:?}, retryable {:?}, fatal {:?}, skipped {:?}",
                report.synced,
                report.retryable,
                report.fatal,
                report.skipped
            ),
            Err(e) => log::warn!("regular_low resync failed: {e}"),
        }
    }
    RESYNC_RUNNING.store(false, Ordering::Release);
}

fn on_connected(b: &Arc<Backend>, groups_synced: &Arc<AtomicBool>) {
    b.ui.send(UiEvent::Connected);
    if let Some(own) = b.own_jid()
        && let Err(e) = b.store.with(|w| w.set_meta("own_jid", &own))
    {
        log::warn!("could not store own_jid: {e:#}");
    }

    tokio::spawn(resync_regular_low(b.clone()));

    let b = b.clone();
    let groups_synced = groups_synced.clone();
    tokio::spawn(async move {
        if b.shared.active.load(Ordering::Relaxed) {
            presence::set(&b, true).await;
        }
        if groups_synced.load(Ordering::Acquire) {
            return;
        }
        let groups = match b.client.groups().list_participating().await {
            Ok(groups) => groups,
            Err(e) => {
                log::warn!("could not list groups: {e}");
                return;
            }
        };
        let store = b.store.clone();
        let written = tokio::task::spawn_blocking(move || {
            store.tx(|w| {
                for g in &groups {
                    if let Some(subject) = g.subject.as_deref().filter(|s| !s.is_empty()) {
                        w.set_group_name(&g.id.to_non_ad().to_string(), subject)?;
                    }
                }
                Ok(())
            })
        })
        .await;
        match written {
            Ok(Ok(())) => {
                groups_synced.store(true, Ordering::Release);
                b.ui.send(UiEvent::ChatsChanged);
            }
            Ok(Err(e)) => log::warn!("could not store group names: {e:#}"),
            Err(e) => log::warn!("group name task failed: {e}"),
        }
    });
}

/// Gracefully stop the bot. With `wait_release`, also wait until the session database is no
/// longer held, so it can be deleted.
async fn stop_session(handle: BotHandle, b: Arc<Backend>, wait_release: Option<StoreRelease>) {
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, handle.shutdown()).await {
        Ok(report) if report.is_clean() => {}
        Ok(_) => log::warn!("the bot did not shut down cleanly"),
        Err(_) => log::warn!("the bot did not shut down within {SHUTDOWN_TIMEOUT:?}"),
    }
    drop(b);
    if let Some(released) = wait_release
        && tokio::time::timeout(SHUTDOWN_TIMEOUT, released.wait()).await.is_err()
    {
        log::warn!("the session database is still in use after shutdown");
    }
}

/// Tell the user an action could not run because there is no session right now.
fn reject_offline(ui: &UiSink, cmd: &Command) {
    if let Command::GifSearch { req, offset, .. } = cmd {
        // The picker waits for exactly one answer per request.
        ui.send(UiEvent::GifResults { req: *req, offset: *offset, items: Vec::new(), next_offset: None });
    }
    // Focus/typing/chat-open signals are state, not user actions; nothing to report.
    if !matches!(cmd, Command::OpenChat(_) | Command::Typing { .. } | Command::WindowActive(_)) {
        ui.send(UiEvent::Error("Not connected: the action was not sent".to_owned()));
    }
}

/// After `StreamReplaced` only these commands matter; the rest are rejected.
async fn wait_for_restart(cmd_rx: &mut mpsc::UnboundedReceiver<Command>, ui: &UiSink) -> End {
    loop {
        match cmd_rx.recv().await {
            None => return End::Closed,
            Some(Command::Reconnect) => return End::Reconnect,
            Some(Command::Logout) => {
                // Not connected, so the phone cannot be told; only local data is removed.
                log::warn!("logging out while replaced: the device stays listed on the phone");
                return End::Logout;
            }
            Some(Command::Shutdown(done)) => return End::Shutdown(done),
            Some(cmd) => reject_offline(ui, &cmd),
        }
    }
}

/// Sleep for `delay`; returns true if the process is shutting down (already acknowledged).
async fn wait_or_shutdown(
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    ui: &UiSink,
    delay: Duration,
) -> bool {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return false,
            cmd = cmd_rx.recv() => match cmd {
                None => return true,
                Some(Command::Shutdown(done)) => {
                    let _ = done.send(());
                    return true;
                }
                Some(Command::Reconnect) => return false,
                Some(cmd) => reject_offline(ui, &cmd),
            },
        }
    }
}

/// Delete the session database and every locally stored chat/media, then tell the UI.
async fn wipe_session(store: &Arc<Store>, ui: &UiSink) {
    let db = paths::session_db();
    for suffix in ["", "-wal", "-shm"] {
        let mut path = db.clone().into_os_string();
        path.push(suffix);
        remove_with_retry(std::path::Path::new(&path)).await;
    }
    let store = store.clone();
    let media = paths::media_dir();
    match tokio::task::spawn_blocking(move || store.wipe(&media)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::error!("could not wipe the chat store: {e:#}"),
        Err(e) => log::error!("wipe task failed: {e}"),
    }
    ui.send(UiEvent::LoggedOut);
}

/// Windows keeps a file locked briefly after its last handle closes.
async fn remove_with_retry(path: &std::path::Path) {
    for attempt in 0..10 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) if attempt == 9 => log::error!("could not delete {}: {e}", path.display()),
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}
