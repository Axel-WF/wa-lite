//! Custom title bar, Windows 11 style caption buttons and edge/corner resize handles for the
//! borderless main window.

use eframe::egui::{self, Align2, Color32, CursorIcon, FontId, Frame, Panel, PointerButton, Pos2, Rect, ResizeDirection, Sense, Stroke, Ui, ViewportCommand, pos2, vec2};

use super::{App, theme};

/// Same height as the official app's title bar.
pub(super) const TITLE_H: f32 = 32.0;
const BUTTON_W: f32 = 46.0;
/// Thickness of the edge resize zones and side of the corner zones.
const EDGE: f32 = 6.0;
const CORNER: f32 = 10.0;
const CLOSE_HOVER: Color32 = Color32::from_rgb(0xC4, 0x2B, 0x1C);
const ICON_SIZE: f32 = 18.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Caption {
    Minimize,
    Maximize,
    Close,
}

/// Caption glyph, 10 px, crisp 1 px strokes.
fn paint_glyph(ui: &Ui, rect: Rect, which: Caption, maximized: bool, color: Color32) {
    let p = ui.painter();
    let ppp = ui.ctx().pixels_per_point();
    // Snap the centre so 1 px strokes land on whole physical pixels.
    let snap = |v: f32| (v * ppp).floor() / ppp + 0.5 / ppp;
    let c = pos2(snap(rect.center().x), snap(rect.center().y));
    let s = Stroke::new(1.0, color);
    let h = 5.0;
    match which {
        Caption::Minimize => {
            p.line_segment([c + vec2(-h, 0.0), c + vec2(h, 0.0)], s);
        }
        Caption::Maximize if maximized => {
            let front = Rect::from_min_max(c + vec2(-h, -h + 2.0), c + vec2(h - 2.0, h));
            p.rect_stroke(front, 1.0, s, egui::StrokeKind::Middle);
            p.add(egui::Shape::line(vec![c + vec2(-h + 2.0, -h + 2.0), c + vec2(-h + 2.0, -h), c + vec2(h, -h), c + vec2(h, h - 2.0), c + vec2(h - 2.0, h - 2.0)], s));
        }
        Caption::Maximize => {
            p.rect_stroke(Rect::from_center_size(c, vec2(2.0 * h, 2.0 * h)), 1.5, s, egui::StrokeKind::Middle);
        }
        Caption::Close => {
            p.line_segment([c + vec2(-h, -h), c + vec2(h, h)], s);
            p.line_segment([c + vec2(h, -h), c + vec2(-h, h)], s);
        }
    }
}

impl App {
    /// Title bar: app icon + title on the left, caption buttons on the right; the rest drags
    /// the window (double click toggles maximize).
    pub(super) fn titlebar_ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let icon = self
            .app_icon
            .get_or_insert_with(|| {
                let d = crate::icon::icon_data();
                let image = egui::ColorImage::from_rgba_unmultiplied([d.width as usize, d.height as usize], &d.rgba);
                ctx.load_texture("app-icon", image, egui::TextureOptions::LINEAR)
            })
            .id();
        let title = if self.offline { "WA Lite (offline)" } else { "WA Lite" };

        Panel::top("titlebar").exact_size(TITLE_H).show_separator_line(false).frame(Frame::new().fill(theme::RAIL_BG)).show(ui, |ui| {
            let bar = ui.max_rect();
            let drag = ui.interact(bar, ui.scope_id().with("drag"), Sense::click_and_drag());
            if drag.drag_started_by(PointerButton::Primary) {
                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
            }
            if drag.double_clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            }

            let p = ui.painter();
            let icon_rect = Rect::from_center_size(pos2(bar.left() + 12.0 + ICON_SIZE / 2.0, bar.center().y), vec2(ICON_SIZE, ICON_SIZE));
            p.image(icon, icon_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            p.text(pos2(icon_rect.right() + 8.0, bar.center().y), Align2::LEFT_CENTER, title, FontId::proportional(12.5), theme::SUBTLE);

            for (i, which) in [Caption::Close, Caption::Maximize, Caption::Minimize].into_iter().enumerate() {
                let rect = Rect::from_min_size(pos2(bar.right() - BUTTON_W * (i + 1) as f32, bar.top()), vec2(BUTTON_W, TITLE_H));
                let resp = ui.interact(rect, ui.scope_id().with(("caption", i)), Sense::click());
                let hover = resp.hovered();
                if hover {
                    let fill = if which == Caption::Close { CLOSE_HOVER } else { theme::ROW_HOVER };
                    ui.painter().rect_filled(rect, 0.0, fill);
                }
                let color = if hover && which == Caption::Close { Color32::WHITE } else { theme::TEXT };
                paint_glyph(ui, rect, which, maximized, color);
                if resp.clicked() {
                    ctx.send_viewport_cmd(match which {
                        Caption::Minimize => ViewportCommand::Minimized(true),
                        Caption::Maximize => ViewportCommand::Maximized(!maximized),
                        Caption::Close => ViewportCommand::Close,
                    });
                }
            }
        });
    }

    /// Resize handles along all edges and corners (not while maximized): the cursor changes
    /// over them and pressing starts an OS resize.
    pub(super) fn resize_handles(&self, ctx: &egui::Context) {
        let (maximized, fullscreen) = ctx.input(|i| (i.viewport().maximized.unwrap_or(false), i.viewport().fullscreen.unwrap_or(false)));
        if maximized || fullscreen {
            return;
        }
        let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else { return };
        let Some((direction, cursor)) = resize_zone(ctx.content_rect(), pos) else { return };
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.button_pressed(PointerButton::Primary)) {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(direction));
        }
    }
}

/// Which resize handle (if any) lies under `pos` in a window of size `window`.
fn resize_zone(window: Rect, pos: Pos2) -> Option<(ResizeDirection, CursorIcon)> {
    use ResizeDirection::*;
    if !window.contains(pos) {
        return None;
    }
    let near = |d: f32, limit: f32| d < limit;
    let (left, right) = (pos.x - window.left(), window.right() - pos.x);
    let (top, bottom) = (pos.y - window.top(), window.bottom() - pos.y);
    let (w, e) = (near(left, CORNER), near(right, CORNER));
    let (n, s) = (near(top, CORNER), near(bottom, CORNER));
    // Corners are CORNER x CORNER squares; edges are EDGE thick between them.
    match (w, e, n, s) {
        (true, _, true, _) => Some((NorthWest, CursorIcon::ResizeNwSe)),
        (_, true, true, _) => Some((NorthEast, CursorIcon::ResizeNeSw)),
        (true, _, _, true) => Some((SouthWest, CursorIcon::ResizeNeSw)),
        (_, true, _, true) => Some((SouthEast, CursorIcon::ResizeNwSe)),
        _ if near(left, EDGE) => Some((West, CursorIcon::ResizeHorizontal)),
        _ if near(right, EDGE) => Some((East, CursorIcon::ResizeHorizontal)),
        _ if near(top, EDGE) => Some((North, CursorIcon::ResizeVertical)),
        _ if near(bottom, EDGE) => Some((South, CursorIcon::ResizeVertical)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_cover_edges_and_corners_only() {
        let win = Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 700.0));
        let dir = |x: f32, y: f32| resize_zone(win, pos2(x, y)).map(|(d, _)| d);
        assert_eq!(dir(500.0, 3.0), Some(ResizeDirection::North));
        assert_eq!(dir(500.0, 697.0), Some(ResizeDirection::South));
        assert_eq!(dir(2.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(dir(998.0, 300.0), Some(ResizeDirection::East));
        assert_eq!(dir(4.0, 4.0), Some(ResizeDirection::NorthWest));
        assert_eq!(dir(996.0, 8.0), Some(ResizeDirection::NorthEast));
        assert_eq!(dir(8.0, 692.0), Some(ResizeDirection::SouthWest));
        assert_eq!(dir(992.0, 696.0), Some(ResizeDirection::SouthEast));
        // Just inside the edge band: no handle, so content stays clickable.
        assert_eq!(dir(500.0, 8.0), None);
        assert_eq!(dir(8.0, 300.0), None);
    }
}
