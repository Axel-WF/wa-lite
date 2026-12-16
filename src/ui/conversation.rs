//! Conversation pane: header, message list, scroll-to-bottom button, open/reload logic and
//! the image texture cache. Bubbles themselves are drawn in `bubble.rs`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::style::ScrollAnimation;
use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Pos2, ScrollArea, Sense, TextureHandle, TextureOptions, Ui, Vec2, vec2};

use super::bubble::{self, Act, Env};
use super::theme::{self, Icon};
use super::{App, Mode, blank_chat, send};
use crate::backend::Command;
use crate::store::query::{ChatRow, MsgRow};

/// Messages loaded per page.
const PAGE: usize = 100;
/// Upper bound of the loaded window.
const WINDOW_CAP: usize = 500;
/// Width of the centred message column on wide windows (official app: ~900 px of bubbles plus
/// gutters); the composer uses the same column.
const MSG_COLUMN: f32 = 940.0;

/// Horizontal inset on each side that centres the message column in a pane `width` wide.
pub(super) fn column_inset(width: f32) -> f32 {
    ((width - MSG_COLUMN) / 2.0).max(0.0).floor()
}

/// Rows this far outside the viewport are not laid out (their cached height is reserved instead).
const CULL_MARGIN: f32 = 400.0;
const THUMB_PX: u32 = 640;
const THUMB_CACHE: usize = 32;

// ---------------------------------------------------------------------------------------------
// State

pub(super) struct OpenChat {
    pub chat: ChatRow,
    /// Ascending by ts.
    pub msgs: Vec<MsgRow>,
    /// Local calendar day of each message (parallel to `msgs`).
    days: Vec<i32>,
    pub has_older: bool,
    /// The newest loaded message is not the chat's newest (capped window or search jump).
    detached: bool,
    pub presence: String,
    pub typing_until: Option<Instant>,
    /// (message id, alignment) to scroll to on the next frame.
    scroll_to: Option<(String, Align)>,
    /// Skip the load-older check on the first frame, while the view settles at the bottom.
    fresh: bool,
    /// Laid-out height per message id, to skip off-screen rows.
    heights: HashMap<String, f32>,
    width: f32,
    /// Media messages whose download was already requested (the backend dedupes too).
    requested: HashSet<String>,
    /// The list was scrolled to the end on the last frame.
    at_bottom: bool,
    /// Messages from others that arrived while scrolled up (badge on the scroll button).
    unseen: u32,
    /// Scroll to the very end on the next frame.
    scroll_bottom: bool,
}

impl OpenChat {
    fn new(chat: ChatRow, msgs: Vec<MsgRow>, has_older: bool, detached: bool) -> Self {
        let mut open = Self {
            chat,
            msgs,
            days: Vec::new(),
            has_older,
            detached,
            presence: String::new(),
            typing_until: None,
            scroll_to: None,
            fresh: true,
            heights: HashMap::new(),
            width: 0.0,
            requested: HashSet::new(),
            at_bottom: true,
            unseen: 0,
            scroll_bottom: false,
        };
        open.rebuild_days();
        open
    }

    fn rebuild_days(&mut self) {
        self.days.clear();
        self.days.extend(self.msgs.iter().map(|m| theme::day_number(m.ts)));
    }
}

// ---------------------------------------------------------------------------------------------
// Texture cache: bubble images are decoded off-thread, downscaled, and kept in a small LRU so
// scrolling through a photo-heavy chat does not hold full-size bitmaps.

enum Slot {
    Loading,
    Failed,
    Ready(TextureHandle),
}

struct Entry {
    slot: Slot,
    used: u64,
}

pub(super) enum Look<'a> {
    Loading,
    Failed,
    Ready(&'a TextureHandle),
}

type Decoded = (String, Option<egui::ColorImage>);

pub(super) struct Thumbs {
    files: HashMap<String, Entry>,
    inline: HashMap<String, Entry>,
    tick: u64,
    tx: mpsc::Sender<Decoded>,
    rx: mpsc::Receiver<Decoded>,
}

fn to_color_image(img: image::DynamicImage) -> egui::ColorImage {
    let rgba = img.into_rgba8();
    egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw())
}

fn evict(map: &mut HashMap<String, Entry>) {
    if map.len() >= THUMB_CACHE
        && let Some(oldest) = map.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone())
    {
        map.remove(&oldest);
    }
}

fn look(entry: &Entry) -> Look<'_> {
    match &entry.slot {
        Slot::Loading => Look::Loading,
        Slot::Failed => Look::Failed,
        Slot::Ready(t) => Look::Ready(t),
    }
}

impl Thumbs {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { files: HashMap::new(), inline: HashMap::new(), tick: 0, tx, rx }
    }

    /// Turn finished decodes into textures. Call once per frame.
    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        self.tick += 1;
        while let Ok((path, img)) = self.rx.try_recv() {
            if let Some(entry) = self.files.get_mut(&path) {
                entry.slot = match img {
                    Some(ci) => Slot::Ready(ctx.load_texture(path, ci, TextureOptions::LINEAR)),
                    None => Slot::Failed,
                };
            }
        }
    }

    pub(super) fn file(&mut self, ctx: &egui::Context, path: &str) -> Look<'_> {
        if !self.files.contains_key(path) {
            evict(&mut self.files);
            self.files.insert(path.to_owned(), Entry { slot: Slot::Loading, used: self.tick });
            let (tx, ctx, path) = (self.tx.clone(), ctx.clone(), path.to_owned());
            std::thread::spawn(move || {
                let img = image::open(&path)
                    .map_err(|e| log::debug!("decoding {path}: {e}"))
                    .ok()
                    .map(|i| to_color_image(i.thumbnail(THUMB_PX, THUMB_PX)));
                let _ = tx.send((path, img));
                ctx.request_repaint();
            });
        }
        let entry = self.files.get_mut(path).expect("inserted above");
        entry.used = self.tick;
        look(entry)
    }

    /// Embedded JPEG thumbnail of message `id`.
    pub(super) fn inline(&mut self, ctx: &egui::Context, id: &str, jpeg: &[u8]) -> Look<'_> {
        if !self.inline.contains_key(id) {
            evict(&mut self.inline);
            let slot = match image::load_from_memory(jpeg) {
                Ok(img) => Slot::Ready(ctx.load_texture(format!("thumb:{id}"), to_color_image(img), TextureOptions::LINEAR)),
                Err(_) => Slot::Failed,
            };
            self.inline.insert(id.to_owned(), Entry { slot, used: self.tick });
        }
        let entry = self.inline.get_mut(id).expect("inserted above");
        entry.used = self.tick;
        look(entry)
    }
}

fn file_uri(path: &str) -> String {
    format!("file:///{}", path.replace('\\', "/"))
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---------------------------------------------------------------------------------------------
// App integration

impl App {
    /// Open `jid`, optionally centered on a message (search hit).
    pub(super) fn open_chat(&mut self, jid: &str, around: Option<(i64, &str)>) {
        let same = self.open.as_ref().is_some_and(|o| o.chat.jid == jid);
        // Pending attachments belong to the open chat: leaving asks first.
        if !same && self.open.is_some() && self.attach_intercept_switch(jid, around) {
            return;
        }
        if matches!(self.mode, Mode::Edit(_)) {
            self.composer.clear();
        }
        if !same {
            if let Some(prev) = &self.open {
                if self.composer.trim().is_empty() {
                    self.drafts.remove(&prev.chat.jid);
                } else {
                    self.drafts.insert(prev.chat.jid.clone(), std::mem::take(&mut self.composer));
                }
            }
            self.composer = self.drafts.remove(jid).unwrap_or_default();
        }
        self.mode = Mode::Normal;

        let chat = match self.read.chat(jid) {
            Ok(Some(c)) => c,
            Ok(None) => blank_chat(jid),
            Err(e) => {
                log::warn!("chat lookup failed: {e:#}");
                blank_chat(jid)
            }
        };
        let mut scroll_to = None;
        let mut msgs = Vec::new();
        if let Some((ts, id)) = around {
            match self.read.messages_around(jid, ts, 50) {
                Ok(v) if !v.is_empty() => {
                    msgs = v;
                    scroll_to = Some((id.to_owned(), Align::Center));
                }
                Ok(_) => {}
                Err(e) => log::warn!("messages_around failed: {e:#}"),
            }
        }
        let jumped = scroll_to.is_some();
        if !jumped {
            match self.read.messages(jid, None, PAGE) {
                Ok(v) => msgs = v,
                Err(e) => log::warn!("messages failed: {e:#}"),
            }
        }
        let has_older = msgs.first().is_some_and(|m| self.read.has_older(jid, m.ts).unwrap_or(false));
        let detached = jumped && msgs.last().is_some_and(|m| m.ts < chat.last_ts);

        let mut open = OpenChat::new(chat, msgs, has_older, detached);
        open.scroll_to = scroll_to;
        open.fresh = !jumped;
        self.open = Some(open);
        self.open_seq += 1;
        self.meta.clear();
        self.focus_composer = true;
        if let Ok(mut open_chat) = self.shared.open_chat.lock() {
            *open_chat = Some(jid.to_owned());
        }
        send(&self.cmd_tx, Command::OpenChat(jid.to_owned()));
    }

    pub(super) fn on_messages_changed(&mut self, chat: &str) {
        if self.open.as_ref().is_some_and(|o| o.chat.jid == chat) {
            self.meta.clear();
            self.reload_open();
        }
        if let Some((pc, id)) = self.pending_play.clone()
            && pc == chat
        {
            match self.read.message(&pc, &id) {
                Ok(Some(row)) if row.media_path.is_some() => {
                    self.pending_play = None;
                    self.play(&id, row.media_path.as_deref());
                }
                Ok(_) => {}
                Err(e) => log::warn!("message lookup failed: {e:#}"),
            }
        }
    }

    /// A profile picture changed: group rows carry the senders' avatar paths.
    pub(super) fn refresh_open_avatars(&mut self) {
        if self.open.as_ref().is_some_and(|o| o.chat.is_group) {
            self.reload_open();
        }
    }

    fn reload_open(&mut self) {
        let Some(open) = self.open.as_mut() else { return };
        let old_last = open.msgs.last().map_or(i64::MAX, |m| m.ts);
        let jid = open.chat.jid.clone();
        let jid = jid.as_str();
        let was_empty = open.msgs.is_empty();
        let res = if was_empty {
            self.read.messages(jid, None, PAGE)
        } else if open.detached {
            let newest = open.msgs.last().map_or(0, |m| m.ts);
            self.read.messages(jid, Some(newest + 1), open.msgs.len())
        } else {
            self.read.messages_since(jid, open.msgs[0].ts)
        };
        let mut msgs = match res {
            Ok(v) => v,
            Err(e) => {
                log::warn!("reloading messages failed: {e:#}");
                return;
            }
        };
        let trimmed = msgs.len() > WINDOW_CAP && !open.detached;
        if trimmed {
            msgs.drain(..msgs.len() - WINDOW_CAP);
        }
        if !open.at_bottom && !was_empty {
            open.unseen += msgs.iter().filter(|m| m.ts > old_last && !m.from_me).count() as u32;
        }
        open.msgs = msgs;
        open.rebuild_days();
        if was_empty || trimmed {
            open.has_older = open.msgs.first().is_some_and(|m| self.read.has_older(jid, m.ts).unwrap_or(false));
        }
    }

    fn load_older(&mut self) {
        let Some(open) = self.open.as_mut() else { return };
        let Some(first) = open.msgs.first() else { return };
        let (first_ts, first_id) = (first.ts, first.id.clone());
        let mut older = match self.read.messages(&open.chat.jid, Some(first_ts), PAGE) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("loading older messages failed: {e:#}");
                open.has_older = false;
                return;
            }
        };
        if older.is_empty() {
            open.has_older = false;
            return;
        }
        older.append(&mut open.msgs);
        if older.len() > WINDOW_CAP {
            older.truncate(WINDOW_CAP);
            open.detached = true;
        }
        open.msgs = older;
        open.rebuild_days();
        open.has_older = open.msgs.first().is_some_and(|m| self.read.has_older(&open.chat.jid, m.ts).unwrap_or(false));
        open.scroll_to = Some((first_id, Align::Min));
    }

    fn jump_latest(&mut self) {
        if let Some(jid) = self.open.as_ref().map(|o| o.chat.jid.clone()) {
            self.open_chat(&jid, None);
        }
    }

    pub(super) fn conversation_header(&mut self, ui: &mut Ui) {
        let Some(open) = &self.open else { return };
        let now = Instant::now();
        let typing = open.typing_until.filter(|t| *t > now);
        if let Some(until) = typing {
            ui.ctx().request_repaint_after(until - now);
        }
        let ctx = ui.ctx().clone();
        let subtitle = if typing.is_some() {
            Some(("typing…", theme::ACCENT))
        } else if !open.presence.is_empty() && !open.chat.is_group {
            Some((open.presence.as_str(), theme::SUBTLE))
        } else {
            None
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(14.0, 0.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
            self.avatars.paint(&ctx, ui.painter(), rect, &open.chat.jid, open.chat.is_group, open.chat.avatar.as_deref());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let width = ui.available_width() - 20.0;
                if subtitle.is_none() {
                    ui.add_space(10.0);
                }
                self.emoji.label(ui, &open.chat.name, theme::semibold(16.0), theme::TEXT, width, 1);
                if let Some((text, color)) = subtitle {
                    self.emoji.label(ui, text, FontId::proportional(13.0), color, width, 1);
                }
            });
        });
    }

    pub(super) fn messages_ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let Some(open) = self.open.as_mut() else {
            let h = ui.available_height();
            ui.vertical_centered(|ui| {
                ui.add_space(h / 2.0 - 30.0);
                ui.label(egui::RichText::new("WA Lite").size(26.0).color(theme::SUBTLE));
                ui.label(egui::RichText::new("Select a chat to start messaging").color(theme::SUBTLE));
            });
            return;
        };

        let panel_rect = ui.max_rect();
        let avail_w = ui.available_width();
        if (open.width - avail_w).abs() > 0.5 {
            open.heights.clear();
            open.width = avail_w;
        }
        let target = open.scroll_to.take();
        let fresh = std::mem::take(&mut open.fresh);
        let scroll_bottom = std::mem::take(&mut open.scroll_bottom);
        let now = chrono::Local::now();
        let group_col = if open.chat.is_group { 34.0 } else { 0.0 };
        let inset = column_inset(avail_w);
        let col_w = avail_w - 2.0 * inset;
        let mut env = Env {
            ctx,
            thumbs: &mut self.thumbs,
            emoji: &mut self.emoji,
            avatars: &mut self.avatars,
            players: &mut self.gif_players,
            session_start: self.started_at,
            requested: &mut open.requested,
            downloads: Vec::new(),
            is_group: open.chat.is_group,
            inset,
            max_w: (col_w * 0.65).max(260.0).min(col_w - 36.0 - group_col),
            now_ts: unix_now(),
            playing: self.playing.as_deref(),
            play_elapsed: crate::media::position().as_secs_f32(),
            paused: crate::media::is_paused(),
            pending_play: self.pending_play.as_ref().map(|(_, id)| id.as_str()),
            act: None,
        };

        let metas = &mut self.meta;
        let out = ScrollArea::vertical()
            .id_salt(("msgs", self.open_seq))
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show_viewport(ui, |ui, viewport| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let top0 = ui.cursor().min.y;
                ui.add_space(8.0);
                for i in 0..open.msgs.len() {
                    let m = &open.msgs[i];
                    let top = ui.cursor().min.y - top0;
                    let is_target = target.as_ref().is_some_and(|(id, _)| *id == m.id);
                    if !is_target
                        && let Some(&h) = open.heights.get(m.id.as_str())
                        && (top + h < viewport.min.y - CULL_MARGIN || top > viewport.max.y + CULL_MARGIN)
                    {
                        ui.allocate_space(vec2(1.0, h));
                        continue;
                    }
                    let new_day = i == 0 || open.days[i] != open.days[i - 1];
                    let first = new_day || open.msgs[i - 1].from_me != m.from_me || open.msgs[i - 1].sender != m.sender;
                    let r = ui.scope(|ui| {
                        if new_day {
                            bubble::day_separator(ui, &mut env, m.ts, &now);
                        }
                        ui.push_id(&m.id, |ui| bubble::message_row(ui, m, first, &mut env, metas));
                    });
                    let h = r.response.rect.height();
                    match open.heights.get_mut(m.id.as_str()) {
                        Some(v) => *v = h,
                        None => {
                            open.heights.insert(m.id.clone(), h);
                        }
                    }
                    if let Some((_, align)) = target.as_ref().filter(|_| is_target) {
                        r.response.scroll_to_me_animation(Some(*align), ScrollAnimation::none());
                    }
                }
                ui.add_space(10.0);
                if scroll_bottom {
                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                }
            });

        let max_offset = (out.content_size.y - out.inner_rect.height()).max(0.0);
        open.at_bottom = !open.detached && out.state.clamped_offset().y >= max_offset - 24.0;
        if open.at_bottom {
            open.unseen = 0;
        }
        let load_older = !fresh
            && target.is_none()
            && open.has_older
            && out.state.clamped_offset().y <= 1.0
            && out.content_size.y > out.inner_rect.height();
        if !open.at_bottom && !fresh {
            let center = Pos2::new(panel_rect.right() - 40.0, panel_rect.bottom() - 40.0);
            let unseen = open.unseen;
            let jump = open.detached;
            egui::Area::new(egui::Id::unique("scroll_bottom"))
                .order(egui::Order::Foreground)
                .fixed_pos(center - Vec2::splat(21.0))
                .show(&env.ctx, |ui| {
                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(42.0), Sense::click());
                    let fill = if resp.hovered() { theme::ROW_SELECTED } else { theme::HEADER_BG };
                    ui.painter().circle_filled(rect.center() + vec2(0.0, 1.5), 21.0, Color32::from_black_alpha(70));
                    ui.painter().circle_filled(rect.center(), 21.0, fill);
                    theme::paint_icon(ui.painter(), rect.shrink(10.0), Icon::ChevronDown, theme::SUBTLE);
                    if unseen > 0 {
                        let c = rect.right_top() + vec2(-4.0, 2.0);
                        let text = if unseen > 99 { "99+".to_owned() } else { unseen.to_string() };
                        let g = ui.painter().layout_no_wrap(text, FontId::proportional(11.0), theme::PANEL_BG);
                        let size = vec2((g.size().x + 10.0).max(20.0), 20.0);
                        let pill = egui::Rect::from_center_size(c, size);
                        ui.painter().rect_filled(pill, CornerRadius::same(10), theme::ACCENT);
                        ui.painter().galley(pill.center() - g.size() / 2.0, g, Color32::BLACK);
                    }
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        env.act = Some(if jump { Act::JumpLatest } else { Act::ScrollBottom });
                    }
                });
        }
        let act = env.act.take();
        let downloads = std::mem::take(&mut env.downloads);
        drop(env);
        if !downloads.is_empty()
            && let Some(chat) = self.open.as_ref().map(|o| o.chat.jid.clone())
        {
            for id in downloads {
                send(&self.cmd_tx, Command::Download { chat: chat.clone(), id, then_open: false });
            }
        }
        if load_older {
            self.load_older();
            ui.ctx().request_repaint();
        }
        if let Some(act) = act {
            self.apply_act(ui.ctx(), act);
        }
    }

    fn find_msg(&self, id: &str) -> Option<&MsgRow> {
        self.open.as_ref()?.msgs.iter().find(|m| m.id == id)
    }

    fn play(&mut self, id: &str, path: Option<&str>) {
        let Some(path) = path else { return };
        match crate::media::play(Path::new(path)) {
            Ok(()) => self.playing = Some(id.to_owned()),
            Err(e) => {
                log::warn!("playback failed: {e:#}");
                self.set_toast("Could not play this audio".to_owned());
            }
        }
    }

    fn apply_act(&mut self, ctx: &egui::Context, act: Act) {
        let Some(chat) = self.open.as_ref().map(|o| o.chat.jid.clone()) else { return };
        match act {
            Act::Reply(id) => {
                if let Some(m) = self.find_msg(&id).cloned() {
                    if matches!(self.mode, Mode::Edit(_)) {
                        self.composer.clear();
                    }
                    self.mode = Mode::Reply(m);
                    self.focus_composer = true;
                }
            }
            Act::Edit(id) => {
                if let Some(m) = self.find_msg(&id).cloned() {
                    self.composer = m.text.clone().unwrap_or_default();
                    self.mode = Mode::Edit(m);
                    self.focus_composer = true;
                }
            }
            Act::React(id, emoji) => send(&self.cmd_tx, Command::React { chat, id, emoji }),
            Act::Copy(text) => ctx.copy_text(text),
            Act::Revoke(id) => self.confirm_delete = Some((chat, id)),
            Act::Download { id, then_open } => send(&self.cmd_tx, Command::Download { chat, id, then_open }),
            Act::Open(id) => {
                if let Some(path) = self.find_msg(&id).and_then(|m| m.media_path.clone())
                    && let Err(e) = open::that(&path)
                {
                    log::warn!("opening {path} failed: {e}");
                    self.set_toast("Could not open the file".to_owned());
                }
            }
            Act::SaveAs(id) => {
                let Some(src) = self.find_msg(&id).and_then(|m| m.media_path.clone()) else { return };
                let name = Path::new(&src).file_name().and_then(|n| n.to_str()).unwrap_or("file").to_owned();
                if let Some(dest) = rfd::FileDialog::new().set_file_name(name).save_file()
                    && let Err(e) = std::fs::copy(&src, &dest)
                {
                    log::warn!("saving {src} to {} failed: {e}", dest.display());
                    self.set_toast(format!("Could not save the file: {e}"));
                }
            }
            Act::Play(id) => match self.find_msg(&id).map(|m| m.media_path.clone()) {
                Some(Some(path)) => self.play(&id, Some(&path)),
                Some(None) => {
                    self.pending_play = Some((chat.clone(), id.clone()));
                    send(&self.cmd_tx, Command::Download { chat, id, then_open: false });
                }
                None => {}
            },
            Act::TogglePause => crate::media::toggle_pause(),
            Act::Seek(id, secs) => {
                if self.playing.as_deref() != Some(id.as_str()) {
                    match self.find_msg(&id).map(|m| m.media_path.clone()) {
                        Some(Some(path)) => self.play(&id, Some(&path)),
                        // Not downloaded yet: download, then play from the start.
                        Some(None) => return self.apply_act(ctx, Act::Play(id)),
                        None => return,
                    }
                }
                crate::media::seek(Duration::from_secs_f32(secs));
            }
            Act::View(path) => self.viewer = Some(file_uri(&path)),
            Act::Retry(id) => send(&self.cmd_tx, Command::Retry { chat, id }),
            Act::ScrollTo(id) => {
                if let Some(open) = self.open.as_mut()
                    && open.msgs.iter().any(|m| m.id == id)
                {
                    open.scroll_to = Some((id, Align::Center));
                    ctx.request_repaint();
                }
            }
            Act::JumpLatest => self.jump_latest(),
            Act::ScrollBottom => {
                if let Some(open) = self.open.as_mut() {
                    open.scroll_bottom = true;
                    open.unseen = 0;
                }
                ctx.request_repaint();
            }
            Act::Link(url) => {
                if let Err(e) = open::that(&url) {
                    log::warn!("opening {url} failed: {e}");
                    self.set_toast("Could not open the link".to_owned());
                }
            }
        }
    }
}
