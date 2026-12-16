//! One message row: part layout (sender, forwarded, quote, link preview, media, text, time and
//! ticks), the bubble shape with its tail, painting, and per-row interactions.
//!
//! Everything is measured up front (`build`) so the bubble hugs its content, then painted at
//! explicit rects (`paint_part`).

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use eframe::egui::text::LayoutJob;
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Galley, Rect, Sense, Shape, Stroke, StrokeKind, TextureHandle, Ui, Vec2, pos2,
    vec2,
};
use whatsapp_rust::prelude::{ProtoMessage, wa};

use super::conversation::{Look, Thumbs};
use super::emoji::Emoji;
use super::gif_player::GifPlayers;
use super::avatar::Avatars;
use super::markdown::{self, Link, Styled};
use super::theme::{self, Icon};
use crate::store::query::MsgRow;
use crate::store::{MsgKind, STATUS_FAILED};

const PAD_X: f32 = 9.0;
const PAD_Y: f32 = 6.0;
/// Padding around media that fills the bubble edge to edge.
const BLEED: f32 = 3.0;
const RADIUS: f32 = 7.5;
const TAIL_W: f32 = 8.0;
/// Space between the pane edge and a bubble (the tail sits inside it).
const GUTTER: f32 = 18.0;
const AVATAR_D: f32 = 28.0;
const GAP_RUN: f32 = 2.0;
const GAP_SENDER: f32 = 9.0;
const REACTION_OVERHANG: f32 = 14.0;

const BODY: f32 = 14.5;
const META_SIZE: f32 = 11.0;
const META_H: f32 = 14.0;
const META_GAP: f32 = 8.0;
const TICK_H: f32 = 15.0;

const IMAGE_MAX: f32 = 330.0;
const STICKER_MAX: f32 = 160.0;
const CARD_W: f32 = 250.0;

const QUOTE_IN: Color32 = theme::QUOTE_IN;
const QUOTE_OUT: Color32 = theme::QUOTE_OUT;
const META_COLOR: Color32 = theme::BUBBLE_META;
const SELF_QUOTE: Color32 = Color32::from_rgb(0x06, 0xCF, 0x9C);

fn sender_color(key: &str) -> Color32 {
    let mut h: u32 = 0x811C_9DC5;
    for b in key.bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    theme::SENDER_PALETTE[h as usize % theme::SENDER_PALETTE.len()]
}

// ---------------------------------------------------------------------------------------------
// Per-message decoded data (cached by message id until the chat reloads)

pub(super) struct Preview {
    title: Option<String>,
    description: Option<String>,
    url: String,
    thumb: Option<Vec<u8>>,
}

#[derive(Default)]
pub(super) struct MsgMeta {
    file_name: Option<String>,
    size: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    seconds: Option<u32>,
    /// Video sent as a looping GIF (`gif_playback`).
    gif: bool,
    thumb: Option<Vec<u8>>,
    preview: Option<Preview>,
    /// Formatted text, laid out without wrapping (wrap width is applied per frame).
    styled: Option<Styled>,
}

fn decode_media(raw: Option<&[u8]>, meta: &mut MsgMeta) {
    let Some(Ok(msg)) = raw.map(wa::Message::decode_from_slice) else { return };
    if let Some(i) = msg.image_message.as_option() {
        meta.size = i.file_length;
        meta.width = i.width;
        meta.height = i.height;
        meta.thumb = i.jpeg_thumbnail.clone();
    } else if let Some(v) = msg.video_message.as_option() {
        meta.size = v.file_length;
        meta.width = v.width;
        meta.height = v.height;
        meta.seconds = v.seconds;
        meta.gif = v.gif_playback.unwrap_or(false);
        meta.thumb = v.jpeg_thumbnail.clone();
    } else if let Some(d) = msg.document_message.as_option() {
        meta.size = d.file_length;
        meta.file_name = d.file_name.clone();
    } else if let Some(a) = msg.audio_message.as_option() {
        meta.size = a.file_length;
        meta.seconds = a.seconds;
    } else if let Some(s) = msg.sticker_message.as_option() {
        meta.size = s.file_length;
        meta.width = s.width;
        meta.height = s.height;
    } else if let Some(e) = msg.extended_text_message.as_option()
        && (e.title.as_deref().is_some_and(|t| !t.is_empty()) || e.description.as_deref().is_some_and(|d| !d.is_empty()))
        && let Some(url) = e.matched_text.clone().filter(|u| !u.is_empty())
    {
        meta.preview = Some(Preview {
            title: e.title.clone().filter(|t| !t.is_empty()),
            description: e.description.clone().filter(|d| !d.is_empty()),
            url,
            thumb: e.jpeg_thumbnail.clone().filter(|t| !t.is_empty()),
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Row environment and actions

pub(super) enum Act {
    Reply(String),
    Edit(String),
    React(String, String),
    Copy(String),
    Revoke(String),
    Download { id: String, then_open: bool },
    Open(String),
    SaveAs(String),
    Play(String),
    /// Pause/resume the loaded track.
    TogglePause,
    /// Seek the message's audio to this many seconds (starts it first if it isn't loaded).
    Seek(String, f32),
    View(String),
    Retry(String),
    ScrollTo(String),
    Link(String),
    ScrollBottom,
    JumpLatest,
}

pub(super) struct Env<'a> {
    pub ctx: egui::Context,
    pub thumbs: &'a mut Thumbs,
    pub emoji: &'a mut Emoji,
    pub avatars: &'a mut Avatars,
    /// Inline playback of GIF videos.
    pub players: &'a mut GifPlayers,
    /// Unix time the app started: GIFs newer than this autoplay once.
    pub session_start: i64,
    /// Messages whose media download was already requested this chat session.
    pub requested: &'a mut HashSet<String>,
    /// Downloads raised while painting; the caller sends them.
    pub downloads: Vec<String>,
    pub is_group: bool,
    /// Horizontal inset on each side of the centred message column.
    pub inset: f32,
    pub max_w: f32,
    pub now_ts: i64,
    pub playing: Option<&'a str>,
    /// Playback position of `playing`, in seconds.
    pub play_elapsed: f32,
    /// `playing` is paused.
    pub paused: bool,
    pub pending_play: Option<&'a str>,
    pub act: Option<Act>,
}

const EDIT_WINDOW_SECS: i64 = 15 * 60;
const REVOKE_WINDOW_SECS: i64 = 60 * 3600;
const REACTIONS: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "🙏"];

pub(super) fn is_media(kind: MsgKind) -> bool {
    matches!(kind, MsgKind::Image | MsgKind::Video | MsgKind::Audio | MsgKind::Voice | MsgKind::Document | MsgKind::Sticker)
}

pub(super) fn human_size(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn fit_media(w: f32, h: f32, max: f32) -> Vec2 {
    let s = (max / w.max(h).max(1.0)).min(2.5);
    vec2((w * s).max(48.0), (h * s).max(48.0))
}

fn duration(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

// ---------------------------------------------------------------------------------------------
// Parts

struct TextP {
    galley: Arc<Galley>,
    links: Vec<Link>,
    quotes: Vec<Range<usize>>,
}

struct MediaP {
    kind: MsgKind,
    size: Vec2,
    /// Downloaded image, or the blurred embedded thumbnail.
    tex: Option<TextureHandle>,
    /// `tex` is the real picture (not the blurred placeholder).
    full: bool,
    failed: bool,
    seconds: Option<u32>,
    gif: bool,
}

struct PreviewP {
    title: Option<Arc<Galley>>,
    desc: Option<Arc<Galley>>,
    domain: Arc<Galley>,
    thumb: Option<(TextureHandle, f32)>,
    url: String,
}

enum Kind {
    Sender { name: Arc<Galley>, phone: Option<Arc<Galley>> },
    Forwarded(Arc<Galley>),
    Quote { name: Option<Arc<Galley>>, body: Arc<Galley>, bar: Color32 },
    Preview(PreviewP),
    Media(MediaP),
    Doc { name: Arc<Galley>, sub: Arc<Galley> },
    Audio { seconds: Option<u32>, voice: bool },
    Text(TextP),
    /// Time and ticks on a line of their own (no text part to share a line with).
    MetaLine,
}

struct Part {
    kind: Kind,
    w: f32,
    h: f32,
    /// Space above this part.
    gap: f32,
    /// Fills the bubble edge to edge (3 px padding) instead of the text padding.
    bleed: bool,
    y: f32,
}

#[derive(PartialEq)]
enum MetaMode {
    /// On the last text line.
    Inline,
    /// On the line below the last part.
    Line,
    /// Over the bottom-right corner of the media.
    Overlay,
}

struct MetaP {
    galley: Arc<Galley>,
    w: f32,
    mode: MetaMode,
}

struct Built {
    parts: Vec<Part>,
    bw: f32,
    bh: f32,
    no_bubble: bool,
    meta: MetaP,
}

fn galley(env: &mut Env, text: &str, font: FontId, color: Color32, max_w: f32, max_rows: usize) -> Arc<Galley> {
    let mut job = LayoutJob::simple(text.to_owned(), font, color, max_w.max(8.0));
    job.wrap.max_rows = max_rows;
    job.wrap.break_anywhere = max_rows == 1;
    env.emoji.layout(&env.ctx, job)
}

fn md_style() -> markdown::Style {
    markdown::Style {
        font: FontId::proportional(BODY),
        bold: theme::semibold(BODY),
        mono: theme::mono(BODY - 1.0),
        color: theme::TEXT,
        link: theme::TICK_READ,
        mono_bg: Color32::from_black_alpha(70),
    }
}

fn domain_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest).trim_start_matches("www.").to_owned()
}

fn media_part(env: &mut Env, m: &MsgRow, meta: &MsgMeta) -> Part {
    let kind = m.kind;
    let max = if kind == MsgKind::Sticker { STICKER_MAX } else { IMAGE_MAX.min(env.max_w - 2.0 * BLEED) };
    let mut tex = None;
    let mut full = false;
    let mut failed = false;
    if kind != MsgKind::Video
        && let Some(path) = m.media_path.as_deref()
    {
        match env.thumbs.file(&env.ctx, path) {
            Look::Ready(t) => {
                tex = Some(t.clone());
                full = true;
            }
            Look::Loading => {}
            Look::Failed => failed = true,
        }
    }
    if tex.is_none()
        && let Some(jpeg) = meta.thumb.as_deref()
        && let Look::Ready(t) = env.thumbs.inline(&env.ctx, &m.id, jpeg)
    {
        tex = Some(t.clone());
    }
    let declared = match (meta.width, meta.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(vec2(w as f32, h as f32)),
        _ => None,
    };
    let natural = declared.or_else(|| tex.as_ref().map(|t| t.resolution_vec2())).unwrap_or(if kind == MsgKind::Sticker {
        vec2(STICKER_MAX, STICKER_MAX)
    } else {
        vec2(240.0, 180.0)
    });
    let size = fit_media(natural.x, natural.y, max);
    Part {
        kind: Kind::Media(MediaP { kind, size, tex, full, failed, seconds: meta.seconds.filter(|_| !meta.gif), gif: meta.gif }),
        w: size.x,
        h: size.y,
        gap: 0.0,
        bleed: kind != MsgKind::Sticker,
        y: 0.0,
    }
}

fn build(ui: &Ui, m: &MsgRow, first: bool, env: &mut Env, meta: &mut MsgMeta) -> Built {
    let own = m.from_me;
    let content_max = env.max_w - 2.0 * PAD_X;
    let mut parts: Vec<Part> = Vec::new();
    let push = |parts: &mut Vec<Part>, kind: Kind, w: f32, h: f32, gap: f32, bleed: bool| {
        parts.push(Part { kind, w, h, gap, bleed, y: 0.0 });
    };

    // Time and ticks.
    let mut meta_text = String::new();
    if m.edited {
        meta_text.push_str("Edited ");
    }
    meta_text.push_str(&theme::clock(m.ts));
    let meta_galley = ui.painter().layout_no_wrap(meta_text, FontId::proportional(META_SIZE), META_COLOR);
    let ticks_w = theme::ticks_width(m.status, TICK_H);
    let meta_w = meta_galley.size().x + if own { 4.0 + ticks_w } else { 0.0 };

    if m.revoked {
        let g = galley(env, "🚫 This message was deleted", egui::FontId::proportional(BODY), theme::SUBTLE, content_max, usize::MAX);
        let (w, h) = (g.size().x, g.size().y);
        push(&mut parts, Kind::Text(TextP { galley: g, links: Vec::new(), quotes: Vec::new() }), w, h, 0.0, false);
        return finish(parts, meta_galley, meta_w, content_max, false);
    }

    if env.is_group && !own && first {
        let (label, phone) = match &m.sender_phone {
            Some(p) if m.sender_name.starts_with('+') => (p.clone(), None),
            Some(p) => (format!("~ {}", m.sender_name), Some(p.clone())),
            None => (m.sender_name.clone(), None),
        };
        let phone_g = phone.map(|p| galley(env, &p, FontId::proportional(12.0), theme::SUBTLE, content_max, 1));
        let name_max = content_max - phone_g.as_ref().map_or(0.0, |g| g.size().x + 12.0);
        let name_g = galley(env, &label, theme::semibold(13.5), sender_color(&m.sender), name_max, 1);
        let w = name_g.size().x + phone_g.as_ref().map_or(0.0, |g| g.size().x + 12.0);
        let h = name_g.size().y;
        push(&mut parts, Kind::Sender { name: name_g, phone: phone_g }, w, h, 0.0, false);
    }

    if m.forwarded {
        let g = {
            let mut job = LayoutJob::simple("Forwarded".to_owned(), FontId::proportional(13.0), theme::SUBTLE, 200.0);
            job.sections[0].format.italics = true;
            env.emoji.layout(&env.ctx, job)
        };
        let (w, h) = (g.size().x + 18.0, g.size().y.max(14.0));
        push(&mut parts, Kind::Forwarded(g), w, h, 2.0, false);
    }

    if m.quoted_id.is_some() {
        let who = m.quoted_sender_name.clone();
        let bar = match who.as_deref() {
            Some("You") => SELF_QUOTE,
            Some(name) => sender_color(name),
            None => theme::ACCENT,
        };
        let inner_max = content_max - 12.0 - 10.0;
        let name = who.map(|n| galley(env, &n, theme::semibold(13.0), bar, inner_max, 1));
        let body_text = m.quoted_preview.clone().unwrap_or_else(|| "Message".to_owned());
        let body = galley(env, &body_text, FontId::proportional(13.0), theme::SUBTLE, inner_max, 3);
        let w = (name.as_ref().map_or(0.0, |g| g.size().x).max(body.size().x) + 22.0).min(content_max);
        let h = 10.0 + name.as_ref().map_or(0.0, |g| g.size().y) + body.size().y;
        push(&mut parts, Kind::Quote { name, body, bar }, w, h, 2.0, false);
    }

    let kind = m.kind;
    let mut media_w = None;
    if matches!(kind, MsgKind::Image | MsgKind::Sticker | MsgKind::Video) {
        let p = media_part(env, m, meta);
        media_w = Some(p.w);
        let gap = if parts.is_empty() { 0.0 } else { 4.0 };
        push(&mut parts, p.kind, p.w, p.h, gap, p.bleed);
    }

    if let Some(pv) = &meta.preview {
        let w = CARD_W.max(130.0).min(content_max);
        let thumb = pv.thumb.as_deref().and_then(|j| match env.thumbs.inline(&env.ctx, &format!("lp:{}", m.id), j) {
            Look::Ready(t) => {
                let s = t.resolution_vec2();
                Some((t.clone(), (w * s.y / s.x.max(1.0)).clamp(40.0, 160.0)))
            }
            _ => None,
        });
        let title = pv.title.as_deref().map(|t| galley(env, t, theme::semibold(13.5), theme::TEXT, w - 20.0, 2));
        let desc = pv.description.as_deref().map(|d| galley(env, d, FontId::proportional(13.0), theme::SUBTLE, w - 20.0, 2));
        let domain = galley(env, &domain_of(&pv.url), FontId::proportional(12.0), theme::SUBTLE, w - 20.0, 1);
        let h = thumb.as_ref().map_or(0.0, |t| t.1)
            + 8.0
            + title.as_ref().map_or(0.0, |g| g.size().y + 2.0)
            + desc.as_ref().map_or(0.0, |g| g.size().y + 2.0)
            + domain.size().y
            + 8.0;
        let url = pv.url.clone();
        push(&mut parts, Kind::Preview(PreviewP { title, desc, domain, thumb, url }), w, h, 2.0, false);
    }

    match kind {
        MsgKind::Document => {
            let name = meta
                .file_name
                .as_deref()
                .or_else(|| m.media_path.as_deref().and_then(|p| Path::new(p).file_name()).and_then(|n| n.to_str()))
                .or(m.text.as_deref())
                .unwrap_or("Document")
                .to_owned();
            let ext = Path::new(&name).extension().and_then(|e| e.to_str()).map(str::to_uppercase);
            let sub = [meta.size.map(human_size), ext].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            let g_name = galley(env, &name, FontId::proportional(14.0), theme::TEXT, CARD_W - 60.0, 1);
            let g_sub = galley(env, if sub.is_empty() { "Document" } else { &sub }, FontId::proportional(12.0), theme::SUBTLE, CARD_W - 60.0, 1);
            let w = (g_name.size().x.max(g_sub.size().x) + 66.0).clamp(CARD_W - 30.0, content_max.max(CARD_W - 30.0));
            push(&mut parts, Kind::Doc { name: g_name, sub: g_sub }, w, 56.0, 2.0, false);
        }
        MsgKind::Audio | MsgKind::Voice => {
            push(&mut parts, Kind::Audio { seconds: meta.seconds, voice: kind == MsgKind::Voice }, CARD_W.min(content_max), 40.0, 0.0, false);
        }
        MsgKind::Unsupported => {
            let g = galley(env, "Unsupported message. Open WhatsApp on your phone.", FontId::proportional(BODY), theme::SUBTLE, content_max, usize::MAX);
            let (w, h) = (g.size().x, g.size().y);
            push(&mut parts, Kind::Text(TextP { galley: g, links: Vec::new(), quotes: Vec::new() }), w, h, 2.0, false);
        }
        _ => {}
    }

    // Caption / text, wrapped to the media width when there is a picture.
    let is_file_name = kind == MsgKind::Document
        && meta.file_name.as_deref().is_none_or(|n| Some(n) == m.text.as_deref());
    if let Some(text) = m.text.as_deref().filter(|t| !t.is_empty() && !is_file_name && kind != MsgKind::Unsupported) {
        if meta.styled.is_none() {
            let blocks = markdown::parse(text);
            let painter = ui.painter();
            meta.styled = Some(markdown::layout(&blocks, &md_style(), &mut |font, s| {
                painter.layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE).size().x
            }));
        }
        let styled = meta.styled.as_ref().expect("set above");
        let wrap = match media_w {
            Some(w) => (w + 2.0 * BLEED - 2.0 * PAD_X).max(160.0).min(content_max),
            None => content_max,
        };
        let mut job = styled.job.clone();
        job.wrap.max_width = wrap;
        let g = env.emoji.layout(&env.ctx, job);
        let gap = if parts.is_empty() { 0.0 } else { 3.0 };
        let (w, h) = (g.size().x, g.size().y);
        push(&mut parts, Kind::Text(TextP { galley: g, links: styled.links.clone(), quotes: styled.quotes.clone() }), w, h, gap, false);
        // `wrap` bounds where the meta may sit inline.
        return finish(parts, meta_galley, meta_w, wrap, false);
    }

    let overlay = matches!(parts.last().map(|p| &p.kind), Some(Kind::Media(_)));
    finish(parts, meta_galley, meta_w, content_max, overlay)
}

/// Decide where time/ticks go and size the bubble.
fn finish(mut parts: Vec<Part>, galley: Arc<Galley>, meta_w: f32, wrap: f32, overlay: bool) -> Built {
    let mut mode = MetaMode::Line;
    if overlay {
        mode = MetaMode::Overlay;
    } else if let Some(Part { kind: Kind::Text(t), w, h, .. }) = parts.last_mut() {
        let last_right = t.galley.rows.last().map_or(0.0, |r| r.pos.x + r.row.size.x);
        let need = last_right + META_GAP + meta_w;
        if need <= wrap {
            mode = MetaMode::Inline;
            *w = w.max(need);
        } else {
            *h += META_H;
            *w = w.max(meta_w);
        }
    } else {
        parts.push(Part { kind: Kind::MetaLine, w: meta_w, h: META_H, gap: 0.0, bleed: false, y: 0.0 });
    }

    let sticker_only = parts.len() == 1 && matches!(&parts[0].kind, Kind::Media(m) if m.kind == MsgKind::Sticker);
    let (top, bottom) = if sticker_only {
        (0.0, 0.0)
    } else {
        (
            if parts.first().is_some_and(|p| p.bleed) { BLEED } else { PAD_Y },
            if parts.last().is_some_and(|p| p.bleed) { BLEED } else { PAD_Y - 1.0 },
        )
    };
    let mut y = top;
    for (i, p) in parts.iter_mut().enumerate() {
        if i > 0 {
            y += p.gap;
        }
        p.y = y;
        y += p.h;
    }
    let need = parts.iter().map(|p| if sticker_only { p.w } else if p.bleed { p.w + 2.0 * BLEED } else { p.w + 2.0 * PAD_X }).fold(0.0, f32::max);
    Built { bh: y + bottom, bw: need, parts, no_bubble: sticker_only, meta: MetaP { galley, w: meta_w, mode } }
}

// ---------------------------------------------------------------------------------------------
// Painting

fn paint_bubble(ui: &Ui, rect: Rect, own: bool, tail: bool) {
    let fill = if own { theme::BUBBLE_OUT } else { theme::BUBBLE_IN };
    let r = RADIUS as u8;
    let mut radius = CornerRadius::same(r);
    if tail {
        if own {
            radius.ne = 0;
        } else {
            radius.nw = 0;
        }
    }
    let p = ui.painter();
    p.rect_filled(rect, radius, fill);
    if tail {
        let (top, h) = (rect.top(), 12.0);
        let pts = if own {
            vec![pos2(rect.right() - 1.0, top), pos2(rect.right() + TAIL_W, top), pos2(rect.right() - 1.0, top + h)]
        } else {
            vec![pos2(rect.left() + 1.0, top), pos2(rect.left() - TAIL_W, top), pos2(rect.left() + 1.0, top + h)]
        };
        p.add(Shape::convex_polygon(pts, fill, Stroke::NONE));
    }
}

fn attach_menu(resp: &egui::Response, m: &MsgRow, env: &mut Env) {
    if !m.revoked {
        resp.context_menu(|ui| context_menu(ui, m, env));
    }
}

fn click_response(ui: &mut Ui, rect: Rect, key: &str, m: &MsgRow, env: &mut Env, hand: bool) -> egui::Response {
    let resp = ui.interact(rect, ui.scope_id().with(key), Sense::click());
    attach_menu(&resp, m, env);
    if hand {
        resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    resp
}

fn click_area(ui: &mut Ui, rect: Rect, key: &str, m: &MsgRow, env: &mut Env, hand: bool) -> bool {
    click_response(ui, rect, key, m, env, hand).clicked()
}

fn paint_text(ui: &mut Ui, env: &mut Env, m: &MsgRow, t: &TextP, rect: Rect) {
    env.emoji.paint_galley(&env.ctx, ui.painter(), rect.min, &t.galley);

    // Quote bars next to `> ` paragraphs.
    for q in &t.quotes {
        let (mut top, mut bottom, mut at) = (f32::MAX, f32::MIN, 0usize);
        for row in &t.galley.rows {
            let n = row.row.glyphs.len() + usize::from(row.ends_with_newline);
            if at < q.end && at + n > q.start {
                top = top.min(row.pos.y);
                bottom = bottom.max(row.pos.y + row.row.size.y);
            }
            at += n;
        }
        if top < bottom {
            let bar = Rect::from_min_max(pos2(rect.left(), rect.top() + top), pos2(rect.left() + 3.0, rect.top() + bottom));
            ui.painter().rect_filled(bar, CornerRadius::same(2), theme::SUBTLE);
        }
    }

    if t.links.is_empty() {
        return;
    }
    let resp = ui.interact(rect, ui.scope_id().with(("text", rect.min.y as i32)), Sense::click());
    attach_menu(&resp, m, env);
    if let Some(pos) = resp.hover_pos() {
        let c: usize = t.galley.cursor_from_pos(pos - rect.min).index.into();
        if let Some(link) = t.links.iter().find(|l| l.chars.contains(&c)) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                env.act = Some(Act::Link(link.url.clone()));
            }
        }
    }
}

fn paint_media(ui: &mut Ui, env: &mut Env, m: &MsgRow, p: &MediaP, rect: Rect) {
    let painter = ui.painter().clone();
    let radius = if p.kind == MsgKind::Sticker { 0.0 } else { RADIUS - BLEED + 0.5 };
    let gif = p.kind == MsgKind::Video && p.gif;
    // The response comes first: a GIF plays while the pointer is over it.
    let resp = click_response(ui, rect, "media", m, env, !gif);

    // GIF videos play inline from their downloaded file; the still stands in until then.
    let mut drawn = false;
    if gif && let Some(path) = &m.media_path && ui.is_rect_visible(rect) {
        let autoplay = m.ts >= env.session_start;
        drawn = env.players.paint(&env.ctx, &painter, rect, radius, &m.id, path, resp.hovered(), autoplay);
    }
    if !drawn {
        match &p.tex {
            Some(tex) => egui::Image::new((tex.id(), p.size)).corner_radius(radius).paint_at(ui, rect),
            None => {
                painter.rect_filled(rect, radius, theme::QUOTE_IN);
                let icon = if p.kind == MsgKind::Video { Icon::Video } else { Icon::Camera };
                if p.failed {
                    theme::paint_icon(&painter, Rect::from_center_size(rect.center(), Vec2::splat(30.0)), icon, theme::SUBTLE);
                }
            }
        }
    }
    let downloadable = m.media_path.is_none() && (matches!(p.kind, MsgKind::Image | MsgKind::Sticker) || gif);
    if downloadable {
        if p.tex.is_none() {
            let icon = match p.kind {
                MsgKind::Sticker => Icon::Sticker,
                MsgKind::Video => Icon::Video,
                _ => Icon::Camera,
            };
            theme::paint_icon(&painter, Rect::from_center_size(rect.center() - vec2(0.0, 16.0), Vec2::splat(28.0)), icon, theme::SUBTLE);
            let spin = Rect::from_center_size(rect.center() + vec2(0.0, 14.0), Vec2::splat(20.0));
            ui.put(spin, egui::Spinner::new().size(20.0).color(theme::SUBTLE));
        } else {
            let spin = Rect::from_center_size(rect.center(), Vec2::splat(26.0));
            painter.circle_filled(rect.center(), 18.0, Color32::from_black_alpha(110));
            ui.put(spin, egui::Spinner::new().size(22.0).color(Color32::WHITE));
        }
        if ui.is_rect_visible(rect) && env.requested.insert(m.id.clone()) {
            env.downloads.push(m.id.clone());
        }
    }
    if p.kind == MsgKind::Video {
        if !gif {
            painter.circle_filled(rect.center(), 24.0, Color32::from_black_alpha(130));
            theme::paint_icon(&painter, Rect::from_center_size(rect.center(), Vec2::splat(26.0)), Icon::Play, Color32::WHITE);
        }
        if p.gif {
            let g = painter.layout_no_wrap("GIF".to_owned(), theme::semibold(11.5), Color32::WHITE);
            let pill = Rect::from_min_size(rect.left_top() + vec2(6.0, 6.0), vec2(g.size().x + 12.0, 18.0));
            painter.rect_filled(pill, 9.0, Color32::from_black_alpha(140));
            painter.galley(pill.min + vec2(6.0, (18.0 - g.size().y) / 2.0), g, Color32::WHITE);
        }
        if let Some(s) = p.seconds {
            let g = painter.layout_no_wrap(duration(s), FontId::proportional(12.0), Color32::WHITE);
            let pill = Rect::from_min_size(rect.left_bottom() + vec2(6.0, -6.0 - 18.0), vec2(g.size().x + 10.0, 18.0));
            painter.rect_filled(pill, 9.0, Color32::from_black_alpha(120));
            painter.galley(pill.min + vec2(5.0, (18.0 - g.size().y) / 2.0), g, Color32::WHITE);
        }
    }

    if resp.clicked() {
        env.act = match (&m.media_path, p.kind) {
            // Hovering already plays a GIF; "Open" / "Save as…" stay in the context menu.
            (Some(_), MsgKind::Video) if p.gif => None,
            (Some(path), MsgKind::Image | MsgKind::Sticker) if p.full => Some(Act::View(path.clone())),
            (Some(_), _) => Some(Act::Open(m.id.clone())),
            (None, MsgKind::Video) if !p.gif => Some(Act::Download { id: m.id.clone(), then_open: true }),
            (None, _) => Some(Act::Download { id: m.id.clone(), then_open: false }),
        };
    }
}

fn paint_part(ui: &mut Ui, env: &mut Env, m: &MsgRow, part: &Part, rect: Rect) {
    let own = m.from_me;
    match &part.kind {
        Kind::Sender { name, phone } => {
            env.emoji.paint_galley(&env.ctx, ui.painter(), rect.min, name);
            if let Some(p) = phone {
                let pos = pos2(rect.right() - p.size().x, rect.top() + (name.size().y - p.size().y).max(0.0) / 2.0 + 1.0);
                env.emoji.paint_galley(&env.ctx, ui.painter(), pos, p);
            }
        }
        Kind::Forwarded(g) => {
            let icon = Rect::from_min_size(pos2(rect.left(), rect.top() + (rect.height() - 14.0) / 2.0), Vec2::splat(14.0));
            theme::paint_icon(ui.painter(), icon, Icon::Forwarded, theme::SUBTLE);
            env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(rect.left() + 18.0, rect.top()), g);
        }
        Kind::Quote { name, body, bar } => {
            let bg = if own { QUOTE_OUT } else { QUOTE_IN };
            ui.painter().rect_filled(rect, 6.0, bg);
            let strip = Rect::from_min_size(rect.min, vec2(4.0, rect.height()));
            ui.painter().rect_filled(strip, CornerRadius { nw: 6, sw: 6, ne: 0, se: 0 }, *bar);
            let mut y = rect.top() + 5.0;
            if let Some(n) = name {
                env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(rect.left() + 12.0, y), n);
                y += n.size().y;
            }
            env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(rect.left() + 12.0, y), body);
            if click_area(ui, rect, "quote", m, env, true)
                && let Some(q) = &m.quoted_id
            {
                env.act = Some(Act::ScrollTo(q.clone()));
            }
        }
        Kind::Preview(p) => {
            let bg = if own { QUOTE_OUT } else { QUOTE_IN };
            ui.painter().rect_filled(rect, 6.0, bg);
            let mut y = rect.top();
            if let Some((tex, h)) = &p.thumb {
                let img = Rect::from_min_size(rect.min, vec2(rect.width(), *h));
                egui::Image::new((tex.id(), img.size())).corner_radius(CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 }).paint_at(ui, img);
                y += h;
            }
            y += 8.0;
            for g in [&p.title, &p.desc].into_iter().flatten() {
                env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(rect.left() + 10.0, y), g);
                y += g.size().y + 2.0;
            }
            env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(rect.left() + 10.0, y), &p.domain);
            if click_area(ui, rect, "preview", m, env, true) {
                env.act = Some(Act::Link(p.url.clone()));
            }
        }
        Kind::Media(p) => paint_media(ui, env, m, p, rect),
        Kind::Doc { name, sub } => {
            let bg = if own { QUOTE_OUT } else { QUOTE_IN };
            ui.painter().rect_filled(rect, 6.0, bg);
            let icon = Rect::from_center_size(pos2(rect.left() + 28.0, rect.center().y), Vec2::splat(26.0));
            theme::paint_icon(ui.painter(), icon, Icon::Document, theme::SUBTLE);
            let x = rect.left() + 52.0;
            let top = rect.center().y - (name.size().y + sub.size().y) / 2.0;
            env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(x, top), name);
            env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(x, top + name.size().y), sub);
            if m.media_path.is_none() {
                let btn = Rect::from_center_size(pos2(rect.right() - 22.0, rect.center().y), Vec2::splat(30.0));
                ui.painter().circle_stroke(btn.center(), 15.0, Stroke::new(1.5, theme::SUBTLE));
                theme::paint_icon(ui.painter(), btn.shrink(7.0), Icon::Download, theme::SUBTLE);
            }
            if click_area(ui, rect, "doc", m, env, true) {
                env.act = Some(if m.media_path.is_some() {
                    Act::Open(m.id.clone())
                } else {
                    Act::Download { id: m.id.clone(), then_open: true }
                });
            }
        }
        Kind::Audio { seconds, voice } => paint_audio(ui, env, m, rect, *seconds, *voice),
        Kind::Text(t) => paint_text(ui, env, m, t, rect),
        Kind::MetaLine => {}
    }
}

fn paint_audio(ui: &mut Ui, env: &mut Env, m: &MsgRow, rect: Rect, seconds: Option<u32>, voice: bool) {
    let mine = env.playing == Some(m.id.as_str());
    let pending = env.pending_play == Some(m.id.as_str());
    let btn = Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(32.0));
    if pending {
        ui.put(btn.shrink(4.0), egui::Spinner::new().color(theme::SUBTLE));
    } else {
        let icon = if mine && !env.paused { Icon::Pause } else { Icon::Play };
        theme::paint_icon(ui.painter(), btn, icon, theme::SUBTLE);
    }
    let track = Rect::from_min_max(pos2(btn.right() + 8.0, rect.center().y - 1.0), pos2(rect.right() - if voice { 30.0 } else { 4.0 }, rect.center().y + 1.0));
    let frac = match (mine, seconds) {
        (true, Some(s)) if s > 0 => (env.play_elapsed / s as f32).clamp(0.0, 1.0),
        _ => 0.0,
    };
    ui.painter().rect_filled(track, 1.0, Color32::from_white_alpha(60));
    let done = Rect::from_min_max(track.min, pos2(track.left() + track.width() * frac, track.bottom()));
    ui.painter().rect_filled(done, 1.0, theme::SUBTLE);
    ui.painter().circle_filled(pos2(track.left() + track.width() * frac, track.center().y), 5.0, if mine { theme::TICK_READ } else { theme::SUBTLE });
    if let Some(s) = seconds {
        let shown = if mine { env.play_elapsed as u32 } else { s };
        let g = ui.painter().layout_no_wrap(duration(shown.min(s.max(shown))), FontId::proportional(11.0), theme::SUBTLE);
        ui.painter().galley(pos2(track.left(), rect.bottom() - g.size().y), g, theme::SUBTLE);
    }
    if voice {
        theme::paint_icon(ui.painter(), Rect::from_center_size(pos2(rect.right() - 12.0, rect.center().y), Vec2::splat(22.0)), Icon::Microphone, theme::ACCENT);
    }
    if click_area(ui, btn.expand(6.0), "play", m, env, true) {
        env.act = Some(if mine { Act::TogglePause } else { Act::Play(m.id.clone()) });
    }
    // Click or drag on the track to seek, as in WhatsApp.
    let seek = ui.interact(track.expand2(vec2(0.0, 8.0)), ui.scope_id().with("seek"), Sense::click_and_drag());
    attach_menu(&seek, m, env);
    if (seek.clicked() || seek.dragged())
        && let (Some(p), Some(s)) = (seek.interact_pointer_pos(), seconds)
    {
        let frac = ((p.x - track.left()) / track.width()).clamp(0.0, 1.0);
        env.act = Some(Act::Seek(m.id.clone(), frac * s as f32));
    }
}

fn paint_meta(ui: &mut Ui, env: &mut Env, m: &MsgRow, b: &Built, bubble: Rect, media_rect: Option<Rect>) {
    let overlay = b.meta.mode == MetaMode::Overlay;
    let right = match (overlay, media_rect) {
        (true, Some(r)) => r.right() - 8.0,
        _ => bubble.right() - if b.no_bubble { 4.0 } else { PAD_X },
    };
    let cy = match (overlay, media_rect) {
        (true, Some(r)) => r.bottom() - 6.0 - META_H / 2.0,
        _ => bubble.bottom() - PAD_Y + 1.0 - META_H / 2.0,
    };
    if overlay {
        let pill = Rect::from_min_max(pos2(right - b.meta.w - 6.0, cy - META_H / 2.0 - 2.0), pos2(right + 6.0, cy + META_H / 2.0 + 2.0));
        ui.painter().rect_filled(pill, 9.0, Color32::from_black_alpha(110));
    }
    let color = if overlay { Color32::from_white_alpha(230) } else { META_COLOR };
    let ticks_w = if m.from_me { 4.0 + theme::ticks_width(m.status, TICK_H) } else { 0.0 };
    let g = &b.meta.galley;
    ui.painter().galley(pos2(right - ticks_w - g.size().x, cy - g.size().y / 2.0), g.clone(), color);
    if m.from_me {
        theme::paint_ticks(ui.painter(), pos2(right, cy), m.status, TICK_H);
        if m.status == STATUS_FAILED {
            let tw = theme::ticks_width(m.status, TICK_H);
            let area = Rect::from_center_size(pos2(right - tw / 2.0, cy), vec2(tw + 6.0, META_H + 4.0));
            let resp = ui.interact(area, ui.scope_id().with("retry"), Sense::click());
            let resp = resp.on_hover_text("Failed to send. Click to retry.").on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                env.act = Some(Act::Retry(m.id.clone()));
            }
        }
    }
}

fn paint_reactions(ui: &mut Ui, env: &mut Env, m: &MsgRow, bubble: Rect) {
    let mut text = String::new();
    for (emoji, count) in &m.reactions {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(emoji);
        if *count > 1 {
            text.push_str(&count.to_string());
        }
    }
    let g = galley(env, &text, FontId::proportional(13.0), theme::TEXT, 240.0, 1);
    let size = vec2(g.size().x + 14.0, 22.0);
    let min = if m.from_me { pos2(bubble.right() - 10.0 - size.x, bubble.bottom() - 10.0) } else { pos2(bubble.left() + 10.0, bubble.bottom() - 10.0) };
    let rect = Rect::from_min_size(min, size);
    ui.painter().rect(rect, 11.0, theme::HEADER_BG, Stroke::new(2.0, theme::CHAT_BG), StrokeKind::Outside);
    env.emoji.paint_galley(&env.ctx, ui.painter(), pos2(rect.left() + 7.0, rect.center().y - g.size().y / 2.0), &g);
    if m.my_reaction.is_some() {
        let resp = ui.interact(rect, ui.scope_id().with("reactions"), Sense::click());
        let resp = resp.on_hover_text("Click to remove your reaction").on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            env.act = Some(Act::React(m.id.clone(), String::new()));
        }
    }
}

pub(super) fn day_separator(ui: &mut Ui, env: &mut Env, ts: i64, now: &chrono::DateTime<chrono::Local>) {
    let g = env.emoji.layout(&env.ctx, LayoutJob::simple_singleline(theme::day_label(ts, now), FontId::proportional(12.5), theme::SUBTLE));
    let size = g.size() + vec2(24.0, 10.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), size.y + 16.0), Sense::hover());
    let pill = Rect::from_center_size(rect.center(), size);
    ui.painter().rect_filled(pill, 8.0, theme::DAY_PILL);
    env.emoji.paint_galley(&env.ctx, ui.painter(), pill.min + vec2(12.0, 5.0), &g);
}

/// Lay out and paint one message; `first` starts a run (tail, gap, sender name, avatar).
pub(super) fn message_row(ui: &mut Ui, m: &MsgRow, first: bool, env: &mut Env, metas: &mut HashMap<String, MsgMeta>) {
    if !metas.contains_key(m.id.as_str()) {
        let mut meta = MsgMeta::default();
        decode_media(m.raw.as_deref(), &mut meta);
        metas.insert(m.id.clone(), meta);
    }
    let meta = metas.get_mut(m.id.as_str()).expect("inserted above");
    let b = build(ui, m, first, env, meta);

    let own = m.from_me;
    let top_gap = if first { GAP_SENDER } else { GAP_RUN };
    let overhang = if m.reactions.is_empty() || m.revoked { 0.0 } else { REACTION_OVERHANG };
    let full = ui.available_width();
    let (row, _) = ui.allocate_exact_size(vec2(full, top_gap + b.bh + overhang), Sense::hover());
    let group_col = if env.is_group && !own { AVATAR_D + 6.0 } else { 0.0 };
    let lane = row.shrink2(vec2(env.inset, 0.0));
    let x = if own { lane.right() - GUTTER - b.bw } else { lane.left() + GUTTER + group_col };
    let bubble = Rect::from_min_size(pos2(x, row.top() + top_gap), vec2(b.bw, b.bh));
    if !ui.is_rect_visible(row) {
        return;
    }

    if env.is_group && !own && first {
        let av = Rect::from_min_size(pos2(lane.left() + GUTTER - 4.0, bubble.top()), Vec2::splat(AVATAR_D));
        env.avatars.paint(&env.ctx, ui.painter(), av, &m.sender, false, m.sender_avatar.as_deref());
    }

    if !b.no_bubble {
        paint_bubble(ui, bubble, own, first);
    }
    // Bubble-wide hit area first so inner widgets take precedence.
    let area = ui.interact(bubble, ui.scope_id().with("bubble"), Sense::click());
    attach_menu(&area, m, env);

    let mut media_rect = None;
    for part in &b.parts {
        let (left, width) = if b.no_bubble {
            (bubble.left(), bubble.width())
        } else if part.bleed {
            (bubble.left() + BLEED, bubble.width() - 2.0 * BLEED)
        } else {
            (bubble.left() + PAD_X, bubble.width() - 2.0 * PAD_X)
        };
        let w = if matches!(part.kind, Kind::Quote { .. } | Kind::Preview(_) | Kind::Doc { .. } | Kind::Audio { .. }) {
            width
        } else {
            part.w.min(width)
        };
        let rect = Rect::from_min_size(pos2(left, bubble.top() + part.y), vec2(w, part.h));
        if matches!(part.kind, Kind::Media(_)) {
            media_rect = Some(rect);
        }
        paint_part(ui, env, m, part, rect);
    }
    paint_meta(ui, env, m, &b, bubble, media_rect);
    if overhang > 0.0 {
        paint_reactions(ui, env, m, bubble);
    }
}

pub(super) fn context_menu(ui: &mut Ui, m: &MsgRow, env: &mut Env) {
    ui.set_min_width(190.0);
    ui.horizontal(|ui| {
        for emoji in REACTIONS {
            if ui.button(emoji).clicked() {
                let next = if m.my_reaction.as_deref() == Some(emoji) { "" } else { emoji };
                env.act = Some(Act::React(m.id.clone(), next.to_owned()));
                ui.close();
            }
        }
    });
    ui.separator();
    if ui.button("Reply").clicked() {
        env.act = Some(Act::Reply(m.id.clone()));
        ui.close();
    }
    if let Some(text) = m.text.as_deref().filter(|t| !t.is_empty())
        && ui.button("Copy").clicked()
    {
        env.act = Some(Act::Copy(text.to_owned()));
        ui.close();
    }
    let age = env.now_ts - m.ts;
    if m.from_me
        && age <= EDIT_WINDOW_SECS
        && matches!(m.kind, MsgKind::Text | MsgKind::Image | MsgKind::Video)
        && ui.button("Edit").clicked()
    {
        env.act = Some(Act::Edit(m.id.clone()));
        ui.close();
    }
    if is_media(m.kind) {
        if m.media_path.is_some() {
            if ui.button("Open").clicked() {
                env.act = Some(Act::Open(m.id.clone()));
                ui.close();
            }
            if ui.button("Save as…").clicked() {
                env.act = Some(Act::SaveAs(m.id.clone()));
                ui.close();
            }
        } else if ui.button("Download").clicked() {
            env.act = Some(Act::Download { id: m.id.clone(), then_open: false });
            ui.close();
        }
    }
    if m.from_me && age <= REVOKE_WINDOW_SECS && m.status != STATUS_FAILED && ui.button("Delete for everyone").clicked() {
        env.act = Some(Act::Revoke(m.id.clone()));
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(gif: bool) -> Vec<u8> {
        let mut v = wa::message::VideoMessage::default();
        v.seconds = Some(7);
        v.gif_playback = gif.then_some(true);
        let mut msg = wa::Message::default();
        msg.video_message = v.into();
        msg.encode_to_vec()
    }

    #[test]
    fn gif_playback_videos_are_flagged() {
        let mut meta = MsgMeta::default();
        decode_media(Some(&video(true)), &mut meta);
        assert!(meta.gif);
        let mut plain = MsgMeta::default();
        decode_media(Some(&video(false)), &mut plain);
        assert!(!plain.gif);
        assert_eq!(plain.seconds, Some(7));
    }
}
