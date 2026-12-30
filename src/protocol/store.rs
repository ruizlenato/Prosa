// SQLCipher encrypted local store with key verification adapted from ZapFast (MIT License).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::OpenOptions;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use whatsapp_rust::wacore::proto_helpers::MessageExt;
use whatsapp_rust::waproto::whatsapp as wa;
use zeroize::Zeroizing;

const MAX_MEDIA_META_CACHE_ENTRIES: usize = 4096;
const MAX_MEDIA_META_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_META_ENTRY_OVERHEAD: usize = 256;

use super::contacts::phone_digits_from_jid;
use super::models::{
    ChatListItem, ContactItem, MediaAttachment, MessageItem, NewChat, NewContact, NewMessage,
    NewStatus, QuotedMessage, STATUS_TTL_MS, StatusGroup, StatusItem, StatusViewer,
};
use crate::safety::sanitize_display_name;

#[derive(Debug)]
pub enum StoreError {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    InvalidCipher(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(e) => write!(f, "database error: {e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::InvalidCipher(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sql(err)
    }
}

impl From<std::io::Error> for StoreError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptUpdate {
    Updated,
    Unchanged,
    NotFound,
}

struct CachedMediaMeta {
    meta: Option<super::media::MediaMeta>,
    thumb_uri: Option<String>,
    bytes: usize,
    stamp: u64,
}

struct MediaMetaCache {
    entries: HashMap<String, CachedMediaMeta>,
    order: VecDeque<(String, u64)>,
    total_bytes: usize,
    next_stamp: u64,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for MediaMetaCache {
    fn default() -> Self {
        Self::new(MAX_MEDIA_META_CACHE_ENTRIES, MAX_MEDIA_META_CACHE_BYTES)
    }
}

impl MediaMetaCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            next_stamp: 0,
            max_entries,
            max_bytes,
        }
    }

    fn estimate_entry_bytes(
        key: &str,
        meta: Option<&super::media::MediaMeta>,
        thumb_uri: Option<&str>,
    ) -> usize {
        let mut bytes = MEDIA_META_ENTRY_OVERHEAD + key.len();
        if let Some(uri) = thumb_uri {
            bytes += uri.len();
        }
        if let Some(m) = meta {
            bytes += m.cache_key.len();
            if let Some(ref c) = m.caption {
                bytes += c.len();
            }
            if let Some(ref t) = m.jpeg_thumbnail {
                bytes += t.len();
            }
            if let Some(ref w) = m.waveform {
                bytes += w.len();
            }
        }
        bytes
    }

    fn get(&mut self, key: &str) -> Option<(Option<super::media::MediaMeta>, Option<String>)> {
        let (result, stamp) = {
            let entry = self.entries.get_mut(key)?;
            self.next_stamp = self.next_stamp.wrapping_add(1);
            entry.stamp = self.next_stamp;
            ((entry.meta.clone(), entry.thumb_uri.clone()), entry.stamp)
        };
        self.order.push_back((key.to_string(), stamp));
        self.compact_order_if_needed();
        Some(result)
    }

    fn insert(&mut self, key: String, meta: Option<super::media::MediaMeta>) {
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        let bytes = Self::estimate_entry_bytes(&key, meta.as_ref(), None);
        if self.max_entries == 0 || bytes > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.max_entries
            || (self.total_bytes + bytes > self.max_bytes && !self.entries.is_empty())
        {
            if !self.evict_one() {
                break;
            }
        }
        self.next_stamp = self.next_stamp.wrapping_add(1);
        let stamp = self.next_stamp;
        self.total_bytes += bytes;
        self.entries.insert(
            key.clone(),
            CachedMediaMeta {
                meta,
                thumb_uri: None,
                bytes,
                stamp,
            },
        );
        self.order.push_back((key, stamp));
        self.compact_order_if_needed();
    }

    fn strip_thumbnail(&mut self, key: &str, thumb_uri: String) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        if let Some(ref mut meta) = entry.meta {
            meta.jpeg_thumbnail = None;
        }
        entry.thumb_uri = Some(thumb_uri);
        let new_bytes =
            Self::estimate_entry_bytes(key, entry.meta.as_ref(), entry.thumb_uri.as_deref());
        self.total_bytes = self.total_bytes.saturating_sub(entry.bytes) + new_bytes;
        entry.bytes = new_bytes;
    }

    fn remove(&mut self, key: &str) {
        if let Some(removed) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    fn evict_one(&mut self) -> bool {
        while let Some((candidate, stamp)) = self.order.pop_front() {
            if self
                .entries
                .get(&candidate)
                .is_some_and(|entry| entry.stamp == stamp)
            {
                if let Some(removed) = self.entries.remove(&candidate) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                }
                return true;
            }
        }
        false
    }

    fn compact_order_if_needed(&mut self) {
        if self.order.len() > self.entries.len().saturating_mul(4).max(64) {
            self.order.retain(|(key, stamp)| {
                self.entries
                    .get(key)
                    .is_some_and(|entry| entry.stamp == *stamp)
            });
        }
    }
}

pub struct Store {
    conn: Connection,
    media_meta_cache: RefCell<MediaMetaCache>,
}

fn key_literal(key: &[u8; 32]) -> Zeroizing<String> {
    use std::fmt::Write;
    let mut literal = Zeroizing::new(String::with_capacity(67));
    literal.push_str("x'");
    for byte in key {
        let _ = write!(&mut *literal, "{byte:02x}");
    }
    literal.push('\'');
    literal
}

impl Store {
    pub fn open(path: &Path, key: &[u8; 32]) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !path.exists() {
            OpenOptions::new().write(true).create_new(true).open(path)?;
        }

        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "key", key_literal(key).as_str())?;

        let cipher_version: String = conn
            .query_row("PRAGMA cipher_version", [], |row| row.get(0))
            .map_err(|_| StoreError::InvalidCipher("SQLCipher is not active in this build"))?;
        if cipher_version.is_empty() {
            return Err(StoreError::InvalidCipher(
                "SQLCipher reported an empty cipher version",
            ));
        }

        // PRAGMA key alone does not verify the passphrase; force a page read before any migration.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        })?;

        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let store = Self {
            conn,
            media_meta_cache: RefCell::new(MediaMetaCache::default()),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS chats (
                jid TEXT PRIMARY KEY,
                name TEXT NOT NULL DEFAULT '',
                muted INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                last_message_time INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                unread_count INTEGER NOT NULL DEFAULT 0,
                read_through INTEGER,
                participant_count INTEGER,
                admins_only INTEGER NOT NULL DEFAULT 0,
                last_message_id TEXT
            );
            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                chat_jid TEXT NOT NULL,
                sender_jid TEXT NOT NULL,
                is_from_me INTEGER NOT NULL DEFAULT 0,
                is_delivered INTEGER NOT NULL DEFAULT 0,
                is_read INTEGER NOT NULL DEFAULT 0,
                is_played INTEGER NOT NULL DEFAULT 0,
                text_content TEXT,
                message_type TEXT NOT NULL,
                media_type TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                push_name TEXT NOT NULL DEFAULT '',
                edited_at INTEGER,
                raw_proto BLOB,
                is_deleted INTEGER NOT NULL DEFAULT 0,
                quoted_message_id TEXT,
                quoted_sender_jid TEXT,
                quoted_text TEXT,
                quoted_media_type TEXT,
                mentioned_jids TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_messages_chat_ts
                ON messages (chat_jid, timestamp DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_messages_sender_ts
                ON messages (sender_jid, timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_messages_unread
                ON messages (chat_jid, timestamp) WHERE is_from_me = 0 AND is_read = 0;
            CREATE INDEX IF NOT EXISTS idx_chats_list
                ON chats (archived, pinned DESC, last_message_time DESC, jid ASC);
            CREATE TABLE IF NOT EXISTS reactions (
                message_id TEXT NOT NULL,
                sender_jid TEXT NOT NULL,
                emoji TEXT NOT NULL,
                timestamp INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (message_id, sender_jid)
            );
            CREATE INDEX IF NOT EXISTS idx_reactions_message_id
                ON reactions (message_id);
            CREATE INDEX IF NOT EXISTS idx_reactions_sender
                ON reactions (sender_jid);
            CREATE TABLE IF NOT EXISTS contacts (
                jid TEXT PRIMARY KEY,
                full_name TEXT,
                first_name TEXT,
                push_name TEXT,
                phone_number TEXT,
                verified_name TEXT,
                saved INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS lid_mappings (
                lid TEXT PRIMARY KEY,
                pn TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS message_receipts (
                message_id TEXT NOT NULL,
                recipient_jid TEXT NOT NULL,
                delivered INTEGER NOT NULL DEFAULT 0,
                read INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (message_id, recipient_jid)
            );
            CREATE INDEX IF NOT EXISTS idx_message_receipts_msg
                ON message_receipts (message_id);
            CREATE INDEX IF NOT EXISTS idx_message_receipts_recipient
                ON message_receipts (recipient_jid);
            CREATE TABLE IF NOT EXISTS status_updates (
                id TEXT PRIMARY KEY,
                sender_jid TEXT NOT NULL,
                is_from_me INTEGER NOT NULL DEFAULT 0,
                text_content TEXT,
                media_type TEXT NOT NULL,
                bg_argb INTEGER,
                timestamp INTEGER NOT NULL,
                push_name TEXT NOT NULL DEFAULT '',
                raw_proto BLOB,
                is_viewed INTEGER NOT NULL DEFAULT 0,
                is_liked INTEGER NOT NULL DEFAULT 0,
                is_reshared INTEGER NOT NULL DEFAULT 0,
                receipt_sender_jid TEXT,
                mentioned_jids TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_status_updates_ts
                ON status_updates (timestamp DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_status_updates_sender
                ON status_updates (sender_jid);
            CREATE TABLE IF NOT EXISTS status_views (
                status_id TEXT NOT NULL,
                viewer_jid TEXT NOT NULL,
                PRIMARY KEY (status_id, viewer_jid)
            );
            CREATE INDEX IF NOT EXISTS idx_status_views_viewer
                ON status_views (viewer_jid);
            ",
        )?;
        self.ensure_chat_columns()?;
        self.ensure_message_columns()?;
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_quoted_sender
             ON messages (quoted_sender_jid) WHERE quoted_sender_jid IS NOT NULL",
            [],
        )?;
        self.ensure_contact_columns()?;
        self.ensure_status_columns()?;
        self.clean_group_sender_push_names()?;
        self.clean_paired_media_duplicates()?;
        self.backfill_chat_last_message_id()?;
        Ok(())
    }

    fn ensure_chat_columns(&self) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(chats)")?;
        let existing: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        if !existing.iter().any(|name| name == "participant_count") {
            self.conn
                .execute("ALTER TABLE chats ADD COLUMN participant_count INTEGER", [])?;
        }
        if !existing.iter().any(|name| name == "admins_only") {
            self.conn
                .execute("ALTER TABLE chats ADD COLUMN admins_only INTEGER NOT NULL DEFAULT 0", [])?;
        }
        if !existing.iter().any(|name| name == "last_message_id") {
            self.conn
                .execute("ALTER TABLE chats ADD COLUMN last_message_id TEXT", [])?;
        }
        Ok(())
    }

    fn backfill_chat_last_message_id(&self) -> Result<(), StoreError> {
        if self.get_meta("chats_last_message_id_v1").is_some() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE chats
             SET last_message_id = (
                 SELECT m.id FROM messages m
                 WHERE m.chat_jid = chats.jid
                 ORDER BY m.timestamp DESC, m.id DESC
                 LIMIT 1
             )",
            [],
        )?;
        self.set_meta("chats_last_message_id_v1", "1")?;
        Ok(())
    }

    fn ensure_status_columns(&self) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(status_updates)")?;
        let existing: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        if !existing.iter().any(|name| name == "is_liked") {
            self.conn.execute(
                "ALTER TABLE status_updates ADD COLUMN is_liked INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !existing.iter().any(|name| name == "is_reshared") {
            self.conn.execute(
                "ALTER TABLE status_updates ADD COLUMN is_reshared INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !existing.iter().any(|name| name == "receipt_sender_jid") {
            self.conn.execute(
                "ALTER TABLE status_updates ADD COLUMN receipt_sender_jid TEXT",
                [],
            )?;
        }
        Ok(())
    }

    fn ensure_contact_columns(&self) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(contacts)")?;
        let has_col = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|name| name == "verified_name");
        drop(stmt);
        if !has_col {
            self.conn
                .execute("ALTER TABLE contacts ADD COLUMN verified_name TEXT", [])?;
        }
        Ok(())
    }

    fn ensure_message_columns(&self) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(messages)")?;
        let existing: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        for (col, def) in [
            ("is_played", "INTEGER NOT NULL DEFAULT 0"),
            ("is_deleted", "INTEGER NOT NULL DEFAULT 0"),
            ("quoted_message_id", "TEXT"),
            ("quoted_sender_jid", "TEXT"),
            ("quoted_text", "TEXT"),
            ("quoted_media_type", "TEXT"),
            ("mentioned_jids", "TEXT"),
        ] {
            if !existing.iter().any(|name| name == col) {
                self.conn
                    .execute(&format!("ALTER TABLE messages ADD COLUMN {col} {def}"), [])?;
            }
        }
        Ok(())
    }

    fn clean_group_sender_push_names(&self) -> Result<(), StoreError> {
        if self.get_meta("cleanup_group_push_v1").is_some() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE messages
             SET push_name = ''
             WHERE chat_jid LIKE '%@g.us'
               AND push_name != ''
               AND push_name = (SELECT c.name FROM chats c WHERE c.jid = messages.chat_jid)",
            [],
        )?;
        self.set_meta("cleanup_group_push_v1", "1")?;
        Ok(())
    }

    pub fn clean_paired_media_duplicates(&self) -> Result<usize, StoreError> {
        if self.get_meta("paired_media_dedup_v1").is_some() {
            return Ok(0);
        }
        let mut duplicate_ids = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, raw_proto FROM messages
                 WHERE media_type IN ('image', 'video') AND raw_proto IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows.flatten() {
                let (id, raw) = row;
                let Ok(msg) = whatsapp_rust::waproto::codec::message_decode(&raw) else {
                    continue;
                };
                let base = super::history::unwrap_container(&msg);
                let inner = base
                    .associated_child_message
                    .as_option()
                    .and_then(|w| w.message.as_option())
                    .map(super::history::unwrap_container)
                    .unwrap_or(base);
                let paired = inner
                    .image_message
                    .as_option()
                    .and_then(|img| img.context_info.as_option())
                    .or_else(|| {
                        inner
                            .video_message
                            .as_option()
                            .or_else(|| inner.ptv_message.as_option())
                            .and_then(|vid| vid.context_info.as_option())
                    })
                    .and_then(|ctx| ctx.paired_media_type);
                if super::media::is_paired_child_media_type(paired) {
                    duplicate_ids.push(id);
                }
            }
        }

        self.conn.execute_batch("SAVEPOINT paired_media_dedup")?;
        let res = (|| -> Result<(), StoreError> {
            for id in &duplicate_ids {
                self.conn
                    .execute("DELETE FROM reactions WHERE message_id = ?1", params![id])?;
                self.conn.execute(
                    "DELETE FROM message_receipts WHERE message_id = ?1",
                    params![id],
                )?;
                self.conn
                    .execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            }
            if !duplicate_ids.is_empty() {
                self.conn.execute(
                    "UPDATE chats
                     SET last_message_id = (
                         SELECT m.id FROM messages m
                         WHERE m.chat_jid = chats.jid
                         ORDER BY m.timestamp DESC, m.id DESC
                         LIMIT 1
                     )
                     WHERE last_message_id IS NOT NULL
                       AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.id = chats.last_message_id)",
                    [],
                )?;
            }
            self.set_meta("paired_media_dedup_v1", "1")?;
            Ok(())
        })();

        match res {
            Ok(()) => {
                self.conn.execute_batch("RELEASE paired_media_dedup")?;
                if !duplicate_ids.is_empty() {
                    self.media_meta_cache.borrow_mut().clear();
                    tracing::info!(
                        removed = duplicate_ids.len(),
                        "Removed duplicate paired media message rows"
                    );
                }
                Ok(duplicate_ids.len())
            }
            Err(err) => {
                let _ = self
                    .conn
                    .execute_batch("ROLLBACK TO paired_media_dedup; RELEASE paired_media_dedup");
                Err(err)
            }
        }
    }

    pub fn close(self) -> Result<(), StoreError> {
        let _ = self.conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");
        self.conn
            .close()
            .map_err(|(_, err)| StoreError::Sql(err))?;
        Ok(())
    }

    pub fn in_transaction<T, F: FnOnce(&Store) -> T>(&self, f: F) -> Result<T, StoreError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = f(self);
        if let Err(err) = self.conn.execute_batch("COMMIT") {
            let _ = self.conn.execute_batch("ROLLBACK");
            return Err(StoreError::Sql(err));
        }
        Ok(res)
    }

    #[allow(dead_code)]
    pub fn chat_count(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM chats WHERE archived = 0", [], |row| {
                row.get(0)
            })
            .unwrap_or(0)
    }

    pub fn get_chat_notification_info(&self, chat_jid: &str) -> (bool, bool, String, bool) {
        let sql = r"
            SELECT
                c.muted,
                c.archived,
                COALESCE(
                    NULLIF(ct.full_name, ''),
                    NULLIF(ct.verified_name, ''),
                    NULLIF(c.name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ),
                CASE
                    WHEN COALESCE(ct.saved, 0) != 0 OR NULLIF(ct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END
            FROM chats c
            LEFT JOIN contacts ct ON ct.jid = c.jid
            WHERE c.jid = ?1
            LIMIT 1
        ";
        self.conn
            .query_row(sql, params![chat_jid], |row| {
                let muted = row.get::<_, i64>(0)? != 0;
                let archived = row.get::<_, i64>(1)? != 0;
                let name: String = row.get(2)?;
                let saved = row.get::<_, i64>(3)? != 0;
                Ok((muted, archived, sanitize_display_name(&name), saved))
            })
            .optional()
            .ok()
            .flatten()
            .unwrap_or((false, false, String::new(), false))
    }

    pub fn get_sender_display_name(&self, sender_jid: &str) -> Option<String> {
        let sql = r"
            SELECT COALESCE(
                NULLIF(full_name, ''),
                NULLIF(verified_name, ''),
                NULLIF(push_name, ''),
                ''
            )
            FROM contacts
            WHERE jid = ?1
            LIMIT 1
        ";
        self.conn
            .query_row(sql, params![sender_jid], |row| row.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .map(|name| sanitize_display_name(&name))
            .filter(|name| !name.is_empty())
    }

    pub fn get_chat_list(&self) -> Vec<ChatListItem> {
        self.get_chat_list_by_archived(false)
    }

    pub fn get_archived_chat_list(&self) -> Vec<ChatListItem> {
        self.get_chat_list_by_archived(true)
    }

    fn get_chat_list_by_archived(&self, archived: bool) -> Vec<ChatListItem> {
        let sql = r"
            SELECT
                c.jid,
                COALESCE(
                    NULLIF(ct.full_name, ''),
                    NULLIF(ct.verified_name, ''),
                    NULLIF(c.name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ) AS display_name,
                CASE
                    WHEN COALESCE(ct.saved, 0) != 0 OR NULLIF(ct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END AS contact_saved,
                c.muted,
                c.pinned,
                c.last_message_time,
                m.text_content,
                COALESCE(m.media_type, ''),
                COALESCE(
                    NULLIF(sct.first_name, ''),
                    NULLIF(sct.full_name, ''),
                    NULLIF(sct.verified_name, ''),
                    NULLIF(m.push_name, ''),
                    NULLIF(sct.push_name, ''),
                    ''
                ) AS last_sender_name,
                COALESCE(m.sender_jid, ''),
                CASE
                    WHEN COALESCE(sct.saved, 0) != 0 OR NULLIF(sct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END AS last_sender_saved,
                COALESCE(m.is_from_me, 0),
                COALESCE(m.is_delivered, 0),
                COALESCE(m.is_read, 0),
                c.unread_count,
                COALESCE(m.is_deleted, 0),
                COALESCE(c.admins_only, 0),
                m.mentioned_jids
            FROM chats c
            LEFT JOIN contacts ct ON ct.jid = c.jid
            LEFT JOIN messages m ON m.id = c.last_message_id
            LEFT JOIN contacts sct ON sct.jid = m.sender_jid
            WHERE c.archived = ?1
              AND c.jid NOT LIKE '%@newsletter'
              AND c.jid NOT LIKE '%@broadcast'
              AND c.jid NOT LIKE '%@status'
            ORDER BY c.pinned DESC, c.last_message_time DESC, c.jid ASC
        ";

        let Ok(mut stmt) = self.conn.prepare_cached(sql) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![i32::from(archived)], |row| {
            let jid: String = row.get(0)?;
            let raw_display: String = row.get(1)?;
            let contact_saved: bool = row.get::<_, i64>(2)? != 0;
            let raw_sender_name: String = row.get(8)?;
            let is_deleted = row.get::<_, i64>(15)? != 0;
            let mentioned_jids: Option<String> = row.get(17)?;
            let last_message: Option<String> = if is_deleted {
                Some("This message was deleted".to_string())
            } else {
                let raw: Option<String> = row.get(6)?;
                raw.map(|text| self.resolve_mentions_in_text(&text, mentioned_jids.as_deref()))
            };
            let last_media_type: String = if is_deleted {
                String::new()
            } else {
                row.get(7)?
            };
            let avatar_uri = super::avatars::avatar_uri(&jid);
            Ok(ChatListItem {
                jid,
                display_name: sanitize_display_name(&raw_display),
                contact_saved,
                muted: row.get::<_, i64>(3)? != 0,
                pinned: row.get::<_, i64>(4)? != 0,
                admins_only: row.get::<_, i64>(16)? != 0,
                last_message_timestamp: row.get(5)?,
                last_message,
                last_media_type,
                last_sender_name: sanitize_display_name(&raw_sender_name),
                last_sender_jid: row.get(9)?,
                last_sender_saved: row.get::<_, i64>(10)? != 0,
                last_is_from_me: row.get::<_, i64>(11)? != 0,
                last_is_delivered: row.get::<_, i64>(12)? != 0,
                last_is_read: row.get::<_, i64>(13)? != 0,
                unread_count: row.get(14)?,
                avatar_uri,
            })
        }) else {
            return Vec::new();
        };

        rows.filter_map(Result::ok).collect()
    }

    pub fn get_recent_messages(&self, chat_jid: &str, limit: i64) -> Vec<MessageItem> {
        let mut items = self.query_messages_desc(chat_jid, None, limit);
        items.reverse();
        items
    }

    pub fn get_messages_before(
        &self,
        chat_jid: &str,
        before_ts: i64,
        before_id: &str,
        limit: i64,
    ) -> Vec<MessageItem> {
        let mut items = self.query_messages_desc(chat_jid, Some((before_ts, before_id)), limit);
        items.reverse();
        items
    }

    pub fn has_messages_before(&self, chat_jid: &str, before_ts: i64, before_id: &str) -> bool {
        self.conn
            .prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM messages
                    WHERE chat_jid = ?1
                      AND (timestamp < ?2 OR (timestamp = ?2 AND id < ?3))
                    LIMIT 1
                )",
            )
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row(params![chat_jid, before_ts, before_id], |row| {
                    row.get::<_, i64>(0).map(|v| v != 0)
                })
                .ok()
            })
            .unwrap_or(false)
    }

    pub fn get_oldest_message_anchor(&self, chat_jid: &str) -> Option<(String, bool, i64)> {
        self.conn
            .prepare_cached(
                "SELECT id, is_from_me, timestamp FROM messages
                 WHERE chat_jid = ?1
                 ORDER BY timestamp ASC, id ASC
                 LIMIT 1",
            )
            .ok()?
            .query_row(params![chat_jid], |row| {
                let id: String = row.get(0)?;
                let from_me: i64 = row.get(1)?;
                let ts: i64 = row.get(2)?;
                Ok((id, from_me != 0, ts))
            })
            .optional()
            .ok()
            .flatten()
    }

    fn resolve_thumbnail_uri(
        &self,
        cache_entry_id: Option<&str>,
        meta: &super::media::MediaMeta,
        cached_thumb_uri: Option<String>,
    ) -> Option<String> {
        if let Some(uri) = cached_thumb_uri {
            return Some(uri);
        }
        let thumb = meta.jpeg_thumbnail.as_deref()?;
        let uri = super::media::ensure_thumbnail_uri(&meta.cache_key, thumb)?;
        if let Some(entry_id) = cache_entry_id {
            self.media_meta_cache
                .borrow_mut()
                .strip_thumbnail(entry_id, uri.clone());
        }
        Some(uri)
    }

    fn build_media_attachment(
        &self,
        id: &str,
        media_type: &str,
        raw_proto: &[u8],
        decoded_slot: &mut Option<wa::Message>,
    ) -> Option<(MediaAttachment, Option<String>)> {
        let (meta, cached_thumb_uri) =
            self.get_or_decode_media_meta(id, media_type, raw_proto, decoded_slot)?;
        let caption = meta.caption.clone();
        let uri = if meta.is_view_once {
            None
        } else {
            super::media::cached_media_uri(meta.kind, &meta.cache_key)
        };
        let preview_uri = if meta.kind == super::media::MediaKind::Image {
            uri.as_deref()
                .and_then(super::media::cached_image_preview_uri_for_uri)
        } else {
            None
        };
        let thumb_uri = if meta.is_view_once {
            None
        } else if meta.kind == super::media::MediaKind::Video {
            super::media::cached_video_hq_thumb_uri(&meta.cache_key)
                .or_else(|| self.resolve_thumbnail_uri(Some(id), &meta, cached_thumb_uri))
        } else {
            self.resolve_thumbnail_uri(Some(id), &meta, cached_thumb_uri)
        };
        Some((
            MediaAttachment {
                is_video: meta.kind == super::media::MediaKind::Video,
                is_audio: meta.kind == super::media::MediaKind::Audio,
                is_ptt: meta.is_ptt,
                uri,
                preview_uri,
                thumb_uri,
                width: meta.width,
                height: meta.height,
                duration_secs: meta.duration_secs,
                file_length: meta.file_length,
                is_gif: meta.is_gif,
                is_view_once: meta.is_view_once,
                is_hd: meta.is_hd,
                downloading: false,
                waveform: meta.waveform.as_deref().map(<[u8]>::to_vec),
            },
            caption,
        ))
    }

    fn invalidate_media_meta(&self, message_id: &str) {
        self.media_meta_cache.borrow_mut().remove(message_id);
    }

    fn get_or_decode_media_meta(
        &self,
        message_id: &str,
        media_type: &str,
        raw_proto: &[u8],
        decoded_slot: &mut Option<wa::Message>,
    ) -> Option<(super::media::MediaMeta, Option<String>)> {
        if let Some((cached, thumb_uri)) = self.media_meta_cache.borrow_mut().get(message_id) {
            return cached.map(|meta| (meta, thumb_uri));
        }
        if decoded_slot.is_none() {
            *decoded_slot = whatsapp_rust::waproto::codec::message_decode(raw_proto).ok();
        }
        let meta = decoded_slot
            .as_ref()
            .and_then(|msg| super::media::inspect_media_message(message_id, media_type, msg));
        self.media_meta_cache
            .borrow_mut()
            .insert(message_id.to_string(), meta.clone());
        meta.map(|m| (m, None))
    }

    fn extract_quoted_preview_uri_cached(
        &self,
        quoted_message_id: &str,
        quoted_media_type: &str,
        reply_raw_proto: Option<&[u8]>,
        decoded_reply: &mut Option<wa::Message>,
        quoted_raw_proto: Option<&[u8]>,
    ) -> Option<String> {
        if quoted_media_type != "image" && quoted_media_type != "video" {
            return None;
        }
        if let Some(raw) = quoted_raw_proto {
            let mut decoded_quoted = None;
            let (meta, cached_thumb_uri) = if quoted_message_id.is_empty() {
                (
                    whatsapp_rust::waproto::codec::message_decode(raw)
                        .ok()
                        .and_then(|msg| {
                            super::media::inspect_media_message(
                                quoted_message_id,
                                quoted_media_type,
                                &msg,
                            )
                        }),
                    None,
                )
            } else {
                match self.get_or_decode_media_meta(
                    quoted_message_id,
                    quoted_media_type,
                    raw,
                    &mut decoded_quoted,
                ) {
                    Some((meta, thumb_uri)) => (Some(meta), thumb_uri),
                    None => (None, None),
                }
            };
            if let Some(meta) = meta {
                if meta.is_view_once {
                    return None;
                }
                if meta.kind == super::media::MediaKind::Image
                    && let Some(uri) = super::media::cached_media_uri(
                        super::media::MediaKind::Image,
                        &meta.cache_key,
                    )
                {
                    return Some(uri);
                }
                if meta.kind == super::media::MediaKind::Video
                    && let Some(uri) = super::media::cached_video_hq_thumb_uri(&meta.cache_key)
                {
                    return Some(uri);
                }
                let cache_id = (!quoted_message_id.is_empty()).then_some(quoted_message_id);
                if let Some(uri) = self.resolve_thumbnail_uri(cache_id, &meta, cached_thumb_uri) {
                    return Some(uri);
                }
            }
        }
        if decoded_reply.is_none() {
            let reply_raw = reply_raw_proto?;
            *decoded_reply = whatsapp_rust::waproto::codec::message_decode(reply_raw).ok();
        }
        let qm = decoded_reply
            .as_ref()?
            .context_info()?
            .quoted_message
            .as_option()?;
        let fallback_id = if quoted_message_id.is_empty() {
            "q_quote".to_string()
        } else {
            format!("q_{quoted_message_id}")
        };
        let meta = super::media::inspect_media_message(&fallback_id, quoted_media_type, qm)?;
        if meta.is_view_once {
            return None;
        }
        if quoted_media_type == "image" {
            return super::media::cached_media_uri(
                super::media::MediaKind::Image,
                &meta.cache_key,
            )
            .or_else(|| {
                meta.jpeg_thumbnail
                    .as_deref()
                    .and_then(|b| super::media::ensure_thumbnail_uri(&meta.cache_key, b))
            });
        }
        if quoted_media_type == "video" {
            return super::media::cached_video_hq_thumb_uri(&meta.cache_key).or_else(|| {
                meta.jpeg_thumbnail
                    .as_deref()
                    .and_then(|b| super::media::ensure_thumbnail_uri(&meta.cache_key, b))
            });
        }
        None
    }

    fn query_messages_desc(
        &self,
        chat_jid: &str,
        before: Option<(i64, &str)>,
        limit: i64,
    ) -> Vec<MessageItem> {
        let sql = if before.is_some() {
            r"
            SELECT
                m.id,
                m.is_from_me,
                m.is_delivered,
                m.is_read,
                m.sender_jid,
                m.text_content,
                m.timestamp,
                m.push_name,
                m.media_type,
                COALESCE(
                    NULLIF(ct.full_name, ''),
                    NULLIF(ct.first_name, ''),
                    NULLIF(ct.verified_name, ''),
                    NULLIF(m.push_name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ) AS sender_name,
                CASE
                    WHEN COALESCE(ct.saved, 0) != 0 OR NULLIF(ct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END AS sender_saved,
                m.edited_at,
                COALESCE(m.is_deleted, 0) AS is_deleted,
                m.quoted_message_id,
                COALESCE(NULLIF(m.quoted_sender_jid, ''), qm.sender_jid, '') AS quoted_sender_jid,
                CASE
                    WHEN qm.is_deleted = 1 THEN NULL
                    ELSE COALESCE(NULLIF(m.quoted_text, ''), qm.text_content)
                END AS quoted_text,
                COALESCE(NULLIF(m.quoted_media_type, ''), qm.media_type, '') AS quoted_media_type,
                COALESCE(
                    NULLIF(qct.full_name, ''),
                    NULLIF(qct.first_name, ''),
                    NULLIF(qct.verified_name, ''),
                    NULLIF(qct.push_name, ''),
                    NULLIF(qm.push_name, ''),
                    ''
                ) AS quoted_sender_name,
                CASE
                    WHEN COALESCE(qct.saved, 0) != 0 OR NULLIF(qct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END AS quoted_sender_saved,
                CASE
                    WHEN m.quoted_sender_jid = 'me' OR COALESCE(qm.is_from_me, 0) != 0 THEN 1
                    ELSE 0
                END AS quoted_is_from_me,
                CASE
                    WHEN m.media_type IN ('sticker', 'image', 'video', 'audio')
                      OR COALESCE(NULLIF(m.quoted_media_type, ''), qm.media_type, '') IN ('image', 'video')
                    THEN m.raw_proto
                    ELSE NULL
                END AS sticker_proto,
                CASE
                    WHEN COALESCE(qm.is_deleted, 0) = 0 AND qm.media_type IN ('image', 'video')
                    THEN qm.raw_proto
                    ELSE NULL
                END AS quoted_proto,
                m.mentioned_jids,
                qm.mentioned_jids,
                COALESCE(m.is_played, 0)
            FROM messages m
            LEFT JOIN contacts ct ON ct.jid = m.sender_jid
            LEFT JOIN messages qm
                ON m.quoted_message_id IS NOT NULL
                AND m.quoted_message_id != ''
                AND qm.id = m.quoted_message_id
            LEFT JOIN contacts qct
                ON qct.jid = COALESCE(NULLIF(m.quoted_sender_jid, ''), qm.sender_jid)
            WHERE m.chat_jid = ?1
              AND (m.timestamp < ?2 OR (m.timestamp = ?2 AND m.id < ?3))
            ORDER BY m.timestamp DESC, m.id DESC
            LIMIT ?4
            "
        } else {
            r"
            SELECT
                m.id,
                m.is_from_me,
                m.is_delivered,
                m.is_read,
                m.sender_jid,
                m.text_content,
                m.timestamp,
                m.push_name,
                m.media_type,
                COALESCE(
                    NULLIF(ct.full_name, ''),
                    NULLIF(ct.first_name, ''),
                    NULLIF(ct.verified_name, ''),
                    NULLIF(m.push_name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ) AS sender_name,
                CASE
                    WHEN COALESCE(ct.saved, 0) != 0 OR NULLIF(ct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END AS sender_saved,
                m.edited_at,
                COALESCE(m.is_deleted, 0) AS is_deleted,
                m.quoted_message_id,
                COALESCE(NULLIF(m.quoted_sender_jid, ''), qm.sender_jid, '') AS quoted_sender_jid,
                CASE
                    WHEN qm.is_deleted = 1 THEN NULL
                    ELSE COALESCE(NULLIF(m.quoted_text, ''), qm.text_content)
                END AS quoted_text,
                COALESCE(NULLIF(m.quoted_media_type, ''), qm.media_type, '') AS quoted_media_type,
                COALESCE(
                    NULLIF(qct.full_name, ''),
                    NULLIF(qct.first_name, ''),
                    NULLIF(qct.verified_name, ''),
                    NULLIF(qct.push_name, ''),
                    NULLIF(qm.push_name, ''),
                    ''
                ) AS quoted_sender_name,
                CASE
                    WHEN COALESCE(qct.saved, 0) != 0 OR NULLIF(qct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END AS quoted_sender_saved,
                CASE
                    WHEN m.quoted_sender_jid = 'me' OR COALESCE(qm.is_from_me, 0) != 0 THEN 1
                    ELSE 0
                END AS quoted_is_from_me,
                CASE
                    WHEN m.media_type IN ('sticker', 'image', 'video', 'audio')
                      OR COALESCE(NULLIF(m.quoted_media_type, ''), qm.media_type, '') IN ('image', 'video')
                    THEN m.raw_proto
                    ELSE NULL
                END AS sticker_proto,
                CASE
                    WHEN COALESCE(qm.is_deleted, 0) = 0 AND qm.media_type IN ('image', 'video')
                    THEN qm.raw_proto
                    ELSE NULL
                END AS quoted_proto,
                m.mentioned_jids,
                qm.mentioned_jids,
                COALESCE(m.is_played, 0)
            FROM messages m
            LEFT JOIN contacts ct ON ct.jid = m.sender_jid
            LEFT JOIN messages qm
                ON m.quoted_message_id IS NOT NULL
                AND m.quoted_message_id != ''
                AND qm.id = m.quoted_message_id
            LEFT JOIN contacts qct
                ON qct.jid = COALESCE(NULLIF(m.quoted_sender_jid, ''), qm.sender_jid)
            WHERE m.chat_jid = ?1
            ORDER BY m.timestamp DESC, m.id DESC
            LIMIT ?2
            "
        };

        let Ok(mut stmt) = self.conn.prepare_cached(sql) else {
            return Vec::new();
        };
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<MessageItem> {
            let is_from_me = row.get::<_, i64>(1)? != 0;
            let sender_jid: String = row.get(4)?;
            let push_name: String = row.get(7)?;
            let sender_name: String = row.get(9)?;
            let sender_avatar_uri = if is_from_me || sender_jid.is_empty() {
                None
            } else {
                super::avatars::avatar_uri(&sender_jid)
            };
            let quoted_message_id: Option<String> = row.get(13)?;
            let quoted_sender_jid: String = row.get(14)?;
            let raw_quoted_text: Option<String> = row.get(15)?;
            let quoted_media_type: String = row.get(16)?;
            let quoted_sender_name: String = row.get(17)?;
            let quoted_sender_saved = row.get::<_, i64>(18)? != 0;
            let quoted_is_from_me = row.get::<_, i64>(19)? != 0;
            let msg_id: String = row.get(0)?;
            let media_type: String = row.get(8)?;
            let is_deleted = row.get::<_, i64>(12)? != 0;
            let sticker_proto: Option<&[u8]> = row.get_ref(20)?.as_blob_or_null()?;
            let quoted_proto: Option<&[u8]> = row.get_ref(21)?.as_blob_or_null()?;
            let mentioned_jids: Option<String> = row.get(22)?;
            let quoted_mentioned_jids: Option<String> = row.get(23)?;
            let mut decoded_reply: Option<wa::Message> = None;
            let mut text_content: Option<String> = row.get(5)?;
            let (sticker_uri, sticker_audio_uri, sticker_has_audio) =
                if !is_deleted && media_type == "sticker" {
                    if let Some(raw) = sticker_proto
                        && let Some(meta) = super::stickers::inspect_sticker_proto(&msg_id, raw)
                    {
                        let (uri, audio_uri) = super::stickers::cached_sticker_uris(&meta.cache_key);
                        (uri, audio_uri, meta.has_audio)
                    } else {
                        (None, None, false)
                    }
                } else {
                    (None, None, false)
                };
            let media = if !is_deleted
                && matches!(media_type.as_str(), "image" | "video" | "audio")
            {
                if let Some(raw) = sticker_proto
                    && let Some((attachment, caption)) =
                        self.build_media_attachment(&msg_id, &media_type, raw, &mut decoded_reply)
                {
                    if text_content.is_none() && caption.is_some() {
                        text_content = caption;
                    }
                    Some(attachment)
                } else {
                    None
                }
            } else {
                None
            };
            let text_content = text_content
                .map(|text| self.resolve_mentions_in_text(&text, mentioned_jids.as_deref()));
            let quoted_text = raw_quoted_text
                .map(|text| self.resolve_mentions_in_text(&text, quoted_mentioned_jids.as_deref()));
            let has_quote = quoted_message_id.as_deref().is_some_and(|s| !s.is_empty())
                || quoted_text.as_deref().is_some_and(|s| !s.is_empty())
                || !quoted_media_type.is_empty();
            let quoted = has_quote.then(|| {
                let qid = quoted_message_id.unwrap_or_default();
                let thumb_uri = self.extract_quoted_preview_uri_cached(
                    &qid,
                    &quoted_media_type,
                    sticker_proto,
                    &mut decoded_reply,
                    quoted_proto,
                );
                QuotedMessage {
                    message_id: qid,
                    sender_jid: quoted_sender_jid,
                    sender_name: sanitize_display_name(&quoted_sender_name),
                    sender_saved: quoted_sender_saved,
                    is_from_me: quoted_is_from_me,
                    text_content: quoted_text,
                    media_type: quoted_media_type,
                    thumb_uri,
                }
            });
            Ok(MessageItem {
                id: msg_id,
                is_from_me,
                is_delivered: row.get::<_, i64>(2)? != 0,
                is_read: row.get::<_, i64>(3)? != 0,
                is_played: row.get::<_, i64>(24)? != 0,
                sender_jid,
                sender_avatar_uri,
                text_content,
                timestamp: row.get(6)?,
                push_name: sanitize_display_name(&push_name),
                media_type,
                sender_name: sanitize_display_name(&sender_name),
                sender_saved: row.get::<_, i64>(10)? != 0,
                edited_at: row.get(11)?,
                is_deleted,
                reactions: Vec::new(),
                quoted,
                sticker_uri,
                sticker_audio_uri,
                sticker_has_audio,
                media,
            })
        };

        let mapped = match before {
            Some((ts, id)) => stmt.query_map(params![chat_jid, ts, id, limit], map_row),
            None => stmt.query_map(params![chat_jid, limit], map_row),
        };
        let Ok(rows) = mapped else {
            return Vec::new();
        };
        let mut items: Vec<MessageItem> = rows.filter_map(Result::ok).collect();
        let mut reactions = self.load_reactions_map(&items);
        for item in &mut items {
            if let Some(rxns) = reactions.remove(&item.id) {
                item.reactions = rxns;
            }
        }
        items
    }

    fn load_reactions_map(&self, items: &[MessageItem]) -> HashMap<String, Vec<(String, usize)>> {
        const REACTIONS_QUERY_CHUNK: usize = 500;
        let mut out: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        for chunk in items.chunks(REACTIONS_QUERY_CHUNK) {
            let placeholders: String = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT message_id, emoji, COUNT(*) AS cnt
                 FROM reactions
                 WHERE message_id IN ({placeholders})
                 GROUP BY message_id, emoji
                 ORDER BY cnt DESC, emoji ASC"
            );
            let Ok(mut stmt) = self.conn.prepare(&sql) else {
                continue;
            };
            let params = rusqlite::params_from_iter(chunk.iter().map(|m| m.id.as_str()));
            let Ok(rows) = stmt.query_map(params, |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?.max(0) as usize,
                ))
            }) else {
                continue;
            };
            for (msg_id, emoji, count) in rows.flatten() {
                out.entry(msg_id).or_default().push((emoji, count));
            }
        }
        out
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Option<String> {
        self.conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")
            .ok()?
            .query_row(params![key], |row| row.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_own_identity(&self, pn_jid: &str, lid_jid: &str, push_name: &str) {
        if !pn_jid.is_empty() {
            let _ = self.set_meta("own_pn_jid", pn_jid);
        }
        if !lid_jid.is_empty() {
            let _ = self.set_meta("own_lid_jid", lid_jid);
        }
        if !push_name.is_empty() {
            let _ = self.set_meta("own_push_name", push_name);
        }
    }

    fn resolve_mention_label(
        &self,
        raw_jid: &str,
        allow_phone_fallback: bool,
    ) -> Option<String> {
        let mapped_pn = if raw_jid.ends_with("@lid") {
            self.conn
                .prepare_cached("SELECT pn FROM lid_mappings WHERE lid = ?1")
                .ok()
                .and_then(|mut stmt| {
                    stmt.query_row(params![raw_jid], |row| row.get::<_, String>(0))
                        .optional()
                        .ok()
                        .flatten()
                })
        } else {
            None
        };
        let mapped_from_lid = mapped_pn.is_some();
        let canonical = mapped_pn.as_deref().unwrap_or(raw_jid);

        let own_pn = self.get_meta("own_pn_jid");
        let own_lid = self.get_meta("own_lid_jid");
        let is_own = own_pn
            .as_deref()
            .is_some_and(|pn| !pn.is_empty() && (pn == canonical || pn == raw_jid))
            || own_lid
                .as_deref()
                .is_some_and(|lid| !lid.is_empty() && (lid == canonical || lid == raw_jid));
        if is_own {
            if let Some(push) = self.get_meta("own_push_name") {
                let clean = sanitize_display_name(&push);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
            if let Some(pn) = own_pn.as_deref().filter(|p| super::contacts::is_pn_jid(p))
                && let Some(digits) = phone_digits_from_jid(pn)
            {
                let formatted = crate::screens::intl_phone(&digits);
                if !formatted.is_empty() {
                    return Some(formatted);
                }
            }
        }

        let lookup_contact = |jid: &str| -> Option<String> {
            let raw_name: String = self
                .conn
                .prepare_cached(
                    "SELECT COALESCE(
                        NULLIF(full_name, ''),
                        NULLIF(first_name, ''),
                        NULLIF(verified_name, ''),
                        NULLIF(push_name, ''),
                        ''
                    ) FROM contacts WHERE jid = ?1",
                )
                .ok()?
                .query_row(params![jid], |row| row.get(0))
                .optional()
                .ok()
                .flatten()?;
            let clean = sanitize_display_name(&raw_name);
            (!clean.is_empty()).then_some(clean)
        };

        if let Some(name) = lookup_contact(canonical) {
            return Some(name);
        }
        if canonical != raw_jid
            && let Some(name) = lookup_contact(raw_jid)
        {
            return Some(name);
        }

        if (allow_phone_fallback || mapped_from_lid) && super::contacts::is_pn_jid(canonical)
            && let Some(digits) = phone_digits_from_jid(canonical)
        {
            let formatted = crate::screens::intl_phone(&digits);
            if !formatted.is_empty() {
                return Some(formatted);
            }
        }

        None
    }

    fn resolve_mentions_in_text(&self, text: &str, mentioned_jids: Option<&str>) -> String {
        if !text.contains('@') {
            return text.to_string();
        }
        let lowered = text.to_ascii_lowercase();
        let mut url_ranges = Vec::new();
        let mut search_from = 0;
        while search_from < lowered.len() {
            let slice = &lowered[search_from..];
            let next_rel = match (slice.find("http://"), slice.find("https://")) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => break,
            };
            let start = search_from + next_rel;
            let len = text[start..]
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(text.len() - start);
            let end = start + len;
            url_ranges.push((start, end));
            search_from = end;
        }

        let explicit_mentions: Vec<&str> = mentioned_jids
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let mut out: Option<String> = None;
        let mut copied = 0;
        for (at, _) in text.match_indices('@') {
            if at < copied {
                continue;
            }
            if text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric())
            {
                continue;
            }
            if url_ranges.iter().any(|(s, e)| at >= *s && at < *e) {
                continue;
            }
            let after = &text[at + 1..];
            let digit_len = after
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(after.len());
            if digit_len == 0 {
                continue;
            }
            let digits = &after[..digit_len];
            let resolved = if let Some(jid) = explicit_mentions
                .iter()
                .copied()
                .find(|jid| jid.split('@').next() == Some(digits))
            {
                self.resolve_mention_label(jid, true)
            } else if digits.len() >= 7 {
                self.resolve_mention_label(&format!("{digits}@lid"), false)
                    .or_else(|| {
                        self.resolve_mention_label(&format!("{digits}@s.whatsapp.net"), false)
                    })
            } else {
                None
            };
            let Some(label) = resolved else {
                continue;
            };
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.push_str(&text[copied..at]);
            buf.push('@');
            buf.push_str(&label);
            copied = at + 1 + digit_len;
        }
        match out {
            Some(mut buf) => {
                buf.push_str(&text[copied..]);
                buf
            }
            None => text.to_string(),
        }
    }

    pub fn upsert_contact(&self, contact: &NewContact) -> Result<(), StoreError> {
        let full_name = contact
            .full_name
            .as_deref()
            .map(sanitize_display_name)
            .filter(|s| !s.is_empty());
        let first_name = contact
            .first_name
            .as_deref()
            .map(sanitize_display_name)
            .filter(|s| !s.is_empty());
        let push_name = contact
            .push_name
            .as_deref()
            .map(sanitize_display_name)
            .filter(|s| !s.is_empty());
        let phone_number = contact
            .phone_number
            .clone()
            .filter(|_| phone_digits_from_jid(&contact.jid).is_some())
            .or_else(|| phone_digits_from_jid(&contact.jid));

        self.conn
            .prepare_cached(
                "INSERT INTO contacts (jid, full_name, first_name, push_name, phone_number, saved)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(jid) DO UPDATE SET
                     full_name = COALESCE(excluded.full_name, contacts.full_name),
                     first_name = COALESCE(excluded.first_name, contacts.first_name),
                     push_name = COALESCE(excluded.push_name, contacts.push_name),
                     phone_number = COALESCE(excluded.phone_number, contacts.phone_number),
                     saved = MAX(contacts.saved, excluded.saved)",
            )?
            .execute(params![
                contact.jid,
                full_name,
                first_name,
                push_name,
                phone_number,
                i32::from(contact.saved),
            ])?;
        Ok(())
    }

    pub fn upsert_push_name(&self, jid: &str, push_name: &str) -> Result<(), StoreError> {
        let clean = sanitize_display_name(push_name);
        if clean.is_empty() {
            return Ok(());
        }
        let phone_number = phone_digits_from_jid(jid);
        self.conn
            .prepare_cached(
                "INSERT INTO contacts (jid, push_name, phone_number, saved)
                 VALUES (?1, ?2, ?3, 0)
                 ON CONFLICT(jid) DO UPDATE SET
                     push_name = excluded.push_name,
                     phone_number = COALESCE(contacts.phone_number, excluded.phone_number)",
            )?
            .execute(params![jid, clean, phone_number])?;
        Ok(())
    }

    pub fn upsert_verified_name(&self, jid: &str, verified_name: &str) -> Result<(), StoreError> {
        let clean = sanitize_display_name(verified_name);
        if clean.is_empty() {
            return Ok(());
        }
        let phone_number = phone_digits_from_jid(jid);
        self.conn
            .prepare_cached(
                "INSERT INTO contacts (jid, verified_name, phone_number, saved)
                 VALUES (?1, ?2, ?3, 0)
                 ON CONFLICT(jid) DO UPDATE SET
                     verified_name = excluded.verified_name,
                     phone_number = COALESCE(contacts.phone_number, excluded.phone_number)",
            )?
            .execute(params![jid, clean, phone_number])?;
        Ok(())
    }

    pub fn dm_missing_verified_name(&self, jid: &str) -> bool {
        self.conn
            .prepare_cached(
                "SELECT EXISTS(
                    SELECT 1
                    FROM chats c
                    LEFT JOIN contacts ct ON ct.jid = c.jid
                    WHERE c.jid = ?1
                      AND c.archived = 0
                      AND c.jid NOT LIKE '%@g.us'
                      AND c.jid NOT LIKE '%@newsletter'
                      AND c.jid NOT LIKE '%@broadcast'
                      AND c.jid NOT LIKE '%@status'
                      AND COALESCE(ct.saved, 0) = 0
                      AND COALESCE(ct.verified_name, '') = ''
                )",
            )
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row(params![jid], |row| row.get::<_, i64>(0).map(|v| v != 0))
                    .ok()
            })
            .unwrap_or(false)
    }

    pub fn unsaved_dm_jids_missing_verified_name(&self) -> Vec<String> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT c.jid
             FROM chats c
             LEFT JOIN contacts ct ON ct.jid = c.jid
             WHERE c.archived = 0
               AND c.jid NOT LIKE '%@g.us'
               AND c.jid NOT LIKE '%@newsletter'
               AND c.jid NOT LIKE '%@broadcast'
               AND c.jid NOT LIKE '%@status'
               AND COALESCE(ct.saved, 0) = 0
               AND COALESCE(ct.verified_name, '') = ''
             ORDER BY c.last_message_time DESC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    #[allow(dead_code)]
    pub fn get_contacts(&self) -> Vec<ContactItem> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT jid, full_name, first_name, push_name, phone_number, saved
             FROM contacts
             ORDER BY COALESCE(NULLIF(full_name, ''), NULLIF(push_name, ''), jid) ASC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok(ContactItem {
                jid: row.get(0)?,
                full_name: row.get(1)?,
                first_name: row.get(2)?,
                push_name: row.get(3)?,
                phone_number: row.get(4)?,
                saved: row.get::<_, i64>(5)? != 0,
            })
        }) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    pub fn resolve_contact_display(&self, jid: &str) -> (String, bool) {
        let row: Option<(String, bool)> = self
            .conn
            .query_row(
                "SELECT
                    COALESCE(
                        NULLIF(first_name, ''),
                        NULLIF(full_name, ''),
                        NULLIF(verified_name, ''),
                        NULLIF(push_name, ''),
                        ''
                    ),
                    CASE
                        WHEN COALESCE(saved, 0) != 0 OR NULLIF(verified_name, '') IS NOT NULL THEN 1
                        ELSE 0
                    END
                 FROM contacts
                 WHERE jid = ?1",
                params![jid],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .optional()
            .ok()
            .flatten();

        let (name, saved) = row.unwrap_or_default();
        let clean = sanitize_display_name(&name);
        if !clean.is_empty() {
            return (clean, saved);
        }

        let fallback: Option<String> = self
            .conn
            .query_row(
                "SELECT push_name FROM messages
                 WHERE sender_jid = ?1 AND push_name != ''
                 ORDER BY timestamp DESC
                 LIMIT 1",
                params![jid],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        (
            fallback
                .as_deref()
                .map(sanitize_display_name)
                .unwrap_or_default(),
            saved,
        )
    }

    pub fn upsert_lid_mapping(&self, lid: &str, pn: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO lid_mappings (lid, pn) VALUES (?1, ?2)
             ON CONFLICT(lid) DO UPDATE SET pn = excluded.pn",
            params![lid, pn],
        )?;
        Ok(())
    }

    pub fn load_lid_mappings(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        let Ok(mut stmt) = self.conn.prepare("SELECT lid, pn FROM lid_mappings") else {
            return map;
        };
        if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))) {
            for row in rows.flatten() {
                map.insert(row.0, row.1);
            }
        }
        map
    }

    pub fn reconcile_lid_to_pn(&self, lid: &str, pn: &str) -> Result<(), StoreError> {
        if lid == pn {
            return Ok(());
        }
        let has_rows: i64 = self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM contacts WHERE jid = ?1)
                     OR EXISTS(SELECT 1 FROM chats WHERE jid = ?1)
                     OR EXISTS(SELECT 1 FROM messages WHERE chat_jid = ?1)
                     OR EXISTS(SELECT 1 FROM messages WHERE sender_jid = ?1)
                     OR EXISTS(SELECT 1 FROM messages WHERE quoted_sender_jid = ?1)
                     OR EXISTS(SELECT 1 FROM reactions WHERE sender_jid = ?1)
                     OR EXISTS(SELECT 1 FROM message_receipts WHERE recipient_jid = ?1)
                     OR EXISTS(SELECT 1 FROM status_updates WHERE sender_jid = ?1)
                     OR EXISTS(SELECT 1 FROM status_views WHERE viewer_jid = ?1)",
            )?
            .query_row(params![lid], |row| row.get(0))?;
        if has_rows == 0 {
            return Ok(());
        }
        let phone = phone_digits_from_jid(pn);
        self.conn.execute_batch("SAVEPOINT reconcile_lid")?;
        let res = (|| -> Result<(), StoreError> {
            self.conn
                .prepare_cached(
                    "INSERT INTO contacts (jid, full_name, first_name, push_name, phone_number, verified_name, saved)
                     SELECT ?2, full_name, first_name, push_name, ?3, verified_name, saved
                     FROM contacts WHERE jid = ?1
                     ON CONFLICT(jid) DO UPDATE SET
                         full_name = COALESCE(NULLIF(contacts.full_name, ''), excluded.full_name),
                         first_name = COALESCE(NULLIF(contacts.first_name, ''), excluded.first_name),
                         push_name = COALESCE(NULLIF(contacts.push_name, ''), excluded.push_name),
                         phone_number = COALESCE(contacts.phone_number, excluded.phone_number),
                         verified_name = COALESCE(NULLIF(contacts.verified_name, ''), excluded.verified_name),
                         saved = MAX(contacts.saved, excluded.saved)",
                )?
                .execute(params![lid, pn, phone])?;
            self.conn
                .prepare_cached("DELETE FROM contacts WHERE jid = ?1")?
                .execute(params![lid])?;

            let mut chat_or_msg_changed = false;
            chat_or_msg_changed |= self
                .conn
                .prepare_cached(
                    "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived, unread_count, read_through)
                     SELECT ?2, name, muted, pinned, last_message_time, archived, unread_count, read_through
                     FROM chats WHERE jid = ?1
                     ON CONFLICT(jid) DO UPDATE SET
                         name = CASE WHEN chats.name = '' THEN excluded.name ELSE chats.name END,
                         muted = MAX(chats.muted, excluded.muted),
                         pinned = MAX(chats.pinned, excluded.pinned),
                         last_message_time = MAX(chats.last_message_time, excluded.last_message_time),
                         archived = MAX(chats.archived, excluded.archived),
                         unread_count = chats.unread_count + excluded.unread_count,
                         read_through = CASE
                             WHEN chats.read_through IS NULL THEN excluded.read_through
                             WHEN excluded.read_through IS NULL THEN chats.read_through
                             ELSE MAX(chats.read_through, excluded.read_through)
                         END",
                )?
                .execute(params![lid, pn])?
                > 0;
            chat_or_msg_changed |= self
                .conn
                .prepare_cached("DELETE FROM chats WHERE jid = ?1")?
                .execute(params![lid])?
                > 0;

            chat_or_msg_changed |= self
                .conn
                .prepare_cached("UPDATE OR IGNORE messages SET chat_jid = ?2 WHERE chat_jid = ?1")?
                .execute(params![lid, pn])?
                > 0;
            chat_or_msg_changed |= self
                .conn
                .prepare_cached("DELETE FROM messages WHERE chat_jid = ?1")?
                .execute(params![lid])?
                > 0;
            self.conn
                .prepare_cached("UPDATE messages SET sender_jid = ?2 WHERE sender_jid = ?1")?
                .execute(params![lid, pn])?;
            self.conn
                .prepare_cached(
                    "UPDATE messages SET quoted_sender_jid = ?2 WHERE quoted_sender_jid = ?1",
                )?
                .execute(params![lid, pn])?;
            self.conn
                .prepare_cached("UPDATE OR IGNORE reactions SET sender_jid = ?2 WHERE sender_jid = ?1")?
                .execute(params![lid, pn])?;
            self.conn
                .prepare_cached("DELETE FROM reactions WHERE sender_jid = ?1")?
                .execute(params![lid])?;
            self.conn
                .prepare_cached(
                    "INSERT INTO message_receipts (message_id, recipient_jid, delivered, read)
                     SELECT message_id, ?2, delivered, read
                     FROM message_receipts WHERE recipient_jid = ?1
                     ON CONFLICT(message_id, recipient_jid) DO UPDATE SET
                         delivered = MAX(message_receipts.delivered, excluded.delivered),
                         read = MAX(message_receipts.read, excluded.read)",
                )?
                .execute(params![lid, pn])?;
            self.conn
                .prepare_cached("DELETE FROM message_receipts WHERE recipient_jid = ?1")?
                .execute(params![lid])?;
            self.conn
                .prepare_cached("UPDATE status_updates SET sender_jid = ?2 WHERE sender_jid = ?1")?
                .execute(params![lid, pn])?;
            self.conn
                .prepare_cached(
                    "INSERT OR IGNORE INTO status_views (status_id, viewer_jid)
                     SELECT status_id, ?2 FROM status_views WHERE viewer_jid = ?1",
                )?
                .execute(params![lid, pn])?;
            self.conn
                .prepare_cached("DELETE FROM status_views WHERE viewer_jid = ?1")?
                .execute(params![lid])?;
            if chat_or_msg_changed {
                self.refresh_chat_last_message(pn, false)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.conn.execute_batch("RELEASE reconcile_lid")?;
                Ok(())
            }
            Err(err) => {
                let _ = self
                    .conn
                    .execute_batch("ROLLBACK TO reconcile_lid; RELEASE reconcile_lid");
                Err(err)
            }
        }
    }

    fn refresh_chat_last_message(
        &self,
        chat_jid: &str,
        reset_time_if_empty: bool,
    ) -> Result<(), StoreError> {
        let latest: Option<(String, i64)> = self
            .conn
            .prepare_cached(
                "SELECT id, timestamp FROM messages
                 WHERE chat_jid = ?1
                 ORDER BY timestamp DESC, id DESC
                 LIMIT 1",
            )?
            .query_row(params![chat_jid], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        match (latest, reset_time_if_empty) {
            (Some((id, ts)), true) => {
                self.conn
                    .prepare_cached(
                        "UPDATE chats SET last_message_id = ?2, last_message_time = ?3 WHERE jid = ?1",
                    )?
                    .execute(params![chat_jid, id, ts])?;
            }
            (Some((id, ts)), false) => {
                self.conn
                    .prepare_cached(
                        "UPDATE chats SET last_message_id = ?2, last_message_time = MAX(last_message_time, ?3) WHERE jid = ?1",
                    )?
                    .execute(params![chat_jid, id, ts])?;
            }
            (None, true) => {
                self.conn
                    .prepare_cached(
                        "UPDATE chats SET last_message_id = NULL, last_message_time = 0 WHERE jid = ?1",
                    )?
                    .execute(params![chat_jid])?;
            }
            (None, false) => {
                self.conn
                    .prepare_cached("UPDATE chats SET last_message_id = NULL WHERE jid = ?1")?
                    .execute(params![chat_jid])?;
            }
        }
        Ok(())
    }

    pub fn chat_exists(&self, chat_jid: &str) -> bool {
        self.conn
            .prepare_cached("SELECT 1 FROM chats WHERE jid = ?1 LIMIT 1")
            .ok()
            .and_then(|mut stmt| stmt.query_row(params![chat_jid], |_| Ok(())).optional().ok())
            .flatten()
            .is_some()
    }

    pub fn upsert_chat(&self, chat: &NewChat, overwrite_name: bool) -> Result<(), StoreError> {
        let name = sanitize_display_name(&chat.name);
        if overwrite_name {
            self.conn.execute(
                "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(jid) DO UPDATE SET
                     name = CASE WHEN excluded.name != '' THEN excluded.name ELSE chats.name END,
                     muted = MAX(chats.muted, excluded.muted),
                     pinned = MAX(chats.pinned, excluded.pinned),
                     last_message_time = MAX(chats.last_message_time, excluded.last_message_time),
                     archived = MAX(chats.archived, excluded.archived)",
                params![
                    chat.jid,
                    name,
                    i32::from(chat.muted),
                    i32::from(chat.pinned),
                    chat.last_message_time,
                    i32::from(chat.archived),
                ],
            )?;
        } else {
            self.conn.execute(
                "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(jid) DO UPDATE SET
                     name = CASE WHEN chats.name = '' THEN excluded.name ELSE chats.name END,
                     muted = MAX(chats.muted, excluded.muted),
                     pinned = MAX(chats.pinned, excluded.pinned),
                     last_message_time = MAX(chats.last_message_time, excluded.last_message_time),
                     archived = MAX(chats.archived, excluded.archived)",
                params![
                    chat.jid,
                    name,
                    i32::from(chat.muted),
                    i32::from(chat.pinned),
                    chat.last_message_time,
                    i32::from(chat.archived),
                ],
            )?;
        }
        Ok(())
    }

    pub fn set_chat_name(
        &self,
        chat_jid: &str,
        name: &str,
        overwrite: bool,
    ) -> Result<(), StoreError> {
        let clean = sanitize_display_name(name);
        if clean.is_empty() {
            return Ok(());
        }
        let sql = if overwrite {
            "INSERT INTO chats (jid, name) VALUES (?1, ?2)
             ON CONFLICT(jid) DO UPDATE SET name = excluded.name"
        } else {
            "INSERT INTO chats (jid, name) VALUES (?1, ?2)
             ON CONFLICT(jid) DO UPDATE SET
                 name = CASE WHEN chats.name = '' THEN excluded.name ELSE chats.name END"
        };
        self.conn.execute(sql, params![chat_jid, clean])?;
        Ok(())
    }

    pub fn save_message(
        &self,
        msg: &NewMessage,
        early_receipt: Option<(bool, bool)>,
    ) -> Result<bool, StoreError> {
        self.conn
            .prepare_cached(
                "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived, last_message_id)
                 VALUES (?1, '', 0, 0, ?2, 0, ?3)
                 ON CONFLICT(jid) DO UPDATE SET
                     last_message_time = MAX(chats.last_message_time, excluded.last_message_time),
                     last_message_id = CASE
                         WHEN chats.last_message_id IS NULL THEN excluded.last_message_id
                         WHEN excluded.last_message_time > COALESCE(
                             (SELECT m.timestamp FROM messages m WHERE m.id = chats.last_message_id),
                             -1
                         ) THEN excluded.last_message_id
                         WHEN excluded.last_message_time = COALESCE(
                             (SELECT m.timestamp FROM messages m WHERE m.id = chats.last_message_id),
                             -1
                         ) AND excluded.last_message_id > chats.last_message_id THEN excluded.last_message_id
                         ELSE chats.last_message_id
                     END",
            )?
            .execute(params![msg.chat_jid, msg.timestamp, msg.id])?;

        let clean_push = sanitize_display_name(&msg.push_name);
        let mentioned_jids =
            (!msg.mentioned_jids.is_empty()).then(|| msg.mentioned_jids.join(","));
        let inserted = self
            .conn
            .prepare_cached(
                "INSERT OR IGNORE INTO messages
                 (id, chat_jid, sender_jid, is_from_me, is_delivered, is_read, is_played, text_content,
                  message_type, media_type, timestamp, push_name, edited_at, raw_proto,
                  quoted_message_id, quoted_sender_jid, quoted_text, quoted_media_type,
                  mentioned_jids)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            )?
            .execute(params![
                msg.id,
                msg.chat_jid,
                msg.sender_jid,
                i32::from(msg.is_from_me),
                i32::from(msg.is_delivered),
                i32::from(msg.is_read),
                i32::from(msg.is_played),
                msg.text_content,
                msg.message_type,
                msg.media_type,
                msg.timestamp,
                clean_push,
                msg.edited_at,
                msg.raw_proto,
                msg.quoted_message_id,
                msg.quoted_sender_jid,
                msg.quoted_text,
                msg.quoted_media_type,
                mentioned_jids,
            ])?
            > 0;

        if !inserted {
            if let (Some(edited_at), Some(text)) = (msg.edited_at, msg.text_content.as_deref()) {
                self.conn
                    .prepare_cached(
                        "UPDATE messages SET text_content = ?3, edited_at = ?4
                         WHERE id = ?1 AND chat_jid = ?2 AND is_deleted = 0
                           AND COALESCE(edited_at, 0) <= ?4",
                    )?
                    .execute(params![msg.id, msg.chat_jid, text, edited_at])?;
            }
            if msg.quoted_message_id.is_some()
                || msg.quoted_text.is_some()
                || msg.quoted_media_type.is_some()
                || mentioned_jids.is_some()
            {
                self.conn
                    .prepare_cached(
                        "UPDATE messages SET
                             quoted_message_id = COALESCE(quoted_message_id, ?2),
                             quoted_sender_jid = COALESCE(quoted_sender_jid, ?3),
                             quoted_text = COALESCE(quoted_text, ?4),
                             quoted_media_type = COALESCE(quoted_media_type, ?5),
                             mentioned_jids = COALESCE(mentioned_jids, ?6)
                         WHERE id = ?1",
                    )?
                    .execute(params![
                        msg.id,
                        msg.quoted_message_id,
                        msg.quoted_sender_jid,
                        msg.quoted_text,
                        msg.quoted_media_type,
                        mentioned_jids,
                    ])?;
            }
            if msg.is_from_me {
                self.conn
                    .prepare_cached(
                        "UPDATE messages SET is_delivered = MAX(is_delivered, ?2),
                         is_read = MAX(is_read, ?3), is_played = MAX(is_played, ?4)
                         WHERE id = ?1 AND is_from_me = 1",
                    )?
                    .execute(params![
                        msg.id,
                        i32::from(msg.is_delivered),
                        i32::from(msg.is_read),
                        i32::from(msg.is_played),
                    ])?;
            }
        }

        if inserted {
            if msg.is_from_me && msg.chat_jid.ends_with("@g.us") {
                let _ = self.recompute_group_receipt_for_message(&msg.chat_jid, &msg.id);
            } else if let Some((delivered, read)) = early_receipt {
                self.conn
                    .prepare_cached(
                        "UPDATE messages SET is_delivered = MAX(is_delivered, ?2),
                         is_read = MAX(is_read, ?3) WHERE id = ?1",
                    )?
                    .execute(params![msg.id, i32::from(delivered), i32::from(read)])?;
            }
        }
        Ok(inserted)
    }

    pub fn bump_chat_unread(&self, chat_jid: &str, msg_ts: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE chats SET unread_count = unread_count + 1
             WHERE jid = ?1 AND (read_through IS NULL OR ?2 > read_through)",
            params![chat_jid, msg_ts],
        )?;
        Ok(())
    }

    pub fn mark_read_through(&self, chat_jid: &str, through_ts: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE chats SET read_through = CASE
                 WHEN read_through IS NULL THEN ?2
                 ELSE MAX(read_through, ?2)
             END
             WHERE jid = ?1",
            params![chat_jid, through_ts],
        )?;
        self.conn.execute(
            "UPDATE messages SET is_read = 1
             WHERE chat_jid = ?1 AND is_from_me = 0 AND is_read = 0 AND timestamp <= ?2",
            params![chat_jid, through_ts],
        )?;
        self.conn.execute(
            "UPDATE chats SET unread_count = (
                 SELECT COUNT(*) FROM messages m
                 WHERE m.chat_jid = ?1 AND m.is_from_me = 0 AND m.is_read = 0
                   AND m.timestamp > COALESCE(chats.read_through, 0)
             )
             WHERE jid = ?1",
            params![chat_jid],
        )?;
        Ok(())
    }

    pub fn mark_chat_read_all(
        &self,
        chat_jid: &str,
    ) -> Result<(Vec<(String, String)>, i64, bool), StoreError> {
        let mut targets = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, sender_jid FROM messages
                 WHERE chat_jid = ?1 AND is_from_me = 0 AND is_read = 0",
            )?;
            let rows = stmt.query_map(params![chat_jid], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows.flatten() {
                targets.push(row);
            }
        }
        let max_ts: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(timestamp), 0) FROM messages WHERE chat_jid = ?1",
                params![chat_jid],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if !targets.is_empty() {
            self.conn.execute(
                "UPDATE messages SET is_read = 1 WHERE chat_jid = ?1 AND is_from_me = 0 AND is_read = 0",
                params![chat_jid],
            )?;
        }
        let unread_cleared = self.conn.execute(
            "UPDATE chats SET unread_count = 0,
                 read_through = CASE
                     WHEN read_through IS NULL THEN ?2
                     ELSE MAX(read_through, ?2)
                 END
             WHERE jid = ?1 AND unread_count != 0",
            params![chat_jid, max_ts],
        )? > 0;
        if !unread_cleared {
            self.conn.execute(
                "UPDATE chats SET read_through = CASE
                     WHEN read_through IS NULL THEN ?2
                     ELSE MAX(read_through, ?2)
                 END
                 WHERE jid = ?1 AND (read_through IS NULL OR read_through < ?2)",
                params![chat_jid, max_ts],
            )?;
        }
        let changed = unread_cleared || !targets.is_empty();
        Ok((targets, max_ts, changed))
    }

    pub fn set_chat_unread_max(&self, chat_jid: &str, count: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE chats SET unread_count = MAX(unread_count, ?2) WHERE jid = ?1",
            params![chat_jid, count],
        )?;
        Ok(())
    }

    pub fn history_unread(&self, chat_jid: &str, remote_unread: i64) -> i64 {
        let read_through: Option<i64> = self
            .conn
            .query_row(
                "SELECT read_through FROM chats WHERE jid = ?1",
                params![chat_jid],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten();
        match read_through {
            Some(rt) => self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM messages
                     WHERE chat_jid = ?1 AND is_from_me = 0 AND is_read = 0 AND timestamp > ?2",
                    params![chat_jid, rt],
                    |row| row.get(0),
                )
                .unwrap_or(0),
            None => remote_unread,
        }
    }

    pub fn set_chat_pinned(&self, chat_jid: &str, pinned: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived)
             VALUES (?1, '', 0, ?2, 0, 0)
             ON CONFLICT(jid) DO UPDATE SET pinned = excluded.pinned",
            params![chat_jid, i32::from(pinned)],
        )?;
        Ok(())
    }

    pub fn set_chat_muted(&self, chat_jid: &str, muted: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived)
             VALUES (?1, '', ?2, 0, 0, 0)
             ON CONFLICT(jid) DO UPDATE SET muted = excluded.muted",
            params![chat_jid, i32::from(muted)],
        )?;
        Ok(())
    }

    pub fn set_chat_archived(&self, chat_jid: &str, archived: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived)
             VALUES (?1, '', 0, 0, 0, ?2)
             ON CONFLICT(jid) DO UPDATE SET archived = excluded.archived",
            params![chat_jid, i32::from(archived)],
        )?;
        Ok(())
    }

    pub fn delete_chat(&self, chat_jid: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM message_receipts WHERE message_id IN (SELECT id FROM messages WHERE chat_jid = ?1)",
            params![chat_jid],
        )?;
        self.conn.execute(
            "DELETE FROM reactions WHERE message_id IN (SELECT id FROM messages WHERE chat_jid = ?1)",
            params![chat_jid],
        )?;
        self.conn.execute("DELETE FROM messages WHERE chat_jid = ?1", params![chat_jid])?;
        self.conn.execute("DELETE FROM chats WHERE jid = ?1", params![chat_jid])?;
        self.media_meta_cache.borrow_mut().clear();
        Ok(())
    }

    pub fn apply_message_edit(
        &self,
        chat_jid: &str,
        target_id: &str,
        new_text: &str,
        edited_at: i64,
    ) -> Result<bool, StoreError> {
        let updated = self
            .conn
            .prepare_cached(
                "UPDATE messages SET text_content = ?3, edited_at = ?4
                 WHERE id = ?1 AND chat_jid = ?2 AND is_deleted = 0
                   AND COALESCE(edited_at, 0) <= ?4",
            )?
            .execute(params![target_id, chat_jid, new_text, edited_at])?
            > 0;
        Ok(updated)
    }

    pub fn apply_message_revoke(&self, chat_jid: &str, target_id: &str) -> Result<bool, StoreError> {
        let updated = self
            .conn
            .prepare_cached(
                "UPDATE messages SET is_deleted = 1, text_content = NULL, raw_proto = NULL
                 WHERE id = ?1 AND chat_jid = ?2",
            )?
            .execute(params![target_id, chat_jid])?
            > 0;
        if updated {
            self.invalidate_media_meta(target_id);
            self.conn
                .prepare_cached("DELETE FROM reactions WHERE message_id = ?1")?
                .execute(params![target_id])?;
        }
        Ok(updated)
    }

    pub fn delete_message(&self, chat_jid: &str, target_id: &str) -> Result<bool, StoreError> {
        let deleted = self
            .conn
            .prepare_cached("DELETE FROM messages WHERE id = ?1 AND chat_jid = ?2")?
            .execute(params![target_id, chat_jid])?
            > 0;
        if deleted {
            self.invalidate_media_meta(target_id);
            self.conn
                .prepare_cached("DELETE FROM reactions WHERE message_id = ?1")?
                .execute(params![target_id])?;
            self.conn
                .prepare_cached("DELETE FROM message_receipts WHERE message_id = ?1")?
                .execute(params![target_id])?;
            let was_last = self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM chats WHERE jid = ?1 AND last_message_id = ?2 LIMIT 1",
                )?
                .query_row(params![chat_jid, target_id], |_| Ok(()))
                .optional()?
                .is_some();
            if was_last {
                self.refresh_chat_last_message(chat_jid, true)?;
            }
        }
        Ok(deleted)
    }

    pub fn apply_reaction(
        &self,
        message_id: &str,
        sender_jid: &str,
        emoji: &str,
        timestamp: i64,
    ) -> Result<bool, StoreError> {
        let clean = sanitize_display_name(emoji);
        if clean.is_empty() {
            let deleted = self
                .conn
                .prepare_cached(
                    "DELETE FROM reactions WHERE message_id = ?1 AND sender_jid = ?2",
                )?
                .execute(params![message_id, sender_jid])?
                > 0;
            return Ok(deleted);
        }
        self.conn
            .prepare_cached(
                "INSERT INTO reactions (message_id, sender_jid, emoji, timestamp)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(message_id, sender_jid) DO UPDATE SET
                     emoji = excluded.emoji,
                     timestamp = excluded.timestamp",
            )?
            .execute(params![message_id, sender_jid, clean, timestamp])?;
        Ok(true)
    }

    pub fn mark_message_played(&self, id: &str) -> Result<bool, StoreError> {
        let updated = self
            .conn
            .prepare_cached("UPDATE messages SET is_played = 1 WHERE id = ?1 AND is_played = 0")?
            .execute(params![id])?
            > 0;
        Ok(updated)
    }

    pub fn mark_message_receipt(
        &self,
        id: &str,
        delivered: bool,
        read: bool,
    ) -> Result<ReceiptUpdate, StoreError> {
        let changed = self
            .conn
            .prepare_cached(
                "UPDATE messages SET is_delivered = MAX(is_delivered, ?2),
                 is_read = MAX(is_read, ?3)
                 WHERE id = ?1 AND (is_delivered < ?2 OR is_read < ?3)",
            )?
            .execute(params![id, i32::from(delivered), i32::from(read)])?;
        if changed > 0 {
            return Ok(ReceiptUpdate::Updated);
        }
        let exists = self
            .conn
            .prepare_cached("SELECT 1 FROM messages WHERE id = ?1 LIMIT 1")?
            .query_row(params![id], |_| Ok(()))
            .optional()?
            .is_some();
        Ok(if exists {
            ReceiptUpdate::Unchanged
        } else {
            ReceiptUpdate::NotFound
        })
    }

    pub fn get_chat_participant_count(&self, chat_jid: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT participant_count FROM chats WHERE jid = ?1",
                params![chat_jid],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub fn set_chat_participant_count(&self, chat_jid: &str, count: i64) -> Result<(), StoreError> {
        if count <= 0 {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO chats (jid, name, muted, pinned, last_message_time, archived, participant_count)
             VALUES (?1, '', 0, 0, 0, 0, ?2)
             ON CONFLICT(jid) DO UPDATE SET participant_count = excluded.participant_count",
            params![chat_jid, count],
        )?;
        Ok(())
    }

    pub fn set_chat_admins_only(&self, chat_jid: &str, admins_only: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE chats SET admins_only = ?2 WHERE jid = ?1",
            params![chat_jid, if admins_only { 1 } else { 0 }],
        )?;
        Ok(())
    }

    pub fn record_group_receipt_raw(
        &self,
        message_id: &str,
        recipient_jid: &str,
        delivered: bool,
        read: bool,
    ) -> Result<bool, StoreError> {
        if recipient_jid.is_empty() || (!delivered && !read) {
            return Ok(false);
        }
        let delivered_flag = i32::from(delivered || read);
        let read_flag = i32::from(read);
        let changed = self
            .conn
            .prepare_cached(
                "INSERT INTO message_receipts (message_id, recipient_jid, delivered, read)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(message_id, recipient_jid) DO UPDATE SET
                     delivered = MAX(message_receipts.delivered, excluded.delivered),
                     read = MAX(message_receipts.read, excluded.read)
                 WHERE message_receipts.delivered < excluded.delivered
                    OR message_receipts.read < excluded.read",
            )?
            .execute(params![message_id, recipient_jid, delivered_flag, read_flag])?
            > 0;
        Ok(changed)
    }

    pub fn record_group_receipt(
        &self,
        chat_jid: &str,
        message_id: &str,
        recipient_jid: &str,
        delivered: bool,
        read: bool,
    ) -> Result<bool, StoreError> {
        if recipient_jid.is_empty() || (!delivered && !read) {
            return Ok(false);
        }
        let _ = self.record_group_receipt_raw(message_id, recipient_jid, delivered, read)?;
        self.recompute_group_receipt_for_message(chat_jid, message_id)
    }

    pub fn recompute_group_receipt_for_message(
        &self,
        chat_jid: &str,
        message_id: &str,
    ) -> Result<bool, StoreError> {
        let Some(participant_count) = self.get_chat_participant_count(chat_jid) else {
            return Ok(false);
        };
        if participant_count <= 1 {
            return Ok(false);
        }
        let expected = participant_count - 1;
        let (delivered_cnt, read_cnt): (i64, i64) = self.conn.query_row(
            "SELECT
                COUNT(CASE WHEN delivered = 1 THEN 1 END),
                COUNT(CASE WHEN read = 1 THEN 1 END)
             FROM message_receipts
             WHERE message_id = ?1",
            params![message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let all_read = read_cnt >= expected;
        let all_delivered = all_read || delivered_cnt >= expected;
        if !all_delivered && !all_read {
            return Ok(false);
        }
        let d_flag = i32::from(all_delivered);
        let r_flag = i32::from(all_read);
        let updated = self.conn.execute(
            "UPDATE messages
             SET is_delivered = MAX(is_delivered, ?2),
                 is_read = MAX(is_read, ?3)
             WHERE id = ?1 AND chat_jid = ?4 AND is_from_me = 1
               AND (is_delivered < ?2 OR is_read < ?3)",
            params![message_id, d_flag, r_flag, chat_jid],
        )? > 0;
        Ok(updated)
    }

    pub fn recompute_group_receipts(&self, chat_jid: &str) -> Result<bool, StoreError> {
        let Some(participant_count) = self.get_chat_participant_count(chat_jid) else {
            return Ok(false);
        };
        if participant_count <= 1 {
            return Ok(false);
        }
        let mut message_ids = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT m.id
                 FROM messages m
                 INNER JOIN message_receipts r ON r.message_id = m.id
                 WHERE m.chat_jid = ?1 AND m.is_from_me = 1
                   AND (m.is_delivered = 0 OR m.is_read = 0)",
            )?;
            let rows = stmt.query_map(params![chat_jid], |row| row.get::<_, String>(0))?;
            for id in rows.flatten() {
                message_ids.push(id);
            }
        }
        let mut any_updated = false;
        for id in message_ids {
            if self.recompute_group_receipt_for_message(chat_jid, &id)? {
                any_updated = true;
            }
        }
        Ok(any_updated)
    }

    pub fn count_messages_from_target(&self, chat_jid: &str, target_id: &str) -> Option<i64> {
        let ts: i64 = self
            .conn
            .query_row(
                "SELECT timestamp FROM messages WHERE chat_jid = ?1 AND id = ?2",
                params![chat_jid, target_id],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()?;
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE chat_jid = ?1 AND (timestamp > ?2 OR (timestamp = ?2 AND id >= ?3))",
                params![chat_jid, ts, target_id],
                |row| row.get(0),
            )
            .ok()?;
        Some((count + 6).min(2000))
    }

    pub fn get_message_raw_proto(&self, message_id: &str) -> Option<Vec<u8>> {
        self.conn
            .prepare_cached("SELECT raw_proto FROM messages WHERE id = ?1")
            .ok()?
            .query_row(params![message_id], |row| row.get::<_, Option<Vec<u8>>>(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub fn get_message_media_proto(&self, message_id: &str) -> Option<(String, Vec<u8>)> {
        let (media_type, raw): (String, Option<Vec<u8>>) = self
            .conn
            .prepare_cached("SELECT media_type, raw_proto FROM messages WHERE id = ?1")
            .ok()?
            .query_row(params![message_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .ok()
            .flatten()?;
        Some((media_type, raw?))
    }

    pub fn save_status(&self, status: &NewStatus) -> Result<bool, StoreError> {
        let mentioned_jids = (!status.mentioned_jids.is_empty())
            .then(|| status.mentioned_jids.join(","));
        let bg_argb = status.bg_argb.map(i64::from);
        let is_viewed = i64::from(status.is_from_me || status.is_viewed);
        let is_reshared = i64::from(status.is_reshared);
        let rows = self
            .conn
            .prepare_cached(
                "INSERT INTO status_updates
                 (id, sender_jid, is_from_me, text_content, media_type, bg_argb,
                  timestamp, push_name, raw_proto, is_viewed, is_reshared, receipt_sender_jid,
                  mentioned_jids)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(id) DO UPDATE SET
                     is_viewed = MAX(status_updates.is_viewed, excluded.is_viewed),
                     is_reshared = MAX(status_updates.is_reshared, excluded.is_reshared),
                     receipt_sender_jid = COALESCE(status_updates.receipt_sender_jid, excluded.receipt_sender_jid)
                 WHERE status_updates.is_viewed < excluded.is_viewed
                    OR status_updates.is_reshared < excluded.is_reshared
                    OR (status_updates.receipt_sender_jid IS NULL AND excluded.receipt_sender_jid IS NOT NULL)",
            )?
            .execute(params![
                status.id,
                status.sender_jid,
                i64::from(status.is_from_me),
                status.text_content,
                status.media_type,
                bg_argb,
                status.timestamp,
                status.push_name,
                status.raw_proto,
                is_viewed,
                is_reshared,
                status.receipt_sender_jid,
                mentioned_jids,
            ])?;
        Ok(rows > 0)
    }

    pub fn revoke_status(&self, status_id: &str) -> Result<bool, StoreError> {
        let rows = self
            .conn
            .prepare_cached("DELETE FROM status_updates WHERE id = ?1")?
            .execute(params![status_id])?;
        if rows > 0 {
            let _ = self
                .conn
                .prepare_cached("DELETE FROM status_views WHERE status_id = ?1")?
                .execute(params![status_id]);
            self.invalidate_media_meta(status_id);
        }
        Ok(rows > 0)
    }

    pub fn record_status_view(&self, status_id: &str, viewer_jid: &str) -> Result<bool, StoreError> {
        if status_id.is_empty() || viewer_jid.is_empty() {
            return Ok(false);
        }
        let rows = self
            .conn
            .prepare_cached(
                "INSERT OR IGNORE INTO status_views (status_id, viewer_jid) VALUES (?1, ?2)",
            )?
            .execute(params![status_id, viewer_jid])?;
        Ok(rows > 0)
    }

    pub fn mark_status_viewed(&self, status_id: &str) -> Result<bool, StoreError> {
        let rows = self
            .conn
            .prepare_cached(
                "UPDATE status_updates SET is_viewed = 1 WHERE id = ?1 AND is_viewed = 0",
            )?
            .execute(params![status_id])?;
        Ok(rows > 0)
    }

    pub fn mark_statuses_viewed_through(&self, through_ms: i64) -> Result<bool, StoreError> {
        let rows = self
            .conn
            .prepare_cached(
                "UPDATE status_updates SET is_viewed = 1 WHERE is_viewed = 0 AND timestamp <= ?1",
            )?
            .execute(params![through_ms])?;
        Ok(rows > 0)
    }

    pub fn get_status_receipt_sender(&self, status_id: &str) -> Option<String> {
        self.conn
            .prepare_cached("SELECT receipt_sender_jid FROM status_updates WHERE id = ?1")
            .ok()?
            .query_row(params![status_id], |row| row.get::<_, Option<String>>(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    pub fn set_status_liked(&self, status_id: &str, liked: bool) -> Result<bool, StoreError> {
        let val = i64::from(liked);
        let rows = self
            .conn
            .prepare_cached(
                "UPDATE status_updates SET is_liked = ?2 WHERE id = ?1 AND is_liked != ?2",
            )?
            .execute(params![status_id, val])?;
        Ok(rows > 0)
    }

    pub fn get_status_quote_info(
        &self,
        status_id: &str,
    ) -> Option<(Option<String>, String, Option<Vec<u8>>)> {
        self.conn
            .prepare_cached(
                "SELECT text_content, media_type, raw_proto FROM status_updates WHERE id = ?1",
            )
            .ok()?
            .query_row(params![status_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()
            .ok()
            .flatten()
    }

    pub fn get_status_media_proto(&self, status_id: &str) -> Option<(String, Vec<u8>)> {
        let (media_type, raw): (String, Option<Vec<u8>>) = self
            .conn
            .prepare_cached("SELECT media_type, raw_proto FROM status_updates WHERE id = ?1")
            .ok()?
            .query_row(params![status_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .ok()
            .flatten()?;
        Some((media_type, raw?))
    }

    pub fn is_status_id(&self, status_id: &str) -> bool {
        self.conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM status_updates WHERE id = ?1)")
            .ok()
            .and_then(|mut stmt| stmt.query_row(params![status_id], |row| row.get::<_, i64>(0)).ok())
            .is_some_and(|exists| exists != 0)
    }

    fn get_status_viewers(&self, status_id: &str) -> Vec<StatusViewer> {
        let sql = "
            SELECT
                sv.viewer_jid,
                COALESCE(
                    NULLIF(ct.first_name, ''),
                    NULLIF(ct.full_name, ''),
                    NULLIF(ct.verified_name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ),
                CASE
                    WHEN COALESCE(ct.saved, 0) != 0 OR NULLIF(ct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END
            FROM status_views sv
            LEFT JOIN contacts ct ON ct.jid = sv.viewer_jid
            WHERE sv.status_id = ?1
            ORDER BY sv.rowid ASC
        ";
        let Ok(mut stmt) = self.conn.prepare_cached(sql) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![status_id], |row| {
            let jid: String = row.get(0)?;
            let name: String = row.get(1)?;
            let saved = row.get::<_, i64>(2)? != 0;
            Ok(StatusViewer {
                avatar_uri: super::avatars::avatar_uri(&jid),
                jid,
                display_name: sanitize_display_name(&name),
                saved,
            })
        }) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    pub fn get_active_status_groups(&self, now_ms: i64) -> Vec<StatusGroup> {
        let cutoff = now_ms.saturating_sub(STATUS_TTL_MS);
        let _ = self
            .conn
            .execute("DELETE FROM status_updates WHERE timestamp < ?1", params![cutoff]);
        let _ = self.conn.execute(
            "DELETE FROM status_views WHERE status_id NOT IN (SELECT id FROM status_updates)",
            [],
        );

        let sql = "
            SELECT
                s.id,
                s.sender_jid,
                s.is_from_me,
                s.text_content,
                s.media_type,
                s.bg_argb,
                s.timestamp,
                s.push_name,
                s.raw_proto,
                s.is_viewed,
                s.is_liked,
                s.is_reshared,
                s.mentioned_jids,
                COALESCE(
                    NULLIF(ct.first_name, ''),
                    NULLIF(ct.full_name, ''),
                    NULLIF(ct.verified_name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ),
                CASE
                    WHEN COALESCE(ct.saved, 0) != 0 OR NULLIF(ct.verified_name, '') IS NOT NULL THEN 1
                    ELSE 0
                END,
                (SELECT COUNT(*) FROM status_views sv WHERE sv.status_id = s.id)
            FROM status_updates s
            LEFT JOIN contacts ct ON ct.jid = s.sender_jid
            WHERE s.timestamp >= ?1
            ORDER BY s.timestamp ASC, s.id ASC
        ";

        let Ok(mut stmt) = self.conn.prepare_cached(sql) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![cutoff], |row| {
            let id: String = row.get(0)?;
            let sender_jid: String = row.get(1)?;
            let is_from_me = row.get::<_, i64>(2)? != 0;
            let mut text_content: Option<String> = row.get(3)?;
            let media_type: String = row.get(4)?;
            let bg_argb: Option<u32> = row.get::<_, Option<i64>>(5)?.map(|v| v as u32);
            let timestamp: i64 = row.get(6)?;
            let push_name: String = row.get(7)?;
            let raw_proto: Option<&[u8]> = row.get_ref(8)?.as_blob_or_null()?;
            let is_viewed = is_from_me || row.get::<_, i64>(9)? != 0;
            let is_liked = row.get::<_, i64>(10)? != 0;
            let mut is_reshared = row.get::<_, i64>(11)? != 0;
            let mentioned_jids: Option<String> = row.get(12)?;
            let contact_name: String = row.get(13)?;
            let contact_saved = row.get::<_, i64>(14)? != 0;
            let (viewers, view_count) = if is_from_me {
                let list = self.get_status_viewers(&id);
                let count = list.len();
                (list, count)
            } else {
                (Vec::new(), row.get::<_, i64>(15)?.max(0) as usize)
            };

            let media = if matches!(media_type.as_str(), "image" | "video" | "audio")
                && let Some(raw) = raw_proto
            {
                let mut decoded_slot = None;
                let attachment = self
                    .build_media_attachment(&id, &media_type, raw, &mut decoded_slot)
                    .map(|(attachment, caption)| {
                        if text_content.is_none() && caption.is_some() {
                            text_content = caption;
                        }
                        attachment
                    });
                if !is_reshared && decoded_slot.is_some() {
                    is_reshared = super::history::extract_status_is_reshared(decoded_slot.as_ref());
                }
                attachment
            } else {
                None
            };

            let text_content = text_content
                .map(|text| self.resolve_mentions_in_text(&text, mentioned_jids.as_deref()));

            Ok((
                StatusItem {
                    id,
                    sender_jid,
                    is_from_me,
                    text_content,
                    media_type,
                    bg_argb,
                    timestamp,
                    push_name: sanitize_display_name(&push_name),
                    is_viewed,
                    is_liked,
                    is_reshared,
                    view_count,
                    viewers,
                    media,
                },
                sanitize_display_name(&contact_name),
                contact_saved,
            ))
        }) else {
            return Vec::new();
        };

        let mut grouped: HashMap<String, StatusGroup> = HashMap::new();
        for (item, contact_name, contact_saved) in rows.filter_map(Result::ok) {
            let group_key = if item.is_from_me {
                "me".to_string()
            } else {
                item.sender_jid.clone()
            };
            let entry = grouped.entry(group_key).or_insert_with(|| {
                let is_from_me = item.is_from_me;
                let avatar_uri = if is_from_me {
                    if item.sender_jid.is_empty() || item.sender_jid == "me" {
                        None
                    } else {
                        super::avatars::avatar_uri(&item.sender_jid)
                    }
                } else {
                    super::avatars::avatar_uri(&item.sender_jid)
                };
                StatusGroup {
                    sender_jid: if is_from_me {
                        "me".to_string()
                    } else {
                        item.sender_jid.clone()
                    },
                    is_from_me,
                    display_name: if is_from_me {
                        "My status".to_string()
                    } else if !contact_name.is_empty() {
                        contact_name
                    } else {
                        item.push_name.clone()
                    },
                    contact_saved: !is_from_me && contact_saved,
                    avatar_uri,
                    latest_timestamp: item.timestamp,
                    unviewed_count: 0,
                    items: Vec::new(),
                }
            });
            if !entry.is_from_me && entry.display_name.is_empty() && !item.push_name.is_empty() {
                entry.display_name = item.push_name.clone();
            }
            if item.timestamp > entry.latest_timestamp {
                entry.latest_timestamp = item.timestamp;
            }
            if !item.is_viewed {
                entry.unviewed_count += 1;
            }
            entry.items.push(item);
        }

        let mut groups: Vec<StatusGroup> = grouped.into_values().collect();
        groups.sort_by(|a, b| {
            b.is_from_me
                .cmp(&a.is_from_me)
                .then_with(|| (b.unviewed_count > 0).cmp(&(a.unviewed_count > 0)))
                .then_with(|| b.latest_timestamp.cmp(&a.latest_timestamp))
                .then_with(|| a.display_name.cmp(&b.display_name))
        });
        groups
    }

    pub fn message_chat_jid(&self, message_id: &str) -> Option<String> {
        self.conn
            .prepare_cached("SELECT chat_jid FROM messages WHERE id = ?1")
            .ok()?
            .query_row(params![message_id], |row| row.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn chat_has_sender(&self, chat_jid: &str, sender_jid: &str) -> bool {
        self.conn
            .prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM messages
                    WHERE sender_jid = ?1 AND chat_jid = ?2
                    LIMIT 1
                )",
            )
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row(params![sender_jid, chat_jid], |row| {
                    row.get::<_, i64>(0).map(|v| v != 0)
                })
                .ok()
            })
            .unwrap_or(false)
    }

    pub fn upgrade_message_media_proto(
        &self,
        chat_jid: &str,
        parent_id: &str,
        hd_raw_proto: &[u8],
        caption: Option<&str>,
    ) -> Result<bool, StoreError> {
        let updated = self
            .conn
            .prepare_cached(
                "UPDATE messages
                 SET raw_proto = ?3,
                     text_content = COALESCE(NULLIF(text_content, ''), ?4)
                 WHERE id = ?1 AND chat_jid = ?2 AND is_deleted = 0",
            )?
            .execute(params![parent_id, chat_jid, hd_raw_proto, caption])?
            > 0;
        if updated {
            self.invalidate_media_meta(parent_id);
        }
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_encrypted_sqlcipher_db_and_rejects_wrong_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.db");
        let key = [0x42u8; 32];

        let store = Store::open(&path, &key).unwrap();
        let temp_store: i64 = store
            .conn
            .query_row("PRAGMA temp_store", [], |row| row.get(0))
            .unwrap();
        assert_eq!(temp_store, 2);

        store.set_meta("version", "1").unwrap();
        store.close().unwrap();

        let header = std::fs::read(&path).unwrap();
        assert!(!header.starts_with(b"SQLite format 3\0"));

        let wrong_key = [0x99u8; 32];
        assert!(Store::open(&path, &wrong_key).is_err());

        let reopened = Store::open(&path, &key).unwrap();
        assert_eq!(reopened.get_meta("version").as_deref(), Some("1"));
        assert_eq!(reopened.chat_count(), 0);
    }

    #[test]
    fn upsert_contact_sanitizes_and_excludes_lid_phone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x11u8; 32]).unwrap();

        store
            .upsert_contact(&NewContact {
                jid: "12345678901234@lid".to_string(),
                full_name: Some("Alice\u{202E}Bob\n".to_string()),
                first_name: Some("Alice".to_string()),
                push_name: None,
                phone_number: Some("12345678901234".to_string()),
                saved: true,
            })
            .unwrap();

        let contacts = store.get_contacts();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].full_name.as_deref(), Some("AliceBob"));
        assert_eq!(contacts[0].phone_number, None);
    }

    #[test]
    fn reconcile_lid_to_pn_merges_contacts_chats_and_messages() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x22u8; 32]).unwrap();
        let lid = "9988776655@lid";
        let pn = "5511999887766@s.whatsapp.net";

        store
            .upsert_contact(&NewContact {
                jid: lid.to_string(),
                full_name: None,
                first_name: None,
                push_name: Some("Ana".to_string()),
                phone_number: None,
                saved: false,
            })
            .unwrap();
        store
            .upsert_contact(&NewContact {
                jid: pn.to_string(),
                full_name: Some("Ana Silva".to_string()),
                first_name: Some("Ana".to_string()),
                push_name: None,
                phone_number: None,
                saved: true,
            })
            .unwrap();

        store
            .conn
            .execute(
                "INSERT INTO chats (jid, name, unread_count) VALUES (?1, '', 2)",
                params![lid],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO messages (id, chat_jid, sender_jid, text_content, message_type, media_type, timestamp)
                 VALUES ('m1', ?1, ?1, 'hi', 'text', 'text', 1000)",
                params![lid],
            )
            .unwrap();

        store.reconcile_lid_to_pn(lid, pn).unwrap();

        let contacts = store.get_contacts();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].jid, pn);
        assert_eq!(contacts[0].full_name.as_deref(), Some("Ana Silva"));
        assert_eq!(contacts[0].push_name.as_deref(), Some("Ana"));
        assert_eq!(contacts[0].phone_number.as_deref(), Some("5511999887766"));

        let chats = store.get_chat_list();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].jid, pn);
        assert_eq!(chats[0].unread_count, 2);

        let msgs = store.get_recent_messages(pn, 10);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].sender_jid, pn);
    }

    #[test]
    fn reconcile_lid_to_pn_is_noop_when_lid_has_no_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x24u8; 32]).unwrap();
        let unused_lid = "1122334455@lid";
        let pn = "5511988776655@s.whatsapp.net";

        store
            .upsert_chat(
                &NewChat {
                    jid: pn.to_string(),
                    name: "Existing".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 1000,
                    archived: false,
                },
                true,
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE chats SET last_message_id = 'sentinel' WHERE jid = ?1",
                params![pn],
            )
            .unwrap();

        store.reconcile_lid_to_pn(unused_lid, pn).unwrap();

        let last_msg_id: Option<String> = store
            .conn
            .query_row(
                "SELECT last_message_id FROM chats WHERE jid = ?1",
                params![pn],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(last_msg_id.as_deref(), Some("sentinel"));
    }

    #[test]
    fn chat_list_sorts_pinned_then_recent_and_tracks_unread_watermarks() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x33u8; 32]).unwrap();

        let a = "551100000001@s.whatsapp.net";
        let b = "551100000002@s.whatsapp.net";

        store
            .upsert_chat(
                &NewChat {
                    jid: a.to_string(),
                    name: "Alice".to_string(),
                    muted: false,
                    pinned: true,
                    last_message_time: 1000,
                    archived: false,
                },
                true,
            )
            .unwrap();
        store
            .upsert_chat(
                &NewChat {
                    jid: b.to_string(),
                    name: "Bob".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 2000,
                    archived: false,
                },
                true,
            )
            .unwrap();

        let msg_b = NewMessage {
            id: "b1".to_string(),
            chat_jid: b.to_string(),
            sender_jid: b.to_string(),
            is_from_me: false,
            is_delivered: false,
            is_read: false,
            is_played: false,
            text_content: Some("hi".to_string()),
            message_type: "text".to_string(),
            media_type: "text".to_string(),
            timestamp: 2000,
            push_name: "Bob".to_string(),
            edited_at: None,
            raw_proto: None,
            quoted_message_id: None,
            quoted_sender_jid: None,
            quoted_text: None,
            quoted_media_type: None,
                    mentioned_jids: Vec::new(),
        };
        assert!(store.save_message(&msg_b, None).unwrap());
        store.bump_chat_unread(b, 2000).unwrap();

        let list = store.get_chat_list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].jid, a);
        assert_eq!(list[1].jid, b);
        assert_eq!(list[1].unread_count, 1);

        let (targets, max_ts, changed) = store.mark_chat_read_all(b).unwrap();
        assert_eq!(targets, vec![("b1".to_string(), b.to_string())]);
        assert_eq!(max_ts, 2000);
        assert!(changed);
        assert_eq!(store.get_chat_list()[1].unread_count, 0);

        let (targets_again, max_ts_again, changed_again) = store.mark_chat_read_all(b).unwrap();
        assert!(targets_again.is_empty());
        assert_eq!(max_ts_again, 2000);
        assert!(!changed_again);

        store.bump_chat_unread(b, 1500).unwrap();
        assert_eq!(store.get_chat_list()[1].unread_count, 0);

        let msg_b2 = NewMessage {
            id: "b2".to_string(),
            timestamp: 3000,
            ..msg_b
        };
        assert!(store.save_message(&msg_b2, None).unwrap());
        store.bump_chat_unread(b, 3000).unwrap();
        assert_eq!(store.get_chat_list()[1].unread_count, 1);

        store.mark_read_through(b, 3000).unwrap();
        assert_eq!(store.get_chat_list()[1].unread_count, 0);
    }

    #[test]
    fn keyset_pagination_handles_tied_timestamps_without_skips() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x44u8; 32]).unwrap();
        let chat = "551199990000@s.whatsapp.net";

        let specs = [
            ("id_1", 1000i64),
            ("id_2", 2000),
            ("id_3", 2000),
            ("id_4", 2000),
            ("id_5", 3000),
            ("id_6", 3000),
        ];
        for (id, ts) in specs {
            assert!(
                store
                    .save_message(
                        &NewMessage {
                            id: id.to_string(),
                            chat_jid: chat.to_string(),
                            sender_jid: chat.to_string(),
                            is_from_me: false,
                            is_delivered: false,
                            is_read: false,
                            is_played: false,
                            text_content: Some(id.to_string()),
                            message_type: "text".to_string(),
                            media_type: "text".to_string(),
                            timestamp: ts,
                            push_name: "Ana".to_string(),
                            edited_at: None,
                            raw_proto: None,
                            quoted_message_id: None,
                            quoted_sender_jid: None,
                            quoted_text: None,
                            quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                        },
                        None,
                    )
                    .unwrap()
            );
        }

        let page1 = store.get_recent_messages(chat, 2);
        let ids1: Vec<&str> = page1.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids1, vec!["id_5", "id_6"]);
        assert!(store.has_messages_before(chat, page1[0].timestamp, &page1[0].id));

        let page2 = store.get_messages_before(chat, page1[0].timestamp, &page1[0].id, 2);
        let ids2: Vec<&str> = page2.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids2, vec!["id_3", "id_4"]);
        assert!(store.has_messages_before(chat, page2[0].timestamp, &page2[0].id));

        let page3 = store.get_messages_before(chat, page2[0].timestamp, &page2[0].id, 2);
        let ids3: Vec<&str> = page3.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids3, vec!["id_1", "id_2"]);
        assert!(!store.has_messages_before(chat, page3[0].timestamp, &page3[0].id));
    }

    #[test]
    fn stores_raw_proto_and_updates_outgoing_receipt_ticks() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x55u8; 32]).unwrap();
        let chat = "551188887777@s.whatsapp.net";
        let raw = vec![0x0a, 0x03, 0x01, 0x02, 0x03];

        assert!(
            store
                .save_message(
                    &NewMessage {
                        id: "out_media_1".to_string(),
                        chat_jid: chat.to_string(),
                        sender_jid: chat.to_string(),
                        is_from_me: true,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: None,
                        message_type: "image".to_string(),
                        media_type: "image".to_string(),
                        timestamp: 5000,
                        push_name: String::new(),
                        edited_at: None,
                        raw_proto: Some(raw.clone()),
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap()
        );

        let stored_blob: Option<Vec<u8>> = store
            .conn
            .query_row(
                "SELECT raw_proto FROM messages WHERE id = 'out_media_1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_blob, Some(raw));

        assert_eq!(
            store.mark_message_receipt("missing_msg", true, false).unwrap(),
            ReceiptUpdate::NotFound
        );
        assert_eq!(
            store.mark_message_receipt("out_media_1", true, false).unwrap(),
            ReceiptUpdate::Updated
        );
        assert_eq!(
            store.mark_message_receipt("out_media_1", true, false).unwrap(),
            ReceiptUpdate::Unchanged
        );
        let after_delivered = store.get_recent_messages(chat, 10);
        assert!(after_delivered[0].is_delivered);
        assert!(!after_delivered[0].is_read);

        assert_eq!(
            store.mark_message_receipt("out_media_1", true, true).unwrap(),
            ReceiptUpdate::Updated
        );
        assert_eq!(
            store.mark_message_receipt("out_media_1", true, true).unwrap(),
            ReceiptUpdate::Unchanged
        );
        assert_eq!(
            store.mark_message_receipt("out_media_1", true, false).unwrap(),
            ReceiptUpdate::Unchanged
        );
        let after_read = store.get_recent_messages(chat, 10);
        assert!(after_read[0].is_delivered);
        assert!(after_read[0].is_read);
    }

    #[test]
    fn pinned_and_muted_flags_survive_subsequent_history_upserts_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.db");
        let key = [0x66u8; 32];
        let jid = "120363000000001@g.us";

        {
            let store = Store::open(&path, &key).unwrap();
            store
                .upsert_chat(
                    &NewChat {
                        jid: jid.to_string(),
                        name: "Grupo Teste".to_string(),
                        muted: true,
                        pinned: true,
                        last_message_time: 1000,
                        archived: false,
                    },
                    false,
                )
                .unwrap();

            store
                .upsert_chat(
                    &NewChat {
                        jid: jid.to_string(),
                        name: "Grupo Teste".to_string(),
                        muted: false,
                        pinned: false,
                        last_message_time: 2000,
                        archived: false,
                    },
                    false,
                )
                .unwrap();

            store.set_chat_name(jid, "Grupo Renomeado", true).unwrap();

            let list = store.get_chat_list();
            assert_eq!(list.len(), 1);
            assert!(list[0].pinned);
            assert!(list[0].muted);
            assert_eq!(list[0].display_name, "Grupo Renomeado");
            store.close().unwrap();
        }

        let reopened = Store::open(&path, &key).unwrap();
        let list = reopened.get_chat_list();
        assert_eq!(list.len(), 1);
        assert!(list[0].pinned);
        assert!(list[0].muted);

        reopened.set_chat_pinned(jid, false).unwrap();
        assert!(!reopened.get_chat_list()[0].pinned);
    }

    #[test]
    fn oldest_message_anchor_uses_timestamp_and_id_tiebreaker() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x77u8; 32]).unwrap();
        let chat = "551177776666@s.whatsapp.net";
        assert_eq!(store.get_oldest_message_anchor(chat), None);

        for (id, from_me, ts) in [("m_b", false, 1000i64), ("m_a", true, 1000), ("m_c", false, 2000)] {
            store
                .save_message(
                    &NewMessage {
                        id: id.to_string(),
                        chat_jid: chat.to_string(),
                        sender_jid: chat.to_string(),
                        is_from_me: from_me,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: Some(id.to_string()),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp: ts,
                        push_name: String::new(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
        }

        assert_eq!(
            store.get_oldest_message_anchor(chat),
            Some(("m_a".to_string(), true, 1000))
        );
    }

    #[test]
    fn applies_edits_revokes_and_reactions_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x88u8; 32]).unwrap();
        let chat = "551166665555@s.whatsapp.net";
        let peer_a = "551100000011@s.whatsapp.net";
        let peer_b = "551100000022@s.whatsapp.net";

        store
            .save_message(
                &NewMessage {
                    id: "msg_1".to_string(),
                    chat_jid: chat.to_string(),
                    sender_jid: chat.to_string(),
                    is_from_me: false,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("original".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 1000,
                    push_name: "Ana".to_string(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        assert!(store.apply_message_edit(chat, "msg_1", "edited", 1500).unwrap());
        let msgs = store.get_recent_messages(chat, 10);
        assert_eq!(msgs[0].text_content.as_deref(), Some("edited"));
        assert_eq!(msgs[0].edited_at, Some(1500));

        assert!(store.apply_reaction("msg_1", peer_a, "👍", 1600).unwrap());
        assert!(store.apply_reaction("msg_1", peer_b, "👍", 1601).unwrap());
        assert!(store.apply_reaction("msg_1", peer_b, "❤️", 1602).unwrap());
        let msgs = store.get_recent_messages(chat, 10);
        assert_eq!(msgs[0].reactions.len(), 2);
        assert!(store.apply_reaction("msg_1", peer_a, "", 1603).unwrap());
        let msgs = store.get_recent_messages(chat, 10);
        assert_eq!(msgs[0].reactions, vec![("❤️".to_string(), 1)]);

        assert!(store.apply_message_revoke(chat, "msg_1").unwrap());
        let msgs = store.get_recent_messages(chat, 10);
        assert!(msgs[0].is_deleted);
        assert_eq!(msgs[0].text_content, None);
        assert!(msgs[0].reactions.is_empty());

        let chats = store.get_chat_list();
        assert_eq!(chats[0].last_message.as_deref(), Some("This message was deleted"));
    }

    #[test]
    fn save_message_merges_edited_snapshot_without_downgrading() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x55u8; 32]).unwrap();
        let chat = "5511999990001@s.whatsapp.net";
        let make_msg = |text: &str, edited_at: Option<i64>| NewMessage {
            id: "msg_edit_merge".to_string(),
            chat_jid: chat.to_string(),
            sender_jid: chat.to_string(),
            is_from_me: false,
            is_delivered: false,
            is_read: false,
            is_played: false,
            text_content: Some(text.to_string()),
            message_type: "text".to_string(),
            media_type: "text".to_string(),
            timestamp: 1000,
            push_name: "Ana".to_string(),
            edited_at,
            raw_proto: None,
            quoted_message_id: None,
            quoted_sender_jid: None,
            quoted_text: None,
            quoted_media_type: None,
            mentioned_jids: Vec::new(),
        };

        assert!(store.save_message(&make_msg("original", None), None).unwrap());
        assert!(!store.save_message(&make_msg("edited v2", Some(2000)), None).unwrap());
        let msgs = store.get_recent_messages(chat, 10);
        assert_eq!(msgs[0].text_content.as_deref(), Some("edited v2"));
        assert_eq!(msgs[0].edited_at, Some(2000));

        assert!(!store.save_message(&make_msg("stale v1", Some(1500)), None).unwrap());
        assert!(!store.save_message(&make_msg("original", None), None).unwrap());
        let msgs = store.get_recent_messages(chat, 10);
        assert_eq!(msgs[0].text_content.as_deref(), Some("edited v2"));
        assert_eq!(msgs[0].edited_at, Some(2000));
    }

    #[test]
    fn cleans_group_name_from_message_push_name_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("messages.db");
        let key = [0x55u8; 32];
        let group = "120363000000000001@g.us";
        let unknown_sender = "5511999990001@s.whatsapp.net";
        let known_sender = "5511999990002@s.whatsapp.net";

        {
            let store = Store::open(&db_path, &key).unwrap();
            store
                .upsert_chat(
                    &NewChat {
                        jid: group.to_string(),
                        name: "RCSP Group".to_string(),
                        muted: false,
                        pinned: false,
                        last_message_time: 2000,
                        archived: false,
                    },
                    false,
                )
                .unwrap();
            store.upsert_push_name(known_sender, "Maria").unwrap();
            store
                .save_message(
                    &NewMessage {
                        id: "m_unknown".to_string(),
                        chat_jid: group.to_string(),
                        sender_jid: unknown_sender.to_string(),
                        is_from_me: false,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: Some("hi".to_string()),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp: 1000,
                        push_name: "RCSP Group".to_string(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
            store
                .save_message(
                    &NewMessage {
                        id: "m_known".to_string(),
                        chat_jid: group.to_string(),
                        sender_jid: known_sender.to_string(),
                        is_from_me: false,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: Some("hey".to_string()),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp: 2000,
                        push_name: "RCSP Group".to_string(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
            store
                .save_message(
                    &NewMessage {
                        id: "m_real".to_string(),
                        chat_jid: group.to_string(),
                        sender_jid: unknown_sender.to_string(),
                        is_from_me: false,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: Some("yo".to_string()),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp: 3000,
                        push_name: "Carlos".to_string(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
            store
                .conn
                .execute("DELETE FROM meta WHERE key = 'cleanup_group_push_v1'", [])
                .unwrap();
            store.close().unwrap();
        }

        let reopened = Store::open(&db_path, &key).unwrap();
        assert_eq!(reopened.get_meta("cleanup_group_push_v1").as_deref(), Some("1"));
        let msgs = reopened.get_recent_messages(group, 10);
        assert_eq!(msgs.len(), 3);
        let by_id = |id: &str| msgs.iter().find(|m| m.id == id).unwrap();
        assert_eq!(by_id("m_unknown").push_name, "");
        assert_eq!(by_id("m_unknown").sender_name, "");
        assert_eq!(by_id("m_known").push_name, "");
        assert_eq!(by_id("m_known").sender_name, "Maria");
        assert_eq!(by_id("m_real").push_name, "Carlos");
        assert_eq!(by_id("m_real").sender_name, "Carlos");
    }

    #[test]
    fn group_receipts_require_all_other_participants_for_ticks() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x91u8; 32]).unwrap();
        let group = "120363000000000010@g.us";
        let p1 = "551100000001@s.whatsapp.net";
        let p2 = "551100000002@s.whatsapp.net";
        let p3 = "551100000003@s.whatsapp.net";

        store.set_chat_participant_count(group, 4).unwrap();
        store
            .save_message(
                &NewMessage {
                    id: "g_msg_1".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: "me".to_string(),
                    is_from_me: true,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("hello group".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 1000,
                    push_name: String::new(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        assert!(!store.record_group_receipt(group, "g_msg_1", p1, true, false).unwrap());
        assert!(!store.record_group_receipt(group, "g_msg_1", p2, true, false).unwrap());
        let msg = &store.get_recent_messages(group, 10)[0];
        assert!(!msg.is_delivered);
        assert!(!msg.is_read);

        assert!(store.record_group_receipt(group, "g_msg_1", p3, true, false).unwrap());
        let msg = &store.get_recent_messages(group, 10)[0];
        assert!(msg.is_delivered);
        assert!(!msg.is_read);

        assert!(!store.record_group_receipt(group, "g_msg_1", p1, true, true).unwrap());
        assert!(!store.record_group_receipt(group, "g_msg_1", p2, true, true).unwrap());
        let msg = &store.get_recent_messages(group, 10)[0];
        assert!(msg.is_delivered);
        assert!(!msg.is_read);

        assert!(store.record_group_receipt(group, "g_msg_1", p3, true, true).unwrap());
        let msg = &store.get_recent_messages(group, 10)[0];
        assert!(msg.is_delivered);
        assert!(msg.is_read);
    }

    #[test]
    fn group_receipts_wait_for_participant_count_and_recompute() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x92u8; 32]).unwrap();
        let group = "120363000000000011@g.us";
        let p1 = "551100000011@s.whatsapp.net";
        let p2 = "551100000012@s.whatsapp.net";

        store
            .save_message(
                &NewMessage {
                    id: "g_msg_2".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: "me".to_string(),
                    is_from_me: true,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("waiting".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 2000,
                    push_name: String::new(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        assert!(!store.record_group_receipt(group, "g_msg_2", p1, true, true).unwrap());
        assert!(!store.record_group_receipt(group, "g_msg_2", p2, true, true).unwrap());
        assert!(!store.get_recent_messages(group, 10)[0].is_read);

        store.set_chat_participant_count(group, 3).unwrap();
        assert!(store.recompute_group_receipts(group).unwrap());
        let msg = &store.get_recent_messages(group, 10)[0];
        assert!(msg.is_delivered);
        assert!(msg.is_read);
    }

    #[test]
    fn reconcile_lid_merges_message_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x93u8; 32]).unwrap();
        let group = "120363000000000012@g.us";
        let lid = "777888999@lid";
        let pn = "5511999887766@s.whatsapp.net";

        store.set_chat_participant_count(group, 3).unwrap();
        store
            .save_message(
                &NewMessage {
                    id: "g_msg_3".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: "me".to_string(),
                    is_from_me: true,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("dedup".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 3000,
                    push_name: String::new(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        store.record_group_receipt(group, "g_msg_3", lid, true, false).unwrap();
        store.record_group_receipt(group, "g_msg_3", pn, true, true).unwrap();
        store.reconcile_lid_to_pn(lid, pn).unwrap();

        let (count, delivered, read): (i64, i64, i64) = store
            .conn
            .query_row(
                "SELECT COUNT(*), MAX(delivered), MAX(read) FROM message_receipts WHERE message_id = 'g_msg_3' AND recipient_jid = ?1",
                params![pn],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(delivered, 1);
        assert_eq!(read, 1);
        // Only 1 distinct non-self participant acknowledged in a 3-person group, so not read by all yet.
        assert!(!store.recompute_group_receipts(group).unwrap());
        assert!(!store.get_recent_messages(group, 10)[0].is_read);
    }

    #[test]
    fn persists_and_resolves_quoted_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x94u8; 32]).unwrap();
        let group = "120363000000000013@g.us";
        let peer = "5511999887766@s.whatsapp.net";

        store
            .upsert_contact(&NewContact {
                jid: peer.to_string(),
                full_name: Some("Ana".to_string()),
                first_name: Some("Ana".to_string()),
                push_name: None,
                phone_number: Some("5511999887766".to_string()),
                saved: true,
            })
            .unwrap();

        store
            .save_message(
                &NewMessage {
                    id: "orig_me".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: "me".to_string(),
                    is_from_me: true,
                    is_delivered: true,
                    is_read: true,
                    is_played: false,
                    text_content: Some("My original message".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 1000,
                    push_name: String::new(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        store
            .save_message(
                &NewMessage {
                    id: "reply_inline".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: "me".to_string(),
                    is_from_me: true,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("Got it".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 2000,
                    push_name: String::new(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: Some("missing_orig".to_string()),
                    quoted_sender_jid: Some(peer.to_string()),
                    quoted_text: Some("See you at 5".to_string()),
                    quoted_media_type: Some("text".to_string()),
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        store
            .save_message(
                &NewMessage {
                    id: "reply_join".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: peer.to_string(),
                    is_from_me: false,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("Sounds good".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 3000,
                    push_name: "Ana".to_string(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: Some("orig_me".to_string()),
                    quoted_sender_jid: Some("me".to_string()),
                    quoted_text: None,
                    quoted_media_type: Some("text".to_string()),
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        let msgs = store.get_recent_messages(group, 10);
        let inline_quote = msgs
            .iter()
            .find(|m| m.id == "reply_inline")
            .unwrap()
            .quoted
            .as_ref()
            .unwrap();
        assert_eq!(inline_quote.message_id, "missing_orig");
        assert_eq!(inline_quote.sender_jid, peer);
        assert_eq!(inline_quote.sender_name, "Ana");
        assert!(inline_quote.sender_saved);
        assert!(!inline_quote.is_from_me);
        assert_eq!(inline_quote.text_content.as_deref(), Some("See you at 5"));

        let join_quote = msgs
            .iter()
            .find(|m| m.id == "reply_join")
            .unwrap()
            .quoted
            .as_ref()
            .unwrap();
        assert_eq!(join_quote.message_id, "orig_me");
        assert!(join_quote.is_from_me);
        assert_eq!(join_quote.text_content.as_deref(), Some("My original message"));
    }

    #[test]
    fn count_messages_from_target_finds_older_message_depth() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x95u8; 32]).unwrap();
        let chat = "551188889999@s.whatsapp.net";

        for i in 1..=20 {
            store
                .save_message(
                    &NewMessage {
                        id: format!("m_{i:02}"),
                        chat_jid: chat.to_string(),
                        sender_jid: chat.to_string(),
                        is_from_me: false,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: Some(format!("msg {i}")),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp: i * 1000,
                        push_name: "Ana".to_string(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
        }

        assert_eq!(store.count_messages_from_target(chat, "m_05"), Some(22));
        assert_eq!(store.count_messages_from_target(chat, "m_20"), Some(7));
        assert_eq!(store.count_messages_from_target(chat, "missing"), None);
    }

    #[test]
    fn verified_business_name_renders_without_saved_flag_and_loses_to_full_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x96u8; 32]).unwrap();
        let biz_jid = "554420181218@s.whatsapp.net";
        let plain_jid = "5511999900001@s.whatsapp.net";

        store
            .upsert_chat(
                &NewChat {
                    jid: biz_jid.to_string(),
                    name: String::new(),
                    muted: false,
                    pinned: false,
                    last_message_time: 2000,
                    archived: false,
                },
                false,
            )
            .unwrap();
        store
            .upsert_chat(
                &NewChat {
                    jid: plain_jid.to_string(),
                    name: String::new(),
                    muted: false,
                    pinned: false,
                    last_message_time: 1000,
                    archived: false,
                },
                false,
            )
            .unwrap();

        assert_eq!(
            store.unsaved_dm_jids_missing_verified_name(),
            vec![biz_jid.to_string(), plain_jid.to_string()]
        );

        store
            .upsert_verified_name(biz_jid, "Vehlor | Agência Digital de Estágios")
            .unwrap();
        let chats = store.get_chat_list();
        assert_eq!(chats[0].jid, biz_jid);
        assert_eq!(
            chats[0].display_name,
            "Vehlor | Agência Digital de Estágios"
        );
        assert!(chats[0].contact_saved);
        assert_eq!(
            store.unsaved_dm_jids_missing_verified_name(),
            vec![plain_jid.to_string()]
        );

        store
            .upsert_contact(&NewContact {
                jid: biz_jid.to_string(),
                full_name: Some("Vehlor Estágios".to_string()),
                first_name: None,
                push_name: None,
                phone_number: Some("554420181218".to_string()),
                saved: true,
            })
            .unwrap();
        let chats_after = store.get_chat_list();
        assert_eq!(chats_after[0].display_name, "Vehlor Estágios");
    }

    #[test]
    fn chat_admins_only_persists_in_chat_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x97u8; 32]).unwrap();
        let group = "120363000000000009@g.us";
        store
            .upsert_chat(
                &NewChat {
                    jid: group.to_string(),
                    name: "Avisos".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 1000,
                    archived: false,
                },
                false,
            )
            .unwrap();
        assert!(!store.get_chat_list()[0].admins_only);
        store.set_chat_admins_only(group, true).unwrap();
        assert!(store.get_chat_list()[0].admins_only);
        store.set_chat_admins_only(group, false).unwrap();
        assert!(!store.get_chat_list()[0].admins_only);
    }

    #[test]
    fn delete_message_removes_row_reactions_and_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x98u8; 32]).unwrap();
        let group = "120363000000000021@g.us";
        let peer = "5511999887766@s.whatsapp.net";

        for (id, text, timestamp) in [("older", "older text", 1000), ("newer", "newer text", 2000)]
        {
            store
                .save_message(
                    &NewMessage {
                        id: id.to_string(),
                        chat_jid: group.to_string(),
                        sender_jid: "me".to_string(),
                        is_from_me: true,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: Some(text.to_string()),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp,
                        push_name: String::new(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
        }
        store.apply_reaction("newer", peer, "👍", 2000).unwrap();
        store
            .record_group_receipt(group, "newer", peer, true, false)
            .unwrap();

        assert!(store.delete_message(group, "newer").unwrap());
        assert!(!store.delete_message(group, "newer").unwrap());
        assert!(!store.delete_message(group, "missing").unwrap());

        let messages = store.get_recent_messages(group, 10);
        assert_eq!(
            messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["older"]
        );
        let count = |table: &str| -> i64 {
            store
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE message_id = ?1"),
                    params!["newer"],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(count("reactions"), 0);
        assert_eq!(count("message_receipts"), 0);

        let chats = store.get_chat_list();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].last_message.as_deref(), Some("older text"));
    }

    #[test]
    fn upgrade_message_media_proto_replaces_proto_and_preserves_parent_caption() {
        use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;
        use whatsapp_rust::waproto::whatsapp as wa;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x71u8; 32]).unwrap();
        let chat = "551199990001@s.whatsapp.net";

        let mut sd_img = wa::message::ImageMessage::default();
        sd_img.file_sha256 = Some(vec![0x01, 0x02]);
        sd_img.width = Some(800);
        sd_img.height = Some(600);
        sd_img.caption = Some("Parent caption".to_string());
        let mut sd_msg = wa::Message::default();
        sd_msg.image_message = Some(sd_img).into();
        let sd_raw = sd_msg.try_encode_to_vec().unwrap();

        let mut hd_img = wa::message::ImageMessage::default();
        hd_img.file_sha256 = Some(vec![0xaa, 0xbb]);
        hd_img.width = Some(3200);
        hd_img.height = Some(2400);
        let mut hd_ctx = wa::ContextInfo::default();
        hd_ctx.paired_media_type = Some(wa::context_info::PairedMediaType::HD_IMAGE_CHILD);
        hd_img.context_info = Some(hd_ctx).into();
        let mut hd_msg = wa::Message::default();
        hd_msg.image_message = Some(hd_img).into();
        let hd_raw = hd_msg.try_encode_to_vec().unwrap();

        assert!(
            !store
                .upgrade_message_media_proto(chat, "missing_parent", &hd_raw, None)
                .unwrap()
        );

        store
            .save_message(
                &NewMessage {
                    id: "parent_1".to_string(),
                    chat_jid: chat.to_string(),
                    sender_jid: chat.to_string(),
                    is_from_me: false,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("Parent caption".to_string()),
                    message_type: "image".to_string(),
                    media_type: "image".to_string(),
                    timestamp: 1000,
                    push_name: "Ana".to_string(),
                    edited_at: None,
                    raw_proto: Some(sd_raw),
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        let before = store.get_recent_messages(chat, 10);
        assert!(!before[0].media.as_ref().unwrap().is_hd);

        assert!(
            store
                .upgrade_message_media_proto(chat, "parent_1", &hd_raw, Some("HD fallback"))
                .unwrap()
        );

        let after = store.get_recent_messages(chat, 10);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].text_content.as_deref(), Some("Parent caption"));
        let att = after[0].media.as_ref().unwrap();
        assert!(att.is_hd);
        assert_eq!(att.width, Some(3200));
        assert_eq!(att.height, Some(2400));
    }

    #[test]
    fn paired_media_dedup_v1_removes_child_duplicates_with_reactions_and_receipts() {
        use wa::context_info::PairedMediaType;
        use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;
        use whatsapp_rust::waproto::whatsapp as wa;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x72u8; 32]).unwrap();
        let chat = "120363000000099@g.us";
        let peer = "551199990002@s.whatsapp.net";

        // Reset meta key so we can simulate a pre-migration database.
        store
            .conn
            .execute("DELETE FROM meta WHERE key = 'paired_media_dedup_v1'", [])
            .unwrap();

        let encode_img = |paired: Option<PairedMediaType>| {
            let mut img = wa::message::ImageMessage::default();
            if let Some(p) = paired {
                let mut ctx = wa::ContextInfo::default();
                ctx.paired_media_type = Some(p);
                img.context_info = Some(ctx).into();
            }
            let mut msg = wa::Message::default();
            msg.image_message = Some(img).into();
            msg.try_encode_to_vec().unwrap()
        };
        let encode_vid = |paired: Option<PairedMediaType>| {
            let mut vid = wa::message::VideoMessage::default();
            if let Some(p) = paired {
                let mut ctx = wa::ContextInfo::default();
                ctx.paired_media_type = Some(p);
                vid.context_info = Some(ctx).into();
            }
            let mut msg = wa::Message::default();
            msg.video_message = Some(vid).into();
            msg.try_encode_to_vec().unwrap()
        };

        let rows = [
            ("sd_parent", "image", encode_img(Some(PairedMediaType::SD_IMAGE_PARENT))),
            ("hd_dup", "image", encode_img(Some(PairedMediaType::HD_IMAGE_CHILD))),
            ("motion_dup", "video", encode_vid(Some(PairedMediaType::MOTION_PHOTO_CHILD))),
            ("normal_vid", "video", encode_vid(None)),
        ];
        for (i, (id, mtype, raw)) in rows.into_iter().enumerate() {
            store
                .save_message(
                    &NewMessage {
                        id: id.to_string(),
                        chat_jid: chat.to_string(),
                        sender_jid: peer.to_string(),
                        is_from_me: true,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: None,
                        message_type: mtype.to_string(),
                        media_type: mtype.to_string(),
                        timestamp: 1000 + i as i64 * 100,
                        push_name: String::new(),
                        edited_at: None,
                        raw_proto: Some(raw),
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
        }
        store.apply_reaction("hd_dup", peer, "❤️", 2000).unwrap();
        store
            .record_group_receipt(chat, "hd_dup", peer, true, true)
            .unwrap();

        assert_eq!(store.clean_paired_media_duplicates().unwrap(), 2);
        assert_eq!(
            store.get_meta("paired_media_dedup_v1").as_deref(),
            Some("1")
        );
        // Second call is gated by the meta key.
        assert_eq!(store.clean_paired_media_duplicates().unwrap(), 0);

        let remaining: Vec<String> = store
            .get_recent_messages(chat, 10)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(remaining, vec!["sd_parent", "normal_vid"]);

        let rxn_cnt: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM reactions WHERE message_id = 'hd_dup'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let rcpt_cnt: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM message_receipts WHERE message_id = 'hd_dup'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rxn_cnt, 0);
        assert_eq!(rcpt_cnt, 0);
    }

    #[test]
    fn last_message_id_handles_out_of_order_saves_deletes_and_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x73u8; 32]).unwrap();
        let chat = "551199990010@s.whatsapp.net";

        let make_msg = |id: &str, chat_jid: &str, text: &str, ts: i64| NewMessage {
            id: id.to_string(),
            chat_jid: chat_jid.to_string(),
            sender_jid: chat_jid.to_string(),
            is_from_me: false,
            is_delivered: false,
            is_read: false,
            is_played: false,
            text_content: Some(text.to_string()),
            message_type: "text".to_string(),
            media_type: "text".to_string(),
            timestamp: ts,
            push_name: "Ana".to_string(),
            edited_at: None,
            raw_proto: None,
            quoted_message_id: None,
            quoted_sender_jid: None,
            quoted_text: None,
            quoted_media_type: None,
                    mentioned_jids: Vec::new(),
        };

        store
            .upsert_chat(
                &NewChat {
                    jid: chat.to_string(),
                    name: "Ana".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 5000,
                    archived: false,
                },
                false,
            )
            .unwrap();

        store.save_message(&make_msg("m_mid", chat, "mid", 2000), None).unwrap();
        assert_eq!(store.get_chat_list()[0].last_message.as_deref(), Some("mid"));

        store.save_message(&make_msg("m_old", chat, "old", 1000), None).unwrap();
        assert_eq!(store.get_chat_list()[0].last_message.as_deref(), Some("mid"));

        store.save_message(&make_msg("m_new_a", chat, "new_a", 3000), None).unwrap();
        assert_eq!(store.get_chat_list()[0].last_message.as_deref(), Some("new_a"));

        store.save_message(&make_msg("m_new_b", chat, "new_b", 3000), None).unwrap();
        assert_eq!(store.get_chat_list()[0].last_message.as_deref(), Some("new_b"));

        store.save_message(&make_msg("m_new_0", chat, "new_0", 3000), None).unwrap();
        assert_eq!(store.get_chat_list()[0].last_message.as_deref(), Some("new_b"));

        assert!(store.delete_message(chat, "m_old").unwrap());
        assert_eq!(store.get_chat_list()[0].last_message.as_deref(), Some("new_b"));

        assert!(store.delete_message(chat, "m_new_b").unwrap());
        let list = store.get_chat_list();
        assert_eq!(list[0].last_message.as_deref(), Some("new_a"));
        assert_eq!(list[0].last_message_timestamp, 3000);

        assert!(store.delete_message(chat, "m_new_a").unwrap());
        assert!(store.delete_message(chat, "m_new_0").unwrap());
        let list = store.get_chat_list();
        assert_eq!(list[0].last_message.as_deref(), Some("mid"));
        assert_eq!(list[0].last_message_timestamp, 2000);

        assert!(store.delete_message(chat, "m_mid").unwrap());
        let list = store.get_chat_list();
        assert_eq!(list[0].last_message, None);
        assert_eq!(list[0].last_message_timestamp, 0);

        let lid = "555666777@lid";
        let pn = "551199990020@s.whatsapp.net";
        store.save_message(&make_msg("lid_newest", lid, "from lid", 9000), None).unwrap();
        store.save_message(&make_msg("pn_older", pn, "from pn", 4000), None).unwrap();
        store.reconcile_lid_to_pn(lid, pn).unwrap();

        let pn_chat = store
            .get_chat_list()
            .into_iter()
            .find(|c| c.jid == pn)
            .unwrap();
        assert_eq!(pn_chat.last_message.as_deref(), Some("from lid"));
        assert_eq!(pn_chat.last_message_timestamp, 9000);
    }

    #[test]
    fn media_meta_cache_invalidates_on_upgrade_and_revoke() {
        use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x74u8; 32]).unwrap();
        let chat = "551199990030@s.whatsapp.net";

        let mut sd_img = wa::message::ImageMessage::default();
        sd_img.file_sha256 = Some(vec![0x11, 0x22]);
        sd_img.width = Some(640);
        sd_img.height = Some(480);
        let mut sd_msg = wa::Message::default();
        sd_msg.image_message = Some(sd_img).into();
        let sd_raw = sd_msg.try_encode_to_vec().unwrap();

        let mut hd_img = wa::message::ImageMessage::default();
        hd_img.file_sha256 = Some(vec![0x33, 0x44]);
        hd_img.width = Some(2560);
        hd_img.height = Some(1920);
        let mut hd_ctx = wa::ContextInfo::default();
        hd_ctx.paired_media_type = Some(wa::context_info::PairedMediaType::HD_IMAGE_CHILD);
        hd_img.context_info = Some(hd_ctx).into();
        let mut hd_msg = wa::Message::default();
        hd_msg.image_message = Some(hd_img).into();
        let hd_raw = hd_msg.try_encode_to_vec().unwrap();

        store
            .save_message(
                &NewMessage {
                    id: "media_cache_1".to_string(),
                    chat_jid: chat.to_string(),
                    sender_jid: chat.to_string(),
                    is_from_me: false,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: None,
                    message_type: "image".to_string(),
                    media_type: "image".to_string(),
                    timestamp: 1000,
                    push_name: "Ana".to_string(),
                    edited_at: None,
                    raw_proto: Some(sd_raw),
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        let first = store.get_recent_messages(chat, 10);
        assert_eq!(first[0].media.as_ref().unwrap().width, Some(640));
        assert!(store.media_meta_cache.borrow().contains_key("media_cache_1"));

        assert!(
            store
                .upgrade_message_media_proto(chat, "media_cache_1", &hd_raw, Some("HD caption"))
                .unwrap()
        );
        assert!(!store.media_meta_cache.borrow().contains_key("media_cache_1"));

        let upgraded = store.get_recent_messages(chat, 10);
        assert_eq!(upgraded[0].media.as_ref().unwrap().width, Some(2560));
        assert!(upgraded[0].media.as_ref().unwrap().is_hd);
        assert_eq!(upgraded[0].text_content.as_deref(), Some("HD caption"));
        assert!(store.media_meta_cache.borrow().contains_key("media_cache_1"));

        assert!(store.apply_message_revoke(chat, "media_cache_1").unwrap());
        assert!(!store.media_meta_cache.borrow().contains_key("media_cache_1"));
        let revoked = store.get_recent_messages(chat, 10);
        assert!(revoked[0].is_deleted);
        assert!(revoked[0].media.is_none());
    }

    #[test]
    fn message_chat_jid_and_chat_has_sender_match_indexed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x75u8; 32]).unwrap();
        let group = "120363000000000055@g.us";
        let sender_a = "551100000051@s.whatsapp.net";
        let sender_b = "551100000052@s.whatsapp.net";

        store
            .save_message(
                &NewMessage {
                    id: "lookup_1".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: sender_a.to_string(),
                    is_from_me: false,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("hi".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 1000,
                    push_name: "Ana".to_string(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        assert_eq!(
            store.message_chat_jid("lookup_1").as_deref(),
            Some(group)
        );
        assert_eq!(store.message_chat_jid("missing"), None);
        assert!(store.chat_has_sender(group, sender_a));
        assert!(!store.chat_has_sender(group, sender_b));
    }

    #[test]
    fn resolves_mentions_in_messages_quotes_and_chat_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x79u8; 32]).unwrap();
        let group = "120363000000000099@g.us";

        let alice_lid = "111222333444@lid";
        let alice_pn = "5511999887766@s.whatsapp.net";
        let bob_lid = "222333444555@lid";
        let unknown_lid = "333444555666@lid";
        let unknown_pn = "5511988776655@s.whatsapp.net";
        let own_lid = "444555666777@lid";
        let own_pn = "5511977665544@s.whatsapp.net";

        store.upsert_lid_mapping(alice_lid, alice_pn).unwrap();
        store.upsert_lid_mapping(unknown_lid, unknown_pn).unwrap();
        store.set_own_identity(own_pn, own_lid, "Renato");
        store
            .upsert_contact(&NewContact {
                jid: alice_pn.to_string(),
                full_name: Some("Alice".to_string()),
                first_name: Some("Alice".to_string()),
                push_name: None,
                phone_number: Some("5511999887766".to_string()),
                saved: true,
            })
            .unwrap();
        store.upsert_push_name(bob_lid, "Bob").unwrap();

        let save = |id: &str, text: &str, ts: i64, quoted_id: Option<&str>, mentions: Vec<&str>| {
            store
                .save_message(
                    &NewMessage {
                        id: id.to_string(),
                        chat_jid: group.to_string(),
                        sender_jid: alice_pn.to_string(),
                        is_from_me: false,
                        is_delivered: false,
                        is_read: false,
                        is_played: false,
                        text_content: Some(text.to_string()),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp: ts,
                        push_name: "Alice".to_string(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: quoted_id.map(str::to_string),
                        quoted_sender_jid: quoted_id.map(|_| alice_pn.to_string()),
                        quoted_text: None,
                        quoted_media_type: quoted_id.map(|_| "text".to_string()),
                        mentioned_jids: mentions.into_iter().map(str::to_string).collect(),
                    },
                    None,
                )
                .unwrap();
        };

        save(
            "m1",
            "Oi @111222333444 e @222333444555 e @333444555666 e @444555666777",
            1000,
            None,
            vec![alice_lid, bob_lid, unknown_lid, own_lid],
        );
        save(
            "m2",
            "PN @5511999887766 | email@111222333444 | https://example.com/@111222333444 | @2026",
            2000,
            Some("m1"),
            vec![alice_pn],
        );
        save("m3", "Legacy @111222333444 e @333444555666", 3000, None, vec![]);

        let messages = store.get_recent_messages(group, 10);
        let expected_phone = crate::screens::intl_phone("5511988776655");
        assert_eq!(
            messages[0].text_content.as_deref(),
            Some(format!("Oi @Alice e @Bob e @{expected_phone} e @Renato").as_str())
        );
        assert_eq!(
            messages[1].text_content.as_deref(),
            Some("PN @Alice | email@111222333444 | https://example.com/@111222333444 | @2026")
        );
        assert_eq!(
            messages[1]
                .quoted
                .as_ref()
                .and_then(|q| q.text_content.as_deref()),
            Some(format!("Oi @Alice e @Bob e @{expected_phone} e @Renato").as_str())
        );
        assert_eq!(
            messages[2].text_content.as_deref(),
            Some(format!("Legacy @Alice e @{expected_phone}").as_str())
        );

        let chats = store.get_chat_list();
        assert_eq!(chats.len(), 1);
        assert_eq!(
            chats[0].last_message.as_deref(),
            Some(format!("Legacy @Alice e @{expected_phone}").as_str())
        );
    }

    #[test]
    fn status_updates_store_group_sort_prune_view_revoke_and_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x7Au8; 32]).unwrap();
        let now = 1_700_100_000_000i64;
        let alice_lid = "111222333444@lid";
        let alice_pn = "5511999887766@s.whatsapp.net";
        let bob_pn = "5511988776655@s.whatsapp.net";

        store
            .upsert_contact(&NewContact {
                jid: alice_pn.to_string(),
                full_name: Some("Alice".to_string()),
                first_name: Some("Alice".to_string()),
                push_name: None,
                phone_number: Some("5511999887766".to_string()),
                saved: true,
            })
            .unwrap();
        store
            .upsert_contact(&NewContact {
                jid: bob_pn.to_string(),
                full_name: Some("Bob".to_string()),
                first_name: Some("Bob".to_string()),
                push_name: None,
                phone_number: Some("5511988776655".to_string()),
                saved: true,
            })
            .unwrap();

        let make_status = |id: &str, sender: &str, from_me: bool, ts: i64, text: &str, mentions: Vec<&str>| {
            NewStatus {
                id: id.to_string(),
                sender_jid: sender.to_string(),
                is_from_me: from_me,
                text_content: Some(text.to_string()),
                media_type: "text".to_string(),
                bg_argb: Some(0xFF1B_8755),
                timestamp: ts,
                push_name: "Push".to_string(),
                raw_proto: None,
                is_viewed: false,
                is_reshared: false,
                receipt_sender_jid: (!from_me).then(|| sender.to_string()),
                mentioned_jids: mentions.into_iter().map(str::to_string).collect(),
            }
        };

        assert!(store.save_status(&make_status("expired", bob_pn, false, now - STATUS_TTL_MS - 1, "old", vec![])).unwrap());
        assert!(store.save_status(&make_status("alice_1", alice_lid, false, now - 5_000, "hi @5511988776655", vec![bob_pn])).unwrap());
        assert!(!store.save_status(&make_status("alice_1", alice_lid, false, now - 5_000, "dup", vec![])).unwrap());
        assert!(store.save_status(&make_status("alice_2", alice_lid, false, now - 3_000, "second", vec![])).unwrap());
        assert!(store.save_status(&make_status("bob_1", bob_pn, false, now - 1_000, "bob latest", vec![])).unwrap());
        assert!(store.save_status(&make_status("me_1", "me", true, now - 9_000, "mine", vec![])).unwrap());

        store.reconcile_lid_to_pn(alice_lid, alice_pn).unwrap();

        let groups = store.get_active_status_groups(now);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].sender_jid, "me");
        assert!(groups[0].is_from_me);
        assert_eq!(groups[0].unviewed_count, 0);
        assert_eq!(groups[1].sender_jid, bob_pn);
        assert_eq!(groups[1].unviewed_count, 1);
        assert_eq!(groups[2].sender_jid, alice_pn);
        assert_eq!(groups[2].display_name, "Alice");
        assert_eq!(groups[2].unviewed_count, 2);
        assert_eq!(groups[2].items.len(), 2);
        assert_eq!(groups[2].items[0].id, "alice_1");
        assert_eq!(groups[2].items[0].text_content.as_deref(), Some("hi @Bob"));
        assert_eq!(groups[2].items[1].id, "alice_2");

        assert!(store.mark_status_viewed("bob_1").unwrap());
        assert!(!store.mark_status_viewed("bob_1").unwrap());
        let after_view = store.get_active_status_groups(now);
        assert_eq!(after_view[1].sender_jid, alice_pn);
        assert_eq!(after_view[2].sender_jid, bob_pn);
        assert_eq!(after_view[2].unviewed_count, 0);

        let mut alice_2_viewed = make_status("alice_2", alice_pn, false, now - 3_000, "second", vec![]);
        alice_2_viewed.is_viewed = true;
        assert!(store.save_status(&alice_2_viewed).unwrap());
        assert!(!store.save_status(&alice_2_viewed).unwrap());
        assert_eq!(store.get_active_status_groups(now)[1].unviewed_count, 1);

        assert!(store.set_status_liked("alice_1", true).unwrap());
        assert!(!store.set_status_liked("alice_1", true).unwrap());
        assert!(store.get_active_status_groups(now)[1].items[0].is_liked);
        assert!(store.set_status_liked("alice_1", false).unwrap());
        assert!(!store.get_active_status_groups(now)[1].items[0].is_liked);

        let mut alice_1_reshared = make_status("alice_1", alice_pn, false, now - 5_000, "hi @5511988776655", vec![bob_pn]);
        alice_1_reshared.is_reshared = true;
        assert!(store.save_status(&alice_1_reshared).unwrap());
        assert!(store.get_active_status_groups(now)[1].items[0].is_reshared);
        assert_eq!(
            store.get_status_receipt_sender("alice_1").as_deref(),
            Some(alice_lid)
        );
        assert_eq!(store.get_status_receipt_sender("me_1"), None);

        assert!(store.record_status_view("me_1", alice_lid).unwrap());
        assert!(!store.record_status_view("me_1", alice_lid).unwrap());
        assert!(store.record_status_view("me_1", bob_pn).unwrap());
        store.reconcile_lid_to_pn(alice_lid, alice_pn).unwrap();
        let my_item = &store.get_active_status_groups(now)[0].items[0];
        assert_eq!(my_item.view_count, 2);
        let viewer_names: Vec<&str> = my_item
            .viewers
            .iter()
            .map(|v| v.display_name.as_str())
            .collect();
        assert_eq!(viewer_names.len(), 2);
        assert!(viewer_names.contains(&"Alice"));
        assert!(viewer_names.contains(&"Bob"));

        assert!(store.is_status_id("alice_2"));
        assert!(store.revoke_status("alice_2").unwrap());
        assert!(!store.is_status_id("alice_2"));
        let after_revoke = store.get_active_status_groups(now);
        assert_eq!(after_revoke[1].items.len(), 1);
        assert_eq!(after_revoke[1].unviewed_count, 1);
    }

    #[test]
    fn migrates_legacy_db_missing_quoted_sender_jid_and_creates_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let key = [0x7Bu8; 32];

        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "key", key_literal(&key).as_str())
                .unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    chat_jid TEXT NOT NULL,
                    sender_jid TEXT NOT NULL,
                    is_from_me INTEGER NOT NULL DEFAULT 0,
                    is_delivered INTEGER NOT NULL DEFAULT 0,
                    is_read INTEGER NOT NULL DEFAULT 0,
                    text_content TEXT,
                    message_type TEXT NOT NULL,
                    media_type TEXT NOT NULL,
                    timestamp INTEGER NOT NULL,
                    push_name TEXT NOT NULL DEFAULT '',
                    edited_at INTEGER,
                    raw_proto BLOB
                );",
            )
            .unwrap();
            conn.close().unwrap();
        }

        let store = Store::open(&path, &key).unwrap();
        let mut stmt = store.conn.prepare("PRAGMA table_info(messages)").unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        assert!(columns.iter().any(|c| c == "quoted_sender_jid"));

        let index_name: Option<String> = store
            .conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_messages_quoted_sender'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(index_name.as_deref(), Some("idx_messages_quoted_sender"));
    }

    #[test]
    fn media_meta_cache_evicts_lru_by_byte_budget_and_strips_thumbnails() {
        use std::sync::Arc;

        let make_meta = |key: &str, thumb_len: usize, wave_len: usize| {
            super::super::media::MediaMeta {
                kind: super::super::media::MediaKind::Image,
                cache_key: key.to_string(),
                ext: "jpg",
                width: Some(800),
                height: Some(600),
                duration_secs: None,
                file_length: Some(1234),
                is_gif: false,
                is_ptt: false,
                is_view_once: false,
                is_hd: false,
                caption: Some("caption".to_string()),
                jpeg_thumbnail: (thumb_len > 0).then(|| Arc::from(vec![0xAAu8; thumb_len])),
                waveform: (wave_len > 0).then(|| Arc::from(vec![0x55u8; wave_len])),
            }
        };

        let mut cache = MediaMetaCache::new(10, 3000);
        cache.insert("m1".to_string(), Some(make_meta("k1", 1000, 0)));
        cache.insert("m2".to_string(), Some(make_meta("k2", 1000, 0)));
        assert!(cache.contains_key("m1"));
        assert!(cache.contains_key("m2"));
        assert!(cache.total_bytes() <= 3000);

        let touched = cache.get("m1");
        assert!(touched.is_some());

        cache.insert("m3".to_string(), Some(make_meta("k3", 1000, 0)));
        assert!(cache.contains_key("m1"));
        assert!(!cache.contains_key("m2"));
        assert!(cache.contains_key("m3"));
        assert!(cache.total_bytes() <= 3000);

        let bytes_before_strip = cache.total_bytes();
        cache.strip_thumbnail("m1", "file:///thumbs/k1.jpg".to_string());
        assert!(cache.total_bytes() < bytes_before_strip);

        let (meta_after, uri_after) = cache.get("m1").unwrap();
        assert!(meta_after.unwrap().jpeg_thumbnail.is_none());
        assert_eq!(uri_after.as_deref(), Some("file:///thumbs/k1.jpg"));
    }

    #[test]
    fn record_group_receipt_raw_batches_before_single_recompute() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x7Cu8; 32]).unwrap();
        let group = "120363000000000088@g.us";
        let p1 = "551100000081@s.whatsapp.net";
        let p2 = "551100000082@s.whatsapp.net";

        store.set_chat_participant_count(group, 3).unwrap();
        store
            .save_message(
                &NewMessage {
                    id: "batch_g1".to_string(),
                    chat_jid: group.to_string(),
                    sender_jid: "me".to_string(),
                    is_from_me: true,
                    is_delivered: false,
                    is_read: false,
                    is_played: false,
                    text_content: Some("batch".to_string()),
                    message_type: "text".to_string(),
                    media_type: "text".to_string(),
                    timestamp: 1000,
                    push_name: String::new(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();

        assert!(store.record_group_receipt_raw("batch_g1", p1, true, false).unwrap());
        assert!(!store.record_group_receipt_raw("batch_g1", p1, true, false).unwrap());
        assert!(store.record_group_receipt_raw("batch_g1", p2, true, true).unwrap());

        let before = &store.get_recent_messages(group, 10)[0];
        assert!(!before.is_delivered);
        assert!(!before.is_read);

        assert!(store.recompute_group_receipt_for_message(group, "batch_g1").unwrap());
        let after_delivered = &store.get_recent_messages(group, 10)[0];
        assert!(after_delivered.is_delivered);
        assert!(!after_delivered.is_read);

        assert!(store.record_group_receipt_raw("batch_g1", p1, true, true).unwrap());
        assert!(store.recompute_group_receipt_for_message(group, "batch_g1").unwrap());
        let after_read = &store.get_recent_messages(group, 10)[0];
        assert!(after_read.is_delivered);
        assert!(after_read.is_read);
    }

    #[test]
    fn dm_missing_verified_name_matches_point_lookup_criteria() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x7Du8; 32]).unwrap();
        let unsaved_dm = "551199991111@s.whatsapp.net";
        let archived_dm = "551199992222@s.whatsapp.net";
        let group = "120363000000000089@g.us";

        for (jid, archived) in [(unsaved_dm, false), (archived_dm, true), (group, false)] {
            store
                .upsert_chat(
                    &NewChat {
                        jid: jid.to_string(),
                        name: String::new(),
                        muted: false,
                        pinned: false,
                        last_message_time: 1000,
                        archived,
                    },
                    false,
                )
                .unwrap();
        }

        assert!(store.dm_missing_verified_name(unsaved_dm));
        assert!(!store.dm_missing_verified_name(archived_dm));
        assert!(!store.dm_missing_verified_name(group));
        assert!(!store.dm_missing_verified_name("551100000000@s.whatsapp.net"));

        store.upsert_verified_name(unsaved_dm, "Acme Corp").unwrap();
        assert!(!store.dm_missing_verified_name(unsaved_dm));

        let saved_dm = "551199993333@s.whatsapp.net";
        store
            .upsert_chat(
                &NewChat {
                    jid: saved_dm.to_string(),
                    name: String::new(),
                    muted: false,
                    pinned: false,
                    last_message_time: 2000,
                    archived: false,
                },
                false,
            )
            .unwrap();
        assert!(store.dm_missing_verified_name(saved_dm));
        store
            .upsert_contact(&NewContact {
                jid: saved_dm.to_string(),
                full_name: Some("Saved Friend".to_string()),
                first_name: None,
                push_name: None,
                phone_number: Some("551199993333".to_string()),
                saved: true,
            })
            .unwrap();
        assert!(!store.dm_missing_verified_name(saved_dm));
    }

    #[test]
    fn mark_message_played_persists_and_migrates_legacy_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("messages.db");
        let key = [0x41u8; 32];
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "key", key_literal(&key).as_str()).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    chat_jid TEXT NOT NULL,
                    sender_jid TEXT NOT NULL,
                    is_from_me INTEGER NOT NULL DEFAULT 0,
                    is_delivered INTEGER NOT NULL DEFAULT 0,
                    is_read INTEGER NOT NULL DEFAULT 0,
                    text_content TEXT,
                    message_type TEXT NOT NULL,
                    media_type TEXT NOT NULL,
                    timestamp INTEGER NOT NULL,
                    push_name TEXT NOT NULL DEFAULT '',
                    edited_at INTEGER,
                    raw_proto BLOB
                );",
            )
            .unwrap();
        }
        let store = Store::open(&db_path, &key).unwrap();
        let chat = "551100000099@s.whatsapp.net";
        store
            .save_message(
                &NewMessage {
                    id: "aud_1".to_string(),
                    chat_jid: chat.to_string(),
                    sender_jid: chat.to_string(),
                    is_from_me: false,
                    is_delivered: true,
                    is_read: true,
                    is_played: false,
                    text_content: None,
                    message_type: "audio".to_string(),
                    media_type: "audio".to_string(),
                    timestamp: 1000,
                    push_name: "Ana".to_string(),
                    edited_at: None,
                    raw_proto: None,
                    quoted_message_id: None,
                    quoted_sender_jid: None,
                    quoted_text: None,
                    quoted_media_type: None,
                    mentioned_jids: Vec::new(),
                },
                None,
            )
            .unwrap();
        assert!(!store.get_recent_messages(chat, 10)[0].is_played);
        assert!(store.mark_message_played("aud_1").unwrap());
        assert!(!store.mark_message_played("aud_1").unwrap());
        assert!(store.get_recent_messages(chat, 10)[0].is_played);
    }

    #[test]
    fn partial_unread_index_exists_and_mark_read_through_updates_only_unread_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("messages.db");
        let key = [0x42u8; 32];
        let store = Store::open(&db_path, &key).unwrap();
        let chat = "551100000100@s.whatsapp.net";

        let index_sql: Option<String> = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_messages_unread'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        let index_sql = index_sql.expect("idx_messages_unread should exist");
        assert!(index_sql.contains("is_from_me = 0 AND is_read = 0"));

        for (id, is_from_me, is_read, timestamp) in [
            ("already_read", false, true, 1000i64),
            ("unread_old", false, false, 1500),
            ("from_me_unread", true, false, 1600),
            ("unread_future", false, false, 3000),
        ] {
            store
                .save_message(
                    &NewMessage {
                        id: id.to_string(),
                        chat_jid: chat.to_string(),
                        sender_jid: chat.to_string(),
                        is_from_me,
                        is_delivered: true,
                        is_read,
                        is_played: false,
                        text_content: Some(id.to_string()),
                        message_type: "text".to_string(),
                        media_type: "text".to_string(),
                        timestamp,
                        push_name: "Ana".to_string(),
                        edited_at: None,
                        raw_proto: None,
                        quoted_message_id: None,
                        quoted_sender_jid: None,
                        quoted_text: None,
                        quoted_media_type: None,
                        mentioned_jids: Vec::new(),
                    },
                    None,
                )
                .unwrap();
        }

        store
            .conn
            .execute_batch(
                "CREATE TEMP TABLE updated_ids (id TEXT NOT NULL);
                 CREATE TEMP TRIGGER log_msg_update AFTER UPDATE ON messages
                 BEGIN
                     INSERT INTO updated_ids (id) VALUES (NEW.id);
                 END;",
            )
            .unwrap();

        store.mark_read_through(chat, 2000).unwrap();
        let mut stmt = store.conn.prepare("SELECT id FROM updated_ids ORDER BY id").unwrap();
        let updated: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        drop(stmt);
        assert_eq!(updated, vec!["unread_old".to_string()]);

        store.mark_read_through(chat, 2000).unwrap();
        let count_after_repeat: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM updated_ids", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count_after_repeat, 1);

        let messages = store.get_recent_messages(chat, 10);
        let state = |id: &str| messages.iter().find(|m| m.id == id).unwrap().is_read;
        assert!(state("already_read"));
        assert!(state("unread_old"));
        assert!(!state("from_me_unread"));
        assert!(!state("unread_future"));
    }

    #[test]
    fn get_chat_notification_info_reports_muted_and_archived_flags() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x49u8; 32]).unwrap();

        let active = "120363000000000001@g.us";
        let muted = "120363000000000002@g.us";
        let archived = "120363000000000003@g.us";
        store
            .upsert_chat(
                &NewChat {
                    jid: active.to_string(),
                    name: "Active Group".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 1000,
                    archived: false,
                },
                false,
            )
            .unwrap();
        store
            .upsert_chat(
                &NewChat {
                    jid: muted.to_string(),
                    name: "Muted Group".to_string(),
                    muted: true,
                    pinned: false,
                    last_message_time: 1000,
                    archived: false,
                },
                false,
            )
            .unwrap();
        store
            .upsert_chat(
                &NewChat {
                    jid: archived.to_string(),
                    name: "Archived Group".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 1000,
                    archived: true,
                },
                false,
            )
            .unwrap();

        assert_eq!(
            store.get_chat_notification_info(active),
            (false, false, "Active Group".to_string(), false)
        );
        assert_eq!(
            store.get_chat_notification_info(muted),
            (true, false, "Muted Group".to_string(), false)
        );
        assert_eq!(
            store.get_chat_notification_info(archived),
            (false, true, "Archived Group".to_string(), false)
        );
    }

    #[test]
    fn get_archived_chat_list_returns_only_archived_chats() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x55u8; 32]).unwrap();
        let active = "551199990001@s.whatsapp.net";
        let archived = "551199990002@s.whatsapp.net";
        store
            .upsert_chat(
                &NewChat {
                    jid: active.to_string(),
                    name: "Active".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 1000,
                    archived: false,
                },
                false,
            )
            .unwrap();
        store
            .upsert_chat(
                &NewChat {
                    jid: archived.to_string(),
                    name: "Archived".to_string(),
                    muted: false,
                    pinned: false,
                    last_message_time: 2000,
                    archived: true,
                },
                false,
            )
            .unwrap();

        let active_list = store.get_chat_list();
        assert_eq!(active_list.len(), 1);
        assert_eq!(active_list[0].jid, active);

        let archived_list = store.get_archived_chat_list();
        assert_eq!(archived_list.len(), 1);
        assert_eq!(archived_list[0].jid, archived);
    }
}
