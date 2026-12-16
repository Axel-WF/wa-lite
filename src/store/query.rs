//! Read-only queries for the UI thread (own read-only connection on `chats.db`).
//!
//! CONTRACT FILE: shared with the UI. Owner: store agent.

use std::path::Path;

use anyhow::Context;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Params, Row};

use super::{pretty_name, MsgKind, BUSY_TIMEOUT};

#[derive(Clone, Debug)]
pub struct ChatRow {
    pub jid: String,
    pub is_group: bool,
    /// Resolved display name (group name / contact full name / push name / "+<user>").
    pub name: String,
    pub last_ts: i64,
    pub last_preview: String,
    pub unread: i64,
    pub pinned: bool,
    /// 0 = not muted, -1 = forever, else unix seconds.
    pub muted_until: i64,
    /// Latest message is own (preview shows ticks / "You: ").
    pub last_from_me: bool,
    /// Status of the latest message when own (STATUS_*), else 0.
    pub last_status: i32,
    /// Groups: display name of the latest message's sender ("You" when own), for the
    /// "Name: preview" prefix. None for DMs.
    pub last_sender_name: Option<String>,
    /// Local profile picture file, when downloaded (see `avatars` table).
    pub avatar: Option<String>,
}

impl ChatRow {
    pub fn is_muted(&self, now: i64) -> bool {
        self.muted_until == super::MUTED_FOREVER || self.muted_until > now
    }
}

#[derive(Clone, Debug)]
pub struct MsgRow {
    pub id: String,
    pub sender: String,
    /// Resolved display name of `sender` ("You" for own messages).
    pub sender_name: String,
    pub from_me: bool,
    pub ts: i64,
    pub kind: MsgKind,
    pub text: Option<String>,
    pub quoted_id: Option<String>,
    /// Resolved display name of the quoted sender, if any.
    pub quoted_sender_name: Option<String>,
    pub quoted_preview: Option<String>,
    pub media_path: Option<String>,
    pub status: i32,
    pub edited: bool,
    pub revoked: bool,
    /// ContextInfo.is_forwarded on the original message.
    pub forwarded: bool,
    /// Formatted phone number of the sender (e.g. "+56 9 8765 4321") when the sender is
    /// not a saved contact; used in groups as "~ PushName  +56 9 …". None otherwise.
    pub sender_phone: Option<String>,
    /// Local profile picture file of the sender, when downloaded.
    pub sender_avatar: Option<String>,
    /// (emoji, count), most frequent first.
    pub reactions: Vec<(String, u32)>,
    /// Own reaction emoji (reactor = meta "own_jid"), if any.
    pub my_reaction: Option<String>,
    pub raw: Option<Vec<u8>>,
}

/// One entry of the sticker picker.
#[derive(Clone, Debug)]
pub struct StickerItem {
    /// Lowercase hex file_sha256; the id used by `Command::SendSticker` / `FetchSticker`.
    pub key: String,
    /// Local webp, when downloaded; None → the UI sends `Command::FetchSticker(key)`.
    pub path: Option<String>,
    pub favorite: bool,
    pub animated: bool,
    /// Unix seconds of the last message carrying it / the last send; 0 = favorite never used.
    pub last_used: i64,
    /// Emoji tags embedded in the sticker (e.g. "😂", "🤣"); empty when unknown or not yet
    /// downloaded. Feed to `backend::stickers::sticker_category` / local search.
    pub emojis: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub chat: String,
    pub chat_name: String,
    pub id: String,
    pub ts: i64,
    pub snippet: String,
}

const CHAT_SELECT: &str = concat!(
    "SELECT c.jid, c.is_group, ",
    name_expr!("c.jid", "c.name", "ct.full_name", "ct.push_name"),
    ", c.last_ts, COALESCE(c.last_preview, ''), c.unread, c.pinned_ts != 0, c.muted_until, \
     COALESCE(lm.from_me, 0), CASE WHEN lm.from_me THEN lm.status ELSE 0 END, \
     CASE WHEN c.is_group AND lm.sender IS NOT NULL THEN \
         CASE WHEN lm.from_me THEN 'You' ELSE ",
    name_expr!("lm.sender", "NULL", "ls.full_name", "ls.push_name"),
    " END END, lm.sender, av.path \
     FROM chats c \
     LEFT JOIN contacts ct ON ct.jid = c.jid \
     LEFT JOIN messages lm ON lm.rowid = ( \
         SELECT rowid FROM messages WHERE chat = c.jid ORDER BY ts DESC, rowid DESC LIMIT 1) \
     LEFT JOIN contacts ls ON ls.jid = lm.sender \
     LEFT JOIN avatars av ON av.jid = c.jid"
);

const CHAT_ORDER: &str = " ORDER BY c.pinned_ts DESC, c.last_ts DESC, c.jid";

/// Separates emojis inside the `group_concat` of reactions (ASCII unit separator).
const EMOJI_SEP: char = '\u{1f}';

/// Message query over a CTE `page(rid, <messages columns>)` selected by `cte`; `?1` must be
/// the chat. Reactions are aggregated per message in one pass restricted to the page, and
/// names come from joins, so the cost stays proportional to the page size.
fn messages_sql(cte: &str) -> String {
    format!(
        "WITH page AS ({cte}) \
         SELECT m.id, m.sender, \
                CASE WHEN m.from_me THEN 'You' ELSE {sender_name} END, \
                m.from_me, m.ts, m.kind, m.text, m.quoted_id, \
                CASE WHEN m.quoted_sender IS NULL THEN NULL \
                     WHEN m.quoted_sender = own.value THEN 'You' \
                     ELSE {quoted_name} END, \
                m.quoted_preview, m.media_path, m.status, m.edited, m.revoked, \
                r.emojis, r.mine, m.raw, m.forwarded, \
                CASE WHEN m.from_me = 0 AND m.sender LIKE '%@s.whatsapp.net' \
                          AND NULLIF(s.full_name, '') IS NULL \
                     THEN substr(m.sender, 1, instr(m.sender, '@') - 1) END, \
                sa.path, COALESCE(qa.pn, m.quoted_sender) \
         FROM page m \
         LEFT JOIN meta own ON own.key = 'own_jid' \
         LEFT JOIN contacts s ON s.jid = m.sender \
         LEFT JOIN avatars sa ON sa.jid = m.sender \
         LEFT JOIN jid_alias qa ON qa.lid = m.quoted_sender \
         LEFT JOIN contacts q ON q.jid = COALESCE(qa.pn, m.quoted_sender) \
         LEFT JOIN ( \
             SELECT msg_id, group_concat(emoji, char(31)) AS emojis, \
                    MAX(CASE WHEN reactor = (SELECT value FROM meta WHERE key = 'own_jid') THEN emoji END) AS mine \
             FROM reactions WHERE chat = ?1 AND msg_id IN (SELECT id FROM page) GROUP BY msg_id \
         ) r ON r.msg_id = m.id \
         ORDER BY m.ts, m.rid",
        sender_name = name_expr!("m.sender", "NULL", "s.full_name", "s.push_name"),
        quoted_name = name_expr!("COALESCE(qa.pn, m.quoted_sender)", "NULL", "q.full_name", "q.push_name"),
    )
}

fn chat_from_row(r: &Row) -> rusqlite::Result<ChatRow> {
    let jid: String = r.get(0)?;
    let name = pretty_name(&jid, r.get(2)?);
    let last_sender_name = match (r.get::<_, Option<String>>(10)?, r.get::<_, Option<String>>(11)?) {
        (Some(name), Some(sender)) => Some(pretty_name(&sender, name)),
        _ => None,
    };
    Ok(ChatRow {
        jid,
        is_group: r.get(1)?,
        name,
        last_ts: r.get(3)?,
        last_preview: r.get(4)?,
        unread: r.get(5)?,
        pinned: r.get(6)?,
        muted_until: r.get(7)?,
        last_from_me: r.get(8)?,
        last_status: r.get(9)?,
        last_sender_name,
        avatar: r.get(12)?,
    })
}

fn msg_from_row(r: &Row) -> rusqlite::Result<MsgRow> {
    let emojis: Option<String> = r.get(14)?;
    let sender: String = r.get(1)?;
    let quoted_sender_name = match (r.get::<_, Option<String>>(8)?, r.get::<_, Option<String>>(20)?) {
        (Some(name), Some(jid)) => Some(pretty_name(&jid, name)),
        (name, _) => name,
    };
    let sender_name = pretty_name(&sender, r.get(2)?);
    Ok(MsgRow {
        id: r.get(0)?,
        sender,
        sender_name,
        from_me: r.get(3)?,
        ts: r.get(4)?,
        kind: MsgKind::from_i64(r.get(5)?),
        text: r.get(6)?,
        quoted_id: r.get(7)?,
        quoted_sender_name,
        quoted_preview: r.get(9)?,
        media_path: r.get(10)?,
        status: r.get(11)?,
        edited: r.get(12)?,
        revoked: r.get(13)?,
        forwarded: r.get(17)?,
        sender_phone: r.get::<_, Option<String>>(18)?.map(|user| super::format_phone(&user)),
        sender_avatar: r.get(19)?,
        reactions: emojis.as_deref().map(count_emojis).unwrap_or_default(),
        my_reaction: r.get(15)?,
        raw: r.get(16)?,
    })
}

fn count_emojis(joined: &str) -> Vec<(String, u32)> {
    let mut counts: Vec<(String, u32)> = Vec::new();
    for emoji in joined.split(EMOJI_SEP).filter(|e| !e.is_empty()) {
        match counts.iter_mut().find(|(e, _)| e == emoji) {
            Some((_, n)) => *n += 1,
            None => counts.push((emoji.to_owned(), 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts
}

/// FTS5 query: every whitespace token quoted and prefix-matched, implicitly ANDed. Tokens
/// without any alphanumeric character tokenize to nothing and are dropped.
fn fts_query(term: &str) -> Option<String> {
    let mut query = String::new();
    for token in term.split_whitespace().filter(|t| t.chars().any(char::is_alphanumeric)) {
        if !query.is_empty() {
            query.push(' ');
        }
        query.push('"');
        query.push_str(&token.replace('"', "\"\""));
        query.push_str("\"*");
    }
    (!query.is_empty()).then_some(query)
}

pub struct ReadStore {
    conn: Connection,
}

impl ReadStore {
    /// Opens read-only. The writer (`Store::open`) must have created the file first.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .with_context(|| format!("opening {} read-only", path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // The phone-number metadata loads lazily (~100 ms); do it off the UI thread so the
        // first chat list does not pay for it.
        static WARM: std::sync::Once = std::sync::Once::new();
        WARM.call_once(|| {
            std::thread::spawn(|| drop(super::format_phone("56987654321")));
        });
        Ok(Self { conn })
    }

    fn chats(&self, tail: &str, params: impl Params) -> anyhow::Result<Vec<ChatRow>> {
        let mut stmt = self.conn.prepare_cached(&format!("{CHAT_SELECT}{tail}"))?;
        let rows = stmt.query_map(params, chat_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn messages_where(&self, cte: &str, params: impl Params) -> anyhow::Result<Vec<MsgRow>> {
        let mut stmt = self.conn.prepare_cached(&messages_sql(cte))?;
        let rows = stmt.query_map(params, msg_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Ordered pinned first (pinned_ts DESC), then last_ts DESC. Archived chats only when
    /// `archived` is true (and then ONLY archived chats).
    pub fn chat_list(&self, archived: bool) -> anyhow::Result<Vec<ChatRow>> {
        self.chats(&format!(" WHERE c.archived = ?1{CHAT_ORDER}"), [archived])
    }

    pub fn archived_count(&self) -> anyhow::Result<i64> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM chats WHERE archived = 1", [], |r| r.get(0))?)
    }

    /// Canonical own JID (`meta.own_jid`), once the account is paired.
    pub fn own_jid(&self) -> anyhow::Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM meta WHERE key = 'own_jid'", [], |r| r.get(0)).optional()?)
    }

    /// Local profile picture file for `jid`, when downloaded.
    pub fn avatar_path(&self, jid: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT path FROM avatars WHERE jid = ?1", [jid], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    /// Sticker picker entries: favorites first, then most recently used. At most `limit`.
    pub fn stickers(&self, limit: usize) -> anyhow::Result<Vec<StickerItem>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, path, favorite, animated, last_used, emojis FROM stickers \
             ORDER BY favorite DESC, last_used DESC, key LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            let emojis: String = r.get(5)?;
            Ok(StickerItem {
                key: r.get(0)?,
                path: r.get(1)?,
                favorite: r.get(2)?,
                animated: r.get(3)?,
                last_used: r.get(4)?,
                emojis: emojis.split_whitespace().map(str::to_owned).collect(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn chat(&self, jid: &str) -> anyhow::Result<Option<ChatRow>> {
        Ok(self.chats(" WHERE c.jid = ?1", [jid])?.pop())
    }

    /// Up to `limit` messages older than `before_ts` (or newest when None), returned in
    /// ascending ts order.
    pub fn messages(&self, chat: &str, before_ts: Option<i64>, limit: usize) -> anyhow::Result<Vec<MsgRow>> {
        self.messages_where(
            "SELECT rowid AS rid, * FROM messages WHERE chat = ?1 AND ts < ?2 ORDER BY ts DESC, rowid DESC LIMIT ?3",
            params![chat, before_ts.unwrap_or(i64::MAX), limit as i64],
        )
    }

    /// Messages with ts in [from_ts, ∞), ascending (used to reload the current window).
    pub fn messages_since(&self, chat: &str, from_ts: i64) -> anyhow::Result<Vec<MsgRow>> {
        self.messages_where("SELECT rowid AS rid, * FROM messages WHERE chat = ?1 AND ts >= ?2", params![chat, from_ts])
    }

    /// `n` messages before and `n` after `ts` (inclusive), ascending.
    pub fn messages_around(&self, chat: &str, ts: i64, n: usize) -> anyhow::Result<Vec<MsgRow>> {
        self.messages_where(
            "SELECT * FROM (SELECT rowid AS rid, * FROM messages WHERE chat = ?1 AND ts < ?2 \
                            ORDER BY ts DESC, rowid DESC LIMIT ?3) \
             UNION ALL \
             SELECT * FROM (SELECT rowid AS rid, * FROM messages WHERE chat = ?1 AND ts >= ?2 \
                            ORDER BY ts, rowid LIMIT ?3)",
            params![chat, ts, n as i64],
        )
    }

    /// Whether the chat has a message older than `ts`.
    pub fn has_older(&self, chat: &str, ts: i64) -> anyhow::Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM messages WHERE chat = ?1 AND ts < ?2)")?
            .query_row(params![chat, ts], |r| r.get(0))?)
    }

    pub fn message(&self, chat: &str, id: &str) -> anyhow::Result<Option<MsgRow>> {
        Ok(self
            .messages_where("SELECT rowid AS rid, * FROM messages WHERE chat = ?1 AND id = ?2", [chat, id])?
            .pop())
    }

    /// Chats whose display name contains `term` (case-insensitive), plus up to 50 message
    /// hits (FTS5 prefix match, newest first).
    pub fn search(&self, term: &str) -> anyhow::Result<(Vec<ChatRow>, Vec<SearchHit>)> {
        let term = term.trim();
        if term.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        // Case folding in Rust: SQLite's LIKE only folds ASCII.
        let needle = term.to_lowercase();
        let mut chats = self.chats(CHAT_ORDER, params![])?;
        chats.retain(|c| c.name.to_lowercase().contains(&needle));

        let Some(query) = fts_query(term) else {
            return Ok((chats, Vec::new()));
        };
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT m.chat, ",
            name_expr!("m.chat", "c.name", "ct.full_name", "ct.push_name"),
            ", m.id, m.ts, snippet(messages_fts, 0, '', '', '…', 12) \
             FROM messages_fts f \
             JOIN messages m ON m.rowid = f.rowid \
             LEFT JOIN chats c ON c.jid = m.chat \
             LEFT JOIN contacts ct ON ct.jid = m.chat \
             WHERE messages_fts MATCH ?1 \
             ORDER BY m.ts DESC LIMIT 50"
        ))?;
        let hits = stmt
            .query_map([query], |r| {
                let chat: String = r.get(0)?;
                let chat_name = pretty_name(&chat, r.get(1)?);
                Ok(SearchHit {
                    chat,
                    chat_name,
                    id: r.get(2)?,
                    ts: r.get(3)?,
                    snippet: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok((chats, hits))
    }
}
