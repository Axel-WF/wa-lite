//! App-owned chat history (`chats.db`). whatsapp-rust stores only protocol state; everything
//! the UI shows lives here. The backend owns the single writer (`Store`); the UI reads through
//! its own read-only connection (`query::ReadStore`).
//!
//! CONTRACT FILE: signatures and types here are shared with backend + UI. Owner: store agent.

/// SQL expression resolving a display name. Arguments are SQL fragments (string literals):
/// the JID column, the group-name column, the contact `full_name` and `push_name` columns.
/// Order: group name, full name, push name (`~`-prefixed for LIDs), then `+<user>` for phone
/// JIDs (the raw user part for LIDs and anything else). Shared by the writer and the UI queries.
macro_rules! name_expr {
    ($jid:literal, $name:literal, $full:literal, $push:literal) => {
        concat!(
            "COALESCE(NULLIF(", $name, ",''), NULLIF(", $full, ",''), ",
            "CASE WHEN ", $jid, " LIKE '%@lid' THEN '~' || NULLIF(", $push, ",'') ELSE NULLIF(", $push, ",'') END, ",
            "CASE WHEN ", $jid, " LIKE '%@s.whatsapp.net' THEN '+' ELSE '' END || ",
            "CASE WHEN instr(", $jid, ",'@') > 0 THEN substr(", $jid, ",1,instr(", $jid, ",'@')-1) ELSE ", $jid, " END)"
        )
    };
}

pub mod query;

use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);
const SCHEMA_VERSION: i64 = 3;

const SCHEMA_V1: &str = "
CREATE TABLE chats(
  jid TEXT PRIMARY KEY,
  is_group INTEGER NOT NULL,
  name TEXT,
  last_ts INTEGER NOT NULL DEFAULT 0,
  last_preview TEXT,
  unread INTEGER NOT NULL DEFAULT 0,
  pinned_ts INTEGER NOT NULL DEFAULT 0,
  archived INTEGER NOT NULL DEFAULT 0,
  muted_until INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE contacts(jid TEXT PRIMARY KEY, full_name TEXT, push_name TEXT);
CREATE TABLE jid_alias(lid TEXT PRIMARY KEY, pn TEXT NOT NULL);
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE messages(
  chat TEXT NOT NULL,
  id TEXT NOT NULL,
  sender TEXT NOT NULL,
  sender_raw TEXT NOT NULL,
  from_me INTEGER NOT NULL,
  ts INTEGER NOT NULL,
  kind INTEGER NOT NULL,
  text TEXT,
  quoted_id TEXT, quoted_sender TEXT, quoted_preview TEXT,
  media_path TEXT,
  status INTEGER NOT NULL DEFAULT 0,
  edited INTEGER NOT NULL DEFAULT 0,
  revoked INTEGER NOT NULL DEFAULT 0,
  raw BLOB,
  PRIMARY KEY(chat, id)
);
CREATE INDEX messages_chat_ts ON messages(chat, ts);
CREATE INDEX messages_sender ON messages(sender);
CREATE TABLE reactions(
  chat TEXT NOT NULL, msg_id TEXT NOT NULL, reactor TEXT NOT NULL, emoji TEXT NOT NULL,
  PRIMARY KEY(chat, msg_id, reactor)
);
CREATE VIRTUAL TABLE messages_fts USING fts5(text, content='messages', content_rowid='rowid');
CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
  INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
END;
CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, text) VALUES('delete', old.rowid, old.text);
END;
CREATE TRIGGER messages_au AFTER UPDATE OF text ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, text) VALUES('delete', old.rowid, old.text);
  INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
END;
";

/// v2: forwarded flag and profile picture bookkeeping. Applied after v1 on fresh databases too.
const SCHEMA_V2: &str = "
CREATE TABLE IF NOT EXISTS avatars(
  jid TEXT PRIMARY KEY,
  pic_id TEXT,
  path TEXT,
  fetched_at INTEGER NOT NULL
);
";

/// v3: the sticker picker (favorites synced from the phone + stickers seen in messages).
/// `key` is the lowercase hex file_sha256; `raw` an encoded `StickerMessage` without
/// context_info; `emojis` the space-separated emoji tags of the sticker.
const SCHEMA_V3: &str = "
CREATE TABLE IF NOT EXISTS stickers(
  key TEXT PRIMARY KEY,
  raw BLOB NOT NULL,
  path TEXT,
  favorite INTEGER NOT NULL DEFAULT 0,
  last_used INTEGER NOT NULL DEFAULT 0,
  animated INTEGER NOT NULL DEFAULT 0,
  emojis TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS stickers_order ON stickers(favorite DESC, last_used DESC);
";

/// Every table holding user data, children before parents.
const DATA_TABLES: [&str; 8] =
    ["messages", "reactions", "avatars", "stickers", "chats", "contacts", "jid_alias", "meta"];

/// `+56987654321`-style digits as an international number (`+56 9 8765 4321`); unparsable
/// input falls back to `+<digits>`.
pub fn format_phone(digits: &str) -> String {
    let plain = format!("+{digits}");
    match phonenumber::parse(None, &plain) {
        Ok(number) => number.format().mode(phonenumber::Mode::International).to_string(),
        Err(_) => plain,
    }
}

/// Upgrades the bare-number fallback name (`+<user>`, see `name_expr!`) of a phone JID to
/// a formatted number; any other name is returned untouched.
fn pretty_name(jid: &str, name: String) -> String {
    match jid.strip_suffix("@s.whatsapp.net") {
        Some(user) if name.strip_prefix('+') == Some(user) => format_phone(user),
        _ => name,
    }
}

/// Message kind, persisted as INTEGER.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgKind {
    Text = 0,
    Image = 1,
    Video = 2,
    Audio = 3,
    Voice = 4,
    Document = 5,
    Sticker = 6,
    Unsupported = 7,
}

impl MsgKind {
    pub fn from_i64(v: i64) -> Self {
        match v {
            0 => Self::Text,
            1 => Self::Image,
            2 => Self::Video,
            3 => Self::Audio,
            4 => Self::Voice,
            5 => Self::Document,
            6 => Self::Sticker,
            _ => Self::Unsupported,
        }
    }
}

/// Own-message delivery status (column `status`). For incoming messages the same column
/// means: `STATUS_PENDING` (0) = unread, `STATUS_SENT` (1) = read receipt sent.
pub const STATUS_FAILED: i32 = -1;
pub const STATUS_PENDING: i32 = 0;
pub const STATUS_SENT: i32 = 1;
pub const STATUS_DELIVERED: i32 = 2;
pub const STATUS_READ: i32 = 3;
pub const STATUS_PLAYED: i32 = 4;

/// `chats.muted_until` value for "muted forever".
pub const MUTED_FOREVER: i64 = -1;

/// One row of `messages`, as written by the backend and returned by `Writer::get_message`.
/// All JIDs are strings in canonical non-AD form (see backend/jid.rs).
#[derive(Clone, Debug, Default)]
pub struct MessageRow {
    pub chat: String,
    pub id: String,
    /// Canonical sender (display / contacts lookup).
    pub sender: String,
    /// Sender JID exactly as addressed on the wire (non-AD); used to build MessageRef.
    pub sender_raw: String,
    pub from_me: bool,
    /// Unix seconds.
    pub ts: i64,
    pub kind: Option<MsgKind>,
    /// Body or caption.
    pub text: Option<String>,
    pub quoted_id: Option<String>,
    pub quoted_sender: Option<String>,
    pub quoted_preview: Option<String>,
    pub media_path: Option<String>,
    pub status: i32,
    /// Ignored by `insert_message`.
    pub revoked: bool,
    /// ContextInfo.is_forwarded.
    pub forwarded: bool,
    /// `wa::Message::encode_to_vec()` of the base message.
    pub raw: Option<Vec<u8>>,
}

/// Profile picture bookkeeping for one JID (`avatars` table).
#[derive(Clone, Debug, Default)]
pub struct AvatarState {
    /// Server picture id; None when the contact has no (visible) picture.
    pub pic_id: Option<String>,
    /// Local file, when downloaded.
    pub path: Option<String>,
    /// Unix seconds of the last lookup (hit or miss).
    pub fetched_at: i64,
}

/// A message row carrying its proto, for the one-time content backfill (`Writer::rows_with_raw`).
#[derive(Clone, Debug)]
pub struct RawRow {
    pub rowid: i64,
    pub chat: String,
    pub id: String,
    pub kind: MsgKind,
    pub text: Option<String>,
    pub forwarded: bool,
    pub raw: Vec<u8>,
}

/// A stored sticker message, for the one-time `stickers` backfill.
#[derive(Clone, Debug)]
pub struct StickerMessageRow {
    pub ts: i64,
    pub media_path: Option<String>,
    /// Encoded `wa::Message`.
    pub raw: Vec<u8>,
}

/// Single writer connection, owned by the backend.
pub struct Store {
    conn: Mutex<Connection>,
}

/// Borrowed write handle; all write/read helpers the backend needs. Obtained via
/// `Store::with` (autocommit) or `Store::tx` (one transaction).
pub struct Writer<'a> {
    conn: &'a Connection,
}

fn is_group_jid(jid: &str) -> bool {
    jid.ends_with("@g.us")
}

impl Store {
    /// Open/create `chats.db`, set WAL pragmas, run migrations (PRAGMA user_version).
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let mut conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=OFF;")?;
        Self::migrate(&mut conn)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            anyhow::bail!("chats.db schema v{version} is newer than this build (v{SCHEMA_VERSION})");
        }
        if version < 1 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(SCHEMA_V1)?;
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        }
        if version < 2 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let has_forwarded: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'forwarded')",
                [],
                |r| r.get(0),
            )?;
            if !has_forwarded {
                tx.execute_batch("ALTER TABLE messages ADD COLUMN forwarded INTEGER NOT NULL DEFAULT 0;")?;
            }
            tx.execute_batch(SCHEMA_V2)?;
            tx.pragma_update(None, "user_version", 2)?;
            tx.commit()?;
        }
        if version < 3 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(SCHEMA_V3)?;
            tx.pragma_update(None, "user_version", 3)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic inside a writer closure leaves the connection itself consistent (SQLite
        // rolls back the open transaction on drop), so poisoning carries no information.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` with the connection locked, autocommit.
    pub fn with<R>(&self, f: impl FnOnce(&Writer) -> anyhow::Result<R>) -> anyhow::Result<R> {
        let conn = self.lock();
        f(&Writer { conn: &conn })
    }

    /// Run `f` inside one transaction; commit on Ok, roll back on Err.
    pub fn tx<R>(&self, f: impl FnOnce(&Writer) -> anyhow::Result<R>) -> anyhow::Result<R> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&Writer { conn: &tx })?;
        tx.commit()?;
        Ok(out)
    }

    /// Logout: delete every row of every table (the UI keeps a read connection open, so the
    /// file is not deleted) and remove `media_dir` recursively.
    pub fn wipe(&self, media_dir: &Path) -> anyhow::Result<()> {
        {
            let mut conn = self.lock();
            let tx: Transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for table in DATA_TABLES {
                tx.execute(&format!("DELETE FROM {table}"), [])?;
            }
            tx.commit()?;
            // Shrink the WAL; the result row is irrelevant.
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        }
        match std::fs::remove_dir_all(media_dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", media_dir.display()))
            }
            _ => Ok(()),
        }
    }
}

const MESSAGE_COLUMNS: &str = "chat, id, sender, sender_raw, from_me, ts, kind, text, quoted_id, quoted_sender, \
     quoted_preview, media_path, status, revoked, forwarded, raw";

impl Writer<'_> {
    /// INSERT OR IGNORE. Returns true if inserted; then also creates/updates the chat:
    /// last_ts/last_preview only when `row.ts >= last_ts`, `unread += add_unread as i64`.
    /// `is_group` is derived from the chat JID ending in "@g.us".
    pub fn insert_message(&self, row: &MessageRow, preview: &str, add_unread: bool) -> anyhow::Result<bool> {
        let inserted = self
            .conn
            .prepare_cached(
                 "INSERT OR IGNORE INTO messages(chat, id, sender, sender_raw, from_me, ts, kind, text, quoted_id, \
                 quoted_sender, quoted_preview, media_path, status, forwarded, raw) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            )?
            .execute(params![
                row.chat,
                row.id,
                row.sender,
                row.sender_raw,
                row.from_me,
                row.ts,
                row.kind.unwrap_or(MsgKind::Text) as i64,
                row.text,
                row.quoted_id,
                row.quoted_sender,
                row.quoted_preview,
                row.media_path,
                row.status,
                row.forwarded,
                row.raw,
            ])?
            > 0;
        if inserted {
            self.conn
                .prepare_cached(
                    "INSERT INTO chats(jid, is_group, last_ts, last_preview, unread) VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(jid) DO UPDATE SET \
                       last_preview = CASE WHEN excluded.last_ts >= last_ts THEN excluded.last_preview ELSE last_preview END, \
                       last_ts = MAX(last_ts, excluded.last_ts), \
                       unread = unread + excluded.unread",
                )?
                .execute(params![row.chat, is_group_jid(&row.chat), row.ts, preview, add_unread as i64])?;
        }
        Ok(inserted)
    }

    /// Moves the chat preview/timestamp forward to `ts` when it is not older than the chat's
    /// latest (e.g. a reaction line). Returns whether the chat row changed.
    pub fn set_preview_if_newest(&self, chat: &str, ts: i64, preview: &str) -> anyhow::Result<bool> {
        let changed = self
            .conn
            .prepare_cached("UPDATE chats SET last_preview = ?3, last_ts = ?2 WHERE jid = ?1 AND last_ts <= ?2")?
            .execute(params![chat, ts, preview])?;
        Ok(changed > 0)
    }

    /// Insert the chat row if missing (no other change).
    pub fn ensure_chat(&self, jid: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO chats(jid, is_group) VALUES (?1, ?2)")?
            .execute(params![jid, is_group_jid(jid)])?;
        Ok(())
    }

    /// Own messages only; status never moves backwards.
    /// Returns how many rows actually changed (0 for duplicate or stale receipts).
    pub fn set_status(&self, chat: &str, ids: &[String], status: i32) -> anyhow::Result<usize> {
        let mut stmt = self.conn.prepare_cached(
            "UPDATE messages SET status = ?1 WHERE chat = ?2 AND id = ?3 AND from_me = 1 AND status < ?1",
        )?;
        let mut changed = 0;
        for id in ids {
            changed += stmt.execute(params![status, chat, id])?;
        }
        Ok(changed)
    }

    /// One-time repair of own messages stuck at STATUS_SENT. Rule 1: own DM messages with a
    /// later-or-equal incoming message in the same chat become STATUS_READ. Rule 2: every other
    /// own STATUS_SENT message older than an hour (relative to `now`) becomes STATUS_DELIVERED.
    /// Returns the rows updated by each rule. Call inside `Store::tx`.
    pub fn backfill_own_status(&self, now: i64) -> anyhow::Result<(usize, usize)> {
        let read = self.conn.execute(
            "UPDATE messages SET status = ?1 \
             WHERE from_me = 1 AND status = ?2 AND chat NOT LIKE '%@g.us' \
               AND EXISTS (SELECT 1 FROM messages r WHERE r.chat = messages.chat AND r.ts >= messages.ts AND r.from_me = 0)",
            params![STATUS_READ, STATUS_SENT],
        )?;
        let delivered = self.conn.execute(
            "UPDATE messages SET status = ?1 WHERE from_me = 1 AND status = ?2 AND ts < ?3",
            params![STATUS_DELIVERED, STATUS_SENT, now - 3600],
        )?;
        Ok((read, delivered))
    }

    /// Own message: status = STATUS_FAILED.
    pub fn set_failed(&self, chat: &str, id: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE messages SET status = ?1 WHERE chat = ?2 AND id = ?3 AND from_me = 1")?
            .execute(params![STATUS_FAILED, chat, id])?;
        Ok(())
    }

    /// Set text/raw, edited=1. If this is the chat's latest message, last_preview = preview.
    /// Returns false when the target row does not exist (no-op).
    pub fn apply_edit(&self, chat: &str, id: &str, text: Option<&str>, raw: Option<&[u8]>, preview: &str) -> anyhow::Result<bool> {
        let changed = self
            .conn
            .prepare_cached(
                "UPDATE messages SET text = ?1, raw = COALESCE(?2, raw), edited = 1 WHERE chat = ?3 AND id = ?4",
            )?
            .execute(params![text, raw, chat, id])?;
        if changed == 0 {
            return Ok(false);
        }
        self.refresh_preview_if_latest(chat, id, preview)?;
        Ok(true)
    }

    /// text/raw/media_path = NULL, revoked=1. If latest, last_preview = preview.
    /// Returns false when the target row does not exist.
    pub fn apply_revoke(&self, chat: &str, id: &str, preview: &str) -> anyhow::Result<bool> {
        let changed = self
            .conn
            .prepare_cached(
                "UPDATE messages SET text = NULL, raw = NULL, media_path = NULL, revoked = 1 WHERE chat = ?1 AND id = ?2",
            )?
            .execute(params![chat, id])?;
        if changed == 0 {
            return Ok(false);
        }
        self.refresh_preview_if_latest(chat, id, preview)?;
        Ok(true)
    }

    /// `chats.last_ts` is the max message ts, so the target is the latest message iff its ts
    /// reaches it.
    fn refresh_preview_if_latest(&self, chat: &str, id: &str, preview: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE chats SET last_preview = ?1 WHERE jid = ?2 \
                 AND last_ts <= (SELECT ts FROM messages WHERE chat = ?2 AND id = ?3)",
            )?
            .execute(params![preview, chat, id])?;
        Ok(())
    }

    /// Empty `emoji` deletes the reaction.
    pub fn set_reaction(&self, chat: &str, msg_id: &str, reactor: &str, emoji: &str) -> anyhow::Result<()> {
        if emoji.is_empty() {
            self.conn
                .prepare_cached("DELETE FROM reactions WHERE chat = ?1 AND msg_id = ?2 AND reactor = ?3")?
                .execute(params![chat, msg_id, reactor])?;
        } else {
            self.conn
                .prepare_cached(
                    "INSERT INTO reactions(chat, msg_id, reactor, emoji) VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(chat, msg_id, reactor) DO UPDATE SET emoji = excluded.emoji",
                )?
                .execute(params![chat, msg_id, reactor, emoji])?;
        }
        Ok(())
    }

    pub fn set_media_path(&self, chat: &str, id: &str, path: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE messages SET media_path = ?1 WHERE chat = ?2 AND id = ?3")?
            .execute(params![path, chat, id])?;
        Ok(())
    }

    /// Replace the stored proto only (no text/edited change).
    pub fn set_raw(&self, chat: &str, id: &str, raw: &[u8]) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE messages SET raw = ?1 WHERE chat = ?2 AND id = ?3")?
            .execute(params![raw, chat, id])?;
        Ok(())
    }

    pub fn set_unread(&self, chat: &str, unread: i64) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE chats SET unread = ?1 WHERE jid = ?2")?
            .execute(params![unread, chat])?;
        Ok(())
    }

    /// unread = MAX(unread, 1) (chat marked unread on another device).
    pub fn mark_chat_unread(&self, chat: &str) -> anyhow::Result<()> {
        self.ensure_chat(chat)?;
        self.conn
            .prepare_cached("UPDATE chats SET unread = MAX(unread, 1) WHERE jid = ?1")?
            .execute([chat])?;
        Ok(())
    }

    /// 0 = not pinned. Creates the chat row if missing.
    pub fn set_pinned(&self, chat: &str, pinned_ts: i64) -> anyhow::Result<()> {
        self.ensure_chat(chat)?;
        self.conn
            .prepare_cached("UPDATE chats SET pinned_ts = ?1 WHERE jid = ?2")?
            .execute(params![pinned_ts, chat])?;
        Ok(())
    }

    /// Creates the chat row if missing.
    pub fn set_archived(&self, chat: &str, archived: bool) -> anyhow::Result<()> {
        self.ensure_chat(chat)?;
        self.conn
            .prepare_cached("UPDATE chats SET archived = ?1 WHERE jid = ?2")?
            .execute(params![archived, chat])?;
        Ok(())
    }

    /// 0 = not muted, MUTED_FOREVER = forever, else unix seconds. Creates the chat row if missing.
    pub fn set_muted_until(&self, chat: &str, until: i64) -> anyhow::Result<()> {
        self.ensure_chat(chat)?;
        self.conn
            .prepare_cached("UPDATE chats SET muted_until = ?1 WHERE jid = ?2")?
            .execute(params![until, chat])?;
        Ok(())
    }

    pub fn muted_until(&self, chat: &str) -> anyhow::Result<i64> {
        Ok(self
            .conn
            .prepare_cached("SELECT muted_until FROM chats WHERE jid = ?1")?
            .query_row([chat], |r| r.get(0))
            .optional()?
            .unwrap_or(0))
    }

    /// Creates the chat row if missing.
    pub fn set_group_name(&self, chat: &str, name: &str) -> anyhow::Result<()> {
        self.ensure_chat(chat)?;
        self.conn
            .prepare_cached("UPDATE chats SET name = ?1 WHERE jid = ?2")?
            .execute(params![name, chat])?;
        Ok(())
    }

    pub fn upsert_contact_full_name(&self, jid: &str, name: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO contacts(jid, full_name) VALUES (?1, NULLIF(?2, '')) \
                 ON CONFLICT(jid) DO UPDATE SET full_name = excluded.full_name",
            )?
            .execute(params![jid, name])?;
        Ok(())
    }

    /// Never overwrites a non-NULL push name with an empty one.
    pub fn upsert_push_name(&self, jid: &str, name: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO contacts(jid, push_name) VALUES (?1, NULLIF(?2, '')) \
                 ON CONFLICT(jid) DO UPDATE SET push_name = COALESCE(excluded.push_name, push_name)",
            )?
            .execute(params![jid, name])?;
        Ok(())
    }

    pub fn add_alias(&self, lid: &str, pn: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO jid_alias(lid, pn) VALUES (?1, ?2)")?
            .execute(params![lid, pn])?;
        Ok(())
    }

    pub fn alias_for_lid(&self, lid: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT pn FROM jid_alias WHERE lid = ?1")?
            .query_row([lid], |r| r.get(0))
            .optional()?)
    }

    pub fn chat_exists(&self, jid: &str) -> anyhow::Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM chats WHERE jid = ?1)")?
            .query_row([jid], |r| r.get(0))?)
    }

    /// Move everything keyed by `from` (a LID) to `to` (its PN), in the caller's transaction
    /// semantics (call inside `Store::tx`): messages/reactions/contacts (UPDATE OR IGNORE then
    /// DELETE leftovers), messages.sender, and the chats row (max last_ts + its preview,
    /// sum unread, max pinned_ts, `to`'s name; `from` row deleted).
    pub fn merge_chat(&self, from: &str, to: &str) -> anyhow::Result<()> {
        if from == to {
            return Ok(());
        }
        let c = self.conn;
        c.execute("UPDATE OR IGNORE messages SET chat = ?2 WHERE chat = ?1", [from, to])?;
        c.execute("DELETE FROM messages WHERE chat = ?1", [from])?;
        c.execute("UPDATE OR IGNORE reactions SET chat = ?2 WHERE chat = ?1", [from, to])?;
        c.execute("DELETE FROM reactions WHERE chat = ?1", [from])?;
        c.execute("UPDATE OR IGNORE reactions SET reactor = ?2 WHERE reactor = ?1", [from, to])?;
        c.execute("DELETE FROM reactions WHERE reactor = ?1", [from])?;
        c.execute("UPDATE messages SET sender = ?2 WHERE sender = ?1", [from, to])?;

        // Names learnt under the LID fill gaps of the PN contact before the LID row goes away.
        c.execute(
            "UPDATE contacts SET \
               full_name = COALESCE(full_name, (SELECT full_name FROM contacts WHERE jid = ?1)), \
               push_name = COALESCE(push_name, (SELECT push_name FROM contacts WHERE jid = ?1)) \
             WHERE jid = ?2",
            [from, to],
        )?;
        c.execute("UPDATE OR IGNORE contacts SET jid = ?2 WHERE jid = ?1", [from, to])?;
        c.execute("DELETE FROM contacts WHERE jid = ?1", [from])?;

        type ChatState = (i64, Option<String>, i64, i64, i64);
        let read = |jid: &str| -> rusqlite::Result<Option<ChatState>> {
            c.query_row(
                "SELECT last_ts, last_preview, unread, pinned_ts, muted_until FROM chats WHERE jid = ?1",
                [jid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
        };
        let Some(f) = read(from)? else {
            return Ok(());
        };
        match read(to)? {
            None => {
                c.execute("UPDATE chats SET jid = ?2 WHERE jid = ?1", [from, to])?;
            }
            Some(t) => {
                let (last_ts, preview) = if f.0 > t.0 { (f.0, f.1) } else { (t.0, t.1) };
                let muted = if t.4 != 0 { t.4 } else { f.4 };
                c.execute(
                    "UPDATE chats SET last_ts = ?1, last_preview = ?2, unread = ?3, pinned_ts = ?4, muted_until = ?5 \
                     WHERE jid = ?6",
                    params![last_ts, preview, f.2 + t.2, f.3.max(t.3), muted, to],
                )?;
                c.execute("DELETE FROM chats WHERE jid = ?1", [from])?;
            }
        }
        Ok(())
    }

    pub fn get_message(&self, chat: &str, id: &str) -> anyhow::Result<Option<MessageRow>> {
        Ok(self
            .conn
            .prepare_cached(&format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE chat = ?1 AND id = ?2"))?
            .query_row([chat, id], |r| {
                Ok(MessageRow {
                    chat: r.get(0)?,
                    id: r.get(1)?,
                    sender: r.get(2)?,
                    sender_raw: r.get(3)?,
                    from_me: r.get(4)?,
                    ts: r.get(5)?,
                    kind: Some(MsgKind::from_i64(r.get(6)?)),
                    text: r.get(7)?,
                    quoted_id: r.get(8)?,
                    quoted_sender: r.get(9)?,
                    quoted_preview: r.get(10)?,
                    media_path: r.get(11)?,
                    status: r.get(12)?,
                    revoked: r.get(13)?,
                    forwarded: r.get(14)?,
                    raw: r.get(15)?,
                })
            })
            .optional()?)
    }

    /// Incoming messages with status STATUS_PENDING (unread): (id, sender_raw).
    pub fn unread_incoming(&self, chat: &str) -> anyhow::Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, sender_raw FROM messages WHERE chat = ?1 AND from_me = 0 AND status = 0 ORDER BY ts",
        )?;
        let rows = stmt.query_map([chat], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replay-safe read mark: only incoming messages up to `until_ts` (unix s) become read;
    /// newer unread ones stay and the badge shrinks to what is still pending.
    pub fn mark_incoming_read_until(&self, chat: &str, until_ts: i64) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE messages SET status = ?1 WHERE chat = ?2 AND from_me = 0 AND status = ?3 AND ts <= ?4",
            )?
            .execute(params![STATUS_SENT, chat, STATUS_PENDING, until_ts])?;
        let remaining: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM messages WHERE chat = ?1 AND from_me = 0 AND status = ?2")?
            .query_row(params![chat, STATUS_PENDING], |r| r.get(0))?;
        self.conn
            .prepare_cached("UPDATE chats SET unread = CASE WHEN ?2 = 0 THEN 0 ELSE MIN(unread, ?2) END WHERE jid = ?1")?
            .execute(params![chat, remaining])?;
        Ok(())
    }

    /// Incoming STATUS_PENDING → STATUS_SENT for the whole chat, and chats.unread = 0.
    pub fn mark_incoming_read(&self, chat: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE messages SET status = ?1 WHERE chat = ?2 AND from_me = 0 AND status = ?3")?
            .execute(params![STATUS_SENT, chat, STATUS_PENDING])?;
        self.set_unread(chat, 0)
    }

    /// Display name: group name, else contact full name, else push name, else "+<user>".
    pub fn display_name(&self, jid: &str) -> anyhow::Result<String> {
        let name: String = self
            .conn
            .prepare_cached(concat!(
                "SELECT ",
                name_expr!("j.jid", "c.name", "ct.full_name", "ct.push_name"),
                " FROM (SELECT ?1 AS jid) j \
                 LEFT JOIN chats c ON c.jid = j.jid \
                 LEFT JOIN contacts ct ON ct.jid = j.jid"
            ))?
            .query_row([jid], |r| r.get(0))?;
        Ok(pretty_name(jid, name))
    }

    pub fn avatar_state(&self, jid: &str) -> anyhow::Result<Option<AvatarState>> {
        Ok(self
            .conn
            .prepare_cached("SELECT pic_id, path, fetched_at FROM avatars WHERE jid = ?1")?
            .query_row([jid], |r| {
                Ok(AvatarState { pic_id: r.get(0)?, path: r.get(1)?, fetched_at: r.get(2)? })
            })
            .optional()?)
    }

    /// Upsert the `avatars` row for `jid`.
    pub fn set_avatar(&self, jid: &str, state: &AvatarState) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO avatars(jid, pic_id, path, fetched_at) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(jid) DO UPDATE SET \
                   pic_id = excluded.pic_id, path = excluded.path, fetched_at = excluded.fetched_at",
            )?
            .execute(params![jid, state.pic_id, state.path, state.fetched_at])?;
        Ok(())
    }

    /// Record a sticker seen or used at `ts` (unix s). Creates the row; on conflict
    /// `last_used` only moves forward, `animated` only turns on, and the stored proto is
    /// replaced by the newest one (its CDN reference is the freshest).
    pub fn upsert_sticker(&self, key: &str, raw: &[u8], ts: i64, animated: bool) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO stickers(key, raw, last_used, animated) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(key) DO UPDATE SET \
                   raw = CASE WHEN excluded.last_used >= stickers.last_used THEN excluded.raw ELSE stickers.raw END, \
                   last_used = MAX(stickers.last_used, excluded.last_used), \
                   animated = stickers.animated OR excluded.animated",
            )?
            .execute(params![key, raw, ts, animated])?;
        Ok(())
    }

    /// Bump `last_used` of a known sticker (a send).
    pub fn touch_sticker(&self, key: &str, ts: i64) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE stickers SET last_used = MAX(last_used, ?2) WHERE key = ?1")?
            .execute(params![key, ts])?;
        Ok(())
    }

    /// Favorite flag of a sticker. With `raw` (favoriting a sticker never seen in a message)
    /// the row is created when missing. Un-favoriting a sticker that was never used removes
    /// it; a used one stays in the recents.
    pub fn set_sticker_favorite(&self, key: &str, favorite: bool, raw: Option<&[u8]>) -> anyhow::Result<()> {
        if let Some(raw) = raw {
            self.conn
                .prepare_cached("INSERT OR IGNORE INTO stickers(key, raw) VALUES (?1, ?2)")?
                .execute(params![key, raw])?;
        }
        self.conn
            .prepare_cached("UPDATE stickers SET favorite = ?2 WHERE key = ?1")?
            .execute(params![key, favorite])?;
        if !favorite {
            self.conn
                .prepare_cached("DELETE FROM stickers WHERE key = ?1 AND favorite = 0 AND last_used = 0")?
                .execute([key])?;
        }
        Ok(())
    }

    /// The phone removed a sticker from its recents (`last_sticker_sent_ts` in unix s, or
    /// None = unconditionally). A favorite stays, without a recents position; anything
    /// else disappears. Entries used after `sent_ts` are kept.
    pub fn remove_recent_sticker(&self, key: &str, sent_ts: Option<i64>) -> anyhow::Result<()> {
        let limit = sent_ts.unwrap_or(i64::MAX);
        self.conn
            .prepare_cached("UPDATE stickers SET last_used = 0 WHERE key = ?1 AND favorite = 1 AND last_used <= ?2")?
            .execute(params![key, limit])?;
        self.conn
            .prepare_cached("DELETE FROM stickers WHERE key = ?1 AND favorite = 0 AND last_used <= ?2")?
            .execute(params![key, limit])?;
        Ok(())
    }

    pub fn set_sticker_path(&self, key: &str, path: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE stickers SET path = ?2 WHERE key = ?1")?
            .execute(params![key, path])?;
        Ok(())
    }

    /// Rewrite the proto and animated flag after inspecting the downloaded file.
    pub fn set_sticker_media(&self, key: &str, raw: &[u8], animated: bool) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE stickers SET raw = ?2, animated = ?3 WHERE key = ?1")?
            .execute(params![key, raw, animated])?;
        Ok(())
    }

    /// Set the emoji tags (space-separated) of a sticker; without `overwrite` only when it
    /// has none yet.
    pub fn set_sticker_emojis(&self, key: &str, emojis: &str, overwrite: bool) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE stickers SET emojis = ?2 WHERE key = ?1 AND (?3 OR emojis = '')")?
            .execute(params![key, emojis, overwrite])?;
        Ok(())
    }

    /// `(raw StickerMessage, local path)` of a sticker.
    pub fn sticker(&self, key: &str) -> anyhow::Result<Option<(Vec<u8>, Option<String>)>> {
        Ok(self
            .conn
            .prepare_cached("SELECT raw, path FROM stickers WHERE key = ?1")?
            .query_row([key], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    /// Every stored sticker message with a proto, oldest first (backfill).
    pub fn sticker_message_rows(&self) -> anyhow::Result<Vec<StickerMessageRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts, media_path, raw FROM messages WHERE kind = ?1 AND raw IS NOT NULL ORDER BY ts, rowid",
        )?;
        let rows = stmt.query_map([MsgKind::Sticker as i64], |r| {
            Ok(StickerMessageRow { ts: r.get(0)?, media_path: r.get(1)?, raw: r.get(2)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_meta(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()?)
    }

    /// Up to `limit` rows with a stored proto and `rowid > after_rowid`, ascending by rowid.
    pub fn rows_with_raw(&self, after_rowid: i64, limit: usize) -> anyhow::Result<Vec<RawRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT rowid, chat, id, kind, text, forwarded, raw FROM messages \
             WHERE raw IS NOT NULL AND rowid > ?1 ORDER BY rowid LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after_rowid, limit as i64], |r| {
            Ok(RawRow {
                rowid: r.get(0)?,
                chat: r.get(1)?,
                id: r.get(2)?,
                kind: MsgKind::from_i64(r.get(3)?),
                text: r.get(4)?,
                forwarded: r.get(5)?,
                raw: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Rewrite kind/text/forwarded of one message (the FTS trigger follows `text`).
    pub fn set_content(&self, chat: &str, id: &str, kind: MsgKind, text: Option<&str>, forwarded: bool) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("UPDATE messages SET kind = ?1, text = ?2, forwarded = ?3 WHERE chat = ?4 AND id = ?5")?
            .execute(params![kind as i64, text, forwarded, chat, id])?;
        Ok(())
    }

    /// Key/value table `meta`. Keys used: "own_jid" (canonical own PN JID).
    pub fn set_meta(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![key, value])?;
        Ok(())
    }

}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::query::ReadStore;
    use super::*;

    const PN: &str = "549111@s.whatsapp.net";
    const LID: &str = "123@lid";

    struct TestDb {
        path: PathBuf,
        store: Store,
        read: ReadStore,
    }

    impl TestDb {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "wa-lite-store-test-{}-{}.db",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let store = Store::open(&path).unwrap();
            let read = ReadStore::open(&path).unwrap();
            Self { path, store, read }
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let mut p = self.path.clone().into_os_string();
                p.push(suffix);
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn msg(chat: &str, id: &str, ts: i64, text: &str, from_me: bool) -> MessageRow {
        MessageRow {
            chat: chat.into(),
            id: id.into(),
            sender: if from_me { "me@s.whatsapp.net".into() } else { chat.into() },
            sender_raw: chat.into(),
            from_me,
            ts,
            kind: Some(MsgKind::Text),
            text: Some(text.into()),
            ..Default::default()
        }
    }

    #[test]
    fn edit_updates_fts() {
        let db = TestDb::new();
        db.store
            .with(|w| {
                w.insert_message(&msg(PN, "M1", 10, "hello world", false), "hello world", true)?;
                assert!(w.apply_edit(PN, "M1", Some("bye"), None, "bye")?);
                assert!(!w.apply_edit(PN, "missing", Some("x"), None, "x")?);
                Ok(())
            })
            .unwrap();
        let (_, hits) = db.read.search("hello").unwrap();
        assert!(hits.is_empty());
        let (_, hits) = db.read.search("bye").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "M1");
        let m = db.read.message(PN, "M1").unwrap().unwrap();
        assert!(m.edited);
        assert_eq!(m.text.as_deref(), Some("bye"));
        assert_eq!(db.read.chat(PN).unwrap().unwrap().last_preview, "bye");
    }

    #[test]
    fn status_never_moves_backwards() {
        let db = TestDb::new();
        let ids = ["M2".to_string()];
        db.store
            .with(|w| {
                w.insert_message(&msg(PN, "M2", 10, "x", true), "x", false)?;
                assert_eq!(w.set_status(PN, &ids, STATUS_READ)?, 1);
                // Stale and duplicate receipts change nothing (and report it).
                assert_eq!(w.set_status(PN, &ids, STATUS_DELIVERED)?, 0);
                assert_eq!(w.set_status(PN, &ids, STATUS_READ)?, 0);
                Ok(())
            })
            .unwrap();
        assert_eq!(db.read.message(PN, "M2").unwrap().unwrap().status, STATUS_READ);
    }

    #[test]
    fn merge_chat_unifies_lid_and_pn() {
        let db = TestDb::new();
        db.store
            .tx(|w| {
                w.insert_message(&msg(LID, "A", 10, "from lid", false), "from lid", true)?;
                w.insert_message(&msg(PN, "B", 20, "from pn", false), "from pn", true)?;
                w.set_reaction(LID, "A", "someone", "👍")?;
                w.merge_chat(LID, PN)
            })
            .unwrap();
        let chats = db.read.chat_list(false).unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].jid, PN);
        assert_eq!(chats[0].unread, 2);
        assert_eq!(chats[0].last_preview, "from pn");
        let msgs = db.read.messages(PN, None, 100).unwrap();
        assert_eq!(msgs.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(msgs[0].sender, PN);
        assert_eq!(msgs[0].reactions, vec![("👍".to_string(), 1)]);
        assert!(db.read.messages(LID, None, 100).unwrap().is_empty());
    }

    #[test]
    fn merge_chat_without_pn_row_renames() {
        let db = TestDb::new();
        db.store
            .tx(|w| {
                w.insert_message(&msg(LID, "A", 10, "hi", false), "hi", true)?;
                w.merge_chat(LID, PN)
            })
            .unwrap();
        let chats = db.read.chat_list(false).unwrap();
        assert_eq!((chats.len(), chats[0].jid.as_str(), chats[0].unread), (1, PN, 1));
    }

    #[test]
    fn empty_reaction_deletes() {
        let db = TestDb::new();
        db.store
            .with(|w| {
                w.set_meta("own_jid", "me@s.whatsapp.net")?;
                w.insert_message(&msg(PN, "M1", 10, "x", false), "x", false)?;
                w.set_reaction(PN, "M1", "me@s.whatsapp.net", "👍")?;
                w.set_reaction(PN, "M1", PN, "❤️")?;
                Ok(())
            })
            .unwrap();
        let m = db.read.message(PN, "M1").unwrap().unwrap();
        assert_eq!(m.reactions.len(), 2);
        assert_eq!(m.my_reaction.as_deref(), Some("👍"));
        db.store.with(|w| w.set_reaction(PN, "M1", "me@s.whatsapp.net", "")).unwrap();
        let m = db.read.message(PN, "M1").unwrap().unwrap();
        assert_eq!(m.reactions, vec![("❤️".to_string(), 1)]);
        assert_eq!(m.my_reaction, None);
    }

    #[test]
    fn insert_message_is_idempotent() {
        let db = TestDb::new();
        let row = msg(PN, "M1", 10, "x", false);
        db.store
            .with(|w| {
                assert!(w.insert_message(&row, "x", true)?);
                assert!(!w.insert_message(&row, "x", true)?);
                Ok(())
            })
            .unwrap();
        assert_eq!(db.read.chat(PN).unwrap().unwrap().unread, 1);
        assert_eq!(db.read.messages(PN, None, 100).unwrap().len(), 1);
    }

    #[test]
    fn chat_list_order_and_archive_filter() {
        let db = TestDb::new();
        let (a, b, c, d) = ("a@s.whatsapp.net", "b@s.whatsapp.net", "c@s.whatsapp.net", "d@g.us");
        db.store
            .tx(|w| {
                w.insert_message(&msg(a, "1", 100, "a", false), "a", false)?;
                w.insert_message(&msg(b, "1", 200, "b", false), "b", false)?;
                w.insert_message(&msg(c, "1", 50, "c", false), "c", false)?;
                w.insert_message(&msg(d, "1", 300, "d", false), "d", false)?;
                w.set_pinned(c, 5)?;
                w.set_archived(d, true)?;
                w.set_group_name(d, "Dev group")?;
                Ok(())
            })
            .unwrap();
        let jids = |archived| {
            db.read.chat_list(archived).unwrap().into_iter().map(|c| c.jid).collect::<Vec<_>>()
        };
        assert_eq!(jids(false), [c, b, a]);
        assert_eq!(jids(true), [d]);
        assert_eq!(db.read.archived_count().unwrap(), 1);
        let archived = db.read.chat(d).unwrap().unwrap();
        assert!(archived.is_group);
        assert_eq!(archived.name, "Dev group");
    }

    #[test]
    fn names_resolve_in_priority_order() {
        let db = TestDb::new();
        db.store
            .with(|w| {
                w.insert_message(&msg(PN, "1", 1, "x", false), "x", false)?;
                w.insert_message(&msg(LID, "1", 2, "x", false), "x", false)?;
                assert_eq!(w.display_name(PN)?, "+54 9111");
                assert_eq!(w.display_name(LID)?, "123");
                w.upsert_push_name(PN, "Pushy")?;
                w.upsert_push_name(LID, "Pushy")?;
                w.upsert_push_name(PN, "")?;
                assert_eq!(w.display_name(PN)?, "Pushy");
                assert_eq!(w.display_name(LID)?, "~Pushy");
                w.upsert_contact_full_name(PN, "Full Name")?;
                assert_eq!(w.display_name(PN)?, "Full Name");
                Ok(())
            })
            .unwrap();
        let names: Vec<_> = db.read.chat_list(false).unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["~Pushy", "Full Name"]);
        let (chats, _) = db.read.search("full").unwrap();
        assert_eq!(chats.len(), 1);
        let m = db.read.message(PN, "1").unwrap().unwrap();
        assert_eq!(m.sender_name, "Full Name");
    }

    #[test]
    fn migrates_v1_database_keeping_rows() {
        let path = std::env::temp_dir().join(format!("wa-lite-store-v1-{}.db", std::process::id()));
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute(
                "INSERT INTO messages(chat, id, sender, sender_raw, from_me, ts, kind, text) \
                 VALUES (?1, 'OLD', ?1, ?1, 0, 5, 0, 'legacy')",
                [PN],
            )
            .unwrap();
            conn.execute("INSERT INTO chats(jid, is_group, last_ts, last_preview) VALUES (?1, 0, 5, 'legacy')", [PN])
                .unwrap();
        }
        // Opening twice proves the migration is idempotent.
        for round in 0..2 {
            let store = Store::open(&path).unwrap();
            store
                .with(|w| {
                    let old = w.get_message(PN, "OLD")?.unwrap();
                    assert_eq!(old.text.as_deref(), Some("legacy"));
                    assert!(!old.forwarded);
                    assert_eq!(w.avatar_state(PN)?.is_some(), round == 1);
                    w.set_avatar(PN, &AvatarState { pic_id: Some("1".into()), path: None, fetched_at: 9 })
                })
                .unwrap();
            let version: i64 =
                store.lock().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
            assert_eq!(version, SCHEMA_VERSION);
        }
        let read = ReadStore::open(&path).unwrap();
        assert_eq!(read.chat(PN).unwrap().unwrap().last_preview, "legacy");
        drop(read);
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn chat_row_reports_latest_message_details() {
        let db = TestDb::new();
        let (dm, group) = ("111@s.whatsapp.net", "g1@g.us");
        let alice = "56987654321@s.whatsapp.net";
        db.store
            .tx(|w| {
                w.set_group_name(group, "Team")?;
                // DM: latest message is own and delivered.
                w.insert_message(&msg(dm, "1", 10, "in", false), "in", false)?;
                let mut own = msg(dm, "2", 20, "out", true);
                own.status = STATUS_DELIVERED;
                w.insert_message(&own, "out", false)?;
                // Group: latest is from a stranger, then from a named contact, finally own.
                let from = |id: &str, ts, sender: &str, from_me| {
                    let mut m = msg(group, id, ts, "x", from_me);
                    m.sender = sender.into();
                    m
                };
                w.insert_message(&from("g1", 30, alice, false), "x", true)?;
                Ok(())
            })
            .unwrap();
        let dm_row = db.read.chat(dm).unwrap().unwrap();
        assert!(dm_row.last_from_me);
        assert_eq!(dm_row.last_status, STATUS_DELIVERED);
        assert_eq!(dm_row.last_sender_name, None);

        let g = db.read.chat(group).unwrap().unwrap();
        assert!(!g.last_from_me);
        assert_eq!(g.last_status, 0);
        assert_eq!(g.last_sender_name.as_deref(), Some("+56 9 8765 4321"));

        db.store.with(|w| w.upsert_contact_full_name(alice, "Alice")).unwrap();
        assert_eq!(db.read.chat(group).unwrap().unwrap().last_sender_name.as_deref(), Some("Alice"));

        db.store
            .with(|w| {
                let mut own = msg(group, "g2", 40, "mine", true);
                own.status = STATUS_READ;
                w.insert_message(&own, "mine", false).map(drop)
            })
            .unwrap();
        let g = db.read.chat(group).unwrap().unwrap();
        assert!(g.last_from_me);
        assert_eq!(g.last_status, STATUS_READ);
        assert_eq!(g.last_sender_name.as_deref(), Some("You"));
    }

    #[test]
    fn phone_numbers_are_formatted() {
        assert_eq!(format_phone("56987654321"), "+56 9 8765 4321");
        assert_eq!(format_phone("0"), "+0");

        let db = TestDb::new();
        let (chat, group) = ("56987654321@s.whatsapp.net", "g@g.us");
        db.store
            .with(|w| {
                assert_eq!(w.display_name(chat)?, "+56 9 8765 4321");
                w.insert_message(&msg(chat, "1", 1, "needle", false), "needle", false)?;
                let mut m = msg(group, "2", 2, "hey", false);
                m.sender = chat.into();
                m.quoted_id = Some("1".into());
                m.quoted_sender = Some(chat.into());
                w.insert_message(&m, "hey", false)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(db.read.chat(chat).unwrap().unwrap().name, "+56 9 8765 4321");
        assert_eq!(db.read.search("needle").unwrap().1[0].chat_name, "+56 9 8765 4321");
        let m = db.read.message(group, "2").unwrap().unwrap();
        assert_eq!(m.sender_name, "+56 9 8765 4321");
        assert_eq!(m.quoted_sender_name.as_deref(), Some("+56 9 8765 4321"));
        assert_eq!(m.sender_phone.as_deref(), Some("+56 9 8765 4321"));

        // Push name: shown as is, number still available for the "~ Name  +56 …" header.
        db.store.with(|w| w.upsert_push_name(chat, "Pushy")).unwrap();
        let m = db.read.message(group, "2").unwrap().unwrap();
        assert_eq!((m.sender_name.as_str(), m.sender_phone.as_deref()), ("Pushy", Some("+56 9 8765 4321")));

        // Saved contact: no number; own and LID senders: none either.
        db.store.with(|w| w.upsert_contact_full_name(chat, "Saved")).unwrap();
        assert_eq!(db.read.message(group, "2").unwrap().unwrap().sender_phone, None);
        db.store
            .with(|w| {
                let mut lid = msg(group, "3", 3, "l", false);
                lid.sender = LID.into();
                w.insert_message(&lid, "l", false)?;
                w.insert_message(&msg(group, "4", 4, "o", true), "o", false).map(drop)
            })
            .unwrap();
        for id in ["3", "4"] {
            assert_eq!(db.read.message(group, id).unwrap().unwrap().sender_phone, None);
        }
    }

    #[test]
    fn avatars_upsert_and_surface_in_queries() {
        let db = TestDb::new();
        let group = "g@g.us";
        db.store
            .with(|w| {
                assert!(w.avatar_state(PN)?.is_none());
                let mut m = msg(group, "1", 1, "x", false);
                m.sender = PN.into();
                w.insert_message(&m, "x", false)?;
                w.set_avatar(PN, &AvatarState { pic_id: None, path: None, fetched_at: 5 })?;
                let miss = w.avatar_state(PN)?.unwrap();
                assert_eq!((miss.pic_id, miss.path, miss.fetched_at), (None, None, 5));
                w.set_avatar(PN, &AvatarState { pic_id: Some("p1".into()), path: Some("a.jpg".into()), fetched_at: 9 })?;
                w.set_avatar(group, &AvatarState { pic_id: Some("p2".into()), path: Some("g.jpg".into()), fetched_at: 9 })?;
                Ok(())
            })
            .unwrap();
        let state = db.store.with(|w| w.avatar_state(PN)).unwrap().unwrap();
        assert_eq!((state.pic_id.as_deref(), state.path.as_deref(), state.fetched_at), (Some("p1"), Some("a.jpg"), 9));
        assert_eq!(db.read.chat(group).unwrap().unwrap().avatar.as_deref(), Some("g.jpg"));
        assert_eq!(db.read.message(group, "1").unwrap().unwrap().sender_avatar.as_deref(), Some("a.jpg"));
        assert_eq!(db.read.avatar_path(PN).unwrap().as_deref(), Some("a.jpg"));
        assert_eq!(db.read.avatar_path("nobody@s.whatsapp.net").unwrap(), None);
    }

    #[test]
    fn own_jid_comes_from_meta() {
        let db = TestDb::new();
        assert_eq!(db.read.own_jid().unwrap(), None);
        db.store.with(|w| w.set_meta("own_jid", PN)).unwrap();
        assert_eq!(db.read.own_jid().unwrap().as_deref(), Some(PN));
    }

    #[test]
    fn forwarded_round_trips() {
        let db = TestDb::new();
        let mut fwd = msg(PN, "F", 1, "fw", false);
        fwd.forwarded = true;
        db.store
            .with(|w| {
                w.insert_message(&fwd, "fw", false)?;
                w.insert_message(&msg(PN, "N", 2, "plain", false), "plain", false)?;
                assert!(w.get_message(PN, "F")?.unwrap().forwarded);
                assert!(!w.get_message(PN, "N")?.unwrap().forwarded);
                Ok(())
            })
            .unwrap();
        assert!(db.read.message(PN, "F").unwrap().unwrap().forwarded);
        assert!(!db.read.message(PN, "N").unwrap().unwrap().forwarded);
    }

    #[test]
    fn content_backfill_helpers() {
        let db = TestDb::new();
        let mut a = msg(PN, "A", 1, "old", false);
        a.raw = Some(vec![1, 2]);
        db.store
            .with(|w| {
                w.insert_message(&a, "old", false)?;
                w.insert_message(&msg(PN, "B", 2, "no raw", false), "x", false)?;
                let rows = w.rows_with_raw(0, 10)?;
                assert_eq!(rows.len(), 1);
                assert_eq!((rows[0].id.as_str(), rows[0].raw.as_slice(), rows[0].forwarded), ("A", &[1u8, 2][..], false));
                assert!(w.rows_with_raw(rows[0].rowid, 10)?.is_empty());
                w.set_content(PN, "A", MsgKind::Image, Some("new"), true)?;
                let m = w.get_message(PN, "A")?.unwrap();
                assert_eq!((m.kind, m.text.as_deref(), m.forwarded), (Some(MsgKind::Image), Some("new"), true));
                assert_eq!(w.get_meta("k")?, None);
                w.set_meta("k", "v")?;
                assert_eq!(w.get_meta("k")?.as_deref(), Some("v"));
                Ok(())
            })
            .unwrap();
        assert_eq!(db.read.search("new").unwrap().1.len(), 1);
        assert!(db.read.search("old").unwrap().1.is_empty());
    }

    #[test]
    fn own_status_backfill() {
        let db = TestDb::new();
        let group = "g@g.us";
        db.store
            .tx(|w| {
                let own = |chat: &str, id: &str, ts| {
                    let mut m = msg(chat, id, ts, "x", true);
                    m.status = STATUS_SENT;
                    m
                };
                // DM: A is followed by an incoming message (read), B is newer and recent (stays sent).
                w.insert_message(&own(PN, "A", 10), "x", false)?;
                w.insert_message(&msg(PN, "in", 20, "x", false), "x", false)?;
                w.insert_message(&own(PN, "B", 30), "x", false)?;
                // Group messages never become read, old ones become delivered.
                w.insert_message(&own(group, "G", 10), "x", false)?;
                w.insert_message(&msg(group, "gin", 20, "x", false), "x", false)?;
                w.insert_message(&own("2@s.whatsapp.net", "S", 5000), "x", false)?;
                assert_eq!(w.backfill_own_status(5100)?, (1, 2));
                Ok(())
            })
            .unwrap();
        let status = |chat, id| db.read.message(chat, id).unwrap().unwrap().status;
        assert_eq!(status(PN, "A"), STATUS_READ);
        assert_eq!(status(PN, "B"), STATUS_DELIVERED);
        assert_eq!(status(group, "G"), STATUS_DELIVERED);
        assert_eq!(status("2@s.whatsapp.net", "S"), STATUS_SENT);
    }

    #[test]
    fn preview_only_moves_forward() {
        let db = TestDb::new();
        db.store
            .with(|w| {
                w.insert_message(&msg(PN, "1", 10, "x", false), "x", false)?;
                assert!(!w.set_preview_if_newest(PN, 5, "old")?);
                assert!(w.set_preview_if_newest(PN, 12, "Reacted")?);
                Ok(())
            })
            .unwrap();
        let c = db.read.chat(PN).unwrap().unwrap();
        assert_eq!((c.last_preview.as_str(), c.last_ts), ("Reacted", 12));
    }

    #[test]
    fn wipe_clears_everything_including_fts() {
        let db = TestDb::new();
        let media = db.path.with_extension("media");
        std::fs::create_dir_all(&media).unwrap();
        db.store
            .with(|w| {
                w.set_meta("own_jid", "me@s.whatsapp.net")?;
                w.insert_message(&msg(PN, "M1", 10, "findme", false), "findme", true)
            })
            .unwrap();
        db.store.wipe(&media).unwrap();
        assert!(!media.exists());
        assert!(db.read.chat_list(false).unwrap().is_empty());
        assert!(db.read.search("findme").unwrap().1.is_empty());
        db.store.with(|w| w.insert_message(&msg(PN, "M1", 10, "findme", false), "findme", true)).unwrap();
        assert_eq!(db.read.search("findme").unwrap().1.len(), 1);
    }

    #[test]
    fn read_mark_until_keeps_newer_unread() {
        let db = TestDb::new();
        db.store
            .with(|w| {
                w.insert_message(&msg(PN, "A", 10, "a", false), "a", true)?;
                w.insert_message(&msg(PN, "B", 20, "b", false), "b", true)?;
                w.insert_message(&msg(PN, "C", 30, "c", false), "c", true)?;
                w.mark_incoming_read_until(PN, 20)
            })
            .unwrap();
        assert_eq!(db.read.chat(PN).unwrap().unwrap().unread, 1);
        let status = |id: &str| db.read.message(PN, id).unwrap().unwrap().status;
        assert_eq!((status("A"), status("B"), status("C")), (STATUS_SENT, STATUS_SENT, STATUS_PENDING));
        // Replaying the same mark changes nothing; a later bound finishes the job.
        db.store.with(|w| w.mark_incoming_read_until(PN, 20)).unwrap();
        assert_eq!(db.read.chat(PN).unwrap().unwrap().unread, 1);
        db.store.with(|w| w.mark_incoming_read_until(PN, 30)).unwrap();
        assert_eq!(db.read.chat(PN).unwrap().unwrap().unread, 0);
    }

    #[test]
    fn migrates_v2_database_to_stickers() {
        let path = std::env::temp_dir().join(format!("wa-lite-store-v2-{}.db", std::process::id()));
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch("ALTER TABLE messages ADD COLUMN forwarded INTEGER NOT NULL DEFAULT 0;").unwrap();
            conn.execute_batch(SCHEMA_V2).unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute(
                "INSERT INTO messages(chat, id, sender, sender_raw, from_me, ts, kind, text) \
                 VALUES (?1, 'OLD', ?1, ?1, 0, 5, 6, NULL)",
                [PN],
            )
            .unwrap();
        }
        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            store.with(|w| w.upsert_sticker("aa", b"raw", 7, false)).unwrap();
            assert_eq!(
                store.with(|w| w.sticker_message_rows()).unwrap().len(),
                0,
                "kind 6 rows without a proto are not backfill candidates"
            );
            let version: i64 =
                store.lock().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
            assert_eq!(version, 3);
        }
        let read = ReadStore::open(&path).unwrap();
        assert_eq!(read.stickers(10).unwrap().len(), 1);
        drop(read);
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn stickers_list_favorites_first_then_recency() {
        let db = TestDb::new();
        db.store
            .with(|w| {
                w.upsert_sticker("old", b"o", 100, false)?;
                w.upsert_sticker("new", b"n", 300, true)?;
                w.upsert_sticker("mid", b"m", 200, false)?;
                w.set_sticker_favorite("old", true, None)?;
                // A never-seen favorite arrives with its proto and no use.
                w.set_sticker_favorite("fav-only", true, Some(b"f"))?;
                // Older sighting must not move last_used back or replace the newer proto.
                w.upsert_sticker("new", b"stale", 50, false)?;
                w.set_sticker_path("new", "C:/s/new.webp")
            })
            .unwrap();
        let items = db.read.stickers(10).unwrap();
        let keys: Vec<_> = items.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, ["old", "fav-only", "new", "mid"]);
        assert!(items[0].favorite && items[1].favorite && !items[2].favorite);
        assert_eq!(items[1].last_used, 0);
        assert!(items[2].animated);
        assert_eq!(items[2].last_used, 300);
        assert_eq!(items[2].path.as_deref(), Some("C:/s/new.webp"));
        assert_eq!(db.store.with(|w| w.sticker("new")).unwrap().unwrap().0, b"n");
        assert_eq!(db.read.stickers(2).unwrap().len(), 2);

        db.store.with(|w| w.touch_sticker("mid", 400)).unwrap();
        let keys: Vec<_> = db.read.stickers(10).unwrap().into_iter().map(|s| s.key).collect();
        assert_eq!(keys, ["old", "fav-only", "mid", "new"]);
    }

    #[test]
    fn sticker_favorite_toggle_and_removal() {
        let db = TestDb::new();
        let keys = |db: &TestDb| db.read.stickers(10).unwrap().into_iter().map(|s| s.key).collect::<Vec<_>>();
        db.store
            .with(|w| {
                w.upsert_sticker("used", b"u", 10, false)?;
                w.set_sticker_favorite("used", true, None)?;
                w.set_sticker_favorite("never", true, Some(b"n"))?;
                // Without raw nothing is created.
                w.set_sticker_favorite("ghost", true, None)
            })
            .unwrap();
        assert_eq!(keys(&db), ["used", "never"]);

        // Un-favorite: a used sticker stays as a recent, a never-used one vanishes.
        db.store
            .with(|w| {
                w.set_sticker_favorite("used", false, None)?;
                w.set_sticker_favorite("never", false, None)
            })
            .unwrap();
        assert_eq!(keys(&db), ["used"]);
        assert!(!db.read.stickers(10).unwrap()[0].favorite);

        // The phone removes it from its recents: the entry is dropped, unless used since.
        db.store.with(|w| w.remove_recent_sticker("used", Some(5))).unwrap();
        assert_eq!(keys(&db), ["used"]);
        db.store.with(|w| w.remove_recent_sticker("used", Some(10))).unwrap();
        assert!(keys(&db).is_empty());

        // A favorite loses only its recents position.
        db.store
            .with(|w| {
                w.upsert_sticker("fav", b"f", 20, false)?;
                w.set_sticker_favorite("fav", true, None)?;
                w.remove_recent_sticker("fav", None)
            })
            .unwrap();
        let items = db.read.stickers(10).unwrap();
        assert_eq!((items.len(), items[0].favorite, items[0].last_used), (1, true, 0));

        db.store.with(|w| w.set_sticker_emojis("fav", "😂 🤣", false)).unwrap();
        db.store.with(|w| w.set_sticker_emojis("fav", "😢", false)).unwrap();
        assert_eq!(db.read.stickers(10).unwrap()[0].emojis, ["😂", "🤣"]);
        db.store.with(|w| w.set_sticker_emojis("fav", "😢", true)).unwrap();
        assert_eq!(db.read.stickers(10).unwrap()[0].emojis, ["😢"]);

        db.store.wipe(&std::env::temp_dir().join("wa-lite-no-such-media-dir")).unwrap();
        assert!(keys(&db).is_empty());
    }
}
