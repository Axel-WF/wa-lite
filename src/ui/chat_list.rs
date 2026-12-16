//! Left pane: "Chats" header with menu, search pill, filter chips, virtualized chat rows,
//! search results. Owner: UiChrome agent.

use chrono::{DateTime, Local};
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Align, Color32, FontId, Layout, Margin, Rect, RichText, ScrollArea, Sense, Stroke, TextEdit,
    Ui, UiBuilder, Vec2, pos2, vec2,
};

use super::avatar::Avatars;
use super::emoji::Emoji;
use super::theme::{self, Icon};
use super::App;
use crate::store::query::{ChatRow, SearchHit};

const ROW_H: f32 = 72.0;
const AVATAR: f32 = 49.0;
const PAD: f32 = 12.0;
const INSET: f32 = 6.0;
const TICK_H: f32 = 16.0;

/// Chat-list filter chips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ChatFilter {
    #[default]
    All,
    Unread,
    Groups,
}

impl ChatFilter {
    const ALL: [(ChatFilter, &'static str); 3] = [(ChatFilter::All, "All"), (ChatFilter::Unread, "Unread"), (ChatFilter::Groups, "Groups")];

    fn matches(self, row: &ChatRow) -> bool {
        match self {
            ChatFilter::All => true,
            ChatFilter::Unread => row.unread > 0,
            ChatFilter::Groups => row.is_group,
        }
    }
}

/// A chat row plus everything derived from it that the painter needs every frame.
pub(super) struct ChatItem {
    pub row: ChatRow,
    /// Display name (phone numbers formatted).
    name: String,
    time: String,
    /// Group sender prefix ("Name:"), shown before the media icon.
    sender: String,
    /// Preview text without the media emoji label.
    preview: String,
    media: Option<Icon>,
    /// Own last message in a DM: status ticks before the preview.
    ticks: Option<i32>,
}

/// Media label emoji produced by the ingest previews, and the icon that replaces it.
const MEDIA_LABELS: [(&str, Icon); 5] = [
    ("📷 ", Icon::Camera),
    ("🎥 ", Icon::Video),
    ("🎤 ", Icon::Microphone),
    ("🎵 ", Icon::Play),
    ("📄 ", Icon::Document),
];

fn split_media(preview: &str) -> (Option<Icon>, &str) {
    for (label, icon) in MEDIA_LABELS {
        if let Some(rest) = preview.strip_prefix(label) {
            let rest = rest.strip_prefix("Photo: ").or_else(|| rest.strip_prefix("Video: ")).unwrap_or(rest);
            return (Some(icon), rest);
        }
    }
    if preview == "Sticker" {
        return (Some(Icon::Sticker), preview);
    }
    (None, preview)
}

impl ChatItem {
    pub(super) fn new(row: ChatRow, now: &DateTime<Local>) -> Self {
        let text = row.last_preview.replace(['\n', '\r'], " ");
        let (media, body) = split_media(&text);
        let sender = match row.last_sender_name.as_deref().filter(|_| row.is_group) {
            Some(name) => format!("{}:", theme::pretty_name(name)),
            None => String::new(),
        };
        Self {
            time: theme::list_time(row.last_ts, now),
            name: theme::pretty_name(&row.name).into_owned(),
            ticks: (row.last_from_me && !row.is_group).then_some(row.last_status),
            media,
            sender,
            preview: body.to_owned(),
            row,
        }
    }
}

pub(super) struct HitItem {
    hit: SearchHit,
    name: String,
    time: String,
    snippet: String,
    avatar: Option<String>,
}

pub(super) struct SearchResults {
    chats: Vec<ChatItem>,
    hits: Vec<HitItem>,
}

/// Painting dependencies shared by all rows of a frame.
struct Env<'a> {
    ctx: egui::Context,
    emoji: &'a mut Emoji,
    avatars: &'a mut Avatars,
}

struct RowView<'a> {
    jid: &'a str,
    is_group: bool,
    avatar: Option<&'a str>,
    name: &'a str,
    time: &'a str,
    sender: &'a str,
    preview: &'a str,
    media: Option<Icon>,
    ticks: Option<i32>,
    unread: i64,
    muted: bool,
    pinned: bool,
    selected: bool,
}

fn one_line(text: &str, font: FontId, color: Color32, max_w: f32) -> LayoutJob {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping::truncate_at_width(max_w.max(1.0));
    job
}

fn paint_row(ui: &mut Ui, v: &RowView, env: &mut Env) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let p = ui.painter_at(rect);
    let bg = rect.shrink2(vec2(INSET, 1.0));
    if v.selected {
        p.rect_filled(bg, 8.0, theme::ROW_SELECTED);
    } else if resp.hovered() {
        p.rect_filled(bg, 8.0, theme::ROW_HOVER);
    }

    let avatar = Rect::from_center_size(pos2(bg.left() + PAD + AVATAR / 2.0, rect.center().y), Vec2::splat(AVATAR));
    env.avatars.paint(&env.ctx, &p, avatar, v.jid, v.is_group, v.avatar);

    let x0 = avatar.right() + 14.0;
    let right = bg.right() - PAD;
    let top_y = rect.center().y - 11.0;
    let bot_y = rect.center().y + 12.0;

    let time_color = if v.unread > 0 && !v.muted { theme::BADGE } else { theme::SUBTLE };
    let time = p.layout_no_wrap(v.time.to_owned(), FontId::proportional(12.0), time_color);
    let time_w = time.size().x;
    p.galley(pos2(right - time_w, top_y - time.size().y / 2.0 + 1.0), time, time_color);

    let name = env.emoji.layout(&env.ctx, one_line(v.name, FontId::proportional(16.0), theme::TEXT, right - x0 - time_w - 8.0));
    env.emoji.paint_galley(&env.ctx, &p, pos2(x0, top_y - name.size().y / 2.0), &name);

    // Right side of the preview line: unread badge, pin, muted.
    let mut tail = right;
    if v.unread > 0 {
        let label = if v.unread > 999 { "999+".to_owned() } else { v.unread.to_string() };
        let g = p.layout_no_wrap(label, theme::semibold(12.0), theme::PANEL_BG);
        let w = (g.size().x + 12.0).max(20.0);
        let badge = Rect::from_center_size(pos2(tail - w / 2.0, bot_y), vec2(w, 20.0));
        p.rect_filled(badge, 10.0, if v.muted { theme::SUBTLE } else { theme::BADGE });
        p.galley(badge.center() - g.size() / 2.0, g, theme::PANEL_BG);
        tail -= w + 6.0;
    }
    for (on, icon) in [(v.pinned, Icon::Pin), (v.muted, Icon::Muted)] {
        if on {
            let r = Rect::from_center_size(pos2(tail - 8.0, bot_y), Vec2::splat(18.0));
            theme::paint_icon(&p, r, icon, theme::SUBTLE);
            tail -= 22.0;
        }
    }

    // Preview line: ticks, media icon, text.
    let mut x = x0;
    if let Some(status) = v.ticks {
        let w = theme::ticks_width(status, TICK_H);
        theme::paint_ticks(&p, pos2(x + w, bot_y), status, TICK_H);
        x += w + 4.0;
    }
    if !v.sender.is_empty() {
        let cap = (tail - x) * 0.5;
        let g = env.emoji.layout(&env.ctx, one_line(v.sender, FontId::proportional(14.0), theme::SUBTLE, cap));
        env.emoji.paint_galley(&env.ctx, &p, pos2(x, bot_y - g.size().y / 2.0), &g);
        x += g.size().x + 4.0;
    }
    if let Some(icon) = v.media {
        theme::paint_icon(&p, Rect::from_center_size(pos2(x + 8.0, bot_y), Vec2::splat(17.0)), icon, theme::SUBTLE);
        x += 21.0;
    }
    let preview = env.emoji.layout(&env.ctx, one_line(v.preview, FontId::proportional(14.0), theme::SUBTLE, tail - x));
    env.emoji.paint_galley(&env.ctx, &p, pos2(x, bot_y - preview.size().y / 2.0), &preview);
    resp
}

fn chat_view(item: &ChatItem, selected: bool, now: i64) -> RowView<'_> {
    RowView {
        jid: &item.row.jid,
        is_group: item.row.is_group,
        avatar: item.row.avatar.as_deref(),
        name: &item.name,
        time: &item.time,
        sender: &item.sender,
        preview: &item.preview,
        media: item.media,
        ticks: item.ticks,
        unread: item.row.unread,
        muted: item.row.is_muted(now),
        pinned: item.row.pinned,
        selected,
    }
}

/// Menu entry: full-width row, optional check mark at the right.
pub(super) fn menu_item(ui: &mut Ui, label: &str, checked: Option<bool>, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width().max(220.0), 38.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(rect.shrink2(vec2(4.0, 1.0)), 6.0, theme::ROW_SELECTED);
    }
    p.text(pos2(rect.left() + 16.0, rect.center().y), egui::Align2::LEFT_CENTER, label, FontId::proportional(14.5), color);
    if checked == Some(true) {
        let c = pos2(rect.right() - 22.0, rect.center().y);
        let s = Stroke::new(2.0, theme::ACCENT);
        p.add(egui::Shape::line(vec![c + vec2(-5.0, 0.0), c + vec2(-1.5, 4.0), c + vec2(5.5, -4.5)], s));
    }
    resp
}

fn chip(ui: &mut Ui, label: &str, active: bool) -> egui::Response {
    let font = FontId::proportional(14.0);
    let (fg, bg) = if active { (theme::CHIP_ACTIVE_FG, theme::CHIP_ACTIVE_BG) } else { (theme::SUBTLE, Color32::TRANSPARENT) };
    let g = ui.painter().layout_no_wrap(label.to_owned(), font, fg);
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 28.0, 30.0), Sense::click());
    let fill = if resp.hovered() && !active { theme::ROW_HOVER } else { bg };
    ui.painter().rect_filled(rect, 15.0, fill);
    if !active {
        ui.painter().rect_stroke(rect, 15.0, Stroke::new(1.0, theme::CHIP_BORDER), egui::StrokeKind::Inside);
    }
    ui.painter().galley(rect.center() - g.size() / 2.0, g, fg);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

impl App {
    pub(super) fn chat_list_ui(&mut self, ui: &mut Ui) {
        self.header_ui(ui);

        let mut search_changed = false;
        ui.add_space(4.0);
        egui::Frame::new().inner_margin(Margin::symmetric(12, 4)).show(ui, |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
            ui.painter().rect_filled(rect, 18.0, theme::SEARCH_BG);
            theme::paint_icon(ui.painter(), Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), Vec2::splat(20.0)), Icon::Search, theme::SUBTLE);
            let clear_w = if self.search.is_empty() { 0.0 } else { 30.0 };
            let edit_rect = Rect::from_min_max(pos2(rect.left() + 38.0, rect.top()), pos2(rect.right() - 10.0 - clear_w, rect.bottom()));
            let mut child = ui.new_child(UiBuilder::new().max_rect(edit_rect).layout(Layout::left_to_right(Align::Center)));
            let resp = child.add(
                TextEdit::singleline(&mut self.search)
                    .hint_text(RichText::new("Search or start a new chat").color(theme::SUBTLE))
                    .frame(egui::Frame::NONE)
                    .desired_width(edit_rect.width())
                    .margin(Margin::ZERO),
            );
            search_changed = resp.changed();
            if clear_w > 0.0 {
                let r = Rect::from_center_size(pos2(rect.right() - 20.0, rect.center().y), Vec2::splat(26.0));
                let mut clear = ui.new_child(UiBuilder::new().max_rect(r));
                if theme::icon_button(&mut clear, Icon::Close, 26.0, theme::SUBTLE).clicked() {
                    self.search.clear();
                    search_changed = true;
                }
            }
        });
        if search_changed {
            self.run_search();
        }

        let searching = !self.search.trim().is_empty();
        if !searching {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(12.0);
                for (filter, label) in ChatFilter::ALL {
                    if chip(ui, label, self.chat_filter == filter).clicked() {
                        self.chat_filter = filter;
                    }
                }
            });
            ui.add_space(6.0);
            if !self.show_archived && self.archived_count > 0 && self.archived_row(ui) {
                self.show_archived = true;
                self.refresh_chats();
            }
        }

        let now = chrono::Utc::now().timestamp();
        let selected = self.open.as_ref().map(|o| o.chat.jid.as_str());
        let mut to_open: Option<(String, Option<(i64, String)>)> = None;
        let filter = self.chat_filter;
        let mut env = Env { ctx: ui.ctx().clone(), emoji: &mut self.emoji, avatars: &mut self.avatars };

        ui.spacing_mut().item_spacing.y = 0.0;
        if searching {
            ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match &self.search_results {
                None => {}
                Some(res) if res.chats.is_empty() && res.hits.is_empty() => {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| ui.label(RichText::new("No results found").color(theme::SUBTLE)));
                }
                Some(res) => {
                    if !res.chats.is_empty() {
                        section_title(ui, "Chats");
                        for item in &res.chats {
                            if paint_row(ui, &chat_view(item, selected == Some(&item.row.jid), now), &mut env).clicked() {
                                to_open = Some((item.row.jid.clone(), None));
                            }
                        }
                    }
                    if !res.hits.is_empty() {
                        section_title(ui, "Messages");
                        for h in &res.hits {
                            let view = RowView {
                                jid: &h.hit.chat,
                                is_group: h.hit.chat.ends_with("@g.us"),
                                avatar: h.avatar.as_deref(),
                                name: &h.name,
                                time: &h.time,
                                sender: "",
                                preview: &h.snippet,
                                media: None,
                                ticks: None,
                                unread: 0,
                                muted: false,
                                pinned: false,
                                selected: false,
                            };
                            if paint_row(ui, &view, &mut env).clicked() {
                                to_open = Some((h.hit.chat.clone(), Some((h.hit.ts, h.hit.id.clone()))));
                            }
                        }
                    }
                }
            });
        } else {
            let count = self.chats.iter().filter(|c| filter.matches(&c.row)).count();
            if count == 0 {
                ui.add_space(24.0);
                let msg = match filter {
                    _ if self.chats.is_empty() => "No chats yet",
                    ChatFilter::Unread => "No unread chats",
                    ChatFilter::Groups => "No groups",
                    ChatFilter::All => "No chats yet",
                };
                ui.vertical_centered(|ui| ui.label(RichText::new(msg).color(theme::SUBTLE)));
            } else {
                ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, ROW_H, count, |ui, range| {
                    let visible = self.chats.iter().filter(|c| filter.matches(&c.row)).skip(range.start).take(range.len());
                    for item in visible {
                        if paint_row(ui, &chat_view(item, selected == Some(&item.row.jid), now), &mut env).clicked() {
                            to_open = Some((item.row.jid.clone(), None));
                        }
                    }
                });
            }
        }

        if let Some((jid, around)) = to_open {
            self.open_chat(&jid, around.as_ref().map(|(ts, id)| (*ts, id.as_str())));
        }
    }

    /// "Chats" title, or back arrow + "Archived" in the archived view.
    fn header_ui(&mut self, ui: &mut Ui) {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.set_height(40.0);
            let title = if self.show_archived {
                if theme::icon_button(ui, Icon::Back, 36.0, theme::SUBTLE).clicked() {
                    self.show_archived = false;
                    self.refresh_chats();
                }
                "Archived"
            } else {
                ui.add_space(8.0);
                "Chats"
            };
            ui.label(RichText::new(title).font(theme::semibold(22.0)).color(theme::TEXT));
        });
    }

    /// The "Archived" row above the chat list; true when clicked.
    fn archived_row(&self, ui: &mut Ui) -> bool {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::click());
        let p = ui.painter_at(rect);
        if resp.hovered() {
            p.rect_filled(rect.shrink2(vec2(INSET, 1.0)), 8.0, theme::ROW_HOVER);
        }
        let icon = Rect::from_center_size(pos2(rect.left() + INSET + PAD + 24.0, rect.center().y), Vec2::splat(24.0));
        theme::paint_icon(&p, icon, Icon::Archive, theme::ACCENT);
        let x = rect.left() + INSET + PAD + AVATAR + 14.0;
        p.text(pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, "Archived", FontId::proportional(16.0), theme::TEXT);
        p.text(pos2(rect.right() - INSET - PAD, rect.center().y), egui::Align2::RIGHT_CENTER, self.archived_count.to_string(), FontId::proportional(12.5), theme::ACCENT);
        resp.clicked()
    }

    fn run_search(&mut self) {
        let term = self.search.trim();
        if term.is_empty() {
            self.search_results = None;
            return;
        }
        match self.read.search(term) {
            Ok((chats, hits)) => {
                let now = Local::now();
                let avatar_of = |jid: &str| -> Option<String> {
                    self.chats.iter().map(|c| &c.row).chain(chats.iter()).find(|r| r.jid == jid).and_then(|r| r.avatar.clone())
                };
                let hits: Vec<HitItem> = hits
                    .into_iter()
                    .map(|hit| HitItem {
                        time: theme::list_time(hit.ts, &now),
                        snippet: hit.snippet.replace(['\n', '\r'], " "),
                        name: theme::pretty_name(&hit.chat_name).into_owned(),
                        avatar: avatar_of(&hit.chat),
                        hit,
                    })
                    .collect();
                self.search_results = Some(SearchResults { chats: chats.into_iter().map(|r| ChatItem::new(r, &now)).collect(), hits });
            }
            Err(e) => {
                log::warn!("search failed: {e:#}");
                self.search_results = None;
            }
        }
    }
}

fn section_title(ui: &mut Ui, title: &str) {
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.add_space(PAD + INSET);
        ui.label(RichText::new(title).font(theme::semibold(13.5)).color(theme::ACCENT));
    });
    ui.add_space(4.0);
}
