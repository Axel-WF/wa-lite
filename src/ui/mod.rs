//! egui front end. Owner: UI agent.

mod attach;
mod avatar;
mod bubble;
mod chat_list;
mod composer;
mod conversation;
#[cfg(debug_assertions)]
mod devscript;
mod emoji;
mod gif_player;
mod markdown;
mod media_picker;
mod rail;
mod theme;
mod wallpaper;
mod window;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, Frame, Margin, RichText, TextureHandle, TextureOptions};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use crate::backend::{Command, Shared, UiEvent};
use crate::store::query::{ChatRow, MsgRow, ReadStore};

use chat_list::{ChatItem, SearchResults};
use avatar::Avatars;
use chat_list::ChatFilter;
use bubble::MsgMeta;
use conversation::{OpenChat, Thumbs};
use emoji::Emoji;
use media_picker::{KeyDialog, KeyDialogResult, MediaPicker};
use wallpaper::Wallpaper;

/// Everything `main` hands to the App.
pub struct AppInit {
    pub ui_rx: std::sync::mpsc::Receiver<UiEvent>,
    pub cmd_tx: UnboundedSender<Command>,
    pub shared: Arc<Shared>,
    /// Kept alive by the App.
    pub tray: Option<tray_icon::TrayIcon>,
    /// Set by toast clicks: chat to open on the next frame.
    pub pending_open: Arc<Mutex<Option<String>>>,
    /// `session.db` existed at startup (skip the pairing screen).
    pub has_session: bool,
    /// Started with `--background` (autostart): stay in the tray.
    pub start_hidden: bool,
    /// `--offline`: no backend; the title bar says so.
    pub offline: bool,
}

const TOAST_TTL: Duration = Duration::from_secs(5);
const QUIT_GRACE: Duration = Duration::from_secs(3);
/// Window geometry is saved once it has been stable this long (and on hide/quit).
const PLACEMENT_SETTLE: Duration = Duration::from_secs(1);

enum Screen {
    Pairing(Option<TextureHandle>),
    Syncing(u32),
    Main,
}

enum Banner {
    Disconnected,
    Replaced,
    Banned(String),
}

enum Mode {
    Normal,
    Reply(MsgRow),
    Edit(MsgRow),
}

pub struct App {
    ui_rx: std::sync::mpsc::Receiver<UiEvent>,
    cmd_tx: UnboundedSender<Command>,
    shared: Arc<Shared>,
    tray: Option<tray_icon::TrayIcon>,
    pending_open: Arc<Mutex<Option<String>>>,

    screen: Screen,
    /// A `Connected` event arrived since the last `Paired`.
    connected: bool,
    banner: Option<Banner>,
    toast: Option<(String, Instant)>,

    read: ReadStore,
    chats: Vec<ChatItem>,
    archived_count: i64,
    show_archived: bool,
    search: String,
    search_results: Option<SearchResults>,
    chat_filter: ChatFilter,
    /// Colour emoji layout/painting and the picker, shared by the chat list and conversation.
    emoji: Emoji,
    avatars: Avatars,
    picker: MediaPicker,
    /// Inline GIF playback in bubbles.
    gif_players: gif_player::GifPlayers,
    /// Unix seconds when the app started (GIFs newer than this autoplay once).
    started_at: i64,
    /// Files/GIFs waiting in the preview of the open chat.
    attach: Option<attach::AttachState>,
    /// Conversation pane (below the header) of the last frame, for the drop overlay.
    conv_rect: egui::Rect,
    /// GIPHY key dialog opened from the rail settings.
    key_dialog: Option<KeyDialog>,
    /// Own JID and profile picture file (rail), refreshed with the chat list.
    own_jid: Option<String>,
    own_avatar: Option<String>,
    wallpaper: Wallpaper,
    app_icon: Option<TextureHandle>,
    offline: bool,

    open: Option<OpenChat>,
    /// Bumped on every chat open; salts the message scroll area so it starts stuck to the bottom.
    open_seq: u64,
    composer: String,
    mode: Mode,
    drafts: HashMap<String, String>,
    focus_composer: bool,

    thumbs: Thumbs,
    meta: HashMap<String, MsgMeta>,
    /// Message id currently playing / waiting for its download before playing.
    playing: Option<String>,
    pending_play: Option<(String, String)>,

    viewer: Option<String>,
    confirm_delete: Option<(String, String)>,

    last_active: Option<bool>,
    /// The window was hidden to the tray; `ui()` is not called until it is shown again.
    hidden: bool,
    /// eframe shows the window after its first painted frame regardless of
    /// `with_visible(false)`, so a `--background` start hides it again right after.
    hide_after_first_frame: bool,
    /// Last seen (outer rect, maximized), to notice moves/resizes.
    last_geom: Option<(egui::Rect, bool)>,
    /// Geometry changed at this time and is not saved yet.
    placement_dirty: Option<Instant>,
    /// Debug builds: scripted UI driver for visual checks (`WA_LITE_UI_SCRIPT`).
    #[cfg(debug_assertions)]
    dev: Option<devscript::DevScript>,
    quitting: bool,
    quit: Option<(oneshot::Receiver<()>, Instant)>,
}

fn send(tx: &UnboundedSender<Command>, cmd: Command) {
    if tx.send(cmd).is_err() {
        log::warn!("backend command channel closed");
    }
}

impl App {
    /// Called inside the eframe creation closure (after the store file exists).
    pub fn new(cc: &eframe::CreationContext<'_>, init: AppInit) -> Self {
        theme::apply(&cc.egui_ctx);
        let read = ReadStore::open(&crate::paths::chats_db()).expect("opening chats.db read-only");
        let avatars = Avatars::new(init.cmd_tx.clone());
        let mut app = Self {
            ui_rx: init.ui_rx,
            cmd_tx: init.cmd_tx,
            shared: init.shared,
            tray: init.tray,
            pending_open: init.pending_open,
            screen: if init.has_session { Screen::Main } else { Screen::Pairing(None) },
            connected: false,
            banner: None,
            toast: None,
            read,
            chats: Vec::new(),
            archived_count: 0,
            show_archived: false,
            search: String::new(),
            search_results: None,
            chat_filter: ChatFilter::default(),
            emoji: Emoji::new(),
            avatars,
            picker: MediaPicker::new(),
            gif_players: gif_player::GifPlayers::new(),
            started_at: chrono::Utc::now().timestamp(),
            attach: None,
            conv_rect: egui::Rect::NOTHING,
            key_dialog: None,
            own_jid: None,
            own_avatar: None,
            wallpaper: Wallpaper::new(&cc.egui_ctx),
            app_icon: None,
            offline: init.offline,
            open: None,
            open_seq: 0,
            composer: String::new(),
            mode: Mode::Normal,
            drafts: HashMap::new(),
            focus_composer: false,
            thumbs: Thumbs::new(),
            meta: HashMap::new(),
            playing: None,
            pending_play: None,
            viewer: None,
            confirm_delete: None,
            last_active: None,
            hidden: false,
            hide_after_first_frame: init.start_hidden,
            last_geom: None,
            placement_dirty: None,
            #[cfg(debug_assertions)]
            dev: devscript::DevScript::from_env(),
            quitting: false,
            quit: None,
        };
        app.refresh_chats();
        app
    }

    fn refresh_own(&mut self) {
        match self.read.own_jid() {
            Ok(jid) => {
                self.own_avatar = jid.as_deref().and_then(|j| self.read.avatar_path(j).ok().flatten());
                self.own_jid = jid;
            }
            Err(e) => log::warn!("own_jid failed: {e:#}"),
        }
    }

    fn refresh_chats(&mut self) {
        self.refresh_own();
        match self.read.chat_list(self.show_archived) {
            Ok(rows) => {
                let now = chrono::Local::now();
                self.chats = rows.into_iter().map(|r| ChatItem::new(r, &now)).collect();
            }
            Err(e) => log::warn!("chat_list failed: {e:#}"),
        }
        match self.read.archived_count() {
            Ok(n) => self.archived_count = n,
            Err(e) => log::warn!("archived_count failed: {e:#}"),
        }
        if self.show_archived && self.archived_count == 0 {
            self.show_archived = false;
            self.refresh_chats();
            return;
        }
        if let Some(open) = &mut self.open {
            match self.read.chat(&open.chat.jid) {
                Ok(Some(row)) => open.chat = row,
                Ok(None) => {}
                Err(e) => log::warn!("chat lookup failed: {e:#}"),
            }
        }
    }

    fn set_toast(&mut self, text: String) {
        self.toast = Some((text, Instant::now()));
    }

    /// Save the window placement once a move/resize/maximize has settled, so it survives a
    /// kill (e.g. Windows shutdown) without waiting for hide/quit.
    fn track_placement(&mut self, ctx: &egui::Context) {
        if self.hidden {
            return;
        }
        let geom = ctx.input(|i| {
            let v = i.viewport();
            if v.minimized == Some(true) {
                return None;
            }
            Some((v.outer_rect?, v.maximized.unwrap_or(false)))
        });
        let Some(geom) = geom else { return };
        if self.last_geom.replace(geom).is_some_and(|old| old != geom) {
            self.placement_dirty = Some(Instant::now());
        }
        if let Some(since) = self.placement_dirty {
            let left = PLACEMENT_SETTLE.saturating_sub(since.elapsed());
            if left.is_zero() {
                crate::platform::save_placement();
                self.placement_dirty = None;
            } else {
                ctx.request_repaint_after(left);
            }
        }
    }

    fn handle_window(&mut self, ctx: &egui::Context) {
        let (close, focused) = ctx.input(|i| {
            let v = i.viewport();
            (v.close_requested(), v.focused)
        });
        // Without a tray icon there is no way back from a hidden window: let the close happen.
        if close && !self.quitting && self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            crate::platform::hide_window();
            self.shared.active.store(false, Ordering::Relaxed);
            send(&self.cmd_tx, Command::WindowActive(false));
            self.last_active = Some(false);
            self.hidden = true;
            crate::platform::save_placement();
            self.placement_dirty = None;
        } else if !self.hidden {
            let active = focused.unwrap_or(false);
            if self.last_active != Some(active) {
                self.last_active = Some(active);
                self.shared.active.store(active, Ordering::Relaxed);
                send(&self.cmd_tx, Command::WindowActive(active));
            }
        }

        self.track_placement(ctx);

        if !self.quitting && crate::platform::QUIT_REQUESTED.swap(false, Ordering::SeqCst) {
            self.quitting = true;
            crate::platform::save_placement();
            let (tx, rx) = oneshot::channel();
            send(&self.cmd_tx, Command::Shutdown(tx));
            self.quit = Some((rx, Instant::now() + QUIT_GRACE));
        }
        if let Some((rx, deadline)) = &mut self.quit {
            let pending = matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            if pending && Instant::now() < *deadline {
                ctx.request_repaint_after(Duration::from_millis(50));
            } else {
                self.quit = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        let mut chats_dirty = false;
        while let Ok(ev) = self.ui_rx.try_recv() {
            match ev {
                UiEvent::Qr(code) => {
                    self.screen = Screen::Pairing(qr_texture(ctx, &code));
                }
                UiEvent::Paired => {
                    self.screen = Screen::Syncing(0);
                    self.connected = false;
                }
                UiEvent::SyncProgress(p) => {
                    if p >= 100 {
                        self.screen = Screen::Main;
                        chats_dirty = true;
                    } else if matches!(self.screen, Screen::Syncing(_)) {
                        self.screen = Screen::Syncing(p);
                    }
                }
                UiEvent::Connected => {
                    self.connected = true;
                    self.banner = None;
                }
                UiEvent::Disconnected => {
                    if self.banner.is_none() {
                        self.banner = Some(Banner::Disconnected);
                    }
                }
                UiEvent::Replaced => self.banner = Some(Banner::Replaced),
                UiEvent::TemporaryBan(info) => self.banner = Some(Banner::Banned(info)),
                UiEvent::LoggedOut => {
                    self.attach_clear(ctx);
                    self.screen = Screen::Pairing(None);
                    self.banner = None;
                    self.open = None;
                    self.composer.clear();
                    self.mode = Mode::Normal;
                    self.drafts.clear();
                    self.search.clear();
                    self.search_results = None;
                    self.meta.clear();
                    self.playing = None;
                    self.pending_play = None;
                    crate::media::stop();
                    chats_dirty = true;
                }
                UiEvent::ChatsChanged => {
                    if self.connected && matches!(self.screen, Screen::Syncing(_)) {
                        self.screen = Screen::Main;
                    }
                    chats_dirty = true;
                }
                UiEvent::MessagesChanged(chat) => self.on_messages_changed(&chat),
                UiEvent::AvatarChanged(jid) => {
                    self.avatars.invalidate(&jid);
                    self.refresh_open_avatars();
                    ctx.request_repaint();
                    chats_dirty = true;
                }
                UiEvent::StickersChanged => self.picker.stickers_changed(),
                UiEvent::GifResults { req, offset, items, next_offset } => self.picker.gif_results(req, offset, items, next_offset),
                UiEvent::Presence { chat, text } => {
                    if let Some(open) = self.open.as_mut().filter(|o| o.chat.jid == chat) {
                        open.presence = text;
                    }
                }
                UiEvent::Typing { chat, until } => {
                    if let Some(open) = self.open.as_mut().filter(|o| o.chat.jid == chat) {
                        open.typing_until = (until > Instant::now()).then_some(until);
                    }
                }
                UiEvent::Error(text) => {
                    self.pending_play = None;
                    self.set_toast(text);
                }
            }
        }
        if chats_dirty {
            self.refresh_chats();
        }
    }

    fn take_pending_open(&mut self) {
        let chat = self.pending_open.lock().ok().and_then(|mut g| g.take());
        if let Some(chat) = chat {
            self.open_chat(&chat, None);
        }
    }

    fn pairing_ui(&mut self, ui: &mut egui::Ui) {
        let Screen::Pairing(qr) = &self.screen else { return };
        egui::CentralPanel::default().show(ui, |ui| {
            let h = ui.available_height();
            ui.vertical_centered(|ui| {
                ui.add_space((h - 560.0).max(16.0) / 2.0);
                ui.heading("Link WA Lite to your phone");
                ui.add_space(16.0);
                match qr {
                    Some(tex) => {
                        let size = tex.resolution_vec2() * (400.0 / tex.resolution_vec2().max_elem()).min(1.0);
                        ui.add(egui::Image::new((tex.id(), size)).corner_radius(8.0));
                    }
                    None => {
                        ui.add_space(160.0);
                        ui.spinner();
                        ui.add_space(8.0);
                        ui.label(RichText::new("Connecting…").color(theme::SUBTLE));
                        ui.add_space(160.0);
                    }
                }
                ui.add_space(16.0);
                ui.label(
                    RichText::new(
                        "Open WhatsApp on your phone → Linked devices → Link a device, and scan this code.",
                    )
                    .color(theme::SUBTLE),
                );
            });
        });
    }

    fn syncing_ui(&mut self, ui: &mut egui::Ui) {
        let Screen::Syncing(p) = self.screen else { return };
        egui::CentralPanel::default().show(ui, |ui| {
            let h = ui.available_height();
            ui.vertical_centered(|ui| {
                ui.add_space((h - 120.0).max(16.0) / 2.0);
                ui.heading("Syncing your chats…");
                ui.add_space(16.0);
                ui.add(
                    egui::ProgressBar::new(p as f32 / 100.0)
                        .desired_width(320.0)
                        .text(format!("{p}%"))
                        .fill(theme::ACCENT),
                );
                ui.add_space(8.0);
                ui.label(RichText::new("This can take a minute on first link.").color(theme::SUBTLE));
            });
        });
    }

    fn banner_ui(&mut self, ui: &mut egui::Ui) {
        let Some(banner) = &self.banner else { return };
        let (text, color, reconnect) = match banner {
            Banner::Disconnected => ("Reconnecting…".to_owned(), theme::BANNER_GREY, false),
            Banner::Replaced => ("This session was opened elsewhere".to_owned(), theme::BANNER_AMBER, true),
            Banner::Banned(info) => (format!("Temporarily banned: {info}"), theme::BANNER_RED, false),
        };
        let mut clicked = false;
        egui::Panel::top("banner")
            .show_separator_line(false)
            .frame(Frame::new().fill(color).inner_margin(Margin::symmetric(12, 6)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(text).color(Color32::WHITE));
                    if reconnect {
                        clicked = ui.button("Reconnect").clicked();
                    }
                });
            });
        if clicked {
            send(&self.cmd_tx, Command::Reconnect);
            self.banner = Some(Banner::Disconnected);
        }
    }

    fn main_ui(&mut self, ui: &mut egui::Ui) {
        self.banner_ui(ui);
        self.rail_ui(ui);
        egui::Panel::left("chats")
            .resizable(true)
            .default_size(340.0)
            .size_range(260.0..=480.0)
            .frame(Frame::new().fill(theme::PANEL_BG))
            .show(ui, |ui| self.chat_list_ui(ui));

        if self.open.is_some() {
            egui::Panel::top("conv_header")
                .show_separator_line(false)
                .frame(Frame::new().fill(theme::HEADER_BG).inner_margin(Margin::symmetric(16, 9)))
                .show(ui, |ui| self.conversation_header(ui));
            let pane = ui.available_rect_before_wrap();
            self.conv_rect = pane;
            if !self.attach_active() {
                // One continuous wallpaper behind the messages and the composer bar.
                self.wallpaper.paint(ui.painter(), pane, pane.min, ui.ctx().pixels_per_point());
                egui::Panel::bottom("composer")
                    .show_separator_line(false)
                    .frame(Frame::new().inner_margin(Margin { left: 16, right: 16, top: 6, bottom: 12 }))
                    .show(ui, |ui| self.composer_ui(ui));
            }
        }
        if self.attach_active() {
            egui::CentralPanel::default().frame(Frame::new()).show(ui, |ui| self.attach_ui(ui));
        } else {
            let central = if self.open.is_some() { Frame::new() } else { Frame::new().fill(theme::CHAT_BG) };
            egui::CentralPanel::default().frame(central).show(ui, |ui| self.messages_ui(ui));
        }

        self.modals_ui(ui.ctx());
        if let Some(dialog) = &mut self.key_dialog {
            match dialog.show(ui.ctx()) {
                KeyDialogResult::Open => {}
                KeyDialogResult::Changed => {
                    self.picker.reload_key();
                    self.key_dialog = None;
                }
                KeyDialogResult::Closed => self.key_dialog = None,
            }
        }
    }

    fn modals_ui(&mut self, ctx: &egui::Context) {
        if let Some(uri) = &self.viewer {
            let size = ctx.content_rect().size() * 0.9;
            let resp = egui::Modal::new(egui::Id::unique("image_viewer"))
                .frame(Frame::new().fill(Color32::TRANSPARENT))
                .backdrop_color(Color32::from_black_alpha(200))
                .show(ctx, |ui| {
                    ui.set_max_size(size);
                    ui.add(egui::Image::new(uri.as_str()).max_size(size).corner_radius(4.0));
                });
            if resp.should_close() {
                ctx.forget_image(uri);
                self.viewer = None;
            }
        }

        if let Some((chat, id)) = &self.confirm_delete {
            let mut decision = None;
            let resp = egui::Modal::new(egui::Id::unique("confirm_delete")).show(ctx, |ui| {
                ui.set_width(280.0);
                ui.heading("Delete message?");
                ui.label("This removes it for everyone in the chat.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new(RichText::new("Delete for everyone").color(Color32::WHITE)).fill(theme::BANNER_RED))
                        .clicked()
                    {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    send(&self.cmd_tx, Command::Revoke { chat: chat.clone(), id: id.clone() });
                    self.confirm_delete = None;
                }
                Some(false) => self.confirm_delete = None,
                None if resp.should_close() => self.confirm_delete = None,
                None => {}
            }
        }
    }

    fn toast_ui(&mut self, ctx: &egui::Context) {
        let Some((text, at)) = &self.toast else { return };
        let Some(left) = TOAST_TTL.checked_sub(at.elapsed()) else {
            self.toast = None;
            return;
        };
        ctx.request_repaint_after(left);
        egui::Area::new(egui::Id::unique("toast"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, [0.0, -90.0])
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::BANNER_RED)
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(14, 8))
                    .show(ui, |ui| ui.label(RichText::new(text).color(Color32::WHITE)));
            });
    }

    fn playback_tick(&mut self, ctx: &egui::Context) {
        if self.playing.is_some() {
            if crate::media::is_playing() {
                ctx.request_repaint_after(Duration::from_millis(150));
            } else if !crate::media::is_active() {
                // Finished (a paused track stays loaded and keeps its position).
                self.playing = None;
            }
        }
    }
}

fn qr_texture(ctx: &egui::Context, code: &str) -> Option<TextureHandle> {
    const SCALE: usize = 8;
    const QUIET: usize = 4;
    let qr = match qrcode::QrCode::new(code.as_bytes()) {
        Ok(qr) => qr,
        Err(e) => {
            log::warn!("QR encode failed: {e}");
            return None;
        }
    };
    let modules = qr.width();
    let side = (modules + 2 * QUIET) * SCALE;
    let mut pixels = vec![Color32::WHITE; side * side];
    for (i, c) in qr.to_colors().into_iter().enumerate() {
        if c != qrcode::Color::Dark {
            continue;
        }
        let x0 = (i % modules + QUIET) * SCALE;
        let y0 = (i / modules + QUIET) * SCALE;
        for y in y0..y0 + SCALE {
            pixels[y * side + x0..y * side + x0 + SCALE].fill(Color32::BLACK);
        }
    }
    Some(ctx.load_texture("qr", egui::ColorImage::new([side, side], pixels), TextureOptions::NEAREST))
}

impl eframe::App for App {
    /// Runs on every pass, also while the window is hidden (no `ui` call then).
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.hide_after_first_frame {
            if ctx.cumulative_frame_nr() == 0 {
                ctx.request_repaint();
            } else {
                self.hide_after_first_frame = false;
                crate::platform::hide_window();
                self.hidden = true;
            }
        }
        self.handle_window(ctx);
        self.drain_events(ctx);
        self.take_pending_open();
        #[cfg(debug_assertions)]
        if let Some(devscript::DevAction::Open(jid)) = self.dev.as_mut().and_then(|d| d.tick(ctx)) {
            self.open_chat(&jid, None);
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        #[cfg(debug_assertions)]
        if let Some(dev) = &mut self.dev {
            dev.inject(raw_input);
        }
        self.translate_clipboard_keys(ctx, raw_input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.hidden = false;
        let ctx = ui.ctx().clone();
        self.thumbs.poll(&ctx);
        self.playback_tick(&ctx);
        self.titlebar_ui(ui);
        self.attach_take_dropped(&ctx);
        match self.screen {
            Screen::Pairing(_) => self.pairing_ui(ui),
            Screen::Syncing(_) => self.syncing_ui(ui),
            Screen::Main => self.main_ui(ui),
        }
        self.toast_ui(&ctx);
        self.gif_players.end_frame();
        self.drop_overlay(&ctx, self.conv_rect);
        self.resize_handles(&ctx);
    }
}

/// Placeholder row for a chat that has no `chats` row yet.
fn blank_chat(jid: &str) -> ChatRow {
    ChatRow {
        jid: jid.to_owned(),
        is_group: jid.ends_with("@g.us"),
        name: jid.split('@').next().unwrap_or(jid).to_owned(),
        last_ts: 0,
        last_preview: String::new(),
        unread: 0,
        pinned: false,
        muted_until: 0,
        last_from_me: false,
        last_status: 0,
        last_sender_name: None,
        avatar: None,
    }
}
