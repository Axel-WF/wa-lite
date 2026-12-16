//! Profile pictures: one worker per session drains a deduplicated request queue with at most
//! two concurrent lookups, downloads the preview JPEG to `media_dir/avatars/` and records the
//! outcome (hit or miss) in the store so a JID is looked up at most once per `FRESH_FOR`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use tokio::sync::{Notify, Semaphore};
use tokio::task::AbortHandle;
use whatsapp_rust::http::HttpRequest;
use whatsapp_rust::prelude::Jid;
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::{
    ErrorChainExt, ProfilePictureLookup, ProfilePictureRequest, ProfilePictureTarget,
    ProfilePictureType,
};

use super::jid::is_ingested_chat;
use super::{Backend, UiEvent};
use crate::store::AvatarState;

const MAX_CONCURRENT: usize = 2;
/// A recorded lookup (found or not) is trusted for this long.
const FRESH_FOR_SECS: i64 = 3 * 24 * 3600;
/// The server answered 429: stop issuing lookups for at least this long.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(60);
/// Delays before the successive automatic retries of a failed lookup; then it is dropped
/// (the UI asks again the next time the avatar is shown).
const RETRY_DELAYS: [Duration; 3] =
    [Duration::from_secs(30), Duration::from_secs(120), Duration::from_secs(600)];
/// A preview is a few KB; anything bigger is not a profile picture.
const MAX_PICTURE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct State {
    queue: VecDeque<String>,
    /// JIDs in `queue` or waiting in `delayed`.
    queued: HashSet<String>,
    in_flight: HashSet<String>,
    /// Requests that must bypass the freshness check (the picture is known to have changed).
    forced: HashSet<String>,
    /// Forced requests that arrived while the JID was being looked up.
    refetch: HashSet<String>,
    delayed: Vec<(Instant, String)>,
    attempts: HashMap<String, usize>,
    paused_until: Option<Instant>,
}

enum Next {
    Job { jid: String, force: bool },
    Wait(Instant),
    Idle,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Notify,
}

impl Shared {
    fn request(&self, jid: &str, force: bool) {
        {
            let mut st = self.state.lock().unwrap();
            if st.in_flight.contains(jid) {
                if force {
                    st.refetch.insert(jid.to_owned());
                }
                return;
            }
            if st.queued.contains(jid) {
                if force {
                    st.forced.insert(jid.to_owned());
                }
                return;
            }
            st.queued.insert(jid.to_owned());
            if force {
                st.forced.insert(jid.to_owned());
            }
            st.queue.push_back(jid.to_owned());
        }
        self.wake.notify_one();
    }

    fn next(&self) -> Next {
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();
        if let Some(until) = st.paused_until {
            if until > now {
                return Next::Wait(until);
            }
            st.paused_until = None;
        }
        let (due, later): (Vec<_>, Vec<_>) =
            std::mem::take(&mut st.delayed).into_iter().partition(|(at, _)| *at <= now);
        st.delayed = later;
        st.queue.extend(due.into_iter().map(|(_, jid)| jid));
        if let Some(jid) = st.queue.pop_front() {
            st.queued.remove(&jid);
            st.in_flight.insert(jid.clone());
            let force = st.forced.remove(&jid);
            return Next::Job { jid, force };
        }
        match st.delayed.iter().map(|(at, _)| *at).min() {
            Some(at) => Next::Wait(at),
            None => Next::Idle,
        }
    }

    fn finish(&self, jid: &str, outcome: Outcome) {
        {
            let mut st = self.state.lock().unwrap();
            st.in_flight.remove(jid);
            let force = st.forced.remove(jid) | st.refetch.remove(jid);
            match outcome {
                Outcome::Done => {
                    st.attempts.remove(jid);
                }
                Outcome::RateLimited(pause) => {
                    st.paused_until = Some(Instant::now() + pause);
                    st.queued.insert(jid.to_owned());
                    st.queue.push_front(jid.to_owned());
                }
                Outcome::Failed => {
                    let n = st.attempts.entry(jid.to_owned()).or_default();
                    *n += 1;
                    match RETRY_DELAYS.get(*n - 1) {
                        Some(delay) => {
                            st.queued.insert(jid.to_owned());
                            st.delayed.push((Instant::now() + *delay, jid.to_owned()));
                        }
                        None => {
                            st.attempts.remove(jid);
                        }
                    }
                }
            }
            if force {
                st.forced.insert(jid.to_owned());
                if st.queued.insert(jid.to_owned()) {
                    st.queue.push_back(jid.to_owned());
                }
            }
        }
        self.wake.notify_one();
    }
}

enum Outcome {
    Done,
    /// Do not record a miss; retry after the pause.
    RateLimited(Duration),
    /// Transient failure; retried a few times with growing delays.
    Failed,
}

/// Per-session avatar worker handle, owned by `Backend`. The worker holds only a `Weak`
/// backend and is aborted when the session ends.
#[derive(Default)]
pub struct Avatars {
    shared: Arc<Shared>,
    worker: Mutex<Option<AbortHandle>>,
}

impl Avatars {
    /// Spawn the worker. Called once, right after the `Backend` is wrapped in an `Arc`.
    pub fn start(&self, b: &Arc<Backend>) {
        let task = tokio::spawn(worker(self.shared.clone(), Arc::downgrade(b)));
        *self.worker.lock().unwrap() = Some(task.abort_handle());
    }

    /// Queue a lookup. Duplicates of queued / in-flight JIDs are dropped; a fresh stored
    /// result makes the worker skip it. `force` ignores freshness (the picture changed).
    pub fn request(&self, jid: &str, force: bool) {
        self.shared.request(jid, force);
    }
}

impl Drop for Avatars {
    fn drop(&mut self) {
        if let Some(task) = self.worker.get_mut().unwrap().take() {
            task.abort();
        }
    }
}

async fn worker(shared: Arc<Shared>, backend: Weak<Backend>) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT));
    loop {
        let Ok(permit) = permits.clone().acquire_owned().await else { return };
        let (jid, force) = loop {
            match shared.next() {
                Next::Job { jid, force } => break (jid, force),
                Next::Wait(until) => {
                    tokio::select! {
                        () = tokio::time::sleep_until(until.into()) => {}
                        () = shared.wake.notified() => {}
                    }
                }
                Next::Idle => shared.wake.notified().await,
            }
        };
        let Some(b) = backend.upgrade() else { return };
        let shared = shared.clone();
        tokio::spawn(async move {
            let outcome = lookup(&b, &jid, force).await;
            shared.finish(&jid, outcome);
            drop(permit);
        });
    }
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `56912345678@s.whatsapp.net` -> `56912345678_s.whatsapp.net`.
fn avatar_path(jid: &str) -> PathBuf {
    let name: String = jid
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect();
    crate::paths::media_dir().join("avatars").join(format!("{name}.jpg"))
}

async fn lookup(b: &Arc<Backend>, jid: &str, force: bool) -> Outcome {
    match lookup_inner(b, jid, force).await {
        Ok(outcome) => outcome,
        Err(e) => {
            log::warn!("avatar lookup for {jid} failed: {e:#}");
            Outcome::Failed
        }
    }
}

async fn lookup_inner(b: &Arc<Backend>, jid: &str, force: bool) -> anyhow::Result<Outcome> {
    let parsed: Jid = jid.parse().map_err(|e| anyhow!("invalid JID {jid:?}: {e}"))?;
    if !is_ingested_chat(&parsed) {
        return Ok(Outcome::Done);
    }
    let now = unix_now();
    let state = b.store.with(|w| w.avatar_state(jid))?;
    if !force && state.as_ref().is_some_and(|s| now - s.fetched_at < FRESH_FOR_SECS) {
        return Ok(Outcome::Done);
    }
    let had_file = state.as_ref().and_then(|s| s.path.as_deref()).map(PathBuf::from);
    let existing_id = match (&state, &had_file) {
        (Some(AvatarState { pic_id: Some(id), .. }), Some(path))
            if !force && tokio::fs::try_exists(path).await.unwrap_or(false) =>
        {
            Some(id.clone())
        }
        _ => None,
    };

    let target = if parsed.is_group() {
        ProfilePictureTarget::Group(&parsed)
    } else {
        ProfilePictureTarget::Contact(&parsed)
    };
    let request = ProfilePictureRequest::new(target, ProfilePictureType::Preview)
        .existing_id(existing_id.as_deref());
    let found = match b.client.pictures().lookup(request).await {
        Ok(found) => found,
        Err(e) => {
            return match e.server_rejection() {
                Some(r) if r.code == 429 => {
                    let pause = Duration::from_secs(u64::from(r.backoff.unwrap_or(0)));
                    log::warn!("avatar lookups are rate limited; pausing");
                    Ok(Outcome::RateLimited(pause.max(RATE_LIMIT_PAUSE)))
                }
                _ => Err(anyhow!(e)),
            };
        }
    };

    match found {
        ProfilePictureLookup::Found(pic) => {
            let bytes = download(b, &pic.url).await?;
            let path = avatar_path(jid);
            write_atomic(&path, &bytes).await?;
            let stored = AvatarState {
                pic_id: Some(pic.id),
                path: Some(path.to_string_lossy().into_owned()),
                fetched_at: now,
            };
            b.store.with(|w| w.set_avatar(jid, &stored))?;
            b.ui.send(UiEvent::AvatarChanged(jid.to_owned()));
        }
        ProfilePictureLookup::Unchanged => {
            let stored = AvatarState { fetched_at: now, ..state.unwrap_or_default() };
            b.store.with(|w| w.set_avatar(jid, &stored))?;
        }
        ProfilePictureLookup::NotFound | ProfilePictureLookup::NotAuthorized => {
            record_miss(b, jid, had_file.as_deref(), now).await?;
        }
        other => log::warn!("unexpected profile picture lookup result for {jid}: {other:?}"),
    }
    Ok(Outcome::Done)
}

/// Remember that `jid` has no visible picture; tell the UI only if one disappeared.
async fn record_miss(
    b: &Backend,
    jid: &str,
    old_file: Option<&Path>,
    now: i64,
) -> anyhow::Result<()> {
    b.store.with(|w| {
        w.set_avatar(jid, &AvatarState { pic_id: None, path: None, fetched_at: now })
    })?;
    if let Some(old) = old_file {
        let _ = tokio::fs::remove_file(old).await;
        b.ui.send(UiEvent::AvatarChanged(jid.to_owned()));
    }
    Ok(())
}

/// The picture of `jid` was removed (`PictureUpdate { removed: true }`).
pub async fn on_removed(b: &Backend, jid: &str) {
    let old = match b.store.with(|w| w.avatar_state(jid)) {
        Ok(state) => state.and_then(|s| s.path).map(PathBuf::from),
        Err(e) => {
            log::warn!("reading avatar state of {jid} failed: {e:#}");
            return;
        }
    };
    if let Err(e) = record_miss(b, jid, old.as_deref(), unix_now()).await {
        log::warn!("recording the removed avatar of {jid} failed: {e:#}");
    }
}

async fn download(b: &Backend, url: &str) -> anyhow::Result<Vec<u8>> {
    let response = b
        .client
        .http_client()
        .execute(HttpRequest::get(url))
        .await
        .map_err(|e| anyhow!("picture download failed: {e}"))?;
    if response.status_code != 200 {
        bail!("picture download answered HTTP {}", response.status_code);
    }
    if response.body.is_empty() || response.body.len() > MAX_PICTURE_BYTES {
        bail!("picture download returned {} bytes", response.body.len());
    }
    Ok(response.body)
}

/// Write via a temporary file so the UI never decodes a half-written picture.
async fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("avatar path has no directory")?;
    tokio::fs::create_dir_all(dir).await?;
    let tmp = path.with_extension("jpg.tmp");
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_queued_and_in_flight() {
        let shared = Shared::default();
        shared.request("a@s.whatsapp.net", false);
        shared.request("a@s.whatsapp.net", false);
        shared.request("b@g.us", false);
        let Next::Job { jid, force } = shared.next() else { panic!("expected a job") };
        assert_eq!((jid.as_str(), force), ("a@s.whatsapp.net", false));
        // In flight: a plain request is dropped, a forced one is remembered for later.
        shared.request("a@s.whatsapp.net", false);
        shared.request("a@s.whatsapp.net", true);
        let Next::Job { jid, .. } = shared.next() else { panic!("expected a job") };
        assert_eq!(jid, "b@g.us");
        assert!(matches!(shared.next(), Next::Idle));

        shared.finish("a@s.whatsapp.net", Outcome::Done);
        let Next::Job { jid, force } = shared.next() else { panic!("expected the refetch") };
        assert_eq!((jid.as_str(), force), ("a@s.whatsapp.net", true));
    }

    #[test]
    fn rate_limit_pauses_and_requeues_without_losing_the_jid() {
        let shared = Shared::default();
        shared.request("a@s.whatsapp.net", false);
        let Next::Job { jid, .. } = shared.next() else { panic!("expected a job") };
        shared.finish(&jid, Outcome::RateLimited(Duration::from_secs(60)));
        assert!(matches!(shared.next(), Next::Wait(_)));
        shared.state.lock().unwrap().paused_until = None;
        assert!(matches!(shared.next(), Next::Job { .. }));
    }

    #[test]
    fn failures_retry_with_delay_then_give_up() {
        let shared = Shared::default();
        for round in 0..=RETRY_DELAYS.len() {
            shared.request("a@s.whatsapp.net", false);
            // Make the previous delay elapse.
            for (at, _) in &mut shared.state.lock().unwrap().delayed {
                *at = Instant::now();
            }
            let Next::Job { jid, .. } = shared.next() else { panic!("round {round}: no job") };
            shared.finish(&jid, Outcome::Failed);
        }
        let st = shared.state.lock().unwrap();
        assert!(st.delayed.is_empty() && st.queue.is_empty() && st.queued.is_empty());
    }

    #[test]
    fn avatar_file_names_are_filesystem_safe() {
        let p = avatar_path("56912345678@s.whatsapp.net");
        assert_eq!(p.file_name().unwrap(), "56912345678_s.whatsapp.net.jpg");
        let g = avatar_path("120363@g.us");
        assert_eq!(g.file_name().unwrap(), "120363_g.us.jpg");
    }
}
