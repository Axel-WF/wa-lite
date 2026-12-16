//! Media downloads. The UI asks for every image/sticker that scrolls into view, so requests
//! go through a bounded newest-first queue with at most `MAX_CONCURRENT` running downloads.
//! User-initiated downloads (open a file) bypass the queue. When the CDN no longer has a
//! file, the phone is asked to re-upload it and the download is retried once.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use tokio::sync::{Notify, Semaphore};
use tokio::task::AbortHandle;
use whatsapp_rust::download::{
    ClientDownloadError, DownloadLimits, DownloadParams, Downloadable,
};
use whatsapp_rust::prelude::{MessageExt, ProtoMessage, wa};
use whatsapp_rust::{ErrorChainExt, MediaRetryResult, MediaReuploadRequest};

use super::actions::Target;
use super::stickers;
use super::{Backend, UiEvent};
use crate::store::MessageRow;

const MAX_CONCURRENT: usize = 3;
/// Oldest requests are dropped beyond this; the UI asks again when they are visible again.
const MAX_QUEUED: usize = 200;
/// An automatic request for a file that just failed is ignored for this long.
const FAILURE_MEMORY: Duration = Duration::from_secs(30 * 60);
const MAX_REMEMBERED_FAILURES: usize = 2000;
/// How long a user-initiated download waits for an identical automatic one in progress.
const OPEN_WAIT: Duration = Duration::from_secs(120);

/// Queue "chat" of sticker-file requests (the `id` is the sticker key): they share the
/// dedupe, failure memory and concurrency limit of message media.
const STICKER_QUEUE: &str = "\u{1}sticker";

fn key(chat: &str, id: &str) -> String {
    format!("{chat}/{id}")
}

#[derive(Default)]
struct State {
    /// Newest last; popped from the end.
    stack: Vec<(String, String)>,
    /// Keys queued or running (automatic requests only).
    active: HashSet<String>,
    failed: HashMap<String, Instant>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Notify,
}

impl Shared {
    fn push(&self, chat: &str, id: &str) {
        {
            let mut st = self.state.lock().unwrap();
            let k = key(chat, id);
            if st.active.contains(&k) {
                return;
            }
            if st.failed.get(&k).is_some_and(|at| at.elapsed() < FAILURE_MEMORY) {
                return;
            }
            st.active.insert(k);
            st.stack.push((chat.to_owned(), id.to_owned()));
            if st.stack.len() > MAX_QUEUED {
                let (c, i) = st.stack.remove(0);
                st.active.remove(&key(&c, &i));
            }
        }
        self.wake.notify_one();
    }

    fn pop(&self) -> Option<(String, String)> {
        self.state.lock().unwrap().stack.pop()
    }

    fn finish(&self, chat: &str, id: &str, failed: bool) {
        let mut st = self.state.lock().unwrap();
        let k = key(chat, id);
        st.active.remove(&k);
        if failed {
            if st.failed.len() >= MAX_REMEMBERED_FAILURES {
                st.failed.retain(|_, at| at.elapsed() < FAILURE_MEMORY);
            }
            if st.failed.len() >= MAX_REMEMBERED_FAILURES {
                st.failed.clear();
            }
            st.failed.insert(k, Instant::now());
        } else {
            st.failed.remove(&k);
        }
    }

    fn forgive(&self, chat: &str, id: &str) {
        self.state.lock().unwrap().failed.remove(&key(chat, id));
    }
}

/// Per-session download queue handle, owned by `Backend`. The worker holds only a `Weak`
/// backend and is aborted when the session ends.
#[derive(Default)]
pub struct Downloads {
    shared: Arc<Shared>,
    worker: Mutex<Option<AbortHandle>>,
}

impl Downloads {
    /// Spawn the worker. Called once, right after the `Backend` is wrapped in an `Arc`.
    pub fn start(&self, b: &Arc<Backend>) {
        let task = tokio::spawn(worker(self.shared.clone(), Arc::downgrade(b)));
        *self.worker.lock().unwrap() = Some(task.abort_handle());
    }

    /// UI / ingest request. Automatic (`then_open == false`) requests are queued newest
    /// first, deduplicated, and fail silently; a user-initiated one starts at once, opens
    /// the file when done and reports errors.
    pub fn request(&self, b: &Arc<Backend>, chat: &str, id: &str, then_open: bool) {
        if !then_open {
            self.shared.push(chat, id);
            return;
        }
        self.shared.forgive(chat, id);
        let b = Arc::clone(b);
        let (chat, id) = (chat.to_owned(), id.to_owned());
        tokio::spawn(async move {
            if let Err(e) = download(&b, &chat, &id, true).await {
                log::warn!("download of {chat}/{id} failed: {e:#}");
                b.ui.send(UiEvent::Error(format!("{e:#}")));
            }
        });
    }
}

impl Downloads {
    /// Queue the webp of a picker sticker without a local file (silent on failure).
    pub fn request_sticker(&self, key: &str) {
        self.shared.push(STICKER_QUEUE, key);
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        if let Some(task) = self.worker.get_mut().unwrap().take() {
            task.abort();
        }
    }
}

async fn worker(shared: Arc<Shared>, backend: Weak<Backend>) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT));
    loop {
        // Take the permit first so the request picked is the newest at that moment.
        let Ok(permit) = permits.clone().acquire_owned().await else { return };
        let (chat, id) = loop {
            if let Some(req) = shared.pop() {
                break req;
            }
            shared.wake.notified().await;
        };
        let Some(b) = backend.upgrade() else { return };
        let shared = shared.clone();
        tokio::spawn(async move {
            let res = if chat == STICKER_QUEUE {
                fetch_sticker(&b, &id).await
            } else {
                download(&b, &chat, &id, false).await
            };
            if let Err(e) = &res {
                log::warn!("automatic download of {chat}/{id} failed: {e:#}");
            }
            shared.finish(&chat, &id, res.is_err());
            drop(permit);
        });
    }
}

// ---------------------------------------------------------------------------------------
// One download
// ---------------------------------------------------------------------------------------

static DOWNLOADING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

struct InFlight(String);

impl InFlight {
    fn claim(key: String) -> Option<Self> {
        DOWNLOADING.lock().unwrap().insert(key.clone()).then_some(Self(key))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        DOWNLOADING.lock().unwrap().remove(&self.0);
    }
}

struct MediaRef<'a> {
    dl: &'a dyn Downloadable,
    mime: Option<&'a str>,
    file_name: Option<&'a str>,
    fallback_ext: &'static str,
}

fn media_of(msg: &wa::Message) -> Option<MediaRef<'_>> {
    let base = msg.get_base_message();
    if let Some(m) = base.image_message.as_option() {
        return Some(MediaRef { dl: m, mime: m.mimetype.as_deref(), file_name: None, fallback_ext: "jpg" });
    }
    if let Some(m) = base.video_message.as_option().or_else(|| base.ptv_message.as_option()) {
        return Some(MediaRef { dl: m, mime: m.mimetype.as_deref(), file_name: None, fallback_ext: "mp4" });
    }
    if let Some(m) = base.audio_message.as_option() {
        return Some(MediaRef { dl: m, mime: m.mimetype.as_deref(), file_name: None, fallback_ext: "ogg" });
    }
    if let Some(m) = base.document_message.as_option() {
        return Some(MediaRef {
            dl: m,
            mime: m.mimetype.as_deref(),
            file_name: m.file_name.as_deref(),
            fallback_ext: "bin",
        });
    }
    if let Some(m) = base.sticker_message.as_option() {
        return Some(MediaRef { dl: m, mime: m.mimetype.as_deref(), file_name: None, fallback_ext: "webp" });
    }
    None
}

fn extension(media: &MediaRef<'_>) -> String {
    let from_name = media
        .file_name
        .and_then(|n| Path::new(n).extension())
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.bytes().all(|c| c.is_ascii_alphanumeric()));
    if let Some(ext) = from_name {
        return ext.to_ascii_lowercase();
    }
    let essence = media.mime.and_then(|m| m.split(';').next()).map_or("", str::trim);
    match essence {
        "image/jpeg" => "jpg",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" => "mp3",
        _ => mime_guess::get_mime_extensions_str(essence)
            .and_then(|exts| exts.first().copied())
            .unwrap_or(media.fallback_ext),
    }
    .to_owned()
}

pub(super) fn media_path_for(chat: &str, id: &str, ext: &str) -> PathBuf {
    crate::paths::media_dir()
        .join(chat.replace([':', '@'], "_"))
        .join(format!("{id}.{ext}"))
}

fn open_file(path: &Path) {
    if let Err(e) = open::that(path) {
        log::warn!("cannot open {}: {e}", path.display());
    }
}

/// The CDN no longer serves this reference (401/403/404/410).
fn is_expired(e: &ClientDownloadError) -> bool {
    matches!(e, ClientDownloadError::ReferenceRejected(_))
        || matches!(e.http_status(), Some(401 | 403 | 404 | 410))
}

/// Create (or truncate) the destination file.
fn open_dest(path: &Path) -> anyhow::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("Cannot create {}", path.display()))
}

/// Download + decrypt `dl` into `path`, removing the partial file on failure.
async fn write_to(
    b: &Backend,
    dl: &dyn Downloadable,
    path: &Path,
) -> anyhow::Result<Result<(), ClientDownloadError>> {
    let file = open_dest(path)?;
    let res = b.client.download_to_writer(dl, file, DownloadLimits::default()).await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(path).await;
    }
    Ok(res.map(drop))
}

/// Ask the phone to put the media back on the CDN; returns download parameters for the
/// new location.
async fn reupload(
    b: &Backend,
    row: &MessageRow,
    media: &MediaRef<'_>,
) -> anyhow::Result<DownloadParams> {
    let key: [u8; 32] = media
        .dl
        .media_key()
        .and_then(|k| k.try_into().ok())
        .context("the message has no media key")?;
    let sha = media.dl.file_sha256().context("the message has no file hash")?;
    let target = Target::new(row)?;
    let request = MediaReuploadRequest { target: target.msg_ref()?, media_key: &key };
    match b.client.media_reupload().request(&request).await? {
        MediaRetryResult::Success { direct_path, .. } => Ok(DownloadParams::reupload(
            direct_path,
            &key,
            sha,
            media.dl.file_length().unwrap_or(0),
            media.dl.app_info(),
        )?),
        other => bail!("the phone could not re-upload the media: {other:?}"),
    }
}

async fn fetch(
    b: &Backend,
    row: &MessageRow,
    media: &MediaRef<'_>,
    path: &Path,
) -> anyhow::Result<()> {
    let expired = match write_to(b, media.dl, path).await? {
        Ok(()) => return Ok(()),
        Err(e) if is_expired(&e) => e,
        Err(e) => {
            log::warn!("media download for {}/{} failed: {e}", row.chat, row.id);
            bail!("Could not download the media. Check your connection and try again.");
        }
    };
    log::info!("media of {}/{} expired ({expired}); asking for a re-upload", row.chat, row.id);

    let unavailable = |e: &dyn std::fmt::Display| {
        log::warn!("re-download of {}/{} failed: {e}", row.chat, row.id);
        anyhow!("Media unavailable (it may have expired on the phone)")
    };
    let params = reupload(b, row, media).await.map_err(|e| unavailable(&format!("{e:#}")))?;
    match write_to(b, &params, path).await? {
        Ok(()) => Ok(()),
        Err(e) => Err(unavailable(&e)),
    }
}

/// Download a message's media to `media_dir/<chat>/<id>.<ext>`, store the path and tell the
/// UI; optionally open it with the default app.
async fn download(b: &Arc<Backend>, chat: &str, id: &str, then_open: bool) -> anyhow::Result<()> {
    let claim_key = key(chat, id);
    let waited = Instant::now();
    let _guard = loop {
        match InFlight::claim(claim_key.clone()) {
            Some(guard) => break guard,
            // Someone else is on it. Automatic requests are done; a user wants the file.
            None if then_open && waited.elapsed() < OPEN_WAIT => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            None => return Ok(()),
        }
    };

    let row = b
        .store
        .with(|w| w.get_message(chat, id))?
        .ok_or_else(|| anyhow!("Message not found"))?;
    if let Some(existing) = row.media_path.as_deref().map(PathBuf::from)
        && tokio::fs::try_exists(&existing).await.unwrap_or(false)
    {
        if then_open {
            open_file(&existing);
        }
        return Ok(());
    }
    if row.revoked {
        bail!("This message was deleted");
    }
    let raw = row.raw.as_deref().ok_or_else(|| anyhow!("This message has no media"))?;
    let msg = wa::Message::decode_from_slice(raw)?;
    let media = media_of(&msg).ok_or_else(|| anyhow!("This message has no media"))?;

    let path = media_path_for(chat, id, &extension(&media));
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    fetch(b, &row, &media, &path).await?;

    b.store.with(|w| w.set_media_path(chat, id, &path.to_string_lossy()))?;
    b.ui.send(UiEvent::MessagesChanged(chat.to_owned()));
    if let Some(sha) = msg
        .get_base_message()
        .sticker_message
        .as_option()
        .and_then(|sm| sm.file_sha256.as_deref())
        .filter(|sha| !sha.is_empty())
        && let Err(e) = stickers::index_file(b, &stickers::hex(sha), &path).await
    {
        log::warn!("could not index sticker file {}: {e:#}", path.display());
    }
    if then_open {
        open_file(&path);
    }
    Ok(())
}

/// Download a picker sticker (a favorite never seen in a message) to
/// `media_dir/stickers/<key>.webp`. Without a message there is nobody to ask for a
/// re-upload, so an expired reference simply fails.
async fn fetch_sticker(b: &Arc<Backend>, key: &str) -> anyhow::Result<()> {
    let Some(_guard) = InFlight::claim(format!("sticker/{key}")) else { return Ok(()) };
    let Some((raw, path)) = b.store.with(|w| w.sticker(key))? else { return Ok(()) };
    if let Some(existing) = path
        && tokio::fs::try_exists(&existing).await.unwrap_or(false)
    {
        return Ok(());
    }
    let sticker = wa::message::StickerMessage::decode_from_slice(&raw)?;
    let dest = stickers::sticker_path(key);
    if let Some(dir) = dest.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    if let Err(e) = write_to(b, &sticker, &dest).await? {
        bail!("sticker {key} could not be downloaded: {e}");
    }
    stickers::index_file(b, key, &dest).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_first_deduped_and_bounded() {
        let shared = Shared::default();
        shared.push("c", "1");
        shared.push("c", "2");
        shared.push("c", "1");
        shared.push("c", "3");
        assert_eq!(shared.pop(), Some(("c".into(), "3".into())));
        // Popped but not finished: still active, so not queued again.
        shared.push("c", "3");
        assert_eq!(shared.pop(), Some(("c".into(), "2".into())));
        shared.finish("c", "3", false);
        shared.push("c", "3");
        assert_eq!(shared.pop(), Some(("c".into(), "3".into())));

        let shared = Shared::default();
        for i in 0..MAX_QUEUED + 10 {
            shared.push("c", &i.to_string());
        }
        let st = shared.state.lock().unwrap();
        assert_eq!(st.stack.len(), MAX_QUEUED);
        assert_eq!(st.stack[0].1, "10");
        assert_eq!(st.active.len(), MAX_QUEUED);
    }

    #[test]
    fn failed_downloads_are_not_retried_automatically() {
        let shared = Shared::default();
        shared.push("c", "1");
        let _ = shared.pop();
        shared.finish("c", "1", true);
        shared.push("c", "1");
        assert_eq!(shared.pop(), None);
        // A user click forgives the failure.
        shared.forgive("c", "1");
        shared.push("c", "1");
        assert_eq!(shared.pop(), Some(("c".into(), "1".into())));
    }

    #[test]
    fn extensions_follow_name_then_mime() {
        let doc = wa::message::DocumentMessage::default();
        let media = MediaRef {
            dl: &doc,
            mime: Some("image/jpeg"),
            file_name: Some("Report.PDF"),
            fallback_ext: "bin",
        };
        assert_eq!(extension(&media), "pdf");
        let media = MediaRef { file_name: None, ..media };
        assert_eq!(extension(&media), "jpg");
    }
}
