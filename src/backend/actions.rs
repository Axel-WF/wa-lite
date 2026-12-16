//! UI commands → protocol calls + store writes. Owner: actions agent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use tokio::task::AbortHandle;
use whatsapp_rust::UploadOptions;
use whatsapp_rust::download::MediaType;
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::media::{
    DocumentOptions, ImageOptions, VideoOptions, document_message, image_message, video_message,
};
use whatsapp_rust::prelude::{
    EditRequest, Jid, MessageBuilderExt, MessageExt, MessageField, MessageId, MessageRef,
    ProtoMessage, SendOptions, SendRequest, wa,
};

use super::downloads::media_path_for;
use super::gif::{self, GifItem};
use super::presence;
use super::stickers;
use super::ingest::preview;
use super::{Backend, Command, UiEvent};
use crate::media::{self, SendKind};
use crate::store::{MessageRow, MsgKind, STATUS_FAILED, STATUS_PENDING, STATUS_SENT};

const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024;
const EDIT_WINDOW_SECS: i64 = 15 * 60;
const REVOKE_WINDOW_SECS: i64 = 60 * 60 * 60;
const COMPOSING_REFRESH: Duration = Duration::from_secs(5);
const PAUSE_AFTER_IDLE: Duration = Duration::from_secs(3);
const QUOTE_PREVIEW_CHARS: usize = 100;
const REVOKED_PREVIEW: &str = "🚫 This message was deleted";

/// Handle every Command except Logout / Reconnect / Shutdown (handled by `run`).
/// Spawned per command; report failures as `UiEvent::Error`.
pub async fn handle_command(b: Arc<Backend>, cmd: Command) {
    let result = match cmd {
        Command::OpenChat(chat) => open_chat(&b, chat).await,
        Command::SendText { chat, text, reply_to } => send_text(&b, chat, text, reply_to).await,
        Command::SendFile { chat, path, caption, reply_to } => {
            send_media(&b, chat, path, caption, reply_to).await
        }
        Command::Retry { chat, id } => retry(&b, &chat, &id).await,
        Command::Edit { chat, id, text } => edit(&b, &chat, &id, &text).await,
        Command::Revoke { chat, id } => revoke(&b, &chat, &id).await,
        Command::React { chat, id, emoji } => react(&b, &chat, &id, &emoji).await,
        Command::Download { chat, id, then_open } => {
            b.downloads.request(&b, &chat, &id, then_open);
            Ok(())
        }
        Command::SendSticker { chat, key, reply_to } => send_sticker(&b, chat, key, reply_to).await,
        Command::FetchSticker(key) => {
            b.downloads.request_sticker(&key);
            Ok(())
        }
        Command::CreateSticker { chat, path, reply_to } => create_sticker(&b, chat, path, reply_to).await,
        Command::GifSearch { req, query, offset } => {
            gif::search(&b, req, query, offset).await;
            Ok(())
        }
        Command::SendGif { chat, item, caption, reply_to } => send_gif(&b, chat, item, caption, reply_to).await,
        Command::Typing { chat } => typing(&b, chat),
        Command::FetchAvatar(jid) => {
            b.avatars.request(&jid, false);
            Ok(())
        }
        Command::WindowActive(active) => window_active(&b, active).await,
        Command::Logout | Command::Reconnect | Command::Shutdown(_) => {
            log::warn!("lifecycle command routed to actions: {cmd:?}");
            Ok(())
        }
    };
    if let Err(e) = result {
        log::warn!("command failed: {e:#}");
        b.ui.send(UiEvent::Error(format!("{e:#}")));
    }
}

/// Send read receipts for all unread incoming messages of `chat`, sync the read badge to
/// other devices, and mark them read locally. Errors are logged only. Called by ingest when
/// a message arrives in the chat being viewed.
pub async fn mark_read(b: &Arc<Backend>, chat: &str) {
    let Ok(jid) = parse_jid(chat) else { return };
    let unread = match b.store.with(|w| w.unread_incoming(chat)) {
        Ok(u) => u,
        Err(e) => {
            log::warn!("reading unread messages of {chat} failed: {e:#}");
            return;
        }
    };

    if !unread.is_empty() {
        let mut by_sender: HashMap<String, Vec<String>> = HashMap::new();
        for (id, sender_raw) in unread {
            by_sender.entry(sender_raw).or_default().push(id);
        }
        for (sender_raw, ids) in &by_sender {
            let sender = if jid.is_group() { parse_jid(sender_raw).ok() } else { None };
            let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
            if let Err(e) = b.client.mark_as_read(&jid, sender.as_ref(), &ids).await {
                log::warn!("read receipt for {chat} failed: {e}");
            }
        }
        if let Err(e) = b.client.chat_actions().mark_chat_as_read(&jid, true, None).await {
            log::warn!("syncing read state of {chat} failed: {e}");
        }
    }

    if let Err(e) = b.store.with(|w| w.mark_incoming_read(chat)) {
        log::warn!("marking {chat} read locally failed: {e:#}");
    }
    changed(b, chat);
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn parse_jid(s: &str) -> anyhow::Result<Jid> {
    s.parse::<Jid>().map_err(|e| anyhow!("invalid JID {s:?}: {e}"))
}

fn own_jid(b: &Backend) -> anyhow::Result<String> {
    b.own_jid().ok_or_else(|| anyhow!("Not logged in"))
}

fn load_row(b: &Backend, chat: &str, id: &str) -> anyhow::Result<MessageRow> {
    b.store
        .with(|w| w.get_message(chat, id))?
        .ok_or_else(|| anyhow!("Message not found"))
}

fn changed(b: &Backend, chat: &str) {
    b.ui.send(UiEvent::MessagesChanged(chat.to_owned()));
    b.ui.send(UiEvent::ChatsChanged);
}

/// A stored message resolved into protocol addressing. `MessageRef` borrows, so the parsed
/// JIDs live here.
pub(super) struct Target {
    chat: Jid,
    sender: Option<Jid>,
    id: MessageId,
    from_me: bool,
}

impl Target {
    pub(super) fn new(row: &MessageRow) -> anyhow::Result<Self> {
        let chat = parse_jid(&row.chat)?;
        let sender = if chat.is_group() && !row.sender_raw.is_empty() {
            Some(parse_jid(&row.sender_raw)?)
        } else {
            None
        };
        Ok(Self { chat, sender, id: MessageId::new(&row.id)?, from_me: row.from_me })
    }

    pub(super) fn msg_ref(&self) -> anyhow::Result<MessageRef<'_>> {
        Ok(MessageRef::new(&self.chat, self.id.clone(), self.sender.as_ref(), self.from_me)?)
    }
}

// ---------------------------------------------------------------------------------------
// Sending

fn quote_context(q: &MessageRow) -> wa::ContextInfo {
    let mut ctx = wa::ContextInfo::default();
    ctx.stanza_id = Some(q.id.clone());
    ctx.participant = Some(q.sender_raw.clone());
    match q.raw.as_deref().map(wa::Message::decode_from_slice) {
        Some(Ok(quoted)) => ctx.quoted_message = MessageField::from_box(quoted.prepare_for_quote()),
        Some(Err(e)) => log::warn!("cannot decode quoted message {}: {e}", q.id),
        None => {}
    }
    ctx
}

fn load_quote(b: &Backend, chat: &str, reply_to: Option<&str>) -> Option<MessageRow> {
    let id = reply_to?;
    match b.store.with(|w| w.get_message(chat, id)) {
        Ok(Some(row)) if !row.revoked => Some(row),
        Ok(_) => {
            log::warn!("reply target {chat}/{id} not found; sending without quote");
            None
        }
        Err(e) => {
            log::warn!("loading reply target failed: {e:#}");
            None
        }
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((end, _)) => s[..end].to_owned(),
        None => s.to_owned(),
    }
}

struct OutgoingBody {
    kind: MsgKind,
    text: Option<String>,
    media_path: Option<String>,
    raw: Option<Vec<u8>>,
}

fn outgoing_row(
    chat: &str,
    id: &MessageId,
    own: &str,
    quote: Option<&MessageRow>,
    body: OutgoingBody,
) -> MessageRow {
    MessageRow {
        chat: chat.to_owned(),
        id: id.to_string(),
        sender: own.to_owned(),
        sender_raw: own.to_owned(),
        from_me: true,
        ts: now_secs(),
        kind: Some(body.kind),
        text: body.text,
        quoted_id: quote.map(|q| q.id.clone()),
        quoted_sender: quote.map(|q| q.sender.clone()),
        quoted_preview: quote.map(|q| match q.text.as_deref().filter(|t| !t.is_empty()) {
            Some(t) => truncate_chars(t, QUOTE_PREVIEW_CHARS),
            None => preview(q.kind.unwrap_or(MsgKind::Unsupported), None),
        }),
        media_path: body.media_path,
        status: STATUS_PENDING,
        raw: body.raw,
        ..MessageRow::default()
    }
}

fn insert_own(b: &Backend, row: &MessageRow) -> anyhow::Result<()> {
    let pv = preview(row.kind.unwrap_or(MsgKind::Unsupported), row.text.as_deref());
    b.store.with(|w| w.insert_message(row, &pv, false))?;
    changed(b, &row.chat);
    Ok(())
}

async fn send_msg(b: &Backend, jid: &Jid, id: &MessageId, msg: wa::Message) -> anyhow::Result<()> {
    let options = SendOptions::default().with_message_id(id.clone());
    b.client.send(SendRequest::new(jid, msg).with_options(options)).await?;
    Ok(())
}

/// Record the outcome of a send on the optimistic row, then clear the typing indicator.
async fn finish(b: &Arc<Backend>, jid: &Jid, chat: &str, id: &MessageId, res: anyhow::Result<()>) {
    let stored = match res {
        Ok(()) => b.store.with(|w| w.set_status(chat, &[id.to_string()], STATUS_SENT).map(drop)),
        Err(e) => {
            log::warn!("sending {chat}/{id} failed: {e:#}");
            b.ui.send(UiEvent::Error(format!("Message not sent: {e:#}")));
            b.store.with(|w| w.set_failed(chat, id.as_str()))
        }
    };
    if let Err(e) = stored {
        log::warn!("updating status of {chat}/{id} failed: {e:#}");
    }
    b.ui.send(UiEvent::MessagesChanged(chat.to_owned()));
    // The chat list preview shows the latest message's ticks too.
    b.ui.send(UiEvent::ChatsChanged);
    stop_typing(b, jid, chat).await;
}

async fn send_text(
    b: &Arc<Backend>,
    chat: String,
    text: String,
    reply_to: Option<String>,
) -> anyhow::Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    let jid = parse_jid(&chat)?;
    let own = own_jid(b)?;
    let quote = load_quote(b, &chat, reply_to.as_deref());
    let msg = match &quote {
        Some(q) => wa::Message::text_with_context(text, quote_context(q)),
        None => wa::Message::text(text),
    };
    let id = b.client.generate_message_id();
    let body = OutgoingBody {
        kind: MsgKind::Text,
        text: Some(text.to_owned()),
        media_path: None,
        raw: Some(msg.encode_to_vec()),
    };
    insert_own(b, &outgoing_row(&chat, &id, &own, quote.as_ref(), body))?;
    let res = send_msg(b, &jid, &id, msg).await;
    finish(b, &jid, &chat, &id, res).await;
    Ok(())
}

async fn retry(b: &Arc<Backend>, chat: &str, id: &str) -> anyhow::Result<()> {
    let row = load_row(b, chat, id)?;
    if !row.from_me || row.status != STATUS_FAILED {
        return Ok(());
    }
    let raw = row.raw.as_deref().ok_or_else(|| anyhow!("This message can no longer be resent"))?;
    let msg = wa::Message::decode_from_slice(raw)?;
    let jid = parse_jid(chat)?;
    let mid = MessageId::new(id)?;
    b.store.with(|w| w.set_status(chat, &[id.to_owned()], STATUS_PENDING))?;
    b.ui.send(UiEvent::MessagesChanged(chat.to_owned()));
    let res = send_msg(b, &jid, &mid, msg).await;
    finish(b, &jid, chat, &mid, res).await;
    Ok(())
}

async fn send_media(
    b: &Arc<Backend>,
    chat: String,
    path: PathBuf,
    caption: Option<String>,
    reply_to: Option<String>,
) -> anyhow::Result<()> {
    let jid = parse_jid(&chat)?;
    let own = own_jid(b)?;
    let caption = caption.map(|c| c.trim().to_owned()).filter(|c| !c.is_empty());

    let meta = tokio::fs::metadata(&path)
        .await
        .with_context(|| format!("Cannot read {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a file", path.display());
    }
    if meta.len() > MAX_UPLOAD_BYTES {
        bail!("File too large (max 100 MB)");
    }
    let file_name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let mime = mime_guess::from_path(&path).first_or_octet_stream().essence_str().to_owned();
    let kind = media::detect(&path);
    let media_path = Some(path.to_string_lossy().into_owned());

    let quote = load_quote(b, &chat, reply_to.as_deref());
    let id = b.client.generate_message_id();
    let (msg_kind, text) = match kind {
        SendKind::Image => (MsgKind::Image, caption.clone()),
        SendKind::Video => (MsgKind::Video, caption.clone()),
        SendKind::Document => (MsgKind::Document, caption.clone().or_else(|| Some(file_name.clone()))),
    };
    let body = OutgoingBody { kind: msg_kind, text, media_path, raw: None };
    insert_own(b, &outgoing_row(&chat, &id, &own, quote.as_ref(), body))?;

    let prepared = PreparedSend {
        path,
        kind,
        file_name,
        mime,
        caption,
        context: quote.as_ref().map(quote_context),
    };
    let res = upload_and_send(b, &jid, &chat, &id, prepared).await;
    finish(b, &jid, &chat, &id, res).await;
    Ok(())
}

struct PreparedSend {
    path: PathBuf,
    kind: SendKind,
    file_name: String,
    mime: String,
    caption: Option<String>,
    context: Option<wa::ContextInfo>,
}

async fn upload_and_send(
    b: &Arc<Backend>,
    jid: &Jid,
    chat: &str,
    id: &MessageId,
    job: PreparedSend,
) -> anyhow::Result<()> {
    let PreparedSend { path, kind, file_name, mime, caption, context } = job;
    let data = tokio::fs::read(&path)
        .await
        .with_context(|| format!("Cannot read {}", path.display()))?;
    let context = context.map(Box::new);

    let msg = match kind {
        SendKind::Image => {
            let img = tokio::task::spawn_blocking(move || media::prepare_image(&data)).await??;
            let upload = b.client.upload(img.jpeg, MediaType::Image, UploadOptions::default()).await?;
            let mut opts = ImageOptions::default().with_jpeg_thumbnail(img.thumb);
            if let Some(c) = caption {
                opts = opts.with_caption(c);
            }
            if let Some(ctx) = context {
                opts = opts.with_context_info(ctx);
            }
            let mut msg = image_message(upload, opts);
            if let Some(m) = msg.image_message.as_option_mut() {
                m.width = Some(img.width);
                m.height = Some(img.height);
            }
            msg
        }
        SendKind::Video => {
            let upload = b.client.upload(data, MediaType::Video, UploadOptions::default()).await?;
            let mut opts = VideoOptions::default().with_mimetype(mime);
            if let Some(c) = caption {
                opts = opts.with_caption(c);
            }
            if let Some(ctx) = context {
                opts = opts.with_context_info(ctx);
            }
            video_message(upload, opts)
        }
        SendKind::Document => {
            let upload = b.client.upload(data, MediaType::Document, UploadOptions::default()).await?;
            let mut opts = DocumentOptions::default().with_mimetype(mime).with_file_name(file_name);
            if let Some(c) = caption {
                opts = opts.with_caption(c);
            }
            if let Some(ctx) = context {
                opts = opts.with_context_info(ctx);
            }
            document_message(upload, opts)
        }
    };

    let raw = msg.encode_to_vec();
    b.store.with(|w| w.set_raw(chat, id.as_str(), &raw))?;
    send_msg(b, jid, id, msg).await
}

async fn send_sticker(
    b: &Arc<Backend>,
    chat: String,
    key: String,
    reply_to: Option<String>,
) -> anyhow::Result<()> {
    let jid = parse_jid(&chat)?;
    let own = own_jid(b)?;
    let (raw, path) = b
        .store
        .with(|w| w.sticker(&key))?
        .ok_or_else(|| anyhow!("Sticker not found"))?;
    let quote = load_quote(b, &chat, reply_to.as_deref());
    let msg = stickers::outgoing_message(&raw, quote.as_ref().map(quote_context))?;
    let id = b.client.generate_message_id();
    let body = OutgoingBody {
        kind: MsgKind::Sticker,
        text: None,
        media_path: path,
        raw: Some(msg.encode_to_vec()),
    };
    insert_own(b, &outgoing_row(&chat, &id, &own, quote.as_ref(), body))?;
    b.store.with(|w| w.touch_sticker(&key, now_secs()))?;
    b.ui.send(UiEvent::StickersChanged);
    let res = send_msg(b, &jid, &id, msg).await;
    finish(b, &jid, &chat, &id, res).await;
    Ok(())
}

async fn create_sticker(
    b: &Arc<Backend>,
    chat: String,
    path: PathBuf,
    reply_to: Option<String>,
) -> anyhow::Result<()> {
    let jid = parse_jid(&chat)?;
    let own = own_jid(b)?;
    let meta = tokio::fs::metadata(&path)
        .await
        .with_context(|| format!("Cannot read {}", path.display()))?;
    if !meta.is_file() || meta.len() > MAX_UPLOAD_BYTES {
        bail!("{} cannot be turned into a sticker", path.display());
    }
    let data = tokio::fs::read(&path)
        .await
        .with_context(|| format!("Cannot read {}", path.display()))?;
    let webp = tokio::task::spawn_blocking(move || stickers::prepare_sticker(&data)).await??;

    let quote = load_quote(b, &chat, reply_to.as_deref());
    let id = b.client.generate_message_id();
    let file = media_path_for(&chat, id.as_str(), "webp");
    write_file(&file, &webp).await?;
    let body = OutgoingBody {
        kind: MsgKind::Sticker,
        text: None,
        media_path: Some(file.to_string_lossy().into_owned()),
        raw: None,
    };
    insert_own(b, &outgoing_row(&chat, &id, &own, quote.as_ref(), body))?;

    let res = upload_sticker(b, &jid, &chat, &id, webp, quote.as_ref().map(quote_context), &file).await;
    finish(b, &jid, &chat, &id, res).await;
    Ok(())
}

async fn upload_sticker(
    b: &Arc<Backend>,
    jid: &Jid,
    chat: &str,
    id: &MessageId,
    webp: Vec<u8>,
    context: Option<wa::ContextInfo>,
    file: &Path,
) -> anyhow::Result<()> {
    let info = stickers::inspect_webp(&webp);
    let upload = b.client.upload(webp, MediaType::Sticker, UploadOptions::default()).await?;
    let msg = stickers::created_message(upload.into(), context);
    let entry = msg
        .sticker_message
        .as_option()
        .and_then(stickers::entry_from_sticker)
        .ok_or_else(|| anyhow!("The upload returned no file hash"))?;
    let raw = msg.encode_to_vec();
    b.store.with(|w| {
        w.set_raw(chat, id.as_str(), &raw)?;
        w.upsert_sticker(&entry.key, &entry.raw, now_secs(), false)?;
        stickers::apply_file_info(w, &entry.key, file, &info)
    })?;
    b.ui.send(UiEvent::StickersChanged);
    send_msg(b, jid, id, msg).await
}

async fn send_gif(
    b: &Arc<Backend>,
    chat: String,
    item: GifItem,
    caption: Option<String>,
    reply_to: Option<String>,
) -> anyhow::Result<()> {
    let caption = caption.map(|c| c.trim().to_owned()).filter(|c| !c.is_empty());
    let jid = parse_jid(&chat)?;
    let own = own_jid(b)?;
    let (mp4, still) = tokio::join!(
        gif::fetch_media(b, &item.mp4_url, gif::MAX_MP4_BYTES),
        gif::fetch_media(b, &item.still_url, gif::MAX_STILL_BYTES)
    );
    let mp4 = mp4?;
    let thumbnail = match still {
        Ok(bytes) => tokio::task::spawn_blocking(move || media::prepare_image(&bytes))
            .await
            .ok()
            .and_then(Result::ok)
            .map(|p| p.thumb),
        Err(e) => {
            log::warn!("GIF still frame unavailable: {e:#}");
            None
        }
    };

    let quote = load_quote(b, &chat, reply_to.as_deref());
    let id = b.client.generate_message_id();
    let file = media_path_for(&chat, id.as_str(), "mp4");
    write_file(&file, &mp4).await?;
    let body = OutgoingBody {
        kind: MsgKind::Video,
        text: caption.clone(),
        media_path: Some(file.to_string_lossy().into_owned()),
        raw: None,
    };
    insert_own(b, &outgoing_row(&chat, &id, &own, quote.as_ref(), body))?;

    let context = quote.as_ref().map(quote_context);
    let res = async {
        let upload = b.client.upload(mp4, MediaType::Video, UploadOptions::default()).await?;
        let msg = gif::video_message(upload.into(), &item, thumbnail, caption, context);
        let raw = msg.encode_to_vec();
        b.store.with(|w| w.set_raw(&chat, id.as_str(), &raw))?;
        send_msg(b, &jid, &id, msg).await
    }
    .await;
    finish(b, &jid, &chat, &id, res).await;
    Ok(())
}

async fn write_file(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(path, data).await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Edit / revoke / react

async fn edit(b: &Arc<Backend>, chat: &str, id: &str, text: &str) -> anyhow::Result<()> {
    let text = text.trim();
    if text.is_empty() {
        bail!("A message cannot be empty");
    }
    let row = load_row(b, chat, id)?;
    if !row.from_me || row.revoked || now_secs() - row.ts > EDIT_WINDOW_SECS {
        bail!("Messages can only be edited within 15 minutes");
    }
    let kind = row.kind.unwrap_or(MsgKind::Unsupported);
    let original = match row.raw.as_deref() {
        Some(raw) => wa::Message::decode_from_slice(raw)?,
        None => bail!("This message cannot be edited"),
    };
    let replacement = match kind {
        MsgKind::Text => match original.context_info() {
            Some(ctx) => wa::Message::text_with_context(text, ctx.clone()),
            None => wa::Message::text(text),
        },
        MsgKind::Image | MsgKind::Video => original
            .media_with_caption(text)
            .ok_or_else(|| anyhow!("This message cannot be edited"))?,
        _ => bail!("This message cannot be edited"),
    };

    let target = Target::new(&row)?;
    b.client
        .edit_message(EditRequest::new(target.msg_ref()?, replacement.clone()))
        .await?;

    let raw = replacement.encode_to_vec();
    let pv = preview(kind, Some(text));
    b.store.with(|w| w.apply_edit(chat, id, Some(text), Some(&raw), &pv))?;
    changed(b, chat);
    Ok(())
}

async fn revoke(b: &Arc<Backend>, chat: &str, id: &str) -> anyhow::Result<()> {
    let row = load_row(b, chat, id)?;
    if !row.from_me || now_secs() - row.ts > REVOKE_WINDOW_SECS {
        bail!("Messages can only be deleted for everyone within 60 hours");
    }
    if row.revoked {
        return Ok(());
    }
    let target = Target::new(&row)?;
    b.client.revoke_message(&target.msg_ref()?).await?;
    b.store.with(|w| w.apply_revoke(chat, id, REVOKED_PREVIEW))?;
    changed(b, chat);
    Ok(())
}

async fn react(b: &Arc<Backend>, chat: &str, id: &str, emoji: &str) -> anyhow::Result<()> {
    let row = load_row(b, chat, id)?;
    if row.revoked {
        return Ok(());
    }
    let own = own_jid(b)?;
    let target = Target::new(&row)?;
    b.client.send_reaction(&target.msg_ref()?, emoji).await?;
    b.store.with(|w| w.set_reaction(chat, id, &own, emoji))?;
    b.ui.send(UiEvent::MessagesChanged(chat.to_owned()));
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Presence, typing, window state

async fn open_chat(b: &Arc<Backend>, chat: String) -> anyhow::Result<()> {
    *b.shared.open_chat.lock().unwrap() = Some(chat.clone());
    presence::subscribe(b, &chat).await;
    if b.shared.active.load(Ordering::Relaxed) {
        mark_read(b, &chat).await;
    }
    Ok(())
}

async fn window_active(b: &Arc<Backend>, active: bool) -> anyhow::Result<()> {
    b.shared.active.store(active, Ordering::Relaxed);
    presence::set(b, active).await;
    if active {
        let open = b.shared.open_chat.lock().unwrap().clone();
        if let Some(chat) = open {
            mark_read(b, &chat).await;
        }
    }
    Ok(())
}

struct TypingState {
    last_composing: Instant,
    generation: u64,
    idle: AbortHandle,
}

static TYPING: LazyLock<Mutex<HashMap<String, TypingState>>> = LazyLock::new(Mutex::default);
static TYPING_GEN: AtomicU64 = AtomicU64::new(0);

/// Composing at most every 5 s per chat; paused after 3 s without keystrokes.
fn typing(b: &Arc<Backend>, chat: String) -> anyhow::Result<()> {
    let jid = parse_jid(&chat)?;
    let generation = TYPING_GEN.fetch_add(1, Ordering::Relaxed);
    let now = Instant::now();

    let mut map = TYPING.lock().unwrap();
    let prev = map.remove(&chat);
    let send_composing = prev
        .as_ref()
        .is_none_or(|p| now.duration_since(p.last_composing) >= COMPOSING_REFRESH);
    let last_composing = match &prev {
        Some(p) if !send_composing => p.last_composing,
        _ => now,
    };
    if let Some(p) = prev {
        p.idle.abort();
    }

    let idle = tokio::spawn({
        let b = Arc::clone(b);
        let chat = chat.clone();
        let jid = jid.clone();
        async move {
            tokio::time::sleep(PAUSE_AFTER_IDLE).await;
            {
                let mut map = TYPING.lock().unwrap();
                if map.get(&chat).is_none_or(|s| s.generation != generation) {
                    return;
                }
                map.remove(&chat);
            }
            if let Err(e) = b.client.chatstate().send_paused(&jid).await {
                log::debug!("send_paused failed: {e}");
            }
        }
    });
    map.insert(chat, TypingState { last_composing, generation, idle: idle.abort_handle() });
    drop(map);

    if send_composing {
        let b = Arc::clone(b);
        tokio::spawn(async move {
            if let Err(e) = b.client.chatstate().send_composing(&jid).await {
                log::debug!("send_composing failed: {e}");
            }
        });
    }
    Ok(())
}

/// Cancel the idle timer and tell the peer we stopped typing, if we had started.
async fn stop_typing(b: &Backend, jid: &Jid, chat: &str) {
    let state = TYPING.lock().unwrap().remove(chat);
    if let Some(state) = state {
        state.idle.abort();
        if let Err(e) = b.client.chatstate().send_paused(jid).await {
            log::debug!("send_paused failed: {e}");
        }
    }
}
