// SQLCipher encrypted local store with key verification adapted from ZapFast (MIT License).

use std::fmt;
use std::fs::OpenOptions;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use zeroize::Zeroizing;

use super::models::{ChatListItem, MessageItem};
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

pub struct Store {
    conn: Connection,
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
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let store = Self { conn };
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
                read_through INTEGER
            );
            CREATE TABLE IF NOT EXISTS messages (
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
            );
            CREATE INDEX IF NOT EXISTS idx_messages_chat_ts
                ON messages (chat_jid, timestamp DESC, id DESC);
            CREATE TABLE IF NOT EXISTS contacts (
                jid TEXT PRIMARY KEY,
                full_name TEXT,
                first_name TEXT,
                push_name TEXT,
                phone_number TEXT,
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
            ",
        )?;
        Ok(())
    }

    pub fn close(self) -> Result<(), StoreError> {
        let _ = self.conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");
        self.conn
            .close()
            .map_err(|(_, err)| StoreError::Sql(err))?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn chat_count(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM chats WHERE archived = 0", [], |row| {
                row.get(0)
            })
            .unwrap_or(0)
    }

    pub fn get_chat_list(&self) -> Vec<ChatListItem> {
        let sql = r"
            SELECT
                c.jid,
                COALESCE(
                    NULLIF(ct.full_name, ''),
                    NULLIF(c.name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ) AS display_name,
                COALESCE(ct.saved, 0) AS contact_saved,
                c.muted,
                c.pinned,
                c.last_message_time,
                m.text_content,
                COALESCE(m.media_type, ''),
                COALESCE(
                    NULLIF(sct.first_name, ''),
                    NULLIF(sct.full_name, ''),
                    NULLIF(m.push_name, ''),
                    NULLIF(sct.push_name, ''),
                    ''
                ) AS last_sender_name,
                COALESCE(m.sender_jid, ''),
                COALESCE(sct.saved, 0) AS last_sender_saved,
                COALESCE(m.is_from_me, 0),
                COALESCE(m.is_delivered, 0),
                COALESCE(m.is_read, 0),
                c.unread_count
            FROM chats c
            LEFT JOIN contacts ct ON ct.jid = c.jid
            LEFT JOIN messages m ON m.id = (
                SELECT m2.id
                FROM messages m2
                WHERE m2.chat_jid = c.jid
                ORDER BY m2.timestamp DESC, m2.id DESC
                LIMIT 1
            )
            LEFT JOIN contacts sct ON sct.jid = m.sender_jid
            WHERE c.archived = 0
              AND c.jid NOT LIKE '%@newsletter'
              AND c.jid NOT LIKE '%@broadcast'
              AND c.jid NOT LIKE '%@status'
            ORDER BY c.pinned DESC, c.last_message_time DESC, c.jid ASC
        ";

        let Ok(mut stmt) = self.conn.prepare(sql) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let jid: String = row.get(0)?;
            let raw_display: String = row.get(1)?;
            let contact_saved: bool = row.get::<_, i64>(2)? != 0;
            let raw_sender_name: String = row.get(8)?;
            Ok(ChatListItem {
                jid,
                display_name: sanitize_display_name(&raw_display),
                contact_saved,
                muted: row.get::<_, i64>(3)? != 0,
                pinned: row.get::<_, i64>(4)? != 0,
                last_message_timestamp: row.get(5)?,
                last_message: row.get(6)?,
                last_media_type: row.get(7)?,
                last_sender_name: sanitize_display_name(&raw_sender_name),
                last_sender_jid: row.get(9)?,
                last_sender_saved: row.get::<_, i64>(10)? != 0,
                last_is_from_me: row.get::<_, i64>(11)? != 0,
                last_is_delivered: row.get::<_, i64>(12)? != 0,
                last_is_read: row.get::<_, i64>(13)? != 0,
                unread_count: row.get(14)?,
                avatar_uri: None,
            })
        }) else {
            return Vec::new();
        };

        rows.filter_map(Result::ok).collect()
    }

    pub fn count_messages(&self, chat_jid: &str) -> i64 {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE chat_jid = ?1",
                params![chat_jid],
                |row| row.get(0),
            )
            .unwrap_or(0)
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
        limit: i64,
    ) -> Vec<MessageItem> {
        let mut items = self.query_messages_desc(chat_jid, Some(before_ts), limit);
        items.reverse();
        items
    }

    fn query_messages_desc(
        &self,
        chat_jid: &str,
        before_ts: Option<i64>,
        limit: i64,
    ) -> Vec<MessageItem> {
        let sql = if before_ts.is_some() {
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
                    NULLIF(m.push_name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ) AS sender_name,
                COALESCE(ct.saved, 0) AS sender_saved
            FROM messages m
            LEFT JOIN contacts ct ON ct.jid = m.sender_jid
            WHERE m.chat_jid = ?1 AND m.timestamp < ?2
            ORDER BY m.timestamp DESC, m.id DESC
            LIMIT ?3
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
                    NULLIF(m.push_name, ''),
                    NULLIF(ct.push_name, ''),
                    ''
                ) AS sender_name,
                COALESCE(ct.saved, 0) AS sender_saved
            FROM messages m
            LEFT JOIN contacts ct ON ct.jid = m.sender_jid
            WHERE m.chat_jid = ?1
            ORDER BY m.timestamp DESC, m.id DESC
            LIMIT ?2
            "
        };

        let Ok(mut stmt) = self.conn.prepare(sql) else {
            return Vec::new();
        };
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<MessageItem> {
            let push_name: String = row.get(7)?;
            let sender_name: String = row.get(9)?;
            Ok(MessageItem {
                id: row.get(0)?,
                is_from_me: row.get::<_, i64>(1)? != 0,
                is_delivered: row.get::<_, i64>(2)? != 0,
                is_read: row.get::<_, i64>(3)? != 0,
                sender_jid: row.get(4)?,
                text_content: row.get(5)?,
                timestamp: row.get(6)?,
                push_name: sanitize_display_name(&push_name),
                media_type: row.get(8)?,
                sender_name: sanitize_display_name(&sender_name),
                sender_saved: row.get::<_, i64>(10)? != 0,
            })
        };

        let mapped = match before_ts {
            Some(ts) => stmt.query_map(params![chat_jid, ts, limit], map_row),
            None => stmt.query_map(params![chat_jid, limit], map_row),
        };
        let Ok(rows) = mapped else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    #[allow(dead_code)]
    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn get_meta(&self, key: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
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
}
