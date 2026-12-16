//! Attachment preview flow: collecting files (paste, drag and drop, the attach button, the
//! GIF picker), the full-pane preview with captions and a thumbnail strip, the discard
//! confirmation, and sending.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Event, FontId, Frame, Id, Key, Margin, Modifiers, Order, Rect, RichText, ScrollArea, Sense, Stroke, TextEdit,
    TextureHandle, TextureOptions, Ui, UiBuilder, Vec2, pos2, vec2,
};
use image::ImageEncoder as _;

use super::bubble::human_size;
use super::composer::insert_at_cursor;
use super::media_picker::Fetcher;
use super::theme::{self, Icon};
use super::{App, send};
use crate::backend::{Command, GifItem};
use crate::media::SendKind;

/// Most files that can be previewed (and sent) at once, as in WhatsApp.
pub(super) const MAX_ATTACHMENTS: usize = 30;
const THUMB: f32 = 56.0;
const THUMB_PX: u32 = 128;
const BIG_PX: u32 = 1600;
const CAPTION_W: f32 = 640.0;
const SEND_D: f32 = 56.0;
const CARD_W: f32 = 380.0;

pub(super) enum Source {
    File(PathBuf),
    /// A pasted picture, PNG-encoded; written to the chat's media folder when sent.
    Pasted(Arc<Vec<u8>>),
    /// A GIPHY result: sent with `Command::SendGif`.
    Gif { item: GifItem, uri: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Image,
    Video,
    Other,
    Gif,
}

pub(super) struct Attachment {
    id: u64,
    source: Source,
    kind: Kind,
    name: String,
    size: u64,
    caption: String,
}

impl Attachment {
    /// "1.2 MB · PDF" for the document card.
    fn detail(&self) -> String {
        let ty = match &self.source {
            Source::File(p) => p.extension().and_then(|e| e.to_str()).map_or_else(|| "File".to_owned(), str::to_uppercase),
            Source::Pasted(_) => "PNG".to_owned(),
            Source::Gif { .. } => "GIF".to_owned(),
        };
        if self.size == 0 { ty } else { format!("{} · {ty}", human_size(self.size)) }
    }
}

pub(super) struct AttachState {
    items: Vec<Attachment>,
    selected: usize,
    next_id: u64,
    confirm_discard: bool,
    /// A chat the user tried to open meanwhile; opened once the selection is discarded.
    pending_switch: Option<(String, Option<(i64, String)>)>,
    emoji_open: bool,
    /// Frames until the caption field gets the keyboard focus (0 = nothing pending).
    focus_in: u8,
    textures: Textures,
    /// Downloads GIF previews; created with the first GIF.
    fetcher: Option<Fetcher>,
}

impl AttachState {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            selected: 0,
            next_id: 1,
            confirm_discard: false,
            pending_switch: None,
            emoji_open: false,
            focus_in: 1,
            textures: Textures::new(),
            fetcher: None,
        }
    }

    fn push(&mut self, source: Source, kind: Kind, name: String, size: u64) {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Attachment { id, source, kind, name, size, caption: String::new() });
    }

    /// Select `index` and put the cursor in its caption.
    fn select(&mut self, index: usize) {
        self.selected = index.min(self.items.len().saturating_sub(1));
        self.focus_in = 1;
    }

    /// Free everything held for the pictures and GIF previews.
    fn release(&mut self, ctx: &egui::Context) {
        if let Some(f) = &mut self.fetcher {
            f.release(ctx);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Decoding pictures off the UI thread

enum Slot {
    Idle,
    Loading,
    Failed,
    Ready(TextureHandle),
}

struct Pictures {
    thumb: Slot,
    big: Slot,
}

enum Src {
    Path(PathBuf),
    Bytes(Arc<Vec<u8>>),
}

struct Job {
    ctx: egui::Context,
    id: u64,
    big: bool,
    src: Src,
}

struct Done {
    id: u64,
    big: bool,
    image: Option<egui::ColorImage>,
}

/// Textures of the previews: a small square thumbnail for every item and a large picture for
/// the selected one only.
struct Textures {
    map: HashMap<u64, Pictures>,
    jobs: Sender<Job>,
    done: Receiver<Done>,
}

impl Textures {
    fn new() -> Self {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (done_tx, done) = mpsc::channel::<Done>();
        std::thread::Builder::new()
            .name("attach-decode".to_owned())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let image = decode(&job.src, job.big);
                    if done_tx.send(Done { id: job.id, big: job.big, image }).is_err() {
                        break;
                    }
                    job.ctx.request_repaint();
                }
            })
            .expect("spawning the attachment decoder thread");
        Self { map: HashMap::new(), jobs, done }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(d) = self.done.try_recv() {
            let Some(p) = self.map.get_mut(&d.id) else { continue };
            let slot = if d.big { &mut p.big } else { &mut p.thumb };
            // A big picture requested for an item that is no longer selected is dropped on arrival.
            *slot = match d.image {
                Some(img) => Slot::Ready(ctx.load_texture(format!("attach-{}-{}", d.id, d.big), img, TextureOptions::LINEAR)),
                None => Slot::Failed,
            };
        }
    }

    fn get(&mut self, ctx: &egui::Context, item: &Attachment, big: bool) -> Option<&TextureHandle> {
        let pictures = self.map.entry(item.id).or_insert(Pictures { thumb: Slot::Idle, big: Slot::Idle });
        let slot = if big { &mut pictures.big } else { &mut pictures.thumb };
        if matches!(slot, Slot::Idle) {
            let src = match &item.source {
                Source::File(p) => Src::Path(p.clone()),
                Source::Pasted(b) => Src::Bytes(b.clone()),
                Source::Gif { .. } => return None,
            };
            *slot = Slot::Loading;
            if self.jobs.send(Job { ctx: ctx.clone(), id: item.id, big, src }).is_err() {
                *slot = Slot::Failed;
            }
        }
        match slot {
            Slot::Ready(t) => Some(t),
            _ => None,
        }
    }

    fn failed(&self, id: u64, big: bool) -> bool {
        self.map.get(&id).is_some_and(|p| matches!(if big { &p.big } else { &p.thumb }, Slot::Failed))
    }

    /// Keep the large picture only for `keep`.
    fn drop_big_except(&mut self, keep: Option<u64>) {
        for (id, p) in &mut self.map {
            if Some(*id) != keep && !matches!(p.big, Slot::Idle) {
                p.big = Slot::Idle;
            }
        }
    }

    fn remove(&mut self, id: u64) {
        self.map.remove(&id);
    }
}

fn decode(src: &Src, big: bool) -> Option<egui::ColorImage> {
    let img = match src {
        Src::Path(p) => image::open(p).map_err(|e| log::debug!("preview of {}: {e}", p.display())).ok()?,
        Src::Bytes(b) => image::load_from_memory(b).ok()?,
    };
    let img = if big {
        img.thumbnail(BIG_PX, BIG_PX)
    } else {
        img.resize_to_fill(THUMB_PX, THUMB_PX, image::imageops::FilterType::Triangle)
    };
    let rgba = img.into_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

// ---------------------------------------------------------------------------------------------
// Clipboard

/// What Ctrl+V found on the clipboard.
pub(super) enum Clip {
    Files(Vec<PathBuf>),
    Image(Vec<u8>),
    Text(String),
    Empty,
}

fn encode_png(img: &arboard::ImageData) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new_with_quality(&mut out, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::Adaptive)
        .write_image(&img.bytes, img.width as u32, img.height as u32, image::ExtendedColorType::Rgba8)
        .map_err(|e| log::warn!("encoding clipboard image failed: {e}"))
        .ok()?;
    Some(out)
}

/// Read the clipboard for a paste. `text_field_focused`: a text field wants plain text first
/// (an Office copy puts a picture next to its text).
pub(super) fn read_clipboard(text_field_focused: bool) -> Clip {
    let Ok(mut cb) = arboard::Clipboard::new() else { return Clip::Empty };
    if let Ok(files) = cb.get().file_list() {
        let files: Vec<PathBuf> = files.into_iter().filter(|p| p.is_file()).collect();
        if !files.is_empty() {
            return Clip::Files(files);
        }
    }
    let text = cb.get_text().ok().filter(|t| !t.is_empty());
    if let Some(text) = &text
        && text_field_focused
    {
        return Clip::Text(text.replace("\r\n", "\n"));
    }
    if let Ok(img) = cb.get_image()
        && let Some(png) = encode_png(&img)
    {
        return Clip::Image(png);
    }
    text.map_or(Clip::Empty, |t| Clip::Text(t.replace("\r\n", "\n")))
}

/// Folder name `media_path_for` uses for a chat.
fn chat_dir(chat: &str) -> String {
    chat.replace([':', '@'], "_")
}

/// Write a pasted PNG to `<media>/<chat>/pasted-<unix ms>.png` (the message's media file).
fn write_pasted(chat: &str, png: &[u8]) -> std::io::Result<PathBuf> {
    write_pasted_in(&crate::paths::media_dir().join(chat_dir(chat)), png)
}

/// `write_pasted` into `dir`; a name already taken moves on to the next millisecond.
fn write_pasted_in(dir: &Path, png: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let mut ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    loop {
        let path = dir.join(format!("pasted-{ms}.png"));
        if !path.exists() {
            std::fs::write(&path, png)?;
            return Ok(path);
        }
        ms += 1;
    }
}

fn kind_of(path: &Path) -> Kind {
    match crate::media::detect(path) {
        SendKind::Image => Kind::Image,
        SendKind::Video => Kind::Video,
        SendKind::Document => Kind::Other,
    }
}

// ---------------------------------------------------------------------------------------------
// App integration

impl App {
    fn attach_state(&mut self) -> Option<&mut AttachState> {
        self.open.as_ref()?;
        Some(self.attach.get_or_insert_with(AttachState::new))
    }

    /// Add files (paste, drop, the attach button). Directories and unreadable paths are skipped.
    pub(super) fn attach_paths(&mut self, paths: Vec<PathBuf>) {
        let files: Vec<(PathBuf, u64)> = paths
            .into_iter()
            .filter_map(|p| std::fs::metadata(&p).ok().filter(std::fs::Metadata::is_file).map(|m| (p, m.len())))
            .collect();
        if files.is_empty() {
            return;
        }
        let mut over = false;
        if let Some(st) = self.attach_state() {
            let first_new = st.items.len();
            for (path, size) in files {
                if st.items.len() >= MAX_ATTACHMENTS {
                    over = true;
                    break;
                }
                let name = path.file_name().map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
                let kind = kind_of(&path);
                st.push(Source::File(path), kind, name, size);
            }
            if st.items.len() > first_new {
                st.select(first_new);
            }
        }
        self.attach_cleanup_empty();
        if over {
            self.set_toast(format!("You can send up to {MAX_ATTACHMENTS} files at once"));
        }
    }

    pub(super) fn attach_png(&mut self, png: Vec<u8>) {
        let size = png.len() as u64;
        let mut over = false;
        if let Some(st) = self.attach_state() {
            if st.items.len() >= MAX_ATTACHMENTS {
                over = true;
            } else {
                st.push(Source::Pasted(Arc::new(png)), Kind::Image, "Pasted image.png".to_owned(), size);
                let last = st.items.len() - 1;
                st.select(last);
            }
        }
        self.attach_cleanup_empty();
        if over {
            self.set_toast(format!("You can send up to {MAX_ATTACHMENTS} files at once"));
        }
    }

    /// A GIPHY result picked in the media picker: previewed (animated) before sending.
    pub(super) fn attach_gif(&mut self, ctx: &egui::Context, item: GifItem) {
        let Some(st) = self.attach_state() else { return };
        if st.items.len() >= MAX_ATTACHMENTS {
            return;
        }
        let uri = format!("bytes://attach-gif-{}.{}", item.id, if item.preview_url.split('?').next().is_some_and(|u| u.ends_with(".gif")) { "gif" } else { "webp" });
        let fetcher = st.fetcher.get_or_insert_with(Fetcher::new);
        if !item.preview_url.is_empty() {
            fetcher.request(ctx, &uri, &item.preview_url);
        }
        let name = if item.title.is_empty() { "GIF".to_owned() } else { item.title.clone() };
        st.push(Source::Gif { item, uri }, Kind::Gif, name, 0);
        let last = st.items.len() - 1;
        st.select(last);
    }

    /// An attachment state without items is not a preview.
    fn attach_cleanup_empty(&mut self) {
        if self.attach.as_ref().is_some_and(|s| s.items.is_empty()) {
            self.attach = None;
        }
    }

    /// Drop the pending attachments (after a confirmation, a send, or logout).
    pub(super) fn attach_clear(&mut self, ctx: &egui::Context) {
        if let Some(mut st) = self.attach.take() {
            st.release(ctx);
        }
    }

    /// The attachment overlay is showing in the open chat.
    pub(super) fn attach_active(&self) -> bool {
        self.attach.is_some() && self.open.is_some()
    }

    /// Opening another chat while attachments are pending asks first. True: handled here.
    pub(super) fn attach_intercept_switch(&mut self, jid: &str, around: Option<(i64, &str)>) -> bool {
        let Some(st) = &mut self.attach else { return false };
        st.pending_switch = Some((jid.to_owned(), around.map(|(ts, id)| (ts, id.to_owned()))));
        st.confirm_discard = true;
        true
    }

    /// Files dropped on the window.
    pub(super) fn attach_take_dropped(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        if dropped.is_empty() || self.open.is_none() || !matches!(self.screen, super::Screen::Main) {
            return;
        }
        self.attach_paths(dropped.iter().map(|f| f.path().to_path_buf()).collect());
    }

    /// Translate the clipboard shortcuts (egui-winit's own handling is switched off, because it
    /// ignores copied files): Ctrl+C/X become copy/cut events, Ctrl+V collects attachments
    /// or becomes a text paste.
    pub(super) fn translate_clipboard_keys(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if !raw.events.iter().any(|e| matches!(e, Event::Key { pressed: true, .. })) {
            return;
        }
        let events = std::mem::take(&mut raw.events);
        for ev in events {
            let Event::Key { key, pressed: true, modifiers, .. } = &ev else {
                raw.events.push(ev);
                continue;
            };
            let (key, m) = (*key, *modifiers);
            if key == Key::Copy || (m.command_only() && key == Key::C) || (m.ctrl && key == Key::Insert) {
                raw.events.push(Event::Copy);
            } else if key == Key::Cut || (m.command_only() && key == Key::X) || (m.shift && key == Key::Delete) {
                raw.events.push(Event::Cut);
            } else if key == Key::Paste || (m.command_only() && key == Key::V) || (m.shift && key == Key::Insert) {
                if let Some(text) = self.handle_paste(ctx) {
                    raw.events.push(Event::Paste(text));
                }
            } else {
                raw.events.push(ev);
            }
        }
    }

    /// Ctrl+V: attachments are collected here; plain text is returned for the focused field.
    fn handle_paste(&mut self, ctx: &egui::Context) -> Option<String> {
        let chat_open = self.open.is_some() && matches!(self.screen, super::Screen::Main);
        let focused = ctx.memory(|m| m.focused()).is_some();
        match read_clipboard(focused) {
            Clip::Files(files) if chat_open => {
                self.attach_paths(files);
                None
            }
            Clip::Image(png) if chat_open => {
                self.attach_png(png);
                None
            }
            Clip::Text(text) => {
                // Nothing focused: the text goes to the composer (or the caption).
                if chat_open && !focused && !self.attach_active() {
                    self.focus_composer = true;
                }
                Some(text)
            }
            _ => None,
        }
    }

    /// The conversation pane while attachments are pending (the chat header stays).
    pub(super) fn attach_ui(&mut self, ui: &mut Ui) {
        let Some(mut st) = self.attach.take() else { return };
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, theme::CHAT_BG);
        st.textures.poll(&ctx);
        if let Some(f) = &mut st.fetcher {
            f.poll(&ctx);
        }
        if st.items.is_empty() {
            return;
        }
        st.selected = st.selected.min(st.items.len() - 1);
        let selected_id = st.items[st.selected].id;
        st.textures.drop_big_except(Some(selected_id));

        // Esc: close the emoji popup, else ask to discard.
        if !st.confirm_discard && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if st.emoji_open {
                st.emoji_open = false;
            } else {
                st.confirm_discard = true;
            }
        }

        // Geometry, from the bottom up.
        let strip = Rect::from_min_max(pos2(rect.left() + 24.0, rect.bottom() - 20.0 - THUMB - 8.0), pos2(rect.right() - 24.0 - SEND_D - 16.0, rect.bottom() - 20.0));
        let send_c = pos2(rect.right() - 24.0 - SEND_D / 2.0, strip.center().y);
        let caption_lines = (st.items[st.selected].caption.matches('\n').count() + 1).min(5);
        let pill_h = 48.0 + (caption_lines - 1) as f32 * 21.0;
        let pill_w = CAPTION_W.min(rect.width() - 48.0).max(200.0);
        let pill = Rect::from_min_max(pos2(rect.center().x - pill_w / 2.0, strip.top() - 14.0 - pill_h), pos2(rect.center().x + pill_w / 2.0, strip.top() - 14.0));
        let centre = Rect::from_min_max(pos2(rect.left() + 24.0, rect.top() + 64.0), pos2(rect.right() - 24.0, pill.top() - 20.0));

        // Close.
        let close = Rect::from_min_size(rect.min + vec2(14.0, 10.0), Vec2::splat(40.0));
        if ui.scope_builder(UiBuilder::new().max_rect(close), |ui| theme::icon_button(ui, Icon::Close, 40.0, theme::TEXT).on_hover_text("Close")).inner.clicked() {
            st.confirm_discard = true;
        }

        self.paint_selected(ui, &mut st, centre);
        let mut do_send = self.caption_ui(ui, &mut st, pill);
        let mut remove = None;
        let mut add_more = false;
        thumbnail_strip(ui, &mut st, strip, &mut remove, &mut add_more);

        // Send button.
        let send_rect = Rect::from_center_size(send_c, Vec2::splat(SEND_D));
        let resp = ui.interact(send_rect, ui.scope_id().with("attach_send"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        let fill = if resp.hovered() { theme::ACCENT.gamma_multiply(0.88) } else { theme::ACCENT };
        ui.painter().circle_filled(send_c, SEND_D / 2.0, fill);
        theme::paint_icon(ui.painter(), Rect::from_center_size(send_c, Vec2::splat(30.0)), Icon::Send, Color32::WHITE);
        if resp.clicked() {
            do_send = true;
        }

        if add_more && let Some(paths) = rfd::FileDialog::new().pick_files() {
            self.attach = Some(st);
            self.attach_paths(paths);
            return;
        }
        if let Some(i) = remove {
            let gone = st.items.remove(i);
            st.textures.remove(gone.id);
            if let Source::Gif { uri, .. } = &gone.source {
                ctx.forget_image(uri);
            }
            if st.items.is_empty() {
                st.release(&ctx);
                return;
            }
            let next = if i < st.selected || st.selected >= st.items.len() { st.selected.saturating_sub(1) } else { st.selected };
            st.select(next);
        }

        let mut discard = false;
        if st.confirm_discard {
            match discard_modal(&ctx) {
                ModalResult::Open => {}
                ModalResult::Discard => discard = true,
                ModalResult::Cancel => {
                    st.confirm_discard = false;
                    st.pending_switch = None;
                    // The modal's own Esc handling would otherwise swallow the focus.
                    st.focus_in = 3;
                    ctx.request_repaint();
                }
            }
        }
        if discard {
            let target = st.pending_switch.take();
            st.release(&ctx);
            if let Some((jid, around)) = target {
                self.open_chat(&jid, around.as_ref().map(|(ts, id)| (*ts, id.as_str())));
            }
            return;
        }
        if do_send && !st.confirm_discard {
            self.attach_send(st, &ctx);
            return;
        }
        self.attach = Some(st);
    }

    /// The selected attachment, large and fitted into `area`.
    fn paint_selected(&mut self, ui: &mut Ui, st: &mut AttachState, area: Rect) {
        let ctx = ui.ctx().clone();
        let item = &st.items[st.selected];
        let (kind, name, detail) = (item.kind, item.name.clone(), item.detail());
        let ppp = ctx.pixels_per_point();
        match kind {
            Kind::Image => {
                let failed = st.textures.failed(item.id, true);
                let item = &st.items[st.selected];
                if let Some(tex) = st.textures.get(&ctx, item, true) {
                    let natural = tex.resolution_vec2() / ppp;
                    let scale = (area.width() / natural.x).min(area.height() / natural.y).min(1.0);
                    let size = natural * scale;
                    egui::Image::new((tex.id(), size)).corner_radius(6).paint_at(ui, Rect::from_center_size(area.center(), size));
                } else if failed {
                    paint_card(ui, area, Icon::Camera, &name, "Preview not available");
                } else {
                    // The thumbnail stands in while the large picture decodes.
                    let item = &st.items[st.selected];
                    if let Some(t) = st.textures.get(&ctx, item, false) {
                        let size = Vec2::splat(area.height().min(area.width()).min(THUMB_PX as f32 * 2.0));
                        egui::Image::new((t.id(), size)).corner_radius(6).tint(Color32::from_white_alpha(150)).paint_at(ui, Rect::from_center_size(area.center(), size));
                    }
                    ui.put(Rect::from_center_size(area.center(), Vec2::splat(28.0)), egui::Spinner::new().color(Color32::WHITE));
                }
            }
            Kind::Gif => {
                let Source::Gif { item: gif, uri } = &st.items[st.selected].source else { return };
                let ready = st.fetcher.as_ref().is_some_and(|f| f.is_ready(uri));
                if ready {
                    let natural = vec2(gif.preview_w.max(1) as f32, gif.preview_h.max(1) as f32) * 2.0;
                    let scale = (area.width() / natural.x).min(area.height() / natural.y).min(1.0);
                    let size = natural * scale;
                    ui.put(Rect::from_center_size(area.center(), size), egui::Image::new(uri.as_str()).fit_to_exact_size(size).corner_radius(6));
                } else {
                    ui.put(Rect::from_center_size(area.center(), Vec2::splat(28.0)), egui::Spinner::new().color(Color32::WHITE));
                }
            }
            Kind::Video => paint_card(ui, area, Icon::Video, &name, &detail),
            Kind::Other => paint_card(ui, area, Icon::Document, &name, &detail),
        }
    }

    /// "Add a caption" pill with the emoji button. Returns true when Enter asks to send.
    fn caption_ui(&mut self, ui: &mut Ui, st: &mut AttachState, pill: Rect) -> bool {
        let ctx = ui.ctx().clone();
        let id = Id::NULL.with(("attach_caption", st.items[st.selected].id));
        if st.focus_in > 0 {
            st.focus_in -= 1;
            if st.focus_in == 0 {
                ctx.memory_mut(|m| m.request_focus(id));
            }
            // Focus lands in a later pass: make sure there is one.
            ctx.request_repaint();
        }
        let mut do_send = false;
        if ctx.memory(|m| m.has_focus(id)) {
            do_send = ui.input_mut(|i| !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::Enter));
        }
        ui.painter().rect_filled(pill, CornerRadius::same(24), theme::PILL_BG);
        let emoji_btn = ui.scope_builder(UiBuilder::new().max_rect(Rect::from_min_size(pill.min + vec2(6.0, 4.0), Vec2::splat(40.0))), |ui| {
            let color = if st.emoji_open { theme::ACCENT } else { theme::SUBTLE };
            theme::icon_button(ui, Icon::Emoji, 40.0, color).on_hover_text("Emoji")
        });
        if emoji_btn.inner.clicked() {
            st.emoji_open = !st.emoji_open;
        }
        let edit_rect = Rect::from_min_max(pill.min + vec2(52.0, 2.0), pill.max - vec2(16.0, 2.0));
        let caption = &mut st.items[st.selected].caption;
        ui.scope_builder(UiBuilder::new().max_rect(edit_rect).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
            ui.add(
                TextEdit::multiline(caption)
                    .id(id)
                    .frame(Frame::NONE)
                    .font(FontId::proportional(15.0))
                    .text_color(theme::TEXT)
                    .desired_rows(1)
                    .desired_width(edit_rect.width())
                    .hint_text(RichText::new("Add a caption").color(theme::SUBTLE))
                    .margin(Margin::symmetric(4, 4)),
            );
        });

        if st.emoji_open {
            let mut picked = None;
            let area = egui::Area::new(Id::NULL.with("attach_emoji"))
                .order(Order::Foreground)
                .pivot(Align2::LEFT_BOTTOM)
                .fixed_pos(pos2(pill.left(), pill.top() - 8.0))
                .show(&ctx, |ui| {
                    Frame::new()
                        .fill(theme::POPUP_BG)
                        .stroke(Stroke::new(1.0, theme::DIVIDER))
                        .corner_radius(CornerRadius::same(14))
                        .shadow(egui::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(120) })
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| picked = self.emoji.picker(ui, vec2(340.0, 320.0)));
                });
            if let Some(e) = picked {
                insert_at_cursor(&ctx, id, &mut st.items[st.selected].caption, &e);
                ctx.memory_mut(|m| m.request_focus(id));
            }
            let outside = ctx.input(|i| {
                i.pointer.any_pressed() && i.pointer.press_origin().is_some_and(|p| !area.response.rect.contains(p) && !emoji_btn.response.rect.contains(p))
            });
            if outside {
                st.emoji_open = false;
            }
        }
        do_send
    }

    /// Send everything in strip order and leave the preview.
    fn attach_send(&mut self, mut st: AttachState, ctx: &egui::Context) {
        let Some(chat) = self.open.as_ref().map(|o| o.chat.jid.clone()) else { return };
        let mut reply_to = self.take_reply_to();
        for item in std::mem::take(&mut st.items) {
            let caption = Some(item.caption.trim().to_owned()).filter(|c| !c.is_empty());
            let cmd = match item.source {
                Source::File(path) => Command::SendFile { chat: chat.clone(), path, caption, reply_to: reply_to.take() },
                Source::Pasted(png) => match write_pasted(&chat, &png) {
                    Ok(path) => Command::SendFile { chat: chat.clone(), path, caption, reply_to: reply_to.take() },
                    Err(e) => {
                        log::warn!("saving the pasted image failed: {e}");
                        self.set_toast(format!("Could not save the pasted image: {e}"));
                        continue;
                    }
                },
                Source::Gif { item: gif, .. } => Command::SendGif { chat: chat.clone(), item: gif, caption, reply_to: reply_to.take() },
            };
            send(&self.cmd_tx, cmd);
        }
        st.release(ctx);
        self.focus_composer = true;
    }

    /// Faint overlay while files are dragged over the window.
    pub(super) fn drop_overlay(&self, ctx: &egui::Context, pane: Rect) {
        if self.open.is_none() || !matches!(self.screen, super::Screen::Main) || ctx.input(|i| i.raw.hovered_files.is_empty()) {
            return;
        }
        let painter = ctx.layer_painter(egui::LayerId::new(Order::Foreground, Id::NULL.with("drop_overlay")));
        painter.rect_filled(pane, 0.0, Color32::from_black_alpha(215));
        let frame = pane.shrink(14.0);
        painter.rect_stroke(frame, 16.0, Stroke::new(2.0, theme::ACCENT.gamma_multiply(0.8)), egui::StrokeKind::Inside);
        theme::paint_icon(&painter, Rect::from_center_size(frame.center() - vec2(0.0, 22.0), Vec2::splat(44.0)), Icon::Download, theme::ACCENT);
        painter.text(frame.center() + vec2(0.0, 24.0), Align2::CENTER_CENTER, "Drop files to send", theme::semibold(18.0), theme::TEXT);
    }
}

/// Card for items without a picture: icon, name, details.
fn paint_card(ui: &mut Ui, area: Rect, icon: Icon, name: &str, detail: &str) {
    let card = Rect::from_center_size(area.center(), vec2(CARD_W.min(area.width()), 230.0_f32.min(area.height())));
    ui.painter().rect_filled(card, 16.0, theme::RAIL_BG);
    theme::paint_icon(ui.painter(), Rect::from_center_size(card.center() - vec2(0.0, 36.0), Vec2::splat(72.0)), icon, theme::SUBTLE);
    let mut job = egui::text::LayoutJob::simple_singleline(name.to_owned(), theme::semibold(16.0), theme::TEXT);
    job.wrap = egui::text::TextWrapping::truncate_at_width(card.width() - 40.0);
    let g = ui.painter().layout_job(job);
    ui.painter().galley(pos2(card.center().x - g.size().x / 2.0, card.center().y + 22.0), g, theme::TEXT);
    ui.painter().text(pos2(card.center().x, card.center().y + 62.0), Align2::CENTER_CENTER, detail, FontId::proportional(13.5), theme::SUBTLE);
}

/// Thumbnails of all attachments plus the "+" tile. Sets `remove` / `add_more` on clicks.
fn thumbnail_strip(ui: &mut Ui, st: &mut AttachState, strip: Rect, remove: &mut Option<usize>, add_more: &mut bool) {
    let content_w = (st.items.len() + 1) as f32 * (THUMB + 8.0) - 8.0;
    let lead = ((strip.width() - content_w) / 2.0).max(0.0);
    let mut clicked = None;
    ui.scope_builder(UiBuilder::new().max_rect(strip), |ui| {
        ScrollArea::horizontal().id_salt("attach_strip").auto_shrink([false, false]).scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded).show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
            ui.horizontal(|ui| {
                ui.add_space(lead);
                for i in 0..st.items.len() {
                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(THUMB), Sense::click());
                    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    paint_thumb(ui, st, i, rect);
                    if i == st.selected {
                        ui.painter().rect_stroke(rect.expand(1.0), 9.0, Stroke::new(2.5, theme::ACCENT), egui::StrokeKind::Outside);
                    }
                    let x_rect = Rect::from_center_size(rect.right_top() + vec2(-11.0, 11.0), Vec2::splat(20.0));
                    let x_hot = resp.hovered() || ui.rect_contains_pointer(x_rect);
                    if x_hot {
                        let xr = ui.interact(x_rect, ui.scope_id().with(("attach_x", i)), Sense::click());
                        ui.painter().circle_filled(x_rect.center(), 10.0, Color32::from_black_alpha(190));
                        theme::paint_icon(ui.painter(), x_rect.shrink(5.0), Icon::Close, Color32::WHITE);
                        if xr.clicked() {
                            *remove = Some(i);
                            continue;
                        }
                    }
                    if resp.clicked() {
                        clicked = Some(i);
                    }
                }
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(THUMB), Sense::click());
                let fill = if resp.hovered() { theme::CHIP_BORDER } else { theme::SEARCH_BG };
                ui.painter().rect_filled(rect, 9.0, fill);
                theme::paint_icon(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(26.0)), Icon::Plus, theme::SUBTLE);
                if resp.on_hover_text("Add files").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    *add_more = true;
                }
            });
        });
    });
    if let Some(i) = clicked {
        st.select(i);
    }
}

fn paint_thumb(ui: &mut Ui, st: &mut AttachState, i: usize, rect: Rect) {
    let ctx = ui.ctx().clone();
    let item = &st.items[i];
    let kind = item.kind;
    match kind {
        Kind::Image => {
            let item = &st.items[i];
            if let Some(tex) = st.textures.get(&ctx, item, false) {
                egui::Image::new((tex.id(), rect.size())).corner_radius(8).paint_at(ui, rect);
                return;
            }
            ui.painter().rect_filled(rect, 8.0, theme::SEARCH_BG);
        }
        Kind::Gif => {
            ui.painter().rect_filled(rect, 8.0, theme::SEARCH_BG);
            if let Source::Gif { uri, .. } = &item.source
                && st.fetcher.as_ref().is_some_and(|f| f.is_ready(uri))
            {
                ui.put(rect, egui::Image::new(uri.as_str()).fit_to_exact_size(rect.size()).corner_radius(8));
            }
        }
        Kind::Video => {
            ui.painter().rect_filled(rect, 8.0, theme::SEARCH_BG);
            theme::paint_icon(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(26.0)), Icon::Video, theme::SUBTLE);
        }
        Kind::Other => {
            ui.painter().rect_filled(rect, 8.0, theme::SEARCH_BG);
            theme::paint_icon(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(26.0)), Icon::Document, theme::SUBTLE);
        }
    }
}

enum ModalResult {
    Open,
    Discard,
    Cancel,
}

/// "Discard selection?": Cancel (green outline) is the default, Discard has red text.
fn discard_modal(ctx: &egui::Context) -> ModalResult {
    let mut result = ModalResult::Open;
    let modal = egui::Modal::new(Id::NULL.with("attach_discard")).show(ctx, |ui| {
        ui.set_width(360.0);
        ui.add_space(6.0);
        ui.label(RichText::new("Discard selection?").font(theme::semibold(18.0)).color(theme::TEXT));
        ui.add_space(22.0);
        ui.allocate_ui_with_layout(vec2(360.0, 38.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let cancel = ui.add(
                egui::Button::new(RichText::new("Cancel").color(theme::ACCENT))
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::new(1.0, theme::ACCENT))
                    .corner_radius(18)
                    .min_size(vec2(96.0, 36.0)),
            );
            let discard = ui.add(
                egui::Button::new(RichText::new("Discard").color(theme::DANGER))
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::new(1.0, theme::DANGER.gamma_multiply(0.7)))
                    .corner_radius(18)
                    .min_size(vec2(96.0, 36.0)),
            );
            if !cancel.has_focus() && !discard.has_focus() {
                cancel.request_focus();
            }
            if discard.clicked() {
                result = ModalResult::Discard;
            }
            if cancel.clicked() || ui.input(|i| i.key_pressed(Key::Enter) && cancel.has_focus()) {
                result = ModalResult::Cancel;
            }
        });
        ui.add_space(4.0);
    });
    if modal.should_close() && matches!(result, ModalResult::Open) {
        result = ModalResult::Cancel;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_follow_the_backend_classification() {
        assert!(kind_of(Path::new("a/photo.JPG")) == Kind::Image);
        assert!(kind_of(Path::new("clip.mp4")) == Kind::Video);
        assert!(kind_of(Path::new("report.pdf")) == Kind::Other);
        assert!(kind_of(Path::new("archive.zip")) == Kind::Other);
    }

    #[test]
    fn chat_folder_matches_the_backend_naming() {
        assert_eq!(chat_dir("56900000000-1600000000@g.us"), "56900000000-1600000000_g.us");
    }

    #[test]
    fn pasted_images_never_overwrite_each_other() {
        let dir = std::env::temp_dir().join(format!("walite-attach-test-{}", std::process::id()));
        let a = write_pasted_in(&dir, b"first").unwrap();
        let b = write_pasted_in(&dir, b"second").unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(&a).unwrap(), b"first");
        assert_eq!(std::fs::read(&b).unwrap(), b"second");
        assert!(a.file_name().unwrap().to_string_lossy().starts_with("pasted-"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
