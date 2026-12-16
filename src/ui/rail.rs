//! Left navigation rail (chats, archived; settings and profile at the bottom).

use eframe::egui::{self, Align, Layout, Panel, Rect, RectAlign, Sense, Ui, Vec2};

use super::chat_list::menu_item;
use super::theme::{self, Icon};
use super::{App, send};
use crate::backend::Command;

pub(super) const RAIL_W: f32 = 56.0;
const BUTTON: f32 = 40.0;
const PROFILE: f32 = 32.0;

/// Rounded-square rail button with the hover/selected highlight; icon painted by `theme`.
fn rail_button(ui: &mut Ui, icon: Icon, selected: bool, tooltip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(BUTTON), Sense::click());
    if selected || resp.hovered() {
        ui.painter().rect_filled(rect, 10.0, theme::ROW_HOVER);
    }
    let color = if selected { theme::TEXT } else { theme::SUBTLE };
    theme::paint_icon(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(26.0)), icon, color);
    resp.on_hover_text(tooltip).on_hover_cursor(egui::CursorIcon::PointingHand)
}

impl App {
    pub(super) fn rail_ui(&mut self, ui: &mut Ui) {
        Panel::left("rail").exact_size(RAIL_W).show_separator_line(false).frame(egui::Frame::new().fill(theme::RAIL_BG)).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.vertical_centered(|ui| {
                ui.add_space(8.0);
                if rail_button(ui, Icon::Chats, !self.show_archived, "Chats").clicked() && self.show_archived {
                    self.show_archived = false;
                    self.refresh_chats();
                }
                if rail_button(ui, Icon::Archive, self.show_archived, "Archived").clicked() {
                    self.show_archived = !self.show_archived;
                    self.refresh_chats();
                }
            });
            ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                ui.add_space(10.0);
                self.profile_picture(ui);
                self.settings_button(ui);
            });
        });
    }

    fn profile_picture(&mut self, ui: &mut Ui) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(BUTTON), Sense::hover());
        let circle = Rect::from_center_size(rect.center(), Vec2::splat(PROFILE));
        match &self.own_jid {
            Some(jid) => self.avatars.paint(ui.ctx(), ui.painter(), circle, jid, false, self.own_avatar.as_deref()),
            None => super::avatar::paint_default(ui.painter(), circle, false),
        }
        resp.on_hover_text("Profile");
    }

    fn settings_button(&mut self, ui: &mut Ui) {
        let button = rail_button(ui, Icon::Settings, false, "Settings");
        let armed = egui::Id::NULL.with("logout_armed");
        if button.clicked() {
            ui.data_mut(|d| d.insert_temp(armed, false));
        }
        egui::Popup::menu(&button)
            .align(RectAlign::RIGHT_END)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(230.0)
            .show(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let autostart = crate::platform::autostart_enabled();
                if menu_item(ui, "Start with Windows", Some(autostart), theme::TEXT).clicked()
                    && let Err(e) = crate::platform::set_autostart(!autostart)
                {
                    log::warn!("changing autostart failed: {e:#}");
                }
                if menu_item(ui, "GIPHY API key…", None, theme::TEXT).clicked() {
                    self.key_dialog = Some(super::media_picker::KeyDialog::new());
                    ui.close();
                }
                let confirming = ui.data(|d| d.get_temp::<bool>(armed)).unwrap_or(false);
                let label = if confirming { "Click again to log out" } else { "Log out" };
                if menu_item(ui, label, None, theme::DANGER).clicked() {
                    if confirming {
                        send(&self.cmd_tx, Command::Logout);
                        ui.close();
                    } else {
                        ui.data_mut(|d| d.insert_temp(armed, true));
                    }
                }
            });
    }
}
