//! Own presence and the own push name.
//!
//! WhatsApp only delivers `online` / `last seen` for contacts we subscribed to while we are
//! ourselves `available`, and the library refuses to send any presence until the account's
//! push name is known. A freshly linked companion device has no push name: it arrives later
//! (history sync `pushnames`, the `setting_pushName` app-state mutation of the critical_block
//! collection, or an account_sync notification). Presence requests and subscriptions made
//! before that moment are lost, so everything is re-applied when the name shows up.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use whatsapp_rust::prelude::Jid;
use whatsapp_rust::wacore_binary::JidExt;

use super::Backend;

/// The library announces `available` itself right after it learns the push name; wait for
/// that before correcting it to the state of our window.
const LIBRARY_PRESENCE_GRACE: Duration = Duration::from_millis(1500);

/// Send `available`/`unavailable`, unless there is no push name yet (nothing can be sent).
pub async fn set(b: &Backend, available: bool) {
    if b.client.push_name().is_empty() {
        log::debug!("presence not sent: the push name is not known yet");
        return;
    }
    let presence = b.client.presence();
    let res = if available { presence.set_available().await } else { presence.set_unavailable().await };
    if let Err(e) = res {
        log::warn!("setting presence (available: {available}) failed: {e}");
    }
}

/// Subscribe to the presence of a DM chat (groups have none).
pub async fn subscribe(b: &Backend, chat: &str) {
    let Ok(jid) = chat.parse::<Jid>() else { return };
    if jid.is_group() {
        return;
    }
    if let Err(e) = b.client.presence().subscribe(jid).await {
        log::warn!("presence subscribe for {chat} failed: {e}");
    }
}

/// The own push name just became known: announce presence for the current window state and
/// re-subscribe the open chat so its header gets "online" / "last seen".
pub fn on_push_name_known(b: &Arc<Backend>) {
    let b = Arc::clone(b);
    tokio::spawn(async move {
        tokio::time::sleep(LIBRARY_PRESENCE_GRACE).await;
        set(&b, b.shared.active.load(Ordering::Relaxed)).await;
        let open = b.shared.open_chat.lock().unwrap().clone();
        if let Some(chat) = open {
            subscribe(&b, &chat).await;
        }
    });
}
