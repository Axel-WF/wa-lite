//! Emoji support: layout/painting helpers and the emoji picker. Owner: UiChrome agent.
//!
//! egui 0.38 rasterizes the COLR glyphs of Segoe UI Emoji (installed by `theme::apply`) in
//! colour, so ordinary emoji need no special handling and keep egui's exact text metrics.
//! Windows has no flag glyphs though (a flag shows as two letter boxes), so flag pairs are made
//! transparent in the layout and a Twemoji image is painted over their glyph rect instead.
//!
//! CONTRACT: signatures below are used by conversation/composer (UiChat agent).

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use eframe::egui::{
    self, Color32, FontId, Galley, Painter, Pos2, Rect, Response, RichText, ScrollArea, Sense, TextureHandle, TextureOptions,
    Ui, pos2, vec2,
    text::{ByteIndex, LayoutJob, LayoutSection, TextWrapping},
};

use super::theme;

/// Cached Twemoji textures; the least recently used quarter is dropped beyond this.
const TEXTURE_CAP: usize = 160;
const RECENT_CAP: usize = 32;
const CELL: f32 = 40.0;
/// Height taken by the search pill, the tab row and their spacing.
const CHROME_H: f32 = 86.0;

pub struct Emoji {
    twemoji: Twemoji,
    recents: Vec<String>,
    tab: usize,
    query: String,
    /// Search hits for `hits_for`.
    hits: Vec<&'static emojis::Emoji>,
    hits_for: String,
}

/// Bounded LRU of decoded Twemoji textures.
#[derive(Default)]
struct Twemoji {
    textures: HashMap<Box<str>, Texture>,
    tick: u64,
}

struct Texture {
    handle: Option<TextureHandle>,
    used: u64,
}

fn is_regional_indicator(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

/// Byte ranges of flag emoji (two regional indicators) in `text`.
fn flag_spans(text: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if is_regional_indicator(c)
            && let Some(&(j, d)) = chars.peek()
            && is_regional_indicator(d)
        {
            chars.next();
            spans.push(i..j + d.len_utf8());
        }
    }
    spans
}

/// Make the glyphs of the flag `spans` invisible, splitting the job's sections around them.
fn hide_spans(job: &mut LayoutJob, spans: &[Range<usize>]) {
    let mut out = Vec::with_capacity(job.sections.len() + spans.len() * 2);
    for sec in job.sections.drain(..) {
        let (start, end) = (sec.byte_range.start.0, sec.byte_range.end.0);
        let mut pieces: Vec<(usize, usize, bool)> = Vec::new();
        let mut cur = start;
        for sp in spans {
            let (a, b) = (sp.start.max(start), sp.end.min(end));
            if a >= b {
                continue;
            }
            if cur < a {
                pieces.push((cur, a, false));
            }
            pieces.push((a, b, true));
            cur = b;
        }
        if cur < end || pieces.is_empty() {
            pieces.push((cur, end, false));
        }
        for (i, (a, b, hidden)) in pieces.into_iter().enumerate() {
            let mut format = sec.format.clone();
            if hidden {
                format.color = Color32::TRANSPARENT;
                format.background = Color32::TRANSPARENT;
                format.underline = egui::Stroke::NONE;
                format.strikethrough = egui::Stroke::NONE;
            }
            out.push(LayoutSection {
                leading_space: if i == 0 { sec.leading_space } else { 0.0 },
                wrap_indent: sec.wrap_indent,
                byte_range: ByteIndex(a)..ByteIndex(b),
                format,
            });
        }
    }
    job.sections = out;
}

/// Newest emoji version Segoe UI Emoji is expected to have glyphs for (newer ones would be
/// empty boxes); only default skin tones are offered.
fn offered(e: &emojis::Emoji) -> bool {
    e.emoji_version() <= emojis::EmojiVersion::new(15, 1) && e.skin_tone().is_none_or(|t| t == emojis::SkinTone::Default)
}

/// Picker categories: (tab glyph, emojis with the default skin tone only).
static GROUPS: LazyLock<Vec<(&'static str, Vec<&'static emojis::Emoji>)>> = LazyLock::new(|| {
    use emojis::Group;
    let glyph = |g: Group| match g {
        Group::SmileysAndEmotion => "😀",
        Group::PeopleAndBody => "👋",
        Group::AnimalsAndNature => "🐻",
        Group::FoodAndDrink => "🍔",
        Group::TravelAndPlaces => "🚗",
        Group::Activities => "⚽",
        Group::Objects => "💡",
        Group::Symbols => "❤",
        Group::Flags => "🏁",
    };
    Group::iter()
        .map(|g| {
            let list = g.emojis().filter(|e| offered(e)).collect();
            (glyph(g), list)
        })
        .collect()
});

impl Twemoji {
    /// Twemoji texture for an emoji sequence, decoded on first use (cached, bounded).
    fn get(&mut self, ctx: &egui::Context, emoji: &str) -> Option<egui::TextureId> {
        self.tick += 1;
        if let Some(t) = self.textures.get_mut(emoji) {
            t.used = self.tick;
            return t.handle.as_ref().map(TextureHandle::id);
        }
        if self.textures.len() >= TEXTURE_CAP {
            let mut by_age: Vec<(u64, Box<str>)> = self.textures.iter().map(|(k, t)| (t.used, k.clone())).collect();
            by_age.sort_unstable();
            for (_, k) in by_age.into_iter().take(TEXTURE_CAP / 4) {
                self.textures.remove(&k);
            }
        }
        let handle = decode_twemoji(emoji).map(|img| ctx.load_texture(format!("twemoji-{emoji}"), img, TextureOptions::LINEAR));
        let id = handle.as_ref().map(TextureHandle::id);
        self.textures.insert(emoji.into(), Texture { handle, used: self.tick });
        id
    }
}

impl Emoji {
    pub fn new() -> Self {
        Self {
            twemoji: Twemoji::default(),
            recents: Vec::new(),
            tab: 1,
            query: String::new(),
            hits: Vec::new(),
            hits_for: String::new(),
        }
    }

    /// Lay out without painting (for measuring before allocating space). Same galley that
    /// `paint_galley` accepts. Geometry equals the plain job's.
    pub fn layout(&mut self, ctx: &egui::Context, mut job: LayoutJob) -> Arc<Galley> {
        if job.text.chars().any(is_regional_indicator) {
            let spans = flag_spans(&job.text);
            if !spans.is_empty() {
                hide_spans(&mut job, &spans);
            }
        }
        ctx.fonts_mut(|f| f.layout_job(job))
    }

    /// Paint a galley produced by `layout`.
    pub fn paint_galley(&mut self, ctx: &egui::Context, painter: &Painter, pos: Pos2, galley: &Arc<Galley>) {
        painter.galley(pos, galley.clone(), theme::TEXT);
        if !galley.job.text.chars().any(is_regional_indicator) {
            return;
        }
        // egui reports the first character of a cluster as `chr` for every glyph of it, so the
        // pair is read from the text; rows hold one glyph per char (newlines omitted).
        let chars: Vec<char> = galley.job.text.chars().collect();
        let mut base = 0;
        for placed in &galley.rows {
            let glyphs = &placed.row.glyphs;
            let mut i = 0;
            while i + 1 < glyphs.len() {
                let pair = (chars.get(base + i), chars.get(base + i + 1));
                let (Some(&c0), Some(&c1)) = pair else { break };
                if !(is_regional_indicator(c0) && is_regional_indicator(c1)) {
                    i += 1;
                    continue;
                }
                let (a, b) = (&glyphs[i], &glyphs[i + 1]);
                i += 2;
                let mut key = [0u8; 8];
                let mut len = c0.encode_utf8(&mut key).len();
                len += c1.encode_utf8(&mut key[len..]).len();
                let Ok(key) = std::str::from_utf8(&key[..len]) else { continue };
                let origin = pos + placed.pos.to_vec2();
                let (x0, x1) = (origin.x + a.pos.x, origin.x + b.pos.x + b.advance_width);
                let mid_y = origin.y + a.pos.y - a.font_ascent + a.font_height / 2.0;
                let size = (a.font_height * 1.05).min((x1 - x0).max(1.0) * 1.2);
                let rect = Rect::from_center_size(pos2((x0 + x1) / 2.0, mid_y), vec2(size, size));
                if let Some(tex) = self.twemoji.get(ctx, key) {
                    painter.image(tex, rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
            }
            base += glyphs.len() + usize::from(placed.ends_with_newline);
        }
    }

    /// Label widget with colour emoji. `max_width` wraps; `max_rows` = 1 elides with "…".
    pub fn label(&mut self, ui: &mut Ui, text: &str, font: FontId, color: Color32, max_width: f32, max_rows: usize) -> Response {
        let mut job = LayoutJob::simple(text.to_owned(), font, color, max_width);
        if max_rows == 1 {
            job.wrap = TextWrapping::truncate_at_width(max_width);
        } else {
            job.wrap.max_rows = max_rows.max(1);
            job.wrap.overflow_character = Some('…');
        }
        let galley = self.layout(ui.ctx(), job);
        let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::hover());
        if ui.is_rect_visible(rect) {
            self.paint_galley(ui.ctx(), ui.painter(), rect.min, &galley);
        }
        resp
    }

    /// Emoji picker body (search box, category tabs, grid, recents) filling `size`. Returns
    /// the clicked emoji.
    pub fn picker(&mut self, ui: &mut Ui, size: egui::Vec2) -> Option<String> {
        let mut picked: Option<String> = None;
        let (picker_w, grid_h) = (size.x, (size.y - CHROME_H).max(CELL));
        ui.set_width(picker_w);
        ui.spacing_mut().item_spacing = vec2(0.0, 6.0);

        theme::search_pill(ui, &mut self.query, "Search emoji");
        let searching = !self.query.trim().is_empty();
        if searching && self.hits_for != self.query {
            self.hits_for.clone_from(&self.query);
            let q = self.query.trim().to_lowercase();
            self.hits = emojis::iter()
                .filter(|e| offered(e))
                .filter(|e| e.name().contains(&q) || e.shortcodes().any(|s| s.contains(&q)))
                .take(400)
                .collect();
        }

        // Category tabs: 0 = recents, 1..=n = groups.
        if !searching {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let n = GROUPS.len() + 1;
                let w = picker_w / n as f32;
                for i in 0..n {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
                    let active = self.tab == i;
                    let p = ui.painter_at(rect);
                    if resp.hovered() && !active {
                        p.rect_filled(rect.shrink2(vec2(2.0, 2.0)), 6.0, theme::ROW_HOVER);
                    }
                    if i == 0 {
                        // A clock for recents.
                        let c = rect.center();
                        let col = if active { theme::TEXT } else { theme::SUBTLE };
                        p.circle_stroke(c, 8.0, egui::Stroke::new(1.6, col));
                        p.line_segment([c, c + vec2(0.0, -5.0)], egui::Stroke::new(1.6, col));
                        p.line_segment([c, c + vec2(3.5, 2.0)], egui::Stroke::new(1.6, col));
                    } else {
                        let mut tab_painter = p.clone();
                        if !active {
                            tab_painter.set_opacity(0.55);
                        }
                        tab_painter.text(rect.center(), egui::Align2::CENTER_CENTER, GROUPS[i - 1].0, FontId::proportional(17.0), theme::TEXT);
                    }
                    if active {
                        p.rect_filled(Rect::from_min_size(pos2(rect.left() + 6.0, rect.bottom() - 3.0), vec2(w - 12.0, 3.0)), 1.5, theme::ACCENT);
                    }
                    if resp.clicked() {
                        self.tab = i;
                    }
                }
            });
        }

        // Grid.
        let recents: Vec<&str> = self.recents.iter().map(String::as_str).collect();
        let tab = self.tab;
        let list: Vec<&str> = if searching {
            self.hits.iter().map(|e| e.as_str()).collect()
        } else if tab == 0 {
            recents
        } else {
            GROUPS[tab - 1].1.iter().map(|e| e.as_str()).collect()
        };
        // The last group is flags, which Segoe UI Emoji cannot draw.
        let flags_tab = !searching && tab == GROUPS.len();
        if list.is_empty() {
            let msg = if searching { "No emoji found" } else { "No recent emoji" };
            ui.allocate_ui(vec2(picker_w, grid_h), |ui| {
                ui.centered_and_justified(|ui| ui.label(RichText::new(msg).color(theme::SUBTLE)));
            });
            return None;
        }
        let cols = ((picker_w - 8.0) / CELL).floor().max(1.0) as usize;
        let rows = list.len().div_ceil(cols);
        let ctx = ui.ctx().clone();
        ScrollArea::vertical()
            .id_salt(("emoji_grid", tab, searching))
            .max_height(grid_h)
            .auto_shrink([false, false])
            .show_rows(ui, CELL, rows, |ui, range| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                for row in range {
                    ui.horizontal(|ui| {
                        for &e in list[row * cols..(row * cols + cols).min(list.len())].iter() {
                            let (rect, resp) = ui.allocate_exact_size(vec2(CELL, CELL), Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(rect.shrink(2.0), 8.0, theme::SEARCH_BG);
                            }
                            if flags_tab || e.chars().next().is_some_and(is_regional_indicator) {
                                if let Some(tex) = self.twemoji.get(&ctx, e) {
                                    let img = Rect::from_center_size(rect.center(), vec2(24.0, 24.0));
                                    ui.painter().image(tex, img, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                                }
                            } else {
                                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, e, FontId::proportional(24.0), theme::TEXT);
                            }
                            if resp.clicked() {
                                picked = Some(e.to_owned());
                            }
                        }
                    });
                }
            });
        if let Some(e) = &picked {
            self.recents.retain(|r| r != e);
            self.recents.insert(0, e.clone());
            self.recents.truncate(RECENT_CAP);
        }
        picked
    }
}

/// Decode the embedded Twemoji PNG for an emoji sequence (also tries the sequence without
/// variation selectors, which Twemoji's file names omit for some emoji).
fn decode_twemoji(emoji: &str) -> Option<egui::ColorImage> {
    use twemoji_assets::png::PngTwemojiAsset;
    let asset = PngTwemojiAsset::from_emoji(emoji).or_else(|| {
        let stripped: String = emoji.chars().filter(|&c| c != '\u{FE0F}').collect();
        PngTwemojiAsset::from_emoji(&stripped)
    })?;
    let bytes: &[u8] = asset;
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_flag_is_picked_out() {
        let text = "hi 👋🏽 ok 🇹🇳";
        let spans = flag_spans(text);
        assert_eq!(spans.len(), 1);
        assert_eq!(&text[spans[0].clone()], "🇹🇳");
        // Adjacent flags are paired from the left; a dangling indicator stays alone.
        let text = "🇨🇱🇹🇳🇫";
        let found: Vec<&str> = flag_spans(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(found, ["🇨🇱", "🇹🇳"]);
    }

    #[test]
    fn hiding_splits_sections_and_keeps_text() {
        let text = "a🇹🇳b";
        let mut job = LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(14.0), Color32::WHITE);
        hide_spans(&mut job, &flag_spans(text));
        assert_eq!(job.text, text);
        let colors: Vec<(String, Color32)> = job.sections.iter().map(|s| (text[s.byte_range.start.0..s.byte_range.end.0].to_owned(), s.format.color)).collect();
        assert_eq!(
            colors,
            [("a".to_owned(), Color32::WHITE), ("🇹🇳".to_owned(), Color32::TRANSPARENT), ("b".to_owned(), Color32::WHITE)]
        );
    }

    #[test]
    fn flags_have_twemoji_art() {
        assert!(decode_twemoji("🇹🇳").is_some());
        assert!(decode_twemoji("🏴‍☠️").is_some());
    }
}
