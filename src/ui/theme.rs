//! Dark theme, palette and small shared drawing/formatting helpers.

use std::borrow::Cow;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Local, TimeZone};
use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Painter, Pos2, Rect, Response, Sense, Shape, Stroke, TextStyle, Ui, Vec2, pos2, vec2,
};

/// App / chat list / header background (neutral dark, WhatsApp 2025).
pub const PANEL_BG: Color32 = Color32::from_rgb(0x16, 0x17, 0x17);
/// Conversation pane base colour (the wallpaper pattern is drawn over it).
pub const CHAT_BG: Color32 = Color32::from_rgb(0x16, 0x17, 0x17);
pub const HEADER_BG: Color32 = Color32::from_rgb(0x16, 0x17, 0x17);
/// Left navigation rail and title bar.
pub const RAIL_BG: Color32 = Color32::from_rgb(0x1D, 0x1F, 0x1F);
pub const BUBBLE_OUT: Color32 = Color32::from_rgb(0x14, 0x4D, 0x37);
pub const BUBBLE_IN: Color32 = Color32::from_rgb(0x24, 0x26, 0x26);
pub const TEXT: Color32 = Color32::from_rgb(0xFA, 0xFA, 0xFA);
pub const SUBTLE: Color32 = Color32::from_rgb(0xA5, 0xA5, 0xA5);
pub const ACCENT: Color32 = Color32::from_rgb(0x21, 0xC0, 0x63);
/// Unread badge and unread time colour (badge text is `PANEL_BG`).
pub const BADGE: Color32 = ACCENT;
pub const TICK_READ: Color32 = Color32::from_rgb(0x53, 0xBD, 0xEB);
pub const DANGER: Color32 = Color32::from_rgb(0xF1, 0x5C, 0x6D);
pub const DIVIDER: Color32 = Color32::from_rgb(0x2E, 0x2F, 0x2F);
pub const DAY_PILL: Color32 = Color32::from_rgb(0x1D, 0x1F, 0x1F);
/// Composer pill.
pub const PILL_BG: Color32 = Color32::from_rgb(0x24, 0x26, 0x26);
/// Search pill and other raised controls.
pub const SEARCH_BG: Color32 = Color32::from_rgb(0x2E, 0x2F, 0x2F);
pub const CHIP_BORDER: Color32 = Color32::from_rgb(0x3B, 0x3D, 0x3D);
pub const CHIP_ACTIVE_BG: Color32 = Color32::from_rgb(0x10, 0x35, 0x29);
pub const CHIP_ACTIVE_FG: Color32 = Color32::from_rgb(0xD9, 0xFD, 0xD3);
pub const BANNER_GREY: Color32 = Color32::from_rgb(0x3B, 0x3D, 0x3D);
pub const BANNER_RED: Color32 = Color32::from_rgb(0xB0, 0x3A, 0x3A);
pub const BANNER_AMBER: Color32 = Color32::from_rgb(0x8A, 0x6D, 0x1F);
pub const ROW_HOVER: Color32 = Color32::from_rgb(0x2E, 0x2F, 0x2F);
pub const ROW_SELECTED: Color32 = Color32::from_rgb(0x2E, 0x2F, 0x2F);
/// Sent/delivered tick grey.
pub const TICK_GREY: Color32 = Color32::from_rgb(0xA5, 0xA5, 0xA5);
/// Time and ticks on message bubbles: white at 60%.
pub const BUBBLE_META: Color32 = Color32::from_rgba_premultiplied(153, 153, 153, 153);
/// Quoted-message insets inside bubbles.
pub const QUOTE_IN: Color32 = Color32::from_rgb(0x1D, 0x1F, 0x1F);
pub const QUOTE_OUT: Color32 = Color32::from_rgb(0x0D, 0x3B, 0x2A);
/// Menus and popups.
pub const POPUP_BG: Color32 = Color32::from_rgb(0x24, 0x26, 0x26);

/// Per-sender name colours (WhatsApp-like).
pub const SENDER_PALETTE: [Color32; 12] = [
    Color32::from_rgb(0x25, 0xD3, 0x66),
    Color32::from_rgb(0x53, 0xBD, 0xEB),
    Color32::from_rgb(0xFC, 0x6C, 0x7F),
    Color32::from_rgb(0xFF, 0xD2, 0x79),
    Color32::from_rgb(0xA5, 0xB3, 0x37),
    Color32::from_rgb(0x06, 0xCF, 0x9C),
    Color32::from_rgb(0xE2, 0x6A, 0xB6),
    Color32::from_rgb(0xA5, 0x7F, 0xE6),
    Color32::from_rgb(0xFA, 0x65, 0x33),
    Color32::from_rgb(0x53, 0xA6, 0xFD),
    Color32::from_rgb(0x00, 0xD0, 0xE2),
    Color32::from_rgb(0xFF, 0x8A, 0x8C),
];

const FONT_DIR: &str = "C:/Windows/Fonts/";
const SEMIBOLD: &str = "semibold";

/// Segoe UI regular + semibold as the proportional families, egui's bundled fonts as
/// fallbacks, Segoe UI Emoji last (egui renders its COLR glyphs in colour). Missing system
/// fonts are skipped, so the app still starts with egui's defaults.
fn install_fonts(ctx: &egui::Context) {
    let load = |file: &str| std::fs::read(format!("{FONT_DIR}{file}")).ok();
    let mut fonts = egui::FontDefinitions::default();
    let mut regular = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut monospace = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let mut semibold = regular.clone();
    let add = |fonts: &mut egui::FontDefinitions, name: &str, file: &str| -> bool {
        let Some(bytes) = load(file) else { return false };
        fonts.font_data.insert(name.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
        true
    };
    if add(&mut fonts, "segoeui", "segoeui.ttf") {
        regular.insert(0, "segoeui".to_owned());
        semibold.insert(0, "segoeui".to_owned());
    }
    if add(&mut fonts, "seguisb", "seguisb.ttf") {
        semibold.insert(0, "seguisb".to_owned());
    }
    if add(&mut fonts, "consola", "consola.ttf") {
        monospace.insert(0, "consola".to_owned());
    }
    if add(&mut fonts, "seguiemj", "seguiemj.ttf") {
        for list in [&mut regular, &mut monospace, &mut semibold] {
            list.push("seguiemj".to_owned());
        }
    }
    fonts.families.insert(FontFamily::Proportional, regular);
    fonts.families.insert(FontFamily::Monospace, monospace);
    fonts.families.insert(FontFamily::Name(SEMIBOLD.into()), semibold);
    ctx.set_fonts(fonts);
}

/// Segoe UI semibold at `size` (falls back to the regular face).
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD.into()))
}

pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    let mut v = egui::Visuals::dark();
    v.panel_fill = PANEL_BG;
    v.window_fill = POPUP_BG;
    v.extreme_bg_color = SEARCH_BG;
    v.widgets.noninteractive.fg_stroke.color = TEXT;
    v.hyperlink_color = TICK_READ;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.55);
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, DIVIDER);
    v.widgets.inactive.weak_bg_fill = SEARCH_BG;
    v.widgets.hovered.weak_bg_fill = CHIP_BORDER;
    v.widgets.active.weak_bg_fill = Color32::from_rgb(0x45, 0x47, 0x47);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.widgets.hovered.bg_stroke = Stroke::NONE;
    v.widgets.active.bg_stroke = Stroke::NONE;
    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
        s.text_styles.insert(TextStyle::Heading, semibold(20.0));
        s.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.5));
    });
}

pub fn local(ts: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(ts, 0).single()
}

/// Chat-list time: today `HH:MM`, within the last week weekday, else `dd/mm/yy`.
pub fn list_time(ts: i64, now: &DateTime<Local>) -> String {
    if ts <= 0 {
        return String::new();
    }
    let Some(t) = local(ts) else { return String::new() };
    let days = now.date_naive().num_days_from_ce() - t.date_naive().num_days_from_ce();
    match days {
        0 => t.format("%H:%M").to_string(),
        1 => "Yesterday".to_owned(),
        2..=6 => t.format("%a").to_string(),
        _ => t.format("%d/%m/%y").to_string(),
    }
}

pub fn clock(ts: i64) -> String {
    local(ts).map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

pub fn day_number(ts: i64) -> i32 {
    local(ts).map_or(0, |t| t.date_naive().num_days_from_ce())
}

pub fn day_label(ts: i64, now: &DateTime<Local>) -> String {
    let Some(t) = local(ts) else { return String::new() };
    match now.date_naive().num_days_from_ce() - t.date_naive().num_days_from_ce() {
        0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        2..=6 => t.format("%A").to_string(),
        _ => t.format("%d/%m/%Y").to_string(),
    }
}


/// Phone-number names (`+56987654321`) in international format (`+56 9 8765 4321`); anything
/// else is returned unchanged.
pub fn pretty_name(name: &str) -> Cow<'_, str> {
    let digits = name.strip_prefix('+').unwrap_or("");
    if digits.len() < 7 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Cow::Borrowed(name);
    }
    match phonenumber::parse(None, name) {
        Ok(n) if phonenumber::is_valid(&n) => Cow::Owned(n.format().mode(phonenumber::Mode::International).to_string()),
        _ => Cow::Borrowed(name),
    }
}

/// Vector icons drawn with the painter (no icon font). CONTRACT: used by every UI file;
/// owner of the drawing code: UiChrome agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Search,
    Attach,
    Emoji,
    Send,
    Pin,
    Muted,
    Forwarded,
    ChevronDown,
    Close,
    Download,
    Play,
    Pause,
    Document,
    Camera,
    Video,
    Microphone,
    Sticker,
    Archive,
    Back,
    Chats,
    Settings,
    Clock,
    Star,
    Plus,
    Chart,
}

/// Drawing surface for one icon: shapes are described in a unit box centred on the origin
/// (-0.5..0.5) and mapped to the target rect.
struct Pen<'a> {
    painter: &'a Painter,
    center: Pos2,
    scale: f32,
    /// -1 mirrors horizontally.
    flip: f32,
    color: Color32,
    width: f32,
}

impl Pen<'_> {
    fn pt(&self, x: f32, y: f32) -> Pos2 {
        self.center + vec2(x * self.flip, y) * self.scale
    }

    fn pts(&self, points: &[(f32, f32)]) -> Vec<Pos2> {
        points.iter().map(|&(x, y)| self.pt(x, y)).collect()
    }

    fn cap(&self, p: Pos2) {
        self.painter.circle_filled(p, self.width / 2.0, self.color);
    }

    fn line(&self, points: &[(f32, f32)]) {
        let pts = self.pts(points);
        self.cap(pts[0]);
        self.cap(pts[pts.len() - 1]);
        self.painter.add(Shape::line(pts, Stroke::new(self.width, self.color)));
    }

    fn closed(&self, points: &[(f32, f32)]) {
        self.painter.add(Shape::closed_line(self.pts(points), Stroke::new(self.width, self.color)));
    }

    fn fill(&self, points: &[(f32, f32)]) {
        self.painter.add(Shape::convex_polygon(self.pts(points), self.color, Stroke::NONE));
    }

    fn ring(&self, x: f32, y: f32, r: f32) {
        self.painter.circle_stroke(self.pt(x, y), r * self.scale, Stroke::new(self.width, self.color));
    }

    fn dot(&self, x: f32, y: f32, r: f32) {
        self.painter.circle_filled(self.pt(x, y), r * self.scale, self.color);
    }
}

/// Points of the arc of a circle, angles in degrees (0 = +x, 90 = +y/down).
fn arc(cx: f32, cy: f32, r: f32, from: f32, to: f32) -> Vec<(f32, f32)> {
    let steps = (((to - from).abs() / 12.0).ceil() as usize).max(2);
    (0..=steps)
        .map(|i| {
            let a = (from + (to - from) * i as f32 / steps as f32).to_radians();
            (cx + r * a.cos(), cy + r * a.sin())
        })
        .collect()
}

fn rotated(points: &[(f32, f32)], degrees: f32) -> Vec<(f32, f32)> {
    let (s, c) = degrees.to_radians().sin_cos();
    points.iter().map(|&(x, y)| (x * c - y * s, x * s + y * c)).collect()
}

fn rect_pts(x0: f32, y0: f32, x1: f32, y1: f32) -> [(f32, f32); 4] {
    [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
}

/// Curved arrow (forward/reply): tail curves up from the bottom, head points along +x.
fn curved_arrow(pen: &Pen) {
    // Quadratic bezier from the bottom-left up and over to the arrow shaft.
    let (p0, c, p2) = ((-0.40f32, 0.30f32), (-0.40f32, -0.04f32), (0.04f32, -0.04f32));
    let tail: Vec<(f32, f32)> = (0..=10)
        .map(|i| {
            let t = i as f32 / 10.0;
            let u = 1.0 - t;
            (u * u * p0.0 + 2.0 * u * t * c.0 + t * t * p2.0, u * u * p0.1 + 2.0 * u * t * c.1 + t * t * p2.1)
        })
        .collect();
    pen.line(&tail);
    pen.fill(&[(0.0, -0.3), (0.42, -0.04), (0.0, 0.22)]);
}

/// Paint `icon` centred in `rect` with `color`.
pub fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let size = rect.size().min_elem();
    let mut pen = Pen { painter, center: rect.center(), scale: size, flip: 1.0, color, width: (size * 0.085).max(1.2) };
    match icon {
        Icon::Search => {
            pen.ring(-0.1, -0.1, 0.27);
            pen.line(&[(0.1, 0.1), (0.36, 0.36)]);
        }
        Icon::Attach => {
            let (r1, r2) = (0.08, 0.19);
            let mut path = vec![(-r1, -0.12), (-r1, 0.16)];
            path.extend(arc(0.0, 0.16, r1, 180.0, 0.0));
            path.push((r1, -0.24));
            path.extend(arc((r1 + r2) / 2.0, -0.24, (r2 - r1) / 2.0, 180.0, 360.0));
            path.push((r2, 0.24));
            path.extend(arc(0.0, 0.24, r2, 0.0, 180.0));
            path.push((-r2, -0.18));
            pen.line(&rotated(&path, 40.0));
        }
        Icon::Emoji => {
            pen.ring(0.0, 0.0, 0.4);
            pen.dot(-0.14, -0.1, 0.05);
            pen.dot(0.14, -0.1, 0.05);
            pen.line(&arc(0.0, 0.0, 0.22, 30.0, 150.0));
        }
        Icon::Send => {
            pen.fill(&[(-0.42, -0.36), (0.44, 0.0), (-0.2, 0.0)]);
            pen.fill(&[(-0.42, 0.36), (0.44, 0.0), (-0.2, 0.0)]);
        }
        Icon::Pin => {
            let tilt = 40.0;
            pen.fill(&rotated(&rect_pts(-0.11, -0.4, 0.11, -0.06), tilt));
            pen.fill(&rotated(&rect_pts(-0.2, -0.06, 0.2, 0.04), tilt));
            pen.line(&rotated(&[(0.0, 0.04), (0.0, 0.42)], tilt));
        }
        Icon::Muted => {
            pen.fill(&rect_pts(-0.4, -0.12, -0.2, 0.12));
            pen.fill(&[(-0.2, -0.12), (0.02, -0.3), (0.02, 0.3), (-0.2, 0.12)]);
            pen.line(&arc(0.02, 0.0, 0.22, -50.0, 50.0));
            pen.width *= 1.1;
            pen.line(&[(-0.38, -0.38), (0.4, 0.4)]);
        }
        Icon::Forwarded => curved_arrow(&pen),
        Icon::ChevronDown => pen.line(&[(-0.26, -0.1), (0.0, 0.16), (0.26, -0.1)]),
        Icon::Close => {
            pen.line(&[(-0.26, -0.26), (0.26, 0.26)]);
            pen.line(&[(0.26, -0.26), (-0.26, 0.26)]);
        }
        Icon::Download => {
            pen.line(&[(0.0, -0.36), (0.0, 0.14)]);
            pen.line(&[(-0.22, -0.08), (0.0, 0.14), (0.22, -0.08)]);
            pen.line(&[(-0.3, 0.36), (0.3, 0.36)]);
        }
        Icon::Play => pen.fill(&[(-0.2, -0.32), (0.34, 0.0), (-0.2, 0.32)]),
        Icon::Pause => {
            pen.fill(&rect_pts(-0.26, -0.3, -0.08, 0.3));
            pen.fill(&rect_pts(0.08, -0.3, 0.26, 0.3));
        }
        Icon::Document => {
            pen.width *= 0.9;
            pen.closed(&[(-0.26, -0.4), (0.06, -0.4), (0.28, -0.18), (0.28, 0.4), (-0.26, 0.4)]);
            pen.line(&[(0.06, -0.4), (0.06, -0.18), (0.28, -0.18)]);
            pen.line(&[(-0.12, 0.08), (0.14, 0.08)]);
            pen.line(&[(-0.12, 0.24), (0.14, 0.24)]);
        }
        Icon::Camera => {
            pen.width *= 0.9;
            pen.closed(&[(-0.4, -0.2), (-0.17, -0.2), (-0.1, -0.32), (0.1, -0.32), (0.17, -0.2), (0.4, -0.2), (0.4, 0.3), (-0.4, 0.3)]);
            pen.ring(0.0, 0.05, 0.13);
        }
        Icon::Video => {
            pen.width *= 0.9;
            pen.closed(&[(-0.42, -0.22), (0.1, -0.22), (0.1, 0.22), (-0.42, 0.22)]);
            pen.fill(&[(0.16, 0.0), (0.42, -0.2), (0.42, 0.2)]);
        }
        Icon::Microphone => {
            pen.width *= 0.9;
            let mut cap = vec![(-0.1, 0.04)];
            cap.extend(arc(0.0, -0.26, 0.1, 180.0, 360.0));
            cap.push((0.1, 0.04));
            cap.extend(arc(0.0, 0.04, 0.1, 0.0, 180.0));
            pen.closed(&cap);
            pen.line(&arc(0.0, 0.04, 0.2, 0.0, 180.0));
            pen.line(&[(0.0, 0.24), (0.0, 0.38)]);
        }
        Icon::Sticker => {
            pen.width *= 0.9;
            pen.closed(&[(-0.38, -0.38), (0.38, -0.38), (0.38, 0.08), (0.08, 0.38), (-0.38, 0.38)]);
            pen.line(&[(0.38, 0.08), (0.2, 0.12), (0.08, 0.2), (0.08, 0.38)]);
            pen.dot(-0.14, -0.1, 0.045);
            pen.dot(0.1, -0.1, 0.045);
            pen.line(&arc(-0.02, 0.0, 0.18, 30.0, 150.0));
        }
        Icon::Archive => {
            pen.width *= 0.9;
            pen.closed(&[(-0.4, -0.36), (0.4, -0.36), (0.4, -0.12), (-0.4, -0.12)]);
            pen.line(&[(-0.32, -0.12), (-0.32, 0.36), (0.32, 0.36), (0.32, -0.12)]);
            pen.line(&[(-0.1, 0.04), (0.1, 0.04)]);
        }
        Icon::Chats => {
            pen.width *= 1.05;
            let mut bubble = arc(-0.28, -0.24, 0.12, 180.0, 270.0);
            bubble.extend(arc(0.28, -0.24, 0.12, 270.0, 360.0));
            bubble.extend(arc(0.28, 0.08, 0.12, 0.0, 90.0));
            bubble.extend([(-0.06, 0.2), (-0.26, 0.4), (-0.26, 0.2)]);
            bubble.extend(arc(-0.28, 0.08, 0.12, 90.0, 180.0));
            pen.closed(&bubble);
        }
        Icon::Settings => {
            let teeth = 8;
            let mut gear = Vec::with_capacity(teeth * 4);
            for i in 0..teeth {
                let base = 360.0 * i as f32 / teeth as f32;
                for (da, r) in [(-14.0, 0.3), (-9.0, 0.4), (9.0, 0.4), (14.0, 0.3)] {
                    let a = (base + da).to_radians();
                    gear.push((r * a.cos(), r * a.sin()));
                }
            }
            pen.closed(&gear);
            pen.ring(0.0, 0.0, 0.13);
        }
        Icon::Clock => {
            pen.ring(0.0, 0.0, 0.38);
            pen.line(&[(0.0, -0.22), (0.0, 0.0), (0.16, 0.1)]);
        }
        Icon::Star => {
            let star: Vec<(f32, f32)> = (0..10)
                .map(|i| {
                    let r = if i % 2 == 0 { 0.44 } else { 0.19 };
                    let a = (i as f32 * 36.0 - 90.0).to_radians();
                    (r * a.cos(), r * a.sin() + 0.03)
                })
                .collect();
            pen.closed(&star);
        }
        Icon::Plus => {
            pen.line(&[(-0.3, 0.0), (0.3, 0.0)]);
            pen.line(&[(0.0, -0.3), (0.0, 0.3)]);
        }
        Icon::Chart => {
            pen.line(&[(-0.4, 0.26), (-0.1, -0.06), (0.08, 0.1), (0.38, -0.26)]);
            pen.line(&[(0.16, -0.28), (0.38, -0.28), (0.38, -0.06)]);
        }
        Icon::Back => {
            pen.line(&[(-0.34, 0.0), (0.36, 0.0)]);
            pen.line(&[(-0.1, -0.24), (-0.36, 0.0), (-0.1, 0.24)]);
        }
    }
}

/// Round hover-highlighted icon button (WhatsApp header/composer style), `size` = side in px.
pub fn icon_button(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if resp.is_pointer_button_down_on() {
            p.circle_filled(rect.center(), size / 2.0, Color32::from_white_alpha(26));
        } else if resp.hovered() {
            p.circle_filled(rect.center(), size / 2.0, Color32::from_white_alpha(15));
        }
        let c = if resp.hovered() { TEXT } else { color };
        paint_icon(p, Rect::from_center_size(rect.center(), Vec2::splat(size * 0.6)), icon, c);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Rounded search field with a magnifier: `text` is edited in place; the pill fills the
/// available width.
pub fn search_pill(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    egui::Frame::new()
        .fill(SEARCH_BG)
        .corner_radius(18)
        .inner_margin(egui::Margin::symmetric(10, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (r, _) = ui.allocate_exact_size(vec2(18.0, 24.0), Sense::hover());
                paint_icon(ui.painter(), r, Icon::Search, SUBTLE);
                ui.add(
                    egui::TextEdit::singleline(text)
                        .hint_text(egui::RichText::new(hint).color(SUBTLE))
                        .frame(egui::Frame::NONE)
                        .desired_width(f32::INFINITY),
                )
            })
            .inner
        })
        .inner
}

/// Width `paint_ticks` will use for `status` at `height`.
pub fn ticks_width(status: i32, height: f32) -> f32 {
    use crate::store::{STATUS_DELIVERED, STATUS_FAILED, STATUS_PLAYED, STATUS_READ, STATUS_SENT};
    match status {
        STATUS_FAILED => height * 0.9,
        STATUS_SENT => height * 0.72,
        STATUS_DELIVERED | STATUS_READ | STATUS_PLAYED => height * 1.02,
        _ => height * 0.8 + 1.0,
    }
}

/// Delivery ticks for own messages, drawn WhatsApp-style (clock, ✓, grey ✓✓, blue ✓✓, failed).
/// Paints right-aligned so that the ticks end at `right_center`; returns the width used.
pub fn paint_ticks(painter: &Painter, right_center: Pos2, status: i32, height: f32) -> f32 {
    use crate::store::{STATUS_DELIVERED, STATUS_FAILED, STATUS_PLAYED, STATUS_READ, STATUS_SENT};
    let h = height;
    let w = Stroke::new((h * 0.13).max(1.1), TICK_GREY);
    // One check mark whose right end is at `right`.
    let check = |right: f32, stroke: Stroke| {
        let (cw, ch) = (h * 0.72, h * 0.5);
        let x0 = right - cw;
        let y0 = right_center.y;
        let pts = vec![
            pos2(x0, y0 + ch * 0.05),
            pos2(x0 + cw * 0.36, y0 + ch * 0.5),
            pos2(right, y0 - ch * 0.5),
        ];
        painter.circle_filled(pts[0], stroke.width / 2.0, stroke.color);
        painter.circle_filled(pts[2], stroke.width / 2.0, stroke.color);
        painter.add(Shape::line(pts, stroke));
    };
    match status {
        STATUS_FAILED => {
            let d = h * 0.9;
            let c = pos2(right_center.x - d / 2.0, right_center.y);
            painter.circle_filled(c, d / 2.0, DANGER);
            let s = Stroke::new((h * 0.12).max(1.0), Color32::WHITE);
            painter.line_segment([c + vec2(0.0, -d * 0.24), c + vec2(0.0, d * 0.06)], s);
            painter.circle_filled(c + vec2(0.0, d * 0.25), s.width * 0.7, Color32::WHITE);
            d
        }
        STATUS_SENT => {
            check(right_center.x, w);
            h * 0.72
        }
        STATUS_DELIVERED | STATUS_READ | STATUS_PLAYED => {
            let stroke = if status == STATUS_DELIVERED { w } else { Stroke::new(w.width, TICK_READ) };
            let gap = h * 0.3;
            check(right_center.x, stroke);
            check(right_center.x - gap, stroke);
            h * 1.02
        }
        _ => {
            // Pending: clock.
            let r = h * 0.4;
            let c = pos2(right_center.x - r - 0.5, right_center.y);
            painter.circle_stroke(c, r, w);
            painter.line_segment([c, c + vec2(0.0, -r * 0.6)], w);
            painter.line_segment([c, c + vec2(r * 0.45, r * 0.2)], w);
            2.0 * r + 1.0
        }
    }
}
