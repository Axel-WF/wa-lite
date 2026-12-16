//! Bottom bar: reply/edit banner, floating pill with attach + emoji + input + send, and the
//! media picker popup.

use eframe::egui::text::{CCursor, CCursorRange};
use eframe::egui::{
    self, CornerRadius, FontId, Frame, Id, Key, Margin, Modifiers, Rect, ScrollArea,
    Sense, TextEdit, Ui, UiBuilder, Vec2, pos2, vec2,
};

use super::media_picker::{Picked, PickerEnv, Tab};
use super::theme::{self, Icon};
use super::{App, Mode, send};
use crate::backend::Command;

/// Max height of the input before it scrolls (about six lines).
const INPUT_MAX_H: f32 = 120.0;
const BUTTON: f32 = 38.0;

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Insert `ins` at the text cursor (replacing a selection) and put the cursor after it.
pub(super) fn insert_at_cursor(ctx: &egui::Context, id: Id, text: &mut String, ins: &str) {
    let len = text.chars().count();
    let mut state = TextEdit::load_state(ctx, id).unwrap_or_default();
    let (from, to) = state.cursor.char_range().map_or((len, len), |r| {
        let (a, b) = (usize::from(r.primary.index).min(len), usize::from(r.secondary.index).min(len));
        (a.min(b), a.max(b))
    });
    let byte = |chars: usize| text.char_indices().nth(chars).map_or(text.len(), |(b, _)| b);
    let (bf, bt) = (byte(from), byte(to));
    text.replace_range(bf..bt, ins);
    let at = from + ins.chars().count();
    state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(at))));
    state.store(ctx, id);
}

impl App {
    /// Composer centred in the same column as the messages.
    pub(super) fn composer_ui(&mut self, ui: &mut Ui) {
        let inset = super::conversation::column_inset(ui.available_width());
        let rect = ui.available_rect_before_wrap().shrink2(vec2(inset, 0.0));
        ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| self.composer_body(ui));
    }

    fn composer_body(&mut self, ui: &mut Ui) {
        let Some(chat) = self.open.as_ref().map(|o| o.chat.jid.clone()) else { return };

        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.picker.open {
                self.picker.close(ui.ctx());
            } else if !matches!(self.mode, Mode::Normal) {
                self.cancel_mode();
            }
        }
        self.mode_banner(ui);

        let id = Id::unique("composer_text");
        if std::mem::take(&mut self.focus_composer) {
            ui.memory_mut(|m| m.request_focus(id));
        }
        let focused = ui.memory(|m| m.has_focus(id));

        let mut do_send = false;
        if focused {
            do_send = ui.input_mut(|i| !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::Enter));
        }

        let mut attach = false;
        let mut changed = false;
        let mut emoji_btn = None;
        let mut sticker_btn = None;
        let can_send = !self.composer.trim().is_empty();
        let tall = self.composer.matches('\n').count() >= 4 || self.composer.len() > 400;
        let pill = Frame::new()
            .fill(theme::PILL_BG)
            .corner_radius(CornerRadius::same(24))
            .inner_margin(Margin { left: 6, right: 6, top: 3, bottom: 3 })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    attach = theme::icon_button(ui, Icon::Attach, BUTTON, theme::SUBTLE).on_hover_text("Attach").clicked();
                    let color = if self.picker.open { theme::ACCENT } else { theme::SUBTLE };
                    emoji_btn = Some(theme::icon_button(ui, Icon::Emoji, BUTTON, color).on_hover_text("Emoji, GIFs and stickers"));
                    sticker_btn = Some(theme::icon_button(ui, Icon::Sticker, BUTTON, theme::SUBTLE).on_hover_text("Stickers"));
                    let width = (ui.available_width() - BUTTON - 6.0).max(100.0);
                    let mut input = |ui: &mut Ui| {
                        let resp = ui.add(
                            TextEdit::multiline(&mut self.composer)
                                .id(id)
                                .frame(Frame::NONE)
                                .font(FontId::proportional(15.0))
                                .text_color(theme::TEXT)
                                .desired_rows(1)
                                .desired_width(width)
                                .hint_text("Type a message")
                                .margin(Margin::symmetric(8, 9)),
                        );
                        changed = resp.changed();
                    };
                    // A scroll area around a one-line input would reserve its full max height.
                    if tall {
                        ScrollArea::vertical().max_height(INPUT_MAX_H).show(ui, input);
                    } else {
                        input(ui);
                    }
                    let color = if can_send { theme::ACCENT } else { theme::SUBTLE };
                    let btn = theme::icon_button(ui, Icon::Send, BUTTON, color).on_hover_text("Send");
                    if btn.clicked() && can_send {
                        do_send = true;
                    }
                });
            });

        let ctx = ui.ctx().clone();
        if emoji_btn.as_ref().is_some_and(|b| b.clicked()) {
            if self.picker.open {
                self.picker.close(&ctx);
            } else {
                self.picker.open_on(None);
            }
        }
        if sticker_btn.as_ref().is_some_and(|b| b.clicked()) {
            if self.picker.open && self.picker.tab() == Tab::Stickers {
                self.picker.close(&ctx);
            } else {
                self.picker.open_on(Some(Tab::Stickers));
            }
        }
        if self.picker.open {
            let buttons: Vec<Rect> = [&emoji_btn, &sticker_btn].into_iter().flatten().map(|b| b.rect).collect();
            let anchor = pos2(pill.response.rect.left(), pill.response.rect.top() - 8.0);
            let mut env = PickerEnv { emoji: &mut self.emoji, read: &self.read, cmd_tx: &self.cmd_tx };
            let picked = self.picker.show(&ctx, anchor, &mut env, &buttons);
            self.handle_picked(&ctx, id, &chat, picked);
        }

        if changed && !self.composer.is_empty() && !matches!(self.mode, Mode::Edit(_)) {
            send(&self.cmd_tx, Command::Typing { chat: chat.clone() });
        }
        if attach && let Some(paths) = rfd::FileDialog::new().pick_files() {
            self.attach_paths(paths);
        }
        if do_send {
            self.submit(chat);
        }
    }

    /// Turn a media picker choice into composer text or a message.
    fn handle_picked(&mut self, ctx: &egui::Context, input: Id, chat: &str, picked: Option<Picked>) {
        let Some(picked) = picked else { return };
        match picked {
            Picked::Emoji(emoji) => {
                insert_at_cursor(ctx, input, &mut self.composer, &emoji);
                ctx.memory_mut(|m| m.request_focus(input));
                // Emoji can be picked repeatedly: the panel stays open.
                self.picker.open_on(None);
            }
            Picked::Sticker(key) => {
                let reply_to = self.take_reply_to();
                send(&self.cmd_tx, Command::SendSticker { chat: chat.to_owned(), key, reply_to });
            }
            // A GIF is previewed (and can get a caption) like a file before it is sent.
            Picked::Gif(item) => self.attach_gif(ctx, item),
            Picked::CreateSticker(path) => {
                let reply_to = self.take_reply_to();
                send(&self.cmd_tx, Command::CreateSticker { chat: chat.to_owned(), path, reply_to });
            }
        }
    }

    fn cancel_mode(&mut self) {
        if matches!(self.mode, Mode::Edit(_)) {
            self.composer.clear();
        }
        self.mode = Mode::Normal;
    }

    pub(super) fn take_reply_to(&mut self) -> Option<String> {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Reply(m) => Some(m.id),
            other => {
                self.mode = other;
                None
            }
        }
    }

    fn submit(&mut self, chat: String) {
        let text = self.composer.trim().to_owned();
        if text.is_empty() {
            return;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Edit(m) => {
                if m.text.as_deref() != Some(text.as_str()) {
                    send(&self.cmd_tx, Command::Edit { chat, id: m.id, text });
                }
            }
            Mode::Reply(m) => send(&self.cmd_tx, Command::SendText { chat, text, reply_to: Some(m.id) }),
            Mode::Normal => send(&self.cmd_tx, Command::SendText { chat, text, reply_to: None }),
        }
        self.composer.clear();
        self.focus_composer = true;
    }

    /// Quote-style banner above the pill (reply target or message being edited).
    fn mode_banner(&mut self, ui: &mut Ui) {
        let (title, body) = match &self.mode {
            Mode::Normal => return,
            Mode::Reply(m) => (
                m.sender_name.clone(),
                one_line(m.text.as_deref().or(m.quoted_preview.as_deref()).unwrap_or("Media")),
            ),
            Mode::Edit(m) => ("Editing message".to_owned(), one_line(m.text.as_deref().unwrap_or_default())),
        };
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(width, 56.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(10), theme::PILL_BG);
        p.rect_filled(
            Rect::from_min_size(rect.min, vec2(5.0, rect.height())),
            CornerRadius { nw: 10, sw: 10, ne: 0, se: 0 },
            theme::ACCENT,
        );
        let text_w = width - 70.0;
        let name = self.emoji.layout(ui.ctx(), {
            let mut job = egui::text::LayoutJob::simple(title, theme::semibold(13.5), theme::ACCENT, text_w);
            job.wrap.max_rows = 1;
            job
        });
        let body = self.emoji.layout(ui.ctx(), {
            let mut job = egui::text::LayoutJob::simple(body, FontId::proportional(13.5), theme::SUBTLE, text_w);
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
            job
        });
        let top = rect.center().y - (name.size().y + body.size().y) / 2.0;
        self.emoji.paint_galley(ui.ctx(), ui.painter(), pos2(rect.left() + 16.0, top), &name);
        self.emoji.paint_galley(ui.ctx(), ui.painter(), pos2(rect.left() + 16.0, top + name.size().y), &body);
        let close = Rect::from_center_size(pos2(rect.right() - 20.0, rect.center().y), Vec2::splat(28.0));
        let resp = ui.interact(close, Id::unique("banner_close"), Sense::click());
        theme::paint_icon(ui.painter(), close.shrink(6.0), Icon::Close, if resp.hovered() { theme::TEXT } else { theme::SUBTLE });
        if resp.on_hover_text("Cancel (Esc)").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            self.cancel_mode();
        }
        ui.add_space(6.0);
    }
}
