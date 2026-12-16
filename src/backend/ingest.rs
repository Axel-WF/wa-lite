//! Protocol events → store writes, UI events, notifications. Owner: backend-core agent.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use whatsapp_rust::prelude::*;
use whatsapp_rust::types::events::{
    FavoriteStickerUpdate, LazyHistorySync, Receipt, RemoveRecentStickerUpdate,
};
use whatsapp_rust::types::presence::{ChatActivity, PresenceStatus, ReceiptType};
use whatsapp_rust::wacore::history_sync::HistorySyncStream;
use whatsapp_rust::wacore::stanza::groups::GroupNotificationAction;
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::store::commands::DeviceCommand;

use super::jid::{canon, is_ingested_chat};
use super::{Backend, UiEvent, presence};
use crate::store::{
    MUTED_FOREVER, MessageRow, MsgKind, STATUS_DELIVERED, STATUS_FAILED, STATUS_PENDING, STATUS_PLAYED,
    STATUS_READ, STATUS_SENT, Writer,
};

/// Chat-list preview of a revoked message.
pub const DELETED_PREVIEW: &str = "🚫 This message was deleted";

/// Images, stickers and voice notes up to this size are downloaded as they arrive.
const AUTO_DOWNLOAD_MAX: u64 = 16 * 1024 * 1024;
const TYPING_TTL: Duration = Duration::from_secs(8);
const REACTION_TARGET_CHARS: usize = 40;

/// Handle one event from the Bot. Must not block for long: bulk work (history sync) goes
/// through `spawn_blocking`.
pub async fn handle_event(b: &Arc<Backend>, event: Arc<Event>) {
    match &*event {
        Event::Messages(batch) => on_messages(b, batch).await,
        Event::HistorySync(lazy) => on_history(b, lazy).await,
        Event::Receipt(r) => on_receipt(b, r).await,
        Event::ContactUpdate(u) => {
            let Some(name) = u.action.full_name.as_deref().filter(|n| !n.is_empty()) else {
                return;
            };
            let jid = canon(b, &u.jid).await.to_string();
            write(b, |w| w.upsert_contact_full_name(&jid, name));
            b.ui.send(UiEvent::ChatsChanged);
        }
        Event::PinUpdate(u) => {
            if !is_ingested_chat(&u.jid) {
                return;
            }
            let chat = canon(b, &u.jid).await.to_string();
            let pinned_ts = if u.action.pinned == Some(true) { u.timestamp.as_secs() } else { 0 };
            if skips_default_replay(b, u.from_full_sync, &chat, pinned_ts == 0) {
                return;
            }
            write(b, |w| w.set_pinned(&chat, pinned_ts));
            b.ui.send(UiEvent::ChatsChanged);
        }
        Event::ArchiveUpdate(u) => {
            if !is_ingested_chat(&u.jid) {
                return;
            }
            let chat = canon(b, &u.jid).await.to_string();
            let archived = u.action.archived == Some(true);
            if skips_default_replay(b, u.from_full_sync, &chat, !archived) {
                return;
            }
            write(b, |w| w.set_archived(&chat, archived));
            b.ui.send(UiEvent::ChatsChanged);
        }
        Event::MuteUpdate(u) => {
            if !is_ingested_chat(&u.jid) {
                return;
            }
            let chat = canon(b, &u.jid).await.to_string();
            let until = mute_until(
                u.action.muted == Some(true),
                u.action.mute_end_timestamp.unwrap_or(0),
            );
            write(b, |w| w.set_muted_until(&chat, until));
            b.ui.send(UiEvent::ChatsChanged);
        }
        Event::MarkChatAsReadUpdate(u) => {
            if !is_ingested_chat(&u.jid) {
                return;
            }
            let chat = canon(b, &u.jid).await.to_string();
            if u.action.read == Some(true) {
                if u.from_full_sync {
                    // A snapshot replay describes the phone's state at `bound`; messages that
                    // arrived here since must stay unread.
                    let bound = u
                        .action
                        .message_range
                        .as_option()
                        .and_then(|r| r.last_message_timestamp)
                        .or_else(|| u.action_timestamp.map(|t| t.as_secs()));
                    if let Some(bound) = bound {
                        write(b, |w| w.mark_incoming_read_until(&chat, bound));
                    }
                } else {
                    write(b, |w| w.mark_incoming_read(&chat));
                }
            } else {
                write(b, |w| w.mark_chat_unread(&chat));
            }
            b.ui.send(UiEvent::ChatsChanged);
        }
        Event::GroupUpdate(u) => {
            if let GroupNotificationAction::Subject { subject, .. } = &*u.action {
                let chat = u.group_jid.to_non_ad().to_string();
                write(b, |w| w.set_group_name(&chat, subject));
                b.ui.send(UiEvent::ChatsChanged);
            }
        }
        Event::ChatPresence(u) => {
            if u.source.is_from_me || !is_ingested_chat(&u.source.chat) {
                return;
            }
            let chat = canon(b, &u.source.chat).await.to_string();
            let now = Instant::now();
            let until = match u.state {
                ChatActivity::Typing | ChatActivity::RecordingAudio => now + TYPING_TTL,
                _ => now,
            };
            b.ui.send(UiEvent::Typing { chat, until });
        }
        Event::PictureUpdate(u) => {
            if !is_ingested_chat(&u.jid) {
                return;
            }
            let jid = canon(b, &u.jid).await.to_string();
            if u.removed {
                super::avatars::on_removed(b, &jid).await;
            } else {
                b.avatars.request(&jid, true);
            }
        }
        Event::FavoriteStickerUpdate(u) => on_favorite_sticker(b, u),
        Event::RemoveRecentStickerUpdate(u) => on_remove_recent_sticker(b, u),
        Event::SelfPushNameUpdated(u) => {
            if !u.new_name.is_empty() {
                presence::on_push_name_known(b);
            }
        }
        Event::Presence(u) => {
            if !is_ingested_chat(&u.from) {
                return;
            }
            let chat = canon(b, &u.from).await.to_string();
            let text = match (&u.status, u.last_seen) {
                (PresenceStatus::Available, _) => "online".to_owned(),
                (_, Some(ts)) => last_seen_text(ts.as_secs()),
                _ => String::new(),
            };
            b.ui.send(UiEvent::Presence { chat, text });
        }
        _ => {}
    }
}

/// A snapshot replay (`from_full_sync`) restating a default state (not pinned, not archived)
/// for a chat that is not stored must not create an empty chat row.
fn skips_default_replay(b: &Backend, from_full_sync: bool, chat: &str, default_state: bool) -> bool {
    from_full_sync && default_state && !b.store.with(|w| w.chat_exists(chat)).unwrap_or(true)
}

/// Chat-list preview text for a stored message kind + text (used by ingest and actions).
pub fn preview(kind: MsgKind, text: Option<&str>) -> String {
    let text = text.filter(|t| !t.is_empty());
    let label = match kind {
        MsgKind::Text => return one_line(text.unwrap_or_default(), 80),
        MsgKind::Document => return format!("📄 {}", one_line(text.unwrap_or("Document"), 80)),
        MsgKind::Image => "📷 Photo",
        MsgKind::Video => "🎥 Video",
        MsgKind::Voice => "🎤 Voice message",
        MsgKind::Audio => "🎵 Audio",
        MsgKind::Sticker => "Sticker",
        MsgKind::Unsupported => {
            return text.map_or_else(|| "Unsupported message".to_owned(), |t| one_line(t, 80));
        }
    };
    match text {
        Some(t) => format!("{label}: {}", one_line(t, 80)),
        None => label.to_owned(),
    }
}

fn one_line(s: &str, max_chars: usize) -> String {
    s.chars()
        .take(max_chars)
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------------------

/// What one decrypted `wa::Message` means for the store.
#[derive(Debug)]
enum Classified {
    /// A visible message. Only the content columns (kind, text, quote, raw) are filled; the
    /// caller supplies chat, id, sender, timestamp and status.
    Content(MessageRow),
    Revoke { target_id: String },
    Edit { target_id: String, kind: MsgKind, text: Option<String>, raw: Vec<u8> },
    Reaction { target_id: String, emoji: String },
    /// Protocol plumbing with nothing to show.
    Ignore,
}

fn classify(msg: &wa::Message) -> Classified {
    let base = msg.get_base_message();

    if let Some(p) = base.protocol_message.as_option() {
        return classify_protocol(p);
    }
    if let Some(r) = base.reaction_message.as_option() {
        return match &r.key.id {
            Some(target_id) => Classified::Reaction {
                target_id: target_id.clone(),
                emoji: r.text.clone().unwrap_or_default(),
            },
            None => Classified::Ignore,
        };
    }

    let (kind, text) = if msg.is_view_once() {
        (MsgKind::Unsupported, Some(VIEW_ONCE_LABEL.to_owned()))
    } else if let Some(content) = kind_and_text(base) {
        content
    } else if let Some(label) = unsupported_label(base) {
        (MsgKind::Unsupported, Some(label))
    } else if is_envelope_only(base) || is_plumbing(base) {
        return Classified::Ignore;
    } else {
        (MsgKind::Unsupported, None)
    };
    let (quoted_id, quoted_sender, quoted_preview) = quote_of(base);
    Classified::Content(MessageRow {
        kind: Some(kind),
        text,
        quoted_id,
        quoted_sender,
        quoted_preview,
        forwarded: msg.is_forwarded(),
        raw: Some(base.encode_to_vec()),
        ..Default::default()
    })
}

fn classify_protocol(p: &wa::message::ProtocolMessage) -> Classified {
    use wa::message::protocol_message::Type;
    match p.r#type {
        Some(Type::REVOKE) => match &p.key.id {
            Some(target_id) => Classified::Revoke { target_id: target_id.clone() },
            None => Classified::Ignore,
        },
        Some(Type::MESSAGE_EDIT) => {
            let (Some(target_id), Some(new)) = (&p.key.id, p.edited_message.as_option()) else {
                return Classified::Ignore;
            };
            let new = new.get_base_message();
            let Some((kind, text)) = kind_and_text(new) else {
                return Classified::Ignore;
            };
            Classified::Edit { target_id: target_id.clone(), kind, text, raw: new.encode_to_vec() }
        }
        _ => Classified::Ignore,
    }
}

fn non_empty(s: &Option<String>) -> Option<String> {
    s.as_ref().filter(|s| !s.is_empty()).cloned()
}

/// Kind and body/caption of a base (already unwrapped) message; `None` when it carries no
/// renderable content.
fn kind_and_text(base: &wa::Message) -> Option<(MsgKind, Option<String>)> {
    if let Some(text) = &base.conversation {
        return Some((MsgKind::Text, Some(text.clone())));
    }
    if let Some(m) = base.extended_text_message.as_option() {
        return Some((MsgKind::Text, m.text.clone()));
    }
    if let Some(m) = base.image_message.as_option() {
        return Some((MsgKind::Image, non_empty(&m.caption)));
    }
    if let Some(m) = base.video_message.as_option().or_else(|| base.ptv_message.as_option()) {
        return Some((MsgKind::Video, non_empty(&m.caption)));
    }
    if let Some(m) = base.audio_message.as_option() {
        let kind = if m.ptt == Some(true) { MsgKind::Voice } else { MsgKind::Audio };
        return Some((kind, None));
    }
    if let Some(m) = base.document_message.as_option() {
        return Some((MsgKind::Document, non_empty(&m.caption).or_else(|| non_empty(&m.file_name))));
    }
    if base.sticker_message.is_set() {
        return Some((MsgKind::Sticker, None));
    }
    None
}

/// A message whose only content is key distribution / context metadata.
fn is_envelope_only(base: &wa::Message) -> bool {
    let mut rest = base.clone();
    rest.sender_key_distribution_message = Default::default();
    rest.fast_ratchet_key_sender_key_distribution_message = Default::default();
    rest.message_context_info = Default::default();
    rest == wa::Message::default()
}

/// Messages that only describe other messages (album headers, shared-history notices,
/// placeholders); the messages they describe are shown on their own.
fn is_plumbing(base: &wa::Message) -> bool {
    base.album_message.is_set()
        || base.message_history_bundle.is_set()
        || base.message_history_notice.is_set()
        || base.placeholder_message.is_set()
}

const VIEW_ONCE_LABEL: &str = "📷 View once message";

/// Non-empty parts joined by newlines.
fn lines<'a>(parts: impl IntoIterator<Item = Option<&'a str>>) -> String {
    parts
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn some_str(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// A readable one-liner for message types without a dedicated bubble (location, contact,
/// poll, event, call, group invite, business templates and buttons).
fn unsupported_label(base: &wa::Message) -> Option<String> {
    if let Some(m) = base.location_message.as_option() {
        return Some(lines([Some("📍 Location"), some_str(&m.name), some_str(&m.address)]));
    }
    if let Some(m) = base.live_location_message.as_option() {
        return Some(lines([Some("📍 Location"), some_str(&m.caption)]));
    }
    if let Some(m) = base.contact_message.as_option() {
        return Some(format!("👤 {}", some_str(&m.display_name).unwrap_or("Contact")));
    }
    if let Some(m) = base.contacts_array_message.as_option() {
        let names = m
            .contacts
            .iter()
            .filter_map(|c| some_str(&c.display_name))
            .collect::<Vec<_>>()
            .join(", ");
        let name = some_str(&m.display_name).unwrap_or(if names.is_empty() { "Contacts" } else { &names });
        return Some(format!("👤 {name}"));
    }
    let poll = base
        .poll_creation_message
        .as_option()
        .or_else(|| base.poll_creation_message_v2.as_option())
        .or_else(|| base.poll_creation_message_v3.as_option())
        .or_else(|| base.poll_creation_message_v5.as_option())
        .or_else(|| base.poll_creation_message_v6.as_option());
    if let Some(m) = poll {
        return Some(format!("📊 {}", some_str(&m.name).unwrap_or("Poll")));
    }
    if let Some(m) = base.event_message.as_option() {
        return Some(format!("📅 {}", some_str(&m.name).unwrap_or("Event")));
    }
    if let Some(m) = base.event_invite_message.as_option() {
        return Some(format!("📅 {}", some_str(&m.event_title).unwrap_or("Event")));
    }
    if base.call_log_messsage.is_set() {
        return Some("📞 Call".to_owned());
    }
    if let Some(m) = base.group_invite_message.as_option() {
        return Some(format!("Group invite: {}", some_str(&m.group_name).unwrap_or("group")));
    }
    if let Some(m) = base.template_message.as_option() {
        let t = m.hydrated_template.as_option()?;
        let title = match &t.title {
            Some(wa::message::template_message::hydrated_four_row_template::Title::HydratedTitleText(
                title,
            )) => Some(title.as_str()),
            _ => None,
        };
        let text = lines([title, some_str(&t.hydrated_content_text)]);
        return (!text.is_empty()).then_some(text);
    }
    if let Some(m) = base.buttons_message.as_option() {
        return Some(lines([some_str(&m.content_text)])).filter(|t| !t.is_empty());
    }
    if let Some(m) = base.list_message.as_option() {
        return Some(lines([some_str(&m.title), some_str(&m.description)])).filter(|t| !t.is_empty());
    }
    if let Some(m) = base.interactive_message.as_option() {
        let body = m.body.as_option().and_then(|b| some_str(&b.text));
        let title = m.header.as_option().and_then(|h| some_str(&h.title));
        return Some(lines([title, body])).filter(|t| !t.is_empty());
    }
    if let Some(m) = base.buttons_response_message.as_option() {
        return match &m.response {
            Some(wa::message::buttons_response_message::Response::SelectedDisplayText(t)) => {
                Some(t.clone()).filter(|t| !t.is_empty())
            }
            _ => None,
        };
    }
    if let Some(m) = base.list_response_message.as_option() {
        return Some(lines([some_str(&m.title)])).filter(|t| !t.is_empty());
    }
    None
}

/// (quoted id, quoted sender, quoted preview) from the reply context, if any.
fn quote_of(base: &wa::Message) -> (Option<String>, Option<String>, Option<String>) {
    let Some(ci) = base.context_info() else { return (None, None, None) };
    let Some(id) = ci.stanza_id.clone() else { return (None, None, None) };
    let quoted_preview = ci.quoted_message.as_option().and_then(|q| {
        let q = q.get_base_message();
        q.text_content()
            .or_else(|| q.get_caption())
            .filter(|t| !t.is_empty())
            .map(|t| t.chars().take(100).collect())
            .or_else(|| {
                kind_and_text(q)
                    .map(|(kind, _)| preview(kind, None))
                    .filter(|p| !p.is_empty())
                    .or_else(|| unsupported_label(q))
            })
    });
    (Some(id), ci.participant.clone(), quoted_preview)
}

fn wants_auto_download(item: &Classified, msg: &wa::Message) -> bool {
    let Classified::Content(row) = item else { return false };
    let base = msg.get_base_message();
    let len = match row.kind {
        Some(MsgKind::Image) => base.image_message.file_length,
        Some(MsgKind::Voice) => base.audio_message.file_length,
        Some(MsgKind::Sticker) => base.sticker_message.file_length,
        _ => return false,
    };
    len.unwrap_or(0) <= AUTO_DOWNLOAD_MAX
}

// ---------------------------------------------------------------------------------------
// Canonicalization cache
// ---------------------------------------------------------------------------------------

/// `canon` with a per-batch memo, so a history sync does not look the same LID up per message.
struct Canon<'a> {
    b: &'a Backend,
    cache: HashMap<String, String>,
}

impl<'a> Canon<'a> {
    fn new(b: &'a Backend) -> Self {
        Self { b, cache: HashMap::new() }
    }

    async fn jid(&mut self, j: &Jid) -> String {
        let key = j.to_string();
        if let Some(v) = self.cache.get(&key) {
            return v.clone();
        }
        let v = canon(self.b, j).await.to_string();
        self.cache.insert(key, v.clone());
        v
    }

    /// Canonical form of a JID string; unparsable input is returned unchanged.
    async fn raw(&mut self, s: &str) -> String {
        match s.parse::<Jid>() {
            Ok(j) => self.jid(&j).await,
            Err(_) => s.to_owned(),
        }
    }

    async fn quote(&mut self, item: &mut Classified) {
        if let Classified::Content(row) = item
            && let Some(q) = row.quoted_sender.take()
        {
            row.quoted_sender = Some(self.raw(&q).await);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Applying classified messages to the store (shared by live and history paths)
// ---------------------------------------------------------------------------------------

struct Prepared {
    chat: String,
    id: String,
    sender: String,
    sender_raw: String,
    from_me: bool,
    ts: i64,
    item: Classified,
    auto_download: bool,
}

struct Applied {
    chat: String,
    id: String,
    sender: String,
    from_me: bool,
    auto_download: bool,
    /// Set when a new visible row was inserted (not a duplicate, not an edit/revoke/reaction).
    new: Option<(MsgKind, String)>,
}

fn apply(w: &Writer, p: Prepared, add_unread: bool) -> anyhow::Result<Applied> {
    let Prepared { chat, id, sender, sender_raw, from_me, ts, item, auto_download } = p;
    let new = match item {
        Classified::Content(mut row) => {
            row.chat = chat;
            row.id = id;
            row.sender = sender;
            row.sender_raw = sender_raw;
            row.from_me = from_me;
            row.ts = ts;
            let kind = row.kind.unwrap_or(MsgKind::Unsupported);
            let pv = preview(kind, row.text.as_deref());
            if kind == MsgKind::Sticker
                && let Some(raw) = row.raw.as_deref()
                && let Err(e) = super::stickers::record_message(w, raw, row.ts)
            {
                log::warn!("could not record sticker of {}/{}: {e:#}", row.chat, row.id);
            }
            let inserted = w.insert_message(&row, &pv, add_unread)?;
            if !inserted && from_me && row.status > STATUS_SENT {
                // Re-delivered history of a known message: only ever upgrade its ticks.
                w.set_status(&row.chat, std::slice::from_ref(&row.id), row.status)?;
            }
            return Ok(Applied {
                chat: row.chat,
                id: row.id,
                sender: row.sender,
                from_me,
                auto_download,
                new: inserted.then_some((kind, pv)),
            });
        }
        Classified::Edit { target_id, kind, text, raw } => {
            let pv = preview(kind, text.as_deref());
            w.apply_edit(&chat, &target_id, text.as_deref(), Some(&raw), &pv)?;
            None
        }
        Classified::Revoke { target_id } => {
            w.apply_revoke(&chat, &target_id, DELETED_PREVIEW)?;
            None
        }
        Classified::Reaction { target_id, emoji } => {
            w.set_reaction(&chat, &target_id, &sender, &emoji)?;
            // A removal changes nothing visible in the chat list.
            if !emoji.is_empty()
                && let Some(target) = w.get_message(&chat, &target_id)?
            {
                let pv = reaction_preview(&target, &emoji, from_me);
                w.set_preview_if_newest(&chat, ts, &pv)?;
            }
            None
        }
        Classified::Ignore => None,
    };
    Ok(Applied { chat, id, sender, from_me, auto_download, new })
}

/// Chat-list line for a reaction: `Reacted 😂 to: "text"` / `You reacted 😂 to: "text"`.
fn reaction_preview(target: &MessageRow, emoji: &str, from_me: bool) -> String {
    let what = match target.text.as_deref().filter(|t| !t.is_empty()) {
        Some(text) => one_line(text, REACTION_TARGET_CHARS),
        None => preview(target.kind.unwrap_or(MsgKind::Text), None),
    };
    let who = if from_me { "You reacted" } else { "Reacted" };
    format!("{who} {emoji} to: \"{what}\"")
}

fn viewing_chat(b: &Backend) -> Option<String> {
    if !b.shared.active.load(Ordering::Relaxed) {
        return None;
    }
    b.shared.open_chat.lock().unwrap().clone()
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Run a quick single-statement write and log failures.
fn write(b: &Backend, f: impl FnOnce(&Writer) -> anyhow::Result<()>) {
    if let Err(e) = b.store.with(f) {
        log::warn!("store write failed: {e:#}");
    }
}

/// `chats.muted_until` from an app-state mute action (seconds, or -1/0 for "no end").
fn mute_until(muted: bool, end: i64) -> i64 {
    if !muted {
        0
    } else if end <= 0 {
        MUTED_FOREVER
    } else if end >= 100_000_000_000 {
        end / 1000
    } else {
        end
    }
}

fn last_seen_text(secs: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(dt) = Local.timestamp_opt(secs, 0).single() else { return String::new() };
    let day = dt.date_naive();
    let today = Local::now().date_naive();
    if day == today {
        format!("last seen today at {}", dt.format("%H:%M"))
    } else if today.pred_opt() == Some(day) {
        format!("last seen yesterday at {}", dt.format("%H:%M"))
    } else {
        format!("last seen {}", dt.format("%d/%m/%y"))
    }
}

// ---------------------------------------------------------------------------------------
// Live messages
// ---------------------------------------------------------------------------------------

struct Notice {
    chat: String,
    title: String,
    body: String,
}

#[derive(Default)]
struct BatchOutcome {
    changed_chats: Vec<String>,
    /// Live: one toast each.
    notices: Vec<Notice>,
    /// Offline drain: folded into one summary toast.
    drained: usize,
    drained_chats: HashSet<String>,
    downloads: Vec<(String, String)>,
    mark_read: Vec<String>,
    /// A sticker message arrived: the picker's recents changed.
    stickers: bool,
}

async fn on_messages(b: &Arc<Backend>, batch: &MessageBatch) {
    let live = batch.origin == BatchOrigin::Live;
    let own = b.own_jid();
    let mut canon = Canon::new(b);

    let mut prepared = Vec::with_capacity(batch.len());
    let mut push_names = Vec::new();
    for m in batch.iter() {
        let src = &m.info.source;
        if !is_ingested_chat(&src.chat) {
            continue;
        }
        let mut item = classify(&m.message);
        if matches!(item, Classified::Ignore) {
            continue;
        }
        let from_me = src.is_from_me;
        let chat = canon.jid(&src.chat).await;
        let sender = match (&own, from_me) {
            (Some(own), true) => own.clone(),
            _ => canon.jid(&src.sender).await,
        };
        canon.quote(&mut item).await;
        if let Classified::Content(row) = &mut item {
            row.status = if from_me { STATUS_SENT } else { STATUS_PENDING };
        }
        if !from_me && !m.info.push_name.is_empty() {
            push_names.push((sender.clone(), m.info.push_name.to_string()));
        }
        prepared.push(Prepared {
            chat,
            id: m.info.id.to_string(),
            sender,
            sender_raw: src.sender.to_non_ad().to_string(),
            from_me,
            ts: m.info.timestamp.as_secs(),
            auto_download: live && wants_auto_download(&item, &m.message),
            item,
        });
    }
    if prepared.is_empty() {
        return;
    }

    let viewing = viewing_chat(b);
    let store = b.store.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        store.tx(|w| {
            for (jid, name) in &push_names {
                w.upsert_push_name(jid, name)?;
            }
            let now = unix_now();
            let mut muted: HashMap<String, bool> = HashMap::new();
            let mut out = BatchOutcome::default();
            for p in prepared {
                let viewed = viewing.as_deref() == Some(p.chat.as_str());
                let incoming_unseen = !p.from_me && !viewed;
                let applied = apply(w, p, incoming_unseen)?;
                if !out.changed_chats.contains(&applied.chat) {
                    out.changed_chats.push(applied.chat.clone());
                }
                let Some((kind, pv)) = applied.new else { continue };
                out.stickers |= kind == MsgKind::Sticker;

                if applied.auto_download {
                    out.downloads.push((applied.chat.clone(), applied.id));
                }
                if applied.from_me {
                    continue;
                }
                if viewed {
                    if !out.mark_read.contains(&applied.chat) {
                        out.mark_read.push(applied.chat.clone());
                    }
                    continue;
                }
                let is_muted = match muted.get(&applied.chat) {
                    Some(m) => *m,
                    None => {
                        let until = w.muted_until(&applied.chat)?;
                        let m = until == MUTED_FOREVER || until > now;
                        muted.insert(applied.chat.clone(), m);
                        m
                    }
                };
                if is_muted {
                    continue;
                }
                if live {
                    let title = w.display_name(&applied.chat)?;
                    let body = if applied.chat.ends_with("@g.us") {
                        format!("{}: {pv}", w.display_name(&applied.sender)?)
                    } else {
                        pv
                    };
                    out.notices.push(Notice { chat: applied.chat, title, body });
                } else {
                    out.drained += 1;
                    out.drained_chats.insert(applied.chat);
                }
            }
            Ok(out)
        })
    })
    .await;

    let out = match outcome {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            log::error!("ingesting messages failed: {e:#}");
            return;
        }
        Err(e) => {
            log::error!("message ingest task failed: {e}");
            return;
        }
    };

    for chat in out.changed_chats {
        b.ui.send(UiEvent::MessagesChanged(chat));
    }
    b.ui.send(UiEvent::ChatsChanged);
    if out.stickers {
        b.ui.send(UiEvent::StickersChanged);
    }

    for n in &out.notices {
        crate::notify::message(&n.chat, &n.title, &n.body);
    }
    if out.drained > 0 {
        crate::notify::summary(out.drained, out.drained_chats.len());
    }
    for (chat, id) in out.downloads {
        b.downloads.request(b, &chat, &id, false);
    }
    for chat in out.mark_read {
        let b = Arc::clone(b);
        tokio::spawn(async move { super::actions::mark_read(&b, &chat).await });
    }
}

// ---------------------------------------------------------------------------------------
// History sync
// ---------------------------------------------------------------------------------------

struct HistMsg {
    id: String,
    from_me: bool,
    participant: Option<String>,
    ts: i64,
    /// Delivery state of an own message as recorded by the phone; `STATUS_SENT` otherwise.
    status: i32,
    item: Classified,
}

/// Own-message state from `WebMessageInfo.status`. Absent or unknown means "sent". Groups
/// show at most delivered ticks, like the live receipt path.
fn history_status(status: Option<wa::web_message_info::Status>, group: bool) -> i32 {
    use wa::web_message_info::Status;
    let mapped = match status {
        Some(Status::ERROR) => STATUS_FAILED,
        Some(Status::PENDING) => STATUS_PENDING,
        Some(Status::DELIVERY_ACK) => STATUS_DELIVERED,
        Some(Status::READ) => STATUS_READ,
        Some(Status::PLAYED) => STATUS_PLAYED,
        _ => STATUS_SENT,
    };
    if group { mapped.min(STATUS_DELIVERED) } else { mapped }
}

struct HistChat {
    jid: Jid,
    name: Option<String>,
    unread: u32,
    marked_unread: bool,
    archived: Option<bool>,
    pinned: Option<u32>,
    mute_end: Option<u64>,
    msgs: Vec<HistMsg>,
}

struct HistoryData {
    chats: Vec<HistChat>,
    pushnames: Vec<(String, String)>,
}

/// Stream-decode a history blob into plain structs. No DB access, no async.
fn decode_history(bytes: &[u8], max_decompressed: u64) -> HistoryData {
    let mut stream = HistorySyncStream::new(bytes, max_decompressed);
    let mut conv = wa::Conversation::default();
    let mut chats = Vec::new();

    loop {
        match stream.next_conversation_into(&mut conv) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                log::warn!("history sync stream aborted: {e}");
                break;
            }
        }
        let jid = match conv.id.parse::<Jid>() {
            Ok(jid) if is_ingested_chat(&jid) => jid,
            Ok(_) => continue,
            Err(e) => {
                log::warn!("history conversation with bad jid {:?}: {e}", conv.id);
                continue;
            }
        };

        let mut msgs = Vec::with_capacity(conv.messages.len());
        for entry in std::mem::take(&mut conv.messages) {
            let Some(info) = entry.message.into_option() else { continue };
            let (Some(id), Some(inner)) = (&info.key.id, info.message.as_option()) else {
                continue;
            };
            let item = classify(inner);
            if matches!(item, Classified::Ignore) {
                continue;
            }
            msgs.push(HistMsg {
                id: id.clone(),
                from_me: info.key.from_me == Some(true),
                participant: info.key.participant.clone().or_else(|| info.participant.clone()),
                ts: info.message_timestamp.and_then(|t| i64::try_from(t).ok()).unwrap_or(0),
                status: history_status(info.status, jid.is_group()),
                item,
            });
        }
        msgs.sort_by_key(|m| m.ts);

        // Only the newest `unread_count` incoming messages stay unread; older history must not
        // trigger read receipts when the chat is opened.
        let unread = conv.unread_count.unwrap_or(0);
        let mut left = unread;
        for m in msgs.iter_mut().rev() {
            if let Classified::Content(row) = &mut m.item {
                row.status = if !m.from_me && left > 0 {
                    left -= 1;
                    STATUS_PENDING
                } else if m.from_me {
                    m.status
                } else {
                    STATUS_SENT
                };
            }
        }

        chats.push(HistChat {
            jid,
            name: conv.name.take().filter(|n| !n.is_empty()),
            unread,
            marked_unread: conv.marked_as_unread == Some(true),
            archived: conv.archived,
            pinned: conv.pinned,
            mute_end: conv.mute_end_time,
            msgs,
        });
    }

    if stream.skipped_conversations() > 0 {
        log::warn!("history sync skipped {} undecodable conversations", stream.skipped_conversations());
    }
    let pushnames = match stream.remainder() {
        Ok(rest) => rest
            .pushnames
            .into_iter()
            .filter_map(|p| Some((p.id?, p.pushname?)))
            .filter(|(id, name)| !id.is_empty() && !name.is_empty())
            .collect(),
        Err(e) => {
            log::warn!("history sync trailer undecodable: {e}");
            Vec::new()
        }
    };
    HistoryData { chats, pushnames }
}

struct ChatWrite {
    chat: String,
    is_group: bool,
    name: Option<String>,
    unread: u32,
    marked_unread: bool,
    archived: Option<bool>,
    pinned: Option<u32>,
    mute_end: Option<u64>,
    items: Vec<Prepared>,
}

async fn on_history(b: &Arc<Backend>, lazy: &LazyHistorySync) {
    let bytes = lazy.compressed_bytes().clone();
    let size = lazy.decompressed_size() as u64;
    let progress = lazy.progress().unwrap_or(0);

    let data = match tokio::task::spawn_blocking(move || decode_history(&bytes, size)).await {
        Ok(data) => data,
        Err(e) => {
            log::error!("history decode task failed: {e}");
            return;
        }
    };

    let own = b.own_jid();
    let mut canon = Canon::new(b);
    let mut writes = Vec::with_capacity(data.chats.len());
    for hc in data.chats {
        let is_group = hc.jid.is_group();
        let chat = canon.jid(&hc.jid).await;
        let mut items = Vec::with_capacity(hc.msgs.len());
        for m in hc.msgs {
            // Group refs need the participant exactly as addressed (may be our LID), so prefer
            // it over the own PN even for own messages.
            let sender_raw = if is_group && let Some(p) = m.participant.filter(|p| !p.is_empty()) {
                p
            } else if m.from_me {
                own.clone().unwrap_or_default()
            } else if is_group {
                String::new()
            } else {
                hc.jid.to_non_ad().to_string()
            };
            let sender = if let (true, Some(own)) = (m.from_me, &own) {
                own.clone()
            } else if sender_raw.is_empty() {
                chat.clone()
            } else {
                canon.raw(&sender_raw).await
            };
            let mut item = m.item;
            canon.quote(&mut item).await;
            items.push(Prepared {
                chat: chat.clone(),
                id: m.id,
                sender,
                sender_raw,
                from_me: m.from_me,
                ts: m.ts,
                item,
                auto_download: false,
            });
        }
        writes.push(ChatWrite {
            chat,
            is_group,
            name: hc.name,
            unread: hc.unread,
            marked_unread: hc.marked_unread,
            archived: hc.archived,
            pinned: hc.pinned,
            mute_end: hc.mute_end,
            items,
        });
    }
    let mut pushnames = Vec::with_capacity(data.pushnames.len());
    for (id, name) in data.pushnames {
        pushnames.push((canon.raw(&id).await, name));
    }

    adopt_own_push_name(b, own.as_deref(), &pushnames).await;

    let store = b.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        store.tx(|w| {
            for c in writes {
                w.ensure_chat(&c.chat)?;
                if c.is_group
                    && let Some(name) = &c.name
                {
                    w.set_group_name(&c.chat, name)?;
                }
                for p in c.items {
                    apply(w, p, false)?;
                }
                w.set_unread(&c.chat, i64::from(c.unread))?;
                if c.marked_unread && c.unread == 0 {
                    w.mark_chat_unread(&c.chat)?;
                }
                if let Some(archived) = c.archived {
                    w.set_archived(&c.chat, archived)?;
                }
                if let Some(pinned) = c.pinned {
                    w.set_pinned(&c.chat, i64::from(pinned))?;
                }
                if let Some(end) = c.mute_end {
                    let end = i64::try_from(end).unwrap_or(-1);
                    w.set_muted_until(&c.chat, mute_until(end != 0, end))?;
                }
            }
            for (jid, name) in &pushnames {
                w.upsert_push_name(jid, name)?;
            }
            Ok(())
        })
    })
    .await;

    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::error!("history sync write failed: {e:#}"),
        Err(e) => log::error!("history write task failed: {e}"),
    }

    if let Some(open) = viewing_chat(b) {
        b.ui.send(UiEvent::MessagesChanged(open));
    }
    b.ui.send(UiEvent::SyncProgress(progress));
    b.ui.send(UiEvent::ChatsChanged);
    b.ui.send(UiEvent::StickersChanged);
}

/// The library learns the own push name from the history sync only when the entry is keyed
/// by the phone-number JID. If it is missing or arrived under another form of our identity,
/// take it from the canonicalized entries and give it to the client locally (no server write).
async fn adopt_own_push_name(b: &Arc<Backend>, own: Option<&str>, pushnames: &[(String, String)]) {
    let Some(own) = own else { return };
    if !b.client.push_name().is_empty() {
        return;
    }
    let Some((_, name)) = pushnames.iter().find(|(id, name)| id == own && name != "-") else {
        return;
    };
    log::info!("adopting the own push name from the history sync");
    b.client
        .persistence_manager()
        .process_command(DeviceCommand::SetPushName(name.clone()))
        .await;
    presence::on_push_name_known(b);
}

// ---------------------------------------------------------------------------------------
// One-time content backfill
// ---------------------------------------------------------------------------------------

const BACKFILL_FLAG: &str = "content_backfill_v1";
const BACKFILL_BATCH: usize = 500;

/// Rows stored before `forwarded` and the descriptive labels existed are re-derived from
/// their stored proto, once. Returns whether anything changed.
pub fn backfill_content(store: &crate::store::Store) -> anyhow::Result<bool> {
    let statuses = backfill_status(store)?;
    if store.with(|w| w.get_meta(BACKFILL_FLAG))?.is_some() {
        return Ok(statuses);
    }
    let mut after = 0;
    let mut changed = statuses;
    loop {
        let batch = store.with(|w| w.rows_with_raw(after, BACKFILL_BATCH))?;
        let Some(last) = batch.last() else { break };
        after = last.rowid;
        store.tx(|w| {
            for old in &batch {
                let Ok(msg) = wa::Message::decode_from_slice(&old.raw) else { continue };
                let Classified::Content(new) = classify(&msg) else { continue };
                let kind = new.kind.unwrap_or(MsgKind::Unsupported);
                let relabel = old.kind == MsgKind::Unsupported
                    && (kind != MsgKind::Unsupported || new.text != old.text);
                if !relabel && new.forwarded == old.forwarded {
                    continue;
                }
                let (kind, text) =
                    if relabel { (kind, new.text.as_deref()) } else { (old.kind, old.text.as_deref()) };
                w.set_content(&old.chat, &old.id, kind, text, new.forwarded)?;
                if relabel && let Some(row) = w.get_message(&old.chat, &old.id)? {
                    w.set_preview_if_newest(&old.chat, row.ts, &preview(kind, text))?;
                }
                changed = true;
            }
            Ok(())
        })?;
    }
    store.with(|w| w.set_meta(BACKFILL_FLAG, "1"))?;
    Ok(changed)
}

const STICKER_BACKFILL_FLAG: &str = "sticker_backfill_v1";

/// Fill the `stickers` table from the stored sticker messages, once: the proto of every
/// kind-Sticker row (oldest first, so the newest reference wins) plus the already
/// downloaded files. Files are read outside the write transaction. Returns whether
/// anything was added.
pub fn backfill_stickers(store: &crate::store::Store) -> anyhow::Result<bool> {
    use super::stickers::{self, WebpInfo};

    if store.with(|w| w.get_meta(STICKER_BACKFILL_FLAG))?.is_some() {
        return Ok(false);
    }
    let rows = store.with(|w| w.sticker_message_rows())?;
    let files: Vec<Option<WebpInfo>> = rows
        .iter()
        .map(|row| {
            let path = row.media_path.as_deref()?;
            std::fs::read(path).ok().map(|bytes| stickers::inspect_webp(&bytes))
        })
        .collect();
    let added = store.tx(|w| {
        let mut added = 0usize;
        let mut located = Vec::new();
        for (row, info) in rows.iter().zip(&files) {
            let (raw, path) = (&row.raw, &row.media_path);
            if let Err(e) = stickers::record_message(w, raw, row.ts) {
                log::warn!("sticker backfill skipped a row: {e:#}");
                continue;
            }
            added += 1;
            if let (Some(path), Some(info)) = (path, info)
                && let Some(key) = wa::Message::decode_from_slice(raw)
                    .ok()
                    .and_then(|m| m.get_base_message().sticker_message.as_option().and_then(stickers::entry_from_sticker))
                    .map(|e| e.key)
            {
                located.push((key, path, info));
            }
        }
        // After every proto is in: a later sighting replaces the proto the file info corrects.
        for (key, path, info) in located {
            stickers::apply_file_info(w, &key, std::path::Path::new(path), info)?;
        }
        w.set_meta(STICKER_BACKFILL_FLAG, "1")?;
        Ok(added)
    })?;
    log::info!("sticker backfill: {added} sticker messages indexed");
    Ok(added > 0)
}

/// Favorites synced from the phone (`favoriteSticker`, a `Set` carrying `isFavorite`).
fn on_favorite_sticker(b: &Arc<Backend>, u: &FavoriteStickerUpdate) {
    use super::stickers;

    let Some(key) = stickers::key_of_filehash(&u.filehash) else {
        log::warn!("favorite sticker update with a malformed filehash ({})", stickers::describe_filehash(&u.filehash));
        return;
    };
    let favorite = u.action.is_favorite == Some(true);
    // A favorite of a sticker never seen in a message needs its media reference.
    let entry = favorite.then(|| stickers::entry_from_favorite(&u.filehash, &u.action)).flatten();
    if favorite && entry.is_none() {
        let known = b.store.with(|w| w.sticker(&key)).ok().flatten().is_some();
        if !known {
            log::warn!("favorite sticker update without a media reference; ignored");
            return;
        }
    }
    write(b, |w| w.set_sticker_favorite(&key, favorite, entry.as_ref().map(|e| e.raw.as_slice())));
    b.ui.send(UiEvent::StickersChanged);
}

/// The phone dropped a sticker from its recents (`removeRecentSticker`).
fn on_remove_recent_sticker(b: &Arc<Backend>, u: &RemoveRecentStickerUpdate) {
    let Some(key) = super::stickers::key_of_filehash(&u.filehash) else { return };
    let sent_ts = u.action.last_sticker_sent_ts.map(super::stickers::unix_seconds);
    write(b, |w| w.remove_recent_sticker(&key, sent_ts));
    b.ui.send(UiEvent::StickersChanged);
}

const STATUS_BACKFILL_FLAG: &str = "status_backfill_v1";

/// History used to store every own message as merely "sent", and the real state is not in
/// the stored proto. Infer it once: a DM message the peer answered later was read; anything
/// else older than an hour was delivered. One transaction, one UPDATE per rule.
fn backfill_status(store: &crate::store::Store) -> anyhow::Result<bool> {
    if store.with(|w| w.get_meta(STATUS_BACKFILL_FLAG))?.is_some() {
        return Ok(false);
    }
    let now = unix_now();
    let (read, delivered) = store.tx(|w| {
        let counts = w.backfill_own_status(now)?;
        w.set_meta(STATUS_BACKFILL_FLAG, "1")?;
        Ok(counts)
    })?;
    log::info!("status backfill: {read} messages read, {delivered} delivered");
    Ok(read + delivered > 0)
}

// ---------------------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------------------

async fn on_receipt(b: &Arc<Backend>, r: &Receipt) {
    if !is_ingested_chat(&r.source.chat) {
        return;
    }
    let chat_jid = canon(b, &r.source.chat).await;
    let chat = chat_jid.to_string();

    if r.r#type == ReceiptType::ReadSelf {
        write(b, |w| w.mark_incoming_read(&chat));
        b.ui.send(UiEvent::ChatsChanged);
        return;
    }

    // Groups show at most delivered ticks: no per-participant read tracking.
    let dm = !chat_jid.is_group();
    let status = match r.r#type {
        ReceiptType::Delivered => STATUS_DELIVERED,
        ReceiptType::Read if dm => STATUS_READ,
        ReceiptType::Played if dm => STATUS_PLAYED,
        _ => return,
    };
    let ids: Vec<String> = r.message_ids.iter().map(|id| id.as_str().to_owned()).collect();
    let changed = match b.store.with(|w| w.set_status(&chat, &ids, status)) {
        Ok(n) => n,
        Err(e) => {
            log::warn!("store write failed: {e:#}");
            return;
        }
    };
    // Group receipts arrive once per participant; most change nothing after the first.
    if changed > 0 {
        b.ui.send(UiEvent::MessagesChanged(chat));
        // The chat list shows the latest message's ticks too.
        b.ui.send(UiEvent::ChatsChanged);
    }
}

// ---------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn text_message(s: &str) -> wa::Message {
        let mut m = wa::Message::default();
        m.conversation = Some(s.to_owned());
        m
    }

    fn content(msg: &wa::Message) -> MessageRow {
        match classify(msg) {
            Classified::Content(row) => row,
            other => panic!("expected Content, got {other:?}"),
        }
    }

    #[test]
    fn plain_text() {
        let row = content(&text_message("hi"));
        assert_eq!(row.kind, Some(MsgKind::Text));
        assert_eq!(row.text.as_deref(), Some("hi"));
        assert_eq!(row.quoted_id, None);
        assert!(row.raw.is_some());
    }

    #[test]
    fn extended_text_with_quote() {
        let mut ci = wa::ContextInfo::default();
        ci.stanza_id = Some("Q1".into());
        ci.participant = Some("123@s.whatsapp.net".into());
        ci.quoted_message = MessageField::some(text_message("orig"));
        let mut ext = wa::message::ExtendedTextMessage::default();
        ext.text = Some("reply".into());
        ext.context_info = MessageField::some(ci);
        let mut m = wa::Message::default();
        m.extended_text_message = MessageField::some(ext);

        let row = content(&m);
        assert_eq!(row.kind, Some(MsgKind::Text));
        assert_eq!(row.text.as_deref(), Some("reply"));
        assert_eq!(row.quoted_id.as_deref(), Some("Q1"));
        assert_eq!(row.quoted_sender.as_deref(), Some("123@s.whatsapp.net"));
        assert_eq!(row.quoted_preview.as_deref(), Some("orig"));
    }

    #[test]
    fn image_with_caption() {
        let mut img = wa::message::ImageMessage::default();
        img.caption = Some("cap".into());
        let mut m = wa::Message::default();
        m.image_message = MessageField::some(img);

        let row = content(&m);
        assert_eq!(row.kind, Some(MsgKind::Image));
        assert_eq!(row.text.as_deref(), Some("cap"));
    }

    #[test]
    fn ptt_audio_is_voice() {
        let mut audio = wa::message::AudioMessage::default();
        audio.ptt = Some(true);
        let mut m = wa::Message::default();
        m.audio_message = MessageField::some(audio);
        assert_eq!(content(&m).kind, Some(MsgKind::Voice));

        let mut m = wa::Message::default();
        m.audio_message = MessageField::some(wa::message::AudioMessage::default());
        assert_eq!(content(&m).kind, Some(MsgKind::Audio));
    }

    #[test]
    fn reaction() {
        let mut key = wa::MessageKey::default();
        key.id = Some("M1".into());
        let mut r = wa::message::ReactionMessage::default();
        r.key = MessageField::some(key);
        r.text = Some("👍".into());
        let mut m = wa::Message::default();
        m.reaction_message = MessageField::some(r);

        match classify(&m) {
            Classified::Reaction { target_id, emoji } => {
                assert_eq!(target_id, "M1");
                assert_eq!(emoji, "👍");
            }
            other => panic!("expected Reaction, got {other:?}"),
        }
    }

    fn protocol(kind: wa::message::protocol_message::Type, id: &str) -> wa::message::ProtocolMessage {
        let mut key = wa::MessageKey::default();
        key.id = Some(id.into());
        let mut p = wa::message::ProtocolMessage::default();
        p.r#type = Some(kind);
        p.key = MessageField::some(key);
        p
    }

    #[test]
    fn revoke() {
        use wa::message::protocol_message::Type;
        let mut m = wa::Message::default();
        m.protocol_message = MessageField::some(protocol(Type::REVOKE, "M1"));
        match classify(&m) {
            Classified::Revoke { target_id } => assert_eq!(target_id, "M1"),
            other => panic!("expected Revoke, got {other:?}"),
        }
    }

    #[test]
    fn edit_direct_and_wrapped() {
        use wa::message::protocol_message::Type;
        let mut p = protocol(Type::MESSAGE_EDIT, "M1");
        p.edited_message = MessageField::some(text_message("new"));
        let mut direct = wa::Message::default();
        direct.protocol_message = MessageField::some(p);

        // Real edits arrive inside an `edited_message` future-proof wrapper.
        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = MessageField::some(wa::Message::default());
        wrapper.message.get_or_insert_default().protocol_message =
            direct.protocol_message.clone();
        let mut wrapped = wa::Message::default();
        wrapped.edited_message = MessageField::some(wrapper);

        for m in [&direct, &wrapped] {
            match classify(m) {
                Classified::Edit { target_id, kind, text, raw } => {
                    assert_eq!(target_id, "M1");
                    assert_eq!(kind, MsgKind::Text);
                    assert_eq!(text.as_deref(), Some("new"));
                    assert!(!raw.is_empty());
                }
                other => panic!("expected Edit, got {other:?}"),
            }
        }
    }

    #[test]
    fn plumbing_is_ignored_and_unknown_is_unsupported() {
        use wa::message::protocol_message::Type;
        let mut m = wa::Message::default();
        m.protocol_message =
            MessageField::some(protocol(Type::HISTORY_SYNC_NOTIFICATION, "X"));
        assert!(matches!(classify(&m), Classified::Ignore));

        let mut m = wa::Message::default();
        m.sender_key_distribution_message =
            MessageField::some(wa::message::SenderKeyDistributionMessage::default());
        assert!(matches!(classify(&m), Classified::Ignore));

        // Unknown content is still shown, as a generic placeholder.
        let mut m = wa::Message::default();
        let mut call = wa::message::Call::default();
        call.call_reason = Some("x".into());
        m.call = MessageField::some(call);
        let row = content(&m);
        assert_eq!(row.kind, Some(MsgKind::Unsupported));
        assert_eq!(row.text, None);
        assert_eq!(preview(MsgKind::Unsupported, row.text.as_deref()), "Unsupported message");
    }

    #[test]
    fn describes_messages_without_a_bubble() {
        fn label(m: &wa::Message) -> String {
            let row = content(m);
            assert_eq!(row.kind, Some(MsgKind::Unsupported));
            row.text.expect("a label")
        }

        let mut loc = wa::message::LocationMessage::default();
        loc.degrees_latitude = Some(48.85);
        let mut m = wa::Message::default();
        m.location_message = MessageField::some(loc.clone());
        assert_eq!(label(&m), "📍 Location");
        loc.name = Some("Eiffel Tower".into());
        loc.address = Some("Champ de Mars".into());
        m.location_message = MessageField::some(loc);
        assert_eq!(label(&m), "📍 Location\nEiffel Tower\nChamp de Mars");
        assert_eq!(
            preview(MsgKind::Unsupported, Some(&label(&m))),
            "📍 Location Eiffel Tower Champ de Mars"
        );

        let mut contact = wa::message::ContactMessage::default();
        contact.display_name = Some("Ana".into());
        let mut m = wa::Message::default();
        m.contact_message = MessageField::some(contact.clone());
        assert_eq!(label(&m), "👤 Ana");

        let mut array = wa::message::ContactsArrayMessage::default();
        array.contacts = vec![contact];
        let mut m = wa::Message::default();
        m.contacts_array_message = MessageField::some(array.clone());
        assert_eq!(label(&m), "👤 Ana");
        array.display_name = Some("2 contacts".into());
        m.contacts_array_message = MessageField::some(array);
        assert_eq!(label(&m), "👤 2 contacts");

        let mut poll = wa::message::PollCreationMessage::default();
        poll.name = Some("Guerra ?".into());
        for v3 in [false, true] {
            let mut m = wa::Message::default();
            if v3 {
                m.poll_creation_message_v3 = MessageField::some(poll.clone());
            } else {
                m.poll_creation_message = MessageField::some(poll.clone());
            }
            assert_eq!(label(&m), "📊 Guerra ?");
        }

        let mut event = wa::message::EventMessage::default();
        event.name = Some("Cumple".into());
        let mut m = wa::Message::default();
        m.event_message = MessageField::some(event);
        assert_eq!(label(&m), "📅 Cumple");

        let mut invite = wa::message::GroupInviteMessage::default();
        invite.group_name = Some("Familia".into());
        let mut m = wa::Message::default();
        m.group_invite_message = MessageField::some(invite);
        assert_eq!(label(&m), "Group invite: Familia");

        let mut m = wa::Message::default();
        m.call_log_messsage = MessageField::some(wa::message::CallLogMessage::default());
        assert_eq!(label(&m), "📞 Call");

        let mut buttons = wa::message::ButtonsMessage::default();
        buttons.content_text = Some("¿Cómo te ayudamos?".into());
        let mut m = wa::Message::default();
        m.buttons_message = MessageField::some(buttons);
        assert_eq!(label(&m), "¿Cómo te ayudamos?");

        let mut list = wa::message::ListMessage::default();
        list.description = Some("Selecciona una fecha".into());
        let mut m = wa::Message::default();
        m.list_message = MessageField::some(list);
        assert_eq!(label(&m), "Selecciona una fecha");

        let mut body = wa::message::interactive_message::Body::default();
        body.text = Some("Hola".into());
        let mut interactive = wa::message::InteractiveMessage::default();
        interactive.body = MessageField::some(body);
        let mut m = wa::Message::default();
        m.interactive_message = MessageField::some(interactive);
        assert_eq!(label(&m), "Hola");
    }

    #[test]
    fn view_once_hides_the_media() {
        let mut img = wa::message::ImageMessage::default();
        img.view_once = Some(true);
        let mut m = wa::Message::default();
        m.image_message = MessageField::some(img);
        let row = content(&m);
        assert_eq!(row.kind, Some(MsgKind::Unsupported));
        assert_eq!(row.text.as_deref(), Some("📷 View once message"));
    }

    #[test]
    fn album_and_history_notices_are_plumbing() {
        let mut m = wa::Message::default();
        m.album_message = MessageField::some(wa::message::AlbumMessage::default());
        assert!(matches!(classify(&m), Classified::Ignore));
        let mut m = wa::Message::default();
        m.message_history_notice =
            MessageField::some(wa::message::MessageHistoryNotice::default());
        assert!(matches!(classify(&m), Classified::Ignore));
    }

    #[test]
    fn forwarded_flag_comes_from_the_context_info() {
        let forwarded = |ci: bool| {
            let mut c = wa::ContextInfo::default();
            c.is_forwarded = Some(ci);
            c
        };
        let mut ext = wa::message::ExtendedTextMessage::default();
        ext.text = Some("fwd".into());
        ext.context_info = MessageField::some(forwarded(true));
        let mut m = wa::Message::default();
        m.extended_text_message = MessageField::some(ext);
        assert!(content(&m).forwarded);

        let mut img = wa::message::ImageMessage::default();
        img.context_info = MessageField::some(forwarded(true));
        let mut m = wa::Message::default();
        m.image_message = MessageField::some(img);
        assert!(content(&m).forwarded);

        let mut img = wa::message::ImageMessage::default();
        img.context_info = MessageField::some(forwarded(false));
        let mut m = wa::Message::default();
        m.image_message = MessageField::some(img);
        assert!(!content(&m).forwarded);
        assert!(!content(&text_message("plain")).forwarded);
    }

    fn row_with(kind: MsgKind, text: Option<&str>) -> MessageRow {
        MessageRow { kind: Some(kind), text: text.map(Into::into), ..Default::default() }
    }

    #[test]
    fn backfill_relabels_old_rows_once() {
        let dir = std::env::temp_dir().join(format!("walite-backfill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Store::open(&dir.join("chats.db")).unwrap();

        let mut loc = wa::message::LocationMessage::default();
        loc.name = Some("Home".into());
        let mut m = wa::Message::default();
        m.location_message = MessageField::some(loc);
        let mut fwd_ctx = wa::ContextInfo::default();
        fwd_ctx.is_forwarded = Some(true);
        let mut ext = wa::message::ExtendedTextMessage::default();
        ext.text = Some("fwd".into());
        ext.context_info = MessageField::some(fwd_ctx);
        let mut f = wa::Message::default();
        f.extended_text_message = MessageField::some(ext);

        let chat = "1@s.whatsapp.net";
        store
            .tx(|w| {
                for (id, kind, text, msg, ts) in [
                    ("L", MsgKind::Unsupported, None, &m, 10),
                    ("F", MsgKind::Text, Some("fwd".to_owned()), &f, 5),
                ] {
                    let row = MessageRow {
                        chat: chat.into(),
                        id: id.into(),
                        sender: chat.into(),
                        sender_raw: chat.into(),
                        ts,
                        kind: Some(kind),
                        text,
                        raw: Some(msg.encode_to_vec()),
                        ..Default::default()
                    };
                    w.insert_message(&row, "Unsupported message", false)?;
                }
                Ok(())
            })
            .unwrap();

        assert!(backfill_content(&store).unwrap());
        let (l, f) = store
            .with(|w| Ok((w.get_message(chat, "L")?.unwrap(), w.get_message(chat, "F")?.unwrap())))
            .unwrap();
        assert_eq!(l.text.as_deref(), Some("📍 Location\nHome"));
        assert!(!l.forwarded);
        assert!(f.forwarded);
        // Done once: the flag stops a second pass.
        assert!(!backfill_content(&store).unwrap());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_status_mapping() {
        use wa::web_message_info::Status;
        assert_eq!(history_status(None, false), STATUS_SENT);
        assert_eq!(history_status(Some(Status::SERVER_ACK), false), STATUS_SENT);
        assert_eq!(history_status(Some(Status::DELIVERY_ACK), false), STATUS_DELIVERED);
        assert_eq!(history_status(Some(Status::READ), false), STATUS_READ);
        assert_eq!(history_status(Some(Status::PLAYED), false), STATUS_PLAYED);
        assert_eq!(history_status(Some(Status::ERROR), false), STATUS_FAILED);
        assert_eq!(history_status(Some(Status::PENDING), false), STATUS_PENDING);
        // Groups never show blue ticks.
        assert_eq!(history_status(Some(Status::READ), true), STATUS_DELIVERED);
        assert_eq!(history_status(Some(Status::SERVER_ACK), true), STATUS_SENT);
    }

    #[test]
    fn redelivered_history_only_upgrades_status() {
        let dir = std::env::temp_dir().join(format!("walite-hist-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Store::open(&dir.join("chats.db")).unwrap();
        let prepared = |status| {
            let mut item = content(&text_message("hi"));
            item.status = status;
            Prepared {
                chat: "1@s.whatsapp.net".into(),
                id: "M".into(),
                sender: "me@s.whatsapp.net".into(),
                sender_raw: "me@s.whatsapp.net".into(),
                from_me: true,
                ts: 100,
                item: Classified::Content(item),
                auto_download: false,
            }
        };
        let status = |store: &crate::store::Store| {
            store.with(|w| Ok(w.get_message("1@s.whatsapp.net", "M")?.unwrap().status)).unwrap()
        };
        store.tx(|w| apply(w, prepared(STATUS_SENT), false).map(drop)).unwrap();
        assert_eq!(status(&store), STATUS_SENT);
        store.tx(|w| apply(w, prepared(STATUS_READ), false).map(drop)).unwrap();
        assert_eq!(status(&store), STATUS_READ);
        store.tx(|w| apply(w, prepared(STATUS_DELIVERED), false).map(drop)).unwrap();
        assert_eq!(status(&store), STATUS_READ);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_backfill_infers_read_and_delivered_once() {
        let dir = std::env::temp_dir().join(format!("walite-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Store::open(&dir.join("chats.db")).unwrap();
        let now = unix_now();
        let dm = "1@s.whatsapp.net";
        let group = "2@g.us";
        // (chat, id, from_me, ts, status)
        let rows = [
            (dm, "own-read", true, now - 6000, STATUS_SENT),
            (dm, "reply", false, now - 5000, STATUS_SENT),
            (dm, "own-delivered", true, now - 4000, STATUS_SENT),
            (dm, "own-fresh", true, now - 60, STATUS_SENT),
            (dm, "own-already", true, now - 9000, STATUS_PLAYED),
            (group, "g-own", true, now - 6000, STATUS_SENT),
            (group, "g-in", false, now - 5000, STATUS_SENT),
        ];
        store
            .tx(|w| {
                for (chat, id, from_me, ts, status) in rows {
                    let mut row = content(&text_message("x"));
                    row.chat = chat.into();
                    row.id = id.into();
                    row.sender = chat.into();
                    row.sender_raw = chat.into();
                    row.from_me = from_me;
                    row.ts = ts;
                    row.status = status;
                    w.insert_message(&row, "x", false)?;
                }
                Ok(())
            })
            .unwrap();

        assert!(backfill_status(&store).unwrap());
        let status = |chat: &str, id: &str| {
            store.with(|w| Ok(w.get_message(chat, id)?.unwrap().status)).unwrap()
        };
        assert_eq!(status(dm, "own-read"), STATUS_READ);
        assert_eq!(status(dm, "own-delivered"), STATUS_DELIVERED);
        assert_eq!(status(dm, "own-fresh"), STATUS_SENT);
        assert_eq!(status(dm, "own-already"), STATUS_PLAYED);
        assert_eq!(status(dm, "reply"), STATUS_SENT);
        // Replies in a group do not prove anyone read it.
        assert_eq!(status(group, "g-own"), STATUS_DELIVERED);

        // The flag keeps later rows (e.g. fresh sends) from being touched again.
        store
            .tx(|w| {
                let mut row = content(&text_message("y"));
                row.chat = dm.into();
                row.id = "late".into();
                row.from_me = true;
                row.ts = now - 7200;
                row.status = STATUS_SENT;
                w.insert_message(&row, "y", false).map(drop)
            })
            .unwrap();
        assert!(!backfill_status(&store).unwrap());
        assert_eq!(status(dm, "late"), STATUS_SENT);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sticker_backfill_indexes_messages_and_files_once() {
        let dir = std::env::temp_dir().join(format!("walite-sticker-backfill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Store::open(&dir.join("chats.db")).unwrap();

        let sticker = |sha: u8, ctx: bool| {
            let mut sm = wa::message::StickerMessage::default();
            sm.file_sha256 = Some(vec![sha; 32]);
            sm.media_key = Some(vec![1; 32]);
            sm.direct_path = Some(format!("/v/{sha}"));
            sm.is_animated = Some(false);
            if ctx {
                let mut ci = wa::ContextInfo::default();
                ci.stanza_id = Some("Q".into());
                sm.context_info = MessageField::some(ci);
            }
            let mut m = wa::Message::default();
            m.sticker_message = MessageField::some(sm);
            m.encode_to_vec()
        };
        // A minimal animated webp carrying emoji tags.
        let mut webp = b"RIFF".to_vec();
        let body: Vec<u8> = {
            let mut b = b"WEBP".to_vec();
            b.extend_from_slice(b"VP8X\x0a\0\0\0\x02\0\0\0\0\0\0\0\0\0");
            let json = br#"{"emojis":["\ud83d\ude02"]}"#;
            b.extend_from_slice(b"EXIF");
            b.extend_from_slice(&(json.len() as u32).to_le_bytes());
            b.extend_from_slice(json);
            if json.len() % 2 == 1 {
                b.push(0);
            }
            b
        };
        webp.extend_from_slice(&(body.len() as u32).to_le_bytes());
        webp.extend(body);
        let file = dir.join("a.webp");
        std::fs::write(&file, &webp).unwrap();

        let chat = "1@s.whatsapp.net";
        store
            .tx(|w| {
                // (id, ts, proto, local file); the same sticker seen twice, plus a text row.
                let rows = [
                    ("S1", 10, Some(sticker(1, true)), Some(file.to_string_lossy().into_owned()), MsgKind::Sticker),
                    ("S2", 30, Some(sticker(2, false)), None, MsgKind::Sticker),
                    ("S3", 20, Some(sticker(1, false)), None, MsgKind::Sticker),
                    ("T", 40, Some(text_message("hi").encode_to_vec()), None, MsgKind::Text),
                ];
                for (id, ts, raw, media_path, kind) in rows {
                    let row = MessageRow {
                        chat: chat.into(),
                        id: id.into(),
                        sender: chat.into(),
                        sender_raw: chat.into(),
                        ts,
                        kind: Some(kind),
                        media_path,
                        raw,
                        ..Default::default()
                    };
                    w.insert_message(&row, "x", false)?;
                }
                Ok(())
            })
            .unwrap();

        assert!(backfill_stickers(&store).unwrap());
        let (a, b) = (stickers_key(1), stickers_key(2));
        store
            .with(|w| {
                let (raw1, path1) = w.sticker(&a)?.unwrap();
                assert_eq!(path1.as_deref(), Some(file.to_string_lossy().as_ref()));
                let sm = wa::message::StickerMessage::decode_from_slice(&raw1).unwrap();
                assert!(!sm.context_info.is_set(), "quotes are stripped");
                assert_eq!(sm.is_animated, Some(true), "the file says animated");
                assert_eq!(w.sticker(&b)?.unwrap().1, None);
                assert!(w.sticker("nope")?.is_none());
                Ok(())
            })
            .unwrap();
        let read = crate::store::query::ReadStore::open(&dir.join("chats.db")).unwrap();
        let items = read.stickers(10).unwrap();
        // Newest use first: sticker 2 at ts 30, sticker 1 last seen at ts 20.
        assert_eq!(items.iter().map(|s| (s.key.clone(), s.last_used)).collect::<Vec<_>>(), [(b, 30), (a, 20)]);
        assert_eq!(items[1].emojis, ["😂"]);
        assert!(items[1].animated);
        // Second run is a no-op.
        assert!(!backfill_stickers(&store).unwrap());
        drop(read);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn stickers_key(sha: u8) -> String {
        super::super::stickers::hex(&[sha; 32])
    }

    #[test]
    fn reaction_preview_lines() {
        let target = row_with(MsgKind::Text, Some("ojala asi sea jajajaja"));
        assert_eq!(reaction_preview(&target, "😂", false), "Reacted 😂 to: \"ojala asi sea jajajaja\"");
        assert_eq!(reaction_preview(&target, "👍", true), "You reacted 👍 to: \"ojala asi sea jajajaja\"");
        let long = row_with(MsgKind::Text, Some(&"x".repeat(100)));
        let line = reaction_preview(&long, "👍", false);
        assert_eq!(line, format!("Reacted 👍 to: \"{}\"", "x".repeat(REACTION_TARGET_CHARS)));
        let photo = row_with(MsgKind::Image, None);
        assert_eq!(reaction_preview(&photo, "❤", false), "Reacted ❤ to: \"📷 Photo\"");
    }

    #[test]
    fn previews() {
        assert_eq!(preview(MsgKind::Text, Some("a\nb")), "a b");
        assert_eq!(preview(MsgKind::Text, Some(&"x".repeat(200))).chars().count(), 80);
        assert_eq!(preview(MsgKind::Image, None), "📷 Photo");
        assert_eq!(preview(MsgKind::Image, Some("cap")), "📷 Photo: cap");
        assert_eq!(preview(MsgKind::Document, Some("a.pdf")), "📄 a.pdf");
    }
}
