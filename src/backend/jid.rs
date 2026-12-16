//! JID canonicalization: non-AD form, LID → phone-number JID when a mapping is known,
//! merging any chat that was stored under the LID. Owner: backend-core agent.

use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::{Jid, Server};

use super::{Backend, UiEvent};

/// Canonical JID for storage keys: non-AD, with a LID replaced by its phone-number JID when
/// the mapping is known (alias table first, then the library's LID/PN cache). A newly learned
/// mapping is persisted and any chat already stored under the LID is merged into the PN chat.
pub async fn canon(b: &Backend, jid: &Jid) -> Jid {
    let j = jid.to_non_ad();
    if !j.is_lid() {
        return j;
    }
    let lid = j.to_string();

    match b.store.with(|w| w.alias_for_lid(&lid)) {
        Ok(Some(pn)) => match pn.parse::<Jid>() {
            Ok(pn) => return pn,
            Err(e) => log::warn!("stored alias {lid} -> {pn} is not a JID: {e}"),
        },
        Ok(None) => {}
        Err(e) => log::warn!("alias lookup for {lid} failed: {e:#}"),
    }

    let entry = match b.client.get_lid_pn_entry(&j).await {
        Ok(Some(entry)) => entry,
        Ok(None) => return j,
        Err(e) => {
            log::debug!("LID mapping lookup for {lid} failed: {e}");
            return j;
        }
    };
    let pn = if entry.phone_number.contains('@') {
        match entry.phone_number.parse::<Jid>() {
            Ok(pn) => pn,
            Err(e) => {
                log::warn!("unparsable phone number {:?} for {lid}: {e}", entry.phone_number);
                return j;
            }
        }
    } else {
        Jid::pn(&*entry.phone_number)
    }
    .to_non_ad();
    let pn_str = pn.to_string();

    let merged = b.store.tx(|w| {
        w.add_alias(&lid, &pn_str)?;
        if w.chat_exists(&lid)? {
            w.merge_chat(&lid, &pn_str)?;
            return Ok(true);
        }
        Ok(false)
    });
    match merged {
        Ok(true) => b.ui.send(UiEvent::ChatsChanged),
        Ok(false) => {}
        Err(e) => log::warn!("merging {lid} into {pn_str} failed: {e:#}"),
    }
    pn
}

/// Whether messages for this chat are ingested at all (no status, newsletters, broadcast
/// lists, or foreign servers).
pub fn is_ingested_chat(jid: &Jid) -> bool {
    !jid.is_status_broadcast()
        && !jid.is_newsletter()
        && !jid.is_broadcast_list()
        && matches!(jid.server, Server::Pn | Server::Lid | Server::Group)
}
