//! The media picker above the composer: Emoji | GIF | Stickers tabs in one panel, plus the
//! small dialog that manages the GIPHY API key.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Frame, Id, Margin, Order, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, TextureHandle,
    TextureOptions, Ui, Vec2, pos2, vec2,
};
use tokio::sync::mpsc::UnboundedSender;

use super::emoji::Emoji;
use super::theme::{self, Icon};
use crate::backend::stickers::{StickerCategory, sticker_category};
use crate::backend::{Command, GifItem, GifQuery};
use crate::store::query::{ReadStore, StickerItem};

const PANEL_W: f32 = 560.0;
const PANEL_H: f32 = 520.0;
const MARGIN: f32 = 12.0;
const INNER_W: f32 = PANEL_W - 2.0 * MARGIN;
const INNER_H: f32 = PANEL_H - 2.0 * MARGIN;
const TAB_BAR_H: f32 = 36.0;
const BODY_H: f32 = INNER_H - TAB_BAR_H - 8.0;
const CATEGORY_H: f32 = 36.0;

const STICKER_COLUMNS: usize = 5;
const STICKER_LIMIT: usize = 400;
const STICKER_THUMB_PX: u32 = 192;
const STICKER_TEXTURE_CAP: usize = 160;

const GIF_COLUMNS: usize = 3;
const GIF_GAP: f32 = 6.0;
const GIF_DEBOUNCE: Duration = Duration::from_millis(350);
const GIF_FETCH_THREADS: usize = 3;
const GIF_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Decoded GIF previews kept at once while scrolling; the rest are released.
const GIF_LIVE_CAP: usize = 48;

/// GIF category row: label for the tooltip, glyph (None = the trending icon) and the search
/// term (None = trending).
const GIF_CATEGORIES: [(&str, Option<&str>, Option<&str>); 7] = [
    ("Trending", None, None),
    ("Haha", Some("😂"), Some("haha")),
    ("Sad", Some("😢"), Some("sad")),
    ("Love", Some("❤️"), Some("love")),
    ("Thumbs up", Some("👍"), Some("thumbs up")),
    ("Sports", Some("🏀"), Some("sports")),
    ("TV", Some("📺"), Some("tv")),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tab {
    Emoji,
    Gif,
    Stickers,
}

/// What the user chose; the composer turns it into a message.
pub(super) enum Picked {
    Emoji(String),
    Sticker(String),
    Gif(GifItem),
    CreateSticker(PathBuf),
}

pub(super) struct PickerEnv<'a> {
    pub emoji: &'a mut Emoji,
    pub read: &'a ReadStore,
    pub cmd_tx: &'a UnboundedSender<Command>,
}

pub(super) struct MediaPicker {
    pub open: bool,
    tab: Tab,
    stickers: Stickers,
    gif: Gifs,
    key: Option<String>,
    key_input: String,
}

/// The configured GIPHY key. Debug builds can pretend it is unset (`WA_LITE_NO_GIPHY_KEY`)
/// to check the explainer.
fn giphy_key() -> Option<String> {
    #[cfg(debug_assertions)]
    if std::env::var_os("WA_LITE_NO_GIPHY_KEY").is_some() {
        return None;
    }
    crate::platform::giphy_key()
}

impl MediaPicker {
    pub(super) fn new() -> Self {
        Self { open: false, tab: Tab::Emoji, stickers: Stickers::new(), gif: Gifs::new(), key: None, key_input: String::new() }
    }

    /// Open the panel; `tab` None keeps the last used one.
    pub(super) fn open_on(&mut self, tab: Option<Tab>) {
        if let Some(tab) = tab {
            self.tab = tab;
        }
        if !self.open {
            self.open = true;
            self.key = giphy_key();
            self.stickers.dirty = true;
        }
    }

    pub(super) fn tab(&self) -> Tab {
        self.tab
    }

    pub(super) fn close(&mut self, ctx: &egui::Context) {
        if self.open {
            self.open = false;
            self.gif.release(ctx);
        }
    }

    /// `UiEvent::StickersChanged`.
    pub(super) fn stickers_changed(&mut self) {
        self.stickers.dirty = true;
    }

    /// `UiEvent::GifResults`.
    pub(super) fn gif_results(&mut self, req: u64, offset: u32, items: Vec<GifItem>, next_offset: Option<u32>) {
        self.gif.results(req, offset, items, next_offset);
    }

    /// The key changed in the settings dialog.
    pub(super) fn reload_key(&mut self) {
        self.key = giphy_key();
        self.gif.reset();
    }

    /// Paint the panel with its bottom-left corner at `anchor`. Clicks outside of it (and of
    /// `keep_open`) close it. Returns what was chosen.
    pub(super) fn show(&mut self, ctx: &egui::Context, anchor: Pos2, env: &mut PickerEnv, keep_open: &[Rect]) -> Option<Picked> {
        let mut picked = None;
        let area = egui::Area::new(Id::NULL.with("media_picker"))
            .order(Order::Foreground)
            .pivot(Align2::LEFT_BOTTOM)
            .fixed_pos(anchor)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::RAIL_BG)
                    .stroke(Stroke::new(1.0, theme::DIVIDER))
                    .corner_radius(CornerRadius::same(16))
                    .shadow(egui::Shadow { offset: [0, 4], blur: 20, spread: 0, color: Color32::from_black_alpha(140) })
                    .inner_margin(Margin::same(MARGIN as i8))
                    .show(ui, |ui| {
                        ui.set_min_size(vec2(INNER_W, INNER_H));
                        ui.spacing_mut().item_spacing = vec2(0.0, 6.0);
                        picked = self.contents(ui, env);
                    });
            });
        let outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer.press_origin().is_some_and(|p| !area.response.rect.contains(p) && !keep_open.iter().any(|r| r.contains(p)))
        });
        if outside || picked.is_some() {
            self.close(ctx);
        }
        picked
    }

    fn contents(&mut self, ui: &mut Ui, env: &mut PickerEnv) -> Option<Picked> {
        let body = vec2(INNER_W, BODY_H);
        let tab = self.tab;
        let picked = ui
            .allocate_ui(body, |ui| {
                ui.set_min_size(body);
                ui.set_max_size(body);
                match tab {
                    Tab::Emoji => env.emoji.picker(ui, body).map(Picked::Emoji),
                    Tab::Stickers => self.stickers.ui(ui, env),
                    Tab::Gif => self.gif_tab(ui, env),
                }
            })
            .inner;
        ui.add_space(2.0);
        self.tab_bar(ui);
        picked
    }

    /// The segmented control at the bottom: emoji | GIF | stickers.
    fn tab_bar(&mut self, ui: &mut Ui) {
        let (row, _) = ui.allocate_exact_size(vec2(INNER_W, TAB_BAR_H), Sense::hover());
        let seg_w = 64.0;
        let pill = Rect::from_center_size(row.center(), vec2(seg_w * 3.0 + 8.0, TAB_BAR_H));
        ui.painter().rect_filled(pill, TAB_BAR_H / 2.0, theme::SEARCH_BG);
        for (i, tab) in [Tab::Emoji, Tab::Gif, Tab::Stickers].into_iter().enumerate() {
            let seg = Rect::from_min_size(pill.min + vec2(4.0 + seg_w * i as f32, 3.0), vec2(seg_w, TAB_BAR_H - 6.0));
            let resp = ui.interact(seg, ui.scope_id().with(("media_tab", i)), Sense::click());
            let active = self.tab == tab;
            if active {
                ui.painter().rect_filled(seg, seg.height() / 2.0, theme::CHIP_BORDER);
            } else if resp.hovered() {
                ui.painter().rect_filled(seg, seg.height() / 2.0, theme::ROW_SELECTED);
            }
            let color = if active { theme::TEXT } else { theme::SUBTLE };
            match tab {
                Tab::Emoji => theme::paint_icon(ui.painter(), Rect::from_center_size(seg.center(), Vec2::splat(22.0)), Icon::Emoji, color),
                Tab::Gif => {
                    ui.painter().text(seg.center(), Align2::CENTER_CENTER, "GIF", theme::semibold(13.5), color);
                }
                Tab::Stickers => theme::paint_icon(ui.painter(), Rect::from_center_size(seg.center(), Vec2::splat(22.0)), Icon::Sticker, color),
            }
            if resp.clicked() {
                self.tab = tab;
            }
        }
    }

    fn gif_tab(&mut self, ui: &mut Ui, env: &mut PickerEnv) -> Option<Picked> {
        if self.key.is_none() {
            self.key_explainer(ui);
            return None;
        }
        self.gif.ui(ui, env)
    }

    /// Shown instead of the grid while no GIPHY key is configured.
    fn key_explainer(&mut self, ui: &mut Ui) {
        ui.add_space(70.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("GIFs need a GIPHY API key").font(theme::semibold(18.0)).color(theme::TEXT));
            ui.add_space(8.0);
            ui.label(RichText::new("Create a free key at developers.giphy.com, then paste it here.").color(theme::SUBTLE));
            ui.hyperlink_to("developers.giphy.com", "https://developers.giphy.com/");
            ui.add_space(14.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.key_input)
                    .password(true)
                    .hint_text("GIPHY API key")
                    .desired_width(320.0)
                    .margin(Margin::symmetric(10, 8)),
            );
            ui.add_space(8.0);
            let enabled = !self.key_input.trim().is_empty();
            let save = ui.add_enabled(enabled, egui::Button::new(RichText::new("Save key").color(theme::PANEL_BG)).fill(theme::ACCENT).corner_radius(18).min_size(vec2(120.0, 34.0)));
            if save.clicked() {
                match crate::platform::set_giphy_key(Some(&self.key_input)) {
                    Ok(()) => {
                        self.key_input.clear();
                        self.reload_key();
                    }
                    Err(e) => log::warn!("saving the GIPHY key failed: {e:#}"),
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Category row shared by the sticker and GIF tabs

/// Row of equally wide category buttons; `paint(i, rect, color)` draws the glyph. Returns the
/// clicked index. The active one (if any) gets the green underline.
fn category_row(ui: &mut Ui, count: usize, active: Option<usize>, tooltips: &dyn Fn(usize) -> &'static str, paint: &dyn Fn(&egui::Painter, usize, Rect, bool)) -> Option<usize> {
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), CATEGORY_H), Sense::hover());
    let w = row.width() / count as f32;
    let mut clicked = None;
    for i in 0..count {
        let rect = Rect::from_min_size(row.min + vec2(w * i as f32, 0.0), vec2(w, CATEGORY_H));
        let resp = ui.interact(rect, ui.scope_id().with(("category", i)), Sense::click()).on_hover_text(tooltips(i)).on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = active == Some(i);
        if resp.hovered() && !on {
            ui.painter().rect_filled(rect.shrink2(vec2(3.0, 3.0)), 8.0, theme::ROW_HOVER);
        }
        paint(ui.painter(), i, rect, on);
        if on {
            ui.painter().rect_filled(Rect::from_min_size(pos2(rect.left() + 10.0, rect.bottom() - 3.0), vec2(w - 20.0, 3.0)), 1.5, theme::ACCENT);
        }
        if resp.clicked() {
            clicked = Some(i);
        }
    }
    clicked
}

/// Paint an emoji glyph as a category icon, dimmed when inactive.
fn paint_glyph(painter: &egui::Painter, rect: Rect, glyph: &str, active: bool) {
    let mut p = painter.clone();
    if !active {
        p.set_opacity(0.6);
    }
    p.text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(20.0), theme::TEXT);
}

// ---------------------------------------------------------------------------------------------
// Stickers

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StickerTab {
    Recent,
    Favorites,
    Category(StickerCategory),
}

impl StickerTab {
    /// Recent, favorites, then the emotion categories in the backend's order.
    const ALL: [StickerTab; 8] = {
        let c = StickerCategory::ALL;
        [Self::Recent, Self::Favorites, Self::Category(c[0]), Self::Category(c[1]), Self::Category(c[2]), Self::Category(c[3]), Self::Category(c[4]), Self::Category(c[5])]
    };

    fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::Favorites => "Favorites",
            Self::Category(c) => c.label(),
        }
    }

    fn includes(self, item: &StickerItem) -> bool {
        match self {
            Self::Recent => item.last_used > 0,
            Self::Favorites => item.favorite,
            Self::Category(c) => sticker_category(&item.emojis) == Some(c),
        }
    }
}

/// Does a sticker match the search text: a typed emoji, an emoji name/shortcode ("heart"),
/// or its category label ("love").
fn sticker_matches(item: &StickerItem, query: &str) -> bool {
    if item.emojis.iter().any(|e| e.contains(query)) {
        return true;
    }
    let q = query.to_lowercase();
    if sticker_category(&item.emojis).is_some_and(|c| c.label().to_lowercase().contains(&q)) {
        return true;
    }
    item.emojis.iter().any(|e| emojis::get(e).is_some_and(|em| em.name().contains(&q) || em.shortcodes().any(|s| s.contains(&q))))
}

struct Stickers {
    items: Vec<StickerItem>,
    dirty: bool,
    loaded: bool,
    version: u64,
    tab: StickerTab,
    query: String,
    /// Indices into `items` for the current tab/query, with what they were built for.
    view: Vec<usize>,
    built_for: Option<(StickerTab, String, u64)>,
    /// Stickers whose download was already requested.
    fetched: HashSet<String>,
    textures: StickerTextures,
}

impl Stickers {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            dirty: true,
            loaded: false,
            version: 0,
            tab: StickerTab::Recent,
            query: String::new(),
            view: Vec::new(),
            built_for: None,
            fetched: HashSet::new(),
            textures: StickerTextures::new(),
        }
    }

    fn reload(&mut self, read: &ReadStore) {
        match read.stickers(STICKER_LIMIT) {
            Ok(items) => self.items = items,
            Err(e) => log::warn!("loading stickers failed: {e:#}"),
        }
        self.dirty = false;
        self.loaded = true;
        self.version += 1;
    }

    fn rebuild_view(&mut self) {
        let q = self.query.trim();
        if self.built_for.as_ref().is_some_and(|(t, bq, v)| *t == self.tab && bq == q && *v == self.version) {
            return;
        }
        self.view.clear();
        let mut idx: Vec<usize> = (0..self.items.len())
            .filter(|&i| if q.is_empty() { self.tab.includes(&self.items[i]) } else { sticker_matches(&self.items[i], q) })
            .collect();
        if q.is_empty() && self.tab == StickerTab::Recent {
            idx.sort_by_key(|&i| std::cmp::Reverse(self.items[i].last_used));
        }
        self.view = idx;
        self.built_for = Some((self.tab, q.to_owned(), self.version));
    }

    fn ui(&mut self, ui: &mut Ui, env: &mut PickerEnv) -> Option<Picked> {
        if self.dirty || !self.loaded {
            self.reload(env.read);
        }
        self.textures.poll(ui.ctx());

        let searching = !self.query.trim().is_empty();
        let active = (!searching).then(|| StickerTab::ALL.iter().position(|t| *t == self.tab)).flatten();
        let clicked = category_row(
            ui,
            StickerTab::ALL.len(),
            active,
            &|i| StickerTab::ALL[i].label(),
            &|p, i, rect, on| match StickerTab::ALL[i] {
                StickerTab::Recent => theme::paint_icon(p, Rect::from_center_size(rect.center(), Vec2::splat(20.0)), Icon::Clock, if on { theme::TEXT } else { theme::SUBTLE }),
                StickerTab::Favorites => theme::paint_icon(p, Rect::from_center_size(rect.center(), Vec2::splat(20.0)), Icon::Star, if on { theme::TEXT } else { theme::SUBTLE }),
                StickerTab::Category(c) => paint_glyph(p, rect, c.icon(), on),
            },
        );
        if let Some(i) = clicked {
            self.tab = StickerTab::ALL[i];
            self.query.clear();
        }
        theme::search_pill(ui, &mut self.query, "Search stickers");
        self.rebuild_view();
        let searching = !self.query.trim().is_empty();

        let Self { items, view, textures, fetched, tab, .. } = self;
        let create = !searching;
        let total = view.len() + usize::from(create);
        let height = ui.available_height();
        let hint = view.is_empty().then_some(match (searching, *tab) {
            (true, _) => "No stickers found",
            (false, StickerTab::Favorites) => "Favorites you star on your phone appear here",
            (false, StickerTab::Recent) => "Stickers you send or receive appear here",
            (false, _) => "No stickers in this category yet",
        });
        if let Some(hint) = hint
            && !create
        {
            ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
                ui.centered_and_justified(|ui| ui.label(RichText::new(hint).color(theme::SUBTLE)));
            });
            return None;
        }

        let mut picked = None;
        let cell = ((ui.available_width() - 12.0) / STICKER_COLUMNS as f32).floor();
        let rows = total.div_ceil(STICKER_COLUMNS);
        let ctx = ui.ctx().clone();
        ScrollArea::vertical().id_salt(("stickers", StickerTab::ALL.iter().position(|t| t == tab), searching)).max_height(if hint.is_some() { cell } else { height }).auto_shrink([false, false]).show_rows(ui, cell, rows, |ui, range| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            for row in range {
                ui.horizontal(|ui| {
                    for col in 0..STICKER_COLUMNS {
                        let i = row * STICKER_COLUMNS + col;
                        if i >= total {
                            break;
                        }
                        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(cell), Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.hovered() {
                            ui.painter().rect_filled(rect.shrink(2.0), 12.0, theme::SEARCH_BG);
                        }
                        if create && i == 0 {
                            paint_create_tile(ui.painter(), rect);
                            if resp.clicked()
                                && let Some(path) = rfd::FileDialog::new().add_filter("Images", &["png", "jpg", "jpeg", "webp", "gif"]).pick_file()
                            {
                                picked = Some(Picked::CreateSticker(path));
                            }
                            continue;
                        }
                        let item = &items[view[i - usize::from(create)]];
                        let img = rect.shrink(8.0);
                        match item.path.as_deref() {
                            Some(path) => match textures.get(&ctx, &item.key, path) {
                                Some(tex) => {
                                    ui.painter().image(tex.id(), img, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                                }
                                None => paint_sticker_placeholder(ui.painter(), img),
                            },
                            None => {
                                paint_sticker_placeholder(ui.painter(), img);
                                if fetched.insert(item.key.clone()) && env.cmd_tx.send(Command::FetchSticker(item.key.clone())).is_err() {
                                    log::warn!("backend command channel closed");
                                }
                            }
                        }
                        if item.animated {
                            // Shown still; the badge tells it moves in chats.
                            let badge = Rect::from_center_size(img.right_bottom() - vec2(10.0, 10.0), Vec2::splat(14.0));
                            ui.painter().circle_filled(badge.center(), 8.0, Color32::from_black_alpha(130));
                            theme::paint_icon(ui.painter(), badge.shrink(1.5), Icon::Play, Color32::WHITE);
                        }
                        if resp.clicked() {
                            picked = Some(Picked::Sticker(item.key.clone()));
                        }
                    }
                });
            }
        });
        if let Some(hint) = hint {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| ui.label(RichText::new(hint).color(theme::SUBTLE)));
        }
        picked
    }
}

fn paint_sticker_placeholder(painter: &egui::Painter, rect: Rect) {
    painter.rect_filled(rect.shrink(10.0), 14.0, theme::ROW_HOVER);
    theme::paint_icon(painter, Rect::from_center_size(rect.center(), Vec2::splat(26.0)), Icon::Sticker, theme::CHIP_BORDER);
}

fn paint_create_tile(painter: &egui::Painter, rect: Rect) {
    let tile = rect.shrink(10.0);
    painter.rect_filled(tile, 14.0, theme::SEARCH_BG);
    theme::paint_icon(painter, Rect::from_center_size(tile.center() - vec2(0.0, 9.0), Vec2::splat(28.0)), Icon::Plus, theme::ACCENT);
    painter.text(tile.center() + vec2(0.0, 18.0), Align2::CENTER_CENTER, "Create", FontId::proportional(13.0), theme::TEXT);
}

/// Bounded cache of decoded sticker pictures; decoding happens on one worker thread.
struct StickerTextures {
    map: HashMap<String, StickerSlot>,
    tick: u64,
    jobs: Sender<StickerJob>,
    done: Receiver<(String, Option<egui::ColorImage>)>,
}

struct StickerJob {
    ctx: egui::Context,
    key: String,
    path: String,
}

enum StickerState {
    Loading,
    Failed,
    Ready(TextureHandle),
}

struct StickerSlot {
    state: StickerState,
    used: u64,
}

impl StickerTextures {
    fn new() -> Self {
        let (jobs, job_rx) = mpsc::channel::<StickerJob>();
        let (done_tx, done) = mpsc::channel();
        std::thread::Builder::new()
            .name("sticker-decode".to_owned())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let image = image::open(&job.path)
                        .map_err(|e| log::debug!("decoding sticker {}: {e}", job.path))
                        .ok()
                        .map(|img| {
                            let rgba = img.thumbnail(STICKER_THUMB_PX, STICKER_THUMB_PX).into_rgba8();
                            egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw())
                        });
                    if done_tx.send((job.key, image)).is_err() {
                        break;
                    }
                    job.ctx.request_repaint();
                }
            })
            .expect("spawning the sticker decoder thread");
        Self { map: HashMap::new(), tick: 0, jobs, done }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        self.tick += 1;
        while let Ok((key, image)) = self.done.try_recv() {
            if let Some(slot) = self.map.get_mut(&key) {
                slot.state = match image {
                    Some(img) => StickerState::Ready(ctx.load_texture(format!("sticker-{key}"), img, TextureOptions::LINEAR)),
                    None => StickerState::Failed,
                };
            }
        }
    }

    fn get(&mut self, ctx: &egui::Context, key: &str, path: &str) -> Option<&TextureHandle> {
        if !self.map.contains_key(key) {
            if self.map.len() >= STICKER_TEXTURE_CAP {
                let mut by_age: Vec<(u64, String)> = self.map.iter().map(|(k, s)| (s.used, k.clone())).collect();
                by_age.sort_unstable();
                for (_, k) in by_age.into_iter().take(STICKER_TEXTURE_CAP / 4) {
                    self.map.remove(&k);
                }
            }
            self.map.insert(key.to_owned(), StickerSlot { state: StickerState::Loading, used: self.tick });
            let job = StickerJob { ctx: ctx.clone(), key: key.to_owned(), path: path.to_owned() };
            if self.jobs.send(job).is_err() {
                self.map.insert(key.to_owned(), StickerSlot { state: StickerState::Failed, used: self.tick });
            }
        }
        let slot = self.map.get_mut(key)?;
        slot.used = self.tick;
        match &slot.state {
            StickerState::Ready(tex) => Some(tex),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GIFs

struct Gifs {
    /// Index into `GIF_CATEGORIES` of the active category.
    cat: usize,
    search: String,
    /// The search text changed at this instant (debounce).
    edited: Option<Instant>,
    /// Request id of the query whose results are wanted; older answers are dropped.
    req: u64,
    next_req: u64,
    started: bool,
    loading: bool,
    items: Vec<GifItem>,
    /// `bytes://` URI per item.
    uris: Vec<String>,
    next_offset: Option<u32>,
    /// Masonry placement of `items`, relative to the grid origin, with what it was built for.
    layout: Vec<Rect>,
    layout_for: (usize, u32),
    layout_height: f32,
    fetcher: Fetcher,
}

impl Gifs {
    fn new() -> Self {
        Self {
            cat: 0,
            search: String::new(),
            edited: None,
            req: 0,
            next_req: 0,
            started: false,
            loading: false,
            items: Vec::new(),
            uris: Vec::new(),
            next_offset: None,
            layout: Vec::new(),
            layout_for: (0, 0),
            layout_height: 0.0,
            fetcher: Fetcher::new(),
        }
    }

    /// Forget everything shown (the key changed or the panel closed).
    fn reset(&mut self) {
        self.started = false;
        self.loading = false;
        self.items.clear();
        self.uris.clear();
        self.layout.clear();
        self.layout_for = (0, 0);
        self.next_offset = None;
        self.req = 0;
    }

    /// Panel closed: release the decoded animations and drop the results.
    fn release(&mut self, ctx: &egui::Context) {
        self.fetcher.release(ctx);
        self.reset();
        self.edited = None;
    }

    fn query(&self) -> GifQuery {
        let text = self.search.trim();
        if !text.is_empty() {
            return GifQuery::Search(text.to_owned());
        }
        match GIF_CATEGORIES[self.cat].2 {
            Some(term) => GifQuery::Search(term.to_owned()),
            None => GifQuery::Trending,
        }
    }

    fn start(&mut self, env: &PickerEnv, offset: u32) {
        if offset == 0 {
            self.next_req += 1;
            self.items.clear();
            self.uris.clear();
            self.layout.clear();
            self.layout_for = (0, 0);
            self.next_offset = None;
        }
        self.req = self.next_req;
        self.started = true;
        self.loading = true;
        #[cfg(debug_assertions)]
        if std::env::var_os("WA_LITE_FAKE_GIFS").is_some() {
            let items = fake_gifs(offset);
            self.results(self.req, offset, items, Some(offset + 24));
            return;
        }
        let cmd = Command::GifSearch { req: self.req, query: self.query(), offset };
        if env.cmd_tx.send(cmd).is_err() {
            log::warn!("backend command channel closed");
        }
    }

    fn results(&mut self, req: u64, offset: u32, items: Vec<GifItem>, next_offset: Option<u32>) {
        if req != self.req {
            return;
        }
        self.loading = false;
        if offset == 0 {
            self.items.clear();
            self.uris.clear();
        }
        self.uris.extend(items.iter().map(|g| {
            let ext = if g.preview_url.split('?').next().is_some_and(|u| u.ends_with(".gif")) { "gif" } else { "webp" };
            format!("bytes://giphy-{}.{ext}", g.id)
        }));
        self.items.extend(items);
        self.next_offset = next_offset;
        self.layout_for = (0, 0);
    }

    fn relayout(&mut self, width: f32) {
        let key = (self.items.len(), width as u32);
        if self.layout_for == key {
            return;
        }
        let col_w = (width - GIF_GAP * (GIF_COLUMNS - 1) as f32) / GIF_COLUMNS as f32;
        let mut heights = [0.0f32; GIF_COLUMNS];
        self.layout.clear();
        for item in &self.items {
            let ratio = if item.preview_w == 0 || item.preview_h == 0 { 1.0 } else { (item.preview_h as f32 / item.preview_w as f32).clamp(0.5, 2.0) };
            let c = (0..GIF_COLUMNS).min_by(|&a, &b| heights[a].total_cmp(&heights[b])).unwrap_or(0);
            let h = (col_w * ratio).round();
            self.layout.push(Rect::from_min_size(pos2((col_w + GIF_GAP) * c as f32, heights[c]), vec2(col_w, h)));
            heights[c] += h + GIF_GAP;
        }
        self.layout_height = heights.iter().copied().fold(0.0, f32::max);
        self.layout_for = key;
    }

    fn ui(&mut self, ui: &mut Ui, env: &mut PickerEnv) -> Option<Picked> {
        let ctx = ui.ctx().clone();
        self.fetcher.poll(&ctx);
        if !self.started {
            self.start(env, 0);
        }

        let search_on = !self.search.trim().is_empty();
        let clicked = category_row(
            ui,
            GIF_CATEGORIES.len(),
            (!search_on).then_some(self.cat),
            &|i| GIF_CATEGORIES[i].0,
            &|p, i, rect, on| match GIF_CATEGORIES[i].1 {
                None => theme::paint_icon(p, Rect::from_center_size(rect.center(), Vec2::splat(22.0)), Icon::Chart, if on { theme::TEXT } else { theme::SUBTLE }),
                Some(glyph) => paint_glyph(p, rect, glyph, on),
            },
        );
        if let Some(i) = clicked {
            self.cat = i;
            self.search.clear();
            self.edited = None;
            self.start(env, 0);
        }
        if theme::search_pill(ui, &mut self.search, "Search GIFs via GIPHY").changed() {
            self.edited = Some(Instant::now());
        }
        if let Some(t) = self.edited {
            let left = GIF_DEBOUNCE.saturating_sub(t.elapsed());
            if left.is_zero() {
                self.edited = None;
                self.start(env, 0);
            } else {
                ctx.request_repaint_after(left);
            }
        }

        let attribution_h = 18.0;
        let height = (ui.available_height() - attribution_h - 2.0 * ui.spacing().item_spacing.y).max(60.0);
        let mut picked = None;
        if self.items.is_empty() {
            ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
                ui.centered_and_justified(|ui| {
                    if self.loading {
                        ui.spinner();
                    } else {
                        ui.label(RichText::new("No GIFs found").color(theme::SUBTLE));
                    }
                });
            });
        } else {
            let width = ui.available_width() - 12.0;
            self.relayout(width);
            let mut want_more = false;
            ScrollArea::vertical().id_salt("gif_grid").max_height(height).auto_shrink([false, false]).show(ui, |ui| {
                let (origin, _) = ui.allocate_exact_size(vec2(width, self.layout_height), Sense::hover());
                for (i, item) in self.items.iter().enumerate() {
                    let rect = self.layout[i].translate(origin.min.to_vec2());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    let uri = &self.uris[i];
                    let resp = ui.interact(rect, ui.scope_id().with(("gif", i)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                    if self.fetcher.is_ready(uri) {
                        self.fetcher.touch(uri);
                        ui.put(rect, egui::Image::new(uri.as_str()).fit_to_exact_size(rect.size()).corner_radius(8));
                    } else {
                        ui.painter().rect_filled(rect, 8.0, theme::SEARCH_BG);
                        if !item.preview_url.is_empty() {
                            self.fetcher.request(&ctx, uri, &item.preview_url);
                        }
                    }
                    if resp.hovered() {
                        ui.painter().rect_stroke(rect, 8.0, Stroke::new(2.0, theme::ACCENT), egui::StrokeKind::Inside);
                    }
                    if resp.clicked() {
                        picked = Some(Picked::Gif(item.clone()));
                    }
                }
                // Near the end of the content: load the next page.
                let near_end = Rect::from_min_max(pos2(origin.left(), origin.bottom() - 360.0), origin.right_bottom());
                want_more = ui.is_rect_visible(near_end);
            });
            if want_more && !self.loading && let Some(next) = self.next_offset {
                self.start(env, next);
            }
            self.fetcher.trim(&ctx);
        }
        ui.allocate_ui(vec2(ui.available_width(), attribution_h), |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new("Powered by GIPHY").size(11.0).color(theme::SUBTLE));
            });
        });
        picked
    }
}

/// Debug-only stand-in for GIPHY results (`WA_LITE_FAKE_GIFS`): checks the layout offline.
#[cfg(debug_assertions)]
fn fake_gifs(offset: u32) -> Vec<GifItem> {
    (0..24)
        .map(|i| {
            let n = offset + i;
            let (w, h) = [(200, 150), (200, 260), (200, 112), (200, 200), (200, 300)][(n as usize * 7) % 5];
            let url = std::env::var("WA_LITE_FAKE_GIFS").ok().filter(|u| u.starts_with("http")).unwrap_or_default();
            GifItem {
                id: format!("fake{n}"),
                title: String::new(),
                preview_url: url,
                preview_w: w,
                preview_h: h,
                still_url: String::new(),
                mp4_url: String::new(),
                width: w,
                height: h,
            }
        })
        .collect()
}

/// Downloads GIF preview bytes on a few worker threads and hands them to egui's byte
/// loader, which decodes the animation. Everything is released with `release`.
pub(super) struct Fetcher {
    jobs: Sender<FetchJob>,
    done: Receiver<FetchDone>,
    requested: HashSet<String>,
    /// URI → frame counter of its last draw.
    ready: HashMap<String, u64>,
    frame: u64,
    /// Bumped on release so answers to older requests are dropped.
    epoch: u64,
}

struct FetchJob {
    ctx: egui::Context,
    epoch: u64,
    uri: String,
    url: String,
}

struct FetchDone {
    epoch: u64,
    uri: String,
    bytes: Option<Vec<u8>>,
}

fn download(agent: &ureq::Agent, url: &str) -> Option<Vec<u8>> {
    let mut resp = agent.get(url).call().map_err(|e| log::debug!("GIF preview {url}: {e}")).ok()?;
    resp.body_mut().with_config().limit(GIF_MAX_BYTES).read_to_vec().map_err(|e| log::debug!("GIF preview {url}: {e}")).ok()
}

impl Fetcher {
    pub(super) fn new() -> Self {
        let (jobs, job_rx) = mpsc::channel::<FetchJob>();
        let (done_tx, done) = mpsc::channel::<FetchDone>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        for n in 0..GIF_FETCH_THREADS {
            let (job_rx, done_tx) = (job_rx.clone(), done_tx.clone());
            std::thread::Builder::new()
                .name(format!("gif-fetch-{n}"))
                .spawn(move || {
                    // ureq is built without a crypto provider of its own; installing ring is a
                    // no-op error when the process already has one.
                    #[allow(deprecated)]
                    let _ = rustls::crypto::ring::default_provider().install_default();
                    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build().into();
                    loop {
                        let job = match job_rx.lock() {
                            Ok(rx) => rx.recv(),
                            Err(_) => break,
                        };
                        let Ok(job) = job else { break };
                        let bytes = download(&agent, &job.url);
                        if done_tx.send(FetchDone { epoch: job.epoch, uri: job.uri, bytes }).is_err() {
                            break;
                        }
                        job.ctx.request_repaint();
                    }
                })
                .expect("spawning a GIF fetch thread");
        }
        Self { jobs, done, requested: HashSet::new(), ready: HashMap::new(), frame: 0, epoch: 0 }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        self.frame += 1;
        while let Ok(done) = self.done.try_recv() {
            if done.epoch != self.epoch {
                continue;
            }
            if let Some(bytes) = done.bytes {
                ctx.include_bytes(done.uri.clone(), bytes);
                self.ready.insert(done.uri, self.frame);
            }
        }
    }

    pub(super) fn is_ready(&self, uri: &str) -> bool {
        self.ready.contains_key(uri)
    }

    fn touch(&mut self, uri: &str) {
        if let Some(f) = self.ready.get_mut(uri) {
            *f = self.frame;
        }
    }

    pub(super) fn request(&mut self, ctx: &egui::Context, uri: &str, url: &str) {
        if self.requested.contains(uri) {
            return;
        }
        self.requested.insert(uri.to_owned());
        let job = FetchJob { ctx: ctx.clone(), epoch: self.epoch, uri: uri.to_owned(), url: url.to_owned() };
        if self.jobs.send(job).is_err() {
            log::warn!("GIF fetch threads are gone");
        }
    }

    /// While scrolling, release the animations that are far off screen.
    fn trim(&mut self, ctx: &egui::Context) {
        if self.ready.len() <= GIF_LIVE_CAP {
            return;
        }
        let frame = self.frame;
        let stale: Vec<String> = self.ready.iter().filter(|(_, f)| **f + 2 < frame).map(|(u, _)| u.clone()).collect();
        for uri in stale {
            ctx.forget_image(&uri);
            self.ready.remove(&uri);
            self.requested.remove(&uri);
        }
    }

    /// Forget every downloaded preview and decoded frame.
    pub(super) fn release(&mut self, ctx: &egui::Context) {
        for uri in self.ready.keys() {
            ctx.forget_image(uri);
        }
        self.ready.clear();
        self.requested.clear();
        self.epoch += 1;
    }
}

// ---------------------------------------------------------------------------------------------
// GIPHY key dialog (Settings)

pub(super) struct KeyDialog {
    current: Option<String>,
    input: String,
}

pub(super) enum KeyDialogResult {
    Open,
    /// The key was saved or removed.
    Changed,
    Closed,
}

/// `••••••••1a2b`: never shows more than the last four characters.
fn masked(key: &str) -> String {
    let tail: String = key.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{}{tail}", "•".repeat(key.chars().count().saturating_sub(4).min(16)))
}

impl KeyDialog {
    pub(super) fn new() -> Self {
        Self { current: giphy_key(), input: String::new() }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) -> KeyDialogResult {
        let mut result = KeyDialogResult::Open;
        let modal = egui::Modal::new(Id::NULL.with("giphy_key_dialog")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.label(RichText::new("GIPHY API key").font(theme::semibold(18.0)).color(theme::TEXT));
            ui.add_space(6.0);
            ui.label(RichText::new("GIFs in the media picker are searched with your own GIPHY key.").color(theme::SUBTLE));
            ui.add_space(8.0);
            match &self.current {
                Some(key) => ui.label(RichText::new(format!("Current key: {}", masked(key))).color(theme::TEXT)),
                None => ui.label(RichText::new("No key set").color(theme::SUBTLE)),
            };
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.input)
                    .password(true)
                    .hint_text("Paste a new key")
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 8)),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let can_save = !self.input.trim().is_empty();
                if ui.add_enabled(can_save, egui::Button::new(RichText::new("Save").color(theme::PANEL_BG)).fill(theme::ACCENT)).clicked() {
                    match crate::platform::set_giphy_key(Some(&self.input)) {
                        Ok(()) => result = KeyDialogResult::Changed,
                        Err(e) => log::warn!("saving the GIPHY key failed: {e:#}"),
                    }
                }
                if ui.add_enabled(self.current.is_some(), egui::Button::new("Remove key")).clicked() {
                    match crate::platform::set_giphy_key(None) {
                        Ok(()) => result = KeyDialogResult::Changed,
                        Err(e) => log::warn!("removing the GIPHY key failed: {e:#}"),
                    }
                }
                if ui.button("Cancel").clicked() {
                    result = KeyDialogResult::Closed;
                }
            });
        });
        if modal.should_close() && matches!(result, KeyDialogResult::Open) {
            result = KeyDialogResult::Closed;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sticker(emojis: &[&str]) -> StickerItem {
        StickerItem { key: "k".into(), path: None, favorite: false, animated: false, last_used: 1, emojis: emojis.iter().map(|e| (*e).to_owned()).collect() }
    }

    #[test]
    fn search_matches_emoji_names_and_categories() {
        let heart = sticker(&["😍"]);
        assert!(sticker_matches(&heart, "😍"), "typed emoji");
        assert!(sticker_matches(&heart, "love"), "category label");
        assert!(sticker_matches(&heart, "heart"), "emoji name");
        assert!(!sticker_matches(&heart, "angry"));
        assert!(!sticker_matches(&sticker(&[]), "love"));
    }

    #[test]
    fn key_is_masked_to_its_last_four_characters() {
        assert_eq!(masked("abcdefgh1234"), "••••••••1234");
        assert_eq!(masked("abc"), "abc");
        assert!(!masked("0123456789abcdefghijklmnopqrstuv").contains("0123"));
    }

    #[test]
    fn gif_layout_fills_the_shortest_column() {
        let item = |w, h| GifItem {
            id: "i".into(),
            title: String::new(),
            preview_url: String::new(),
            preview_w: w,
            preview_h: h,
            still_url: String::new(),
            mp4_url: String::new(),
            width: w,
            height: h,
        };
        let mut g = Gifs::new();
        g.items = vec![item(100, 200), item(100, 100), item(100, 100), item(100, 100)];
        g.relayout(318.0);
        // col width 102: tall item in column 0, the next two fill columns 1 and 2, the fourth
        // goes to the shortest column (1).
        assert_eq!(g.layout[0].min.x, 0.0);
        assert_eq!(g.layout[1].min.x, 108.0);
        assert_eq!(g.layout[2].min.x, 216.0);
        assert_eq!(g.layout[3].min.x, 108.0);
        assert_eq!(g.layout[3].min.y, g.layout[1].max.y + GIF_GAP);
    }
}
