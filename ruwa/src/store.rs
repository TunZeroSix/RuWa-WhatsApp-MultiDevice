//! Chats, messages, accounts, schedules and settings. WhatsApp's own session keys live in the
//! library's separate database (`storages/whatsapp.db`).

use crate::error::{ApiError, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, ToSql, params, params_from_iter};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::{Mutex, MutexGuard}};

const SCHEMA: &str = "
PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS devices(
  device_id TEXT PRIMARY KEY, store_id INTEGER NOT NULL UNIQUE, display_name TEXT NOT NULL DEFAULT '',
  jid TEXT NOT NULL DEFAULT '', lid TEXT NOT NULL DEFAULT '', last_jid TEXT NOT NULL DEFAULT '',
  proxy_url TEXT NOT NULL DEFAULT '', webhook TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS chats(
  device_id TEXT NOT NULL REFERENCES devices ON DELETE CASCADE, jid TEXT NOT NULL, name TEXT NOT NULL DEFAULT '',
  last_message_time INTEGER NOT NULL DEFAULT 0, ephemeral INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0,
  pinned INTEGER NOT NULL DEFAULT 0, muted_until INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(device_id, jid));
CREATE TABLE IF NOT EXISTS messages(
  device_id TEXT NOT NULL REFERENCES devices ON DELETE CASCADE, chat_jid TEXT NOT NULL, id TEXT NOT NULL,
  sender TEXT NOT NULL, sender_name TEXT NOT NULL DEFAULT '', content TEXT NOT NULL DEFAULT '', timestamp INTEGER NOT NULL,
  from_me INTEGER NOT NULL, media_type TEXT NOT NULL DEFAULT '', filename TEXT NOT NULL DEFAULT '', url TEXT NOT NULL DEFAULT '',
  file_length INTEGER NOT NULL DEFAULT 0, context TEXT NOT NULL DEFAULT '', call_metadata TEXT NOT NULL DEFAULT '',
  raw BLOB, status TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL, PRIMARY KEY(device_id, chat_jid, id));
CREATE INDEX IF NOT EXISTS messages_by_time ON messages(device_id, chat_jid, timestamp DESC);
CREATE INDEX IF NOT EXISTS messages_by_id ON messages(device_id, id);
CREATE TABLE IF NOT EXISTS reactions(
  device_id TEXT NOT NULL REFERENCES devices ON DELETE CASCADE, chat_jid TEXT NOT NULL, message_id TEXT NOT NULL,
  sender TEXT NOT NULL, emoji TEXT NOT NULL, from_me INTEGER NOT NULL, timestamp INTEGER NOT NULL,
  PRIMARY KEY(device_id, chat_jid, message_id, sender));
CREATE TABLE IF NOT EXISTS contacts(
  device_id TEXT NOT NULL REFERENCES devices ON DELETE CASCADE, jid TEXT NOT NULL, lid TEXT NOT NULL DEFAULT '',
  full_name TEXT NOT NULL DEFAULT '', first_name TEXT NOT NULL DEFAULT '', push_name TEXT NOT NULL DEFAULT '',
  business_name TEXT NOT NULL DEFAULT '', PRIMARY KEY(device_id, jid));
CREATE TABLE IF NOT EXISTS schedules(
  id TEXT PRIMARY KEY, device_id TEXT NOT NULL REFERENCES devices ON DELETE CASCADE, op TEXT NOT NULL,
  phone TEXT NOT NULL, summary TEXT NOT NULL DEFAULT '', payload TEXT NOT NULL, spec TEXT NOT NULL,
  status TEXT NOT NULL, next_run_at INTEGER, occurrence_count INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0,
  message_id TEXT NOT NULL DEFAULT '', last_run_at INTEGER, last_message_id TEXT NOT NULL DEFAULT '',
  last_error TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS schedules_due ON schedules(status, next_run_at);
CREATE TABLE IF NOT EXISTS live_updates(
  device_id TEXT NOT NULL REFERENCES devices ON DELETE CASCADE, newsletter_id TEXT NOT NULL, duration INTEGER NOT NULL,
  renewed_at INTEGER NOT NULL, last_error TEXT NOT NULL DEFAULT '', PRIMARY KEY(device_id, newsletter_id));
CREATE TABLE IF NOT EXISTS idempotency(
  device_id TEXT NOT NULL REFERENCES devices ON DELETE CASCADE, key TEXT NOT NULL, fingerprint TEXT NOT NULL,
  message TEXT NOT NULL, results TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(device_id, key));
CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

pub struct Store(Mutex<Connection>);

#[derive(Clone, Debug, Default, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DeviceWebhook {
    pub webhook_url: String,
    pub webhook_secret: String,
    pub webhook_events: String,
    pub webhook_insecure_skip_verify: bool,
    pub webhook_headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct DeviceRow {
    pub device_id: String,
    pub store_id: i32,
    pub display_name: String,
    pub jid: String,
    pub lid: String,
    pub proxy_url: String,
    pub webhook: DeviceWebhook,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub chat_jid: String,
    pub id: String,
    pub sender: String,
    pub sender_name: String,
    pub content: String,
    pub timestamp: i64,
    pub from_me: bool,
    pub media_type: String,
    pub filename: String,
    pub url: String,
    pub file_length: u64,
    pub context: String,
    pub call_metadata: String,
    pub raw: Vec<u8>,
    pub status: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Chat {
    pub jid: String,
    pub name: String,
    pub last_message_time: i64,
    pub ephemeral: u32,
    pub archived: bool,
    pub pinned: bool,
    pub muted_until: i64,
    pub unread: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Contact {
    pub jid: String,
    pub lid: String,
    pub full_name: String,
    pub first_name: String,
    pub push_name: String,
    pub business_name: String,
}

impl Contact {
    /// Saved name first, then the name the person chose, then a business name.
    pub fn best_name(&self) -> Option<&str> {
        [&self.full_name, &self.push_name, &self.business_name].into_iter().find(|n| !n.is_empty()).map(String::as_str)
    }
}

#[derive(Default)]
pub struct ChatFilter {
    pub search: String,
    pub has_media: bool,
    pub archived: Option<bool>,
    /// Restricts to these chats (used for label filters).
    pub only: Option<Vec<String>>,
}

#[derive(Default)]
pub struct MessageFilter {
    pub search: String,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub media_only: bool,
    pub from_me: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Schedule {
    pub id: String,
    pub device_id: String,
    pub op: String,
    pub phone: String,
    pub summary: String,
    pub payload: String,
    pub spec: String,
    pub status: String,
    pub next_run_at: Option<i64>,
    pub occurrence_count: u32,
    pub attempts: u32,
    pub message_id: String,
    pub last_run_at: Option<i64>,
    pub last_message_id: String,
    pub last_error: String,
    pub created_at: i64,
    pub updated_at: i64,
}

pub fn now() -> i64 {
    Utc::now().timestamp()
}

pub fn rfc3339(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0).unwrap_or_default().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Escapes LIKE wildcards so a search for "50%" means just that.
fn like(term: &str) -> String {
    format!("%{}%", term.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

fn device_row(r: &Row) -> rusqlite::Result<DeviceRow> {
    Ok(DeviceRow {
        device_id: r.get(0)?,
        store_id: r.get(1)?,
        display_name: r.get(2)?,
        jid: r.get(3)?,
        lid: r.get(4)?,
        proxy_url: r.get(5)?,
        webhook: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        created_at: r.get(7)?,
    })
}
const DEVICE_COLS: &str = "device_id, store_id, display_name, jid, lid, proxy_url, webhook, created_at";

fn chat_row(r: &Row) -> rusqlite::Result<Chat> {
    Ok(Chat {
        jid: r.get(0)?,
        name: r.get(1)?,
        last_message_time: r.get(2)?,
        ephemeral: r.get(3)?,
        archived: r.get(4)?,
        pinned: r.get(5)?,
        muted_until: r.get(6)?,
        unread: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}
const CHAT_COLS: &str = "jid, name, last_message_time, ephemeral, archived, pinned, muted_until, unread, created_at, updated_at";

fn message_row(r: &Row) -> rusqlite::Result<Message> {
    Ok(Message {
        chat_jid: r.get(0)?,
        id: r.get(1)?,
        sender: r.get(2)?,
        sender_name: r.get(3)?,
        content: r.get(4)?,
        timestamp: r.get(5)?,
        from_me: r.get(6)?,
        media_type: r.get(7)?,
        filename: r.get(8)?,
        url: r.get(9)?,
        file_length: r.get::<_, i64>(10)? as u64,
        context: r.get(11)?,
        call_metadata: r.get(12)?,
        raw: r.get::<_, Option<Vec<u8>>>(13)?.unwrap_or_default(),
        status: r.get(14)?,
        updated_at: r.get(15)?,
    })
}
const MESSAGE_COLS: &str = "chat_jid, id, sender, sender_name, content, timestamp, from_me, media_type, filename, url, file_length, context, call_metadata, raw, status, updated_at";

fn schedule_row(r: &Row) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: r.get(0)?,
        device_id: r.get(1)?,
        op: r.get(2)?,
        phone: r.get(3)?,
        summary: r.get(4)?,
        payload: r.get(5)?,
        spec: r.get(6)?,
        status: r.get(7)?,
        next_run_at: r.get(8)?,
        occurrence_count: r.get(9)?,
        attempts: r.get(10)?,
        message_id: r.get(11)?,
        last_run_at: r.get(12)?,
        last_message_id: r.get(13)?,
        last_error: r.get(14)?,
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
    })
}
const SCHEDULE_COLS: &str = "id, device_id, op, phone, summary, payload, spec, status, next_run_at, occurrence_count, attempts, message_id, last_run_at, last_message_id, last_error, created_at, updated_at";

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(SCHEMA)?;
        Ok(Self(Mutex::new(db)))
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        Self(Mutex::new(db))
    }

    // shortcut: one shared connection serialises queries; use a pool if many accounts sync at once.
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- accounts ----

    pub fn devices(&self) -> Result<Vec<DeviceRow>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!("SELECT {DEVICE_COLS} FROM devices ORDER BY created_at, rowid"))?;
        Ok(stmt.query_map([], device_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn device(&self, id: &str) -> Result<Option<DeviceRow>> {
        Ok(self.db().query_row(&format!("SELECT {DEVICE_COLS} FROM devices WHERE device_id=?"), [id], device_row).optional()?)
    }

    pub fn add_device(&self, id: &str, store_id: i32, display_name: &str, proxy: &str, webhook: &DeviceWebhook) -> Result<()> {
        self.db().execute(
            "INSERT INTO devices(device_id, store_id, display_name, proxy_url, webhook, created_at) VALUES(?,?,?,?,?,?)",
            params![id, store_id, display_name, proxy, json!(webhook).to_string(), now()],
        )?;
        Ok(())
    }

    /// Removes the account and, through the foreign keys, everything stored for it.
    pub fn remove_device(&self, id: &str) -> Result<()> {
        self.db().execute("DELETE FROM devices WHERE device_id=?", [id])?;
        Ok(())
    }

    pub fn set_device_field(&self, id: &str, field: DeviceField, value: &str) -> Result<()> {
        let column = match field {
            DeviceField::DisplayName => "display_name",
            DeviceField::Proxy => "proxy_url",
            DeviceField::Webhook => "webhook",
        };
        self.db().execute(&format!("UPDATE devices SET {column}=? WHERE device_id=?"), [value, id])?;
        Ok(())
    }

    /// Records the paired number. A different number starts with an empty history, so one
    /// person's chats never show up under another account.
    pub fn set_identity(&self, id: &str, jid: &str, lid: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let last: String = tx.query_row("SELECT last_jid FROM devices WHERE device_id=?", [id], |r| r.get(0))?;
        if !jid.is_empty() && !last.is_empty() && last != jid {
            for table in ["chats", "messages", "reactions", "contacts", "live_updates", "idempotency"] {
                tx.execute(&format!("DELETE FROM {table} WHERE device_id=?"), [id])?;
            }
            // Jobs queued by the previous number must not go out from the new one.
            tx.execute(
                "UPDATE schedules SET status='cancelled', next_run_at=NULL, last_error='a different number was linked' WHERE device_id=? AND status IN ('active','paused','running')",
                [id],
            )?;
        }
        tx.execute(
            "UPDATE devices SET jid=?1, lid=?2, last_jid=CASE WHEN ?1='' THEN last_jid ELSE ?1 END WHERE device_id=?3",
            [jid, lid, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- chats and messages ----

    /// Adds a chat or updates its name and latest activity. Older messages never move it back.
    pub fn touch_chat(&self, device: &str, jid: &str, name: &str, ts: i64, unread: bool) -> Result<()> {
        let t = now();
        self.db().execute(
            "INSERT INTO chats(device_id, jid, name, last_message_time, unread, created_at, updated_at) VALUES(?1,?2,?3,?4,?5,?6,?6)
             ON CONFLICT(device_id, jid) DO UPDATE SET name=CASE WHEN ?3='' THEN name ELSE ?3 END,
               last_message_time=MAX(last_message_time, ?4), unread=unread+?5, updated_at=?6",
            params![device, jid, name, ts, unread, t],
        )?;
        Ok(())
    }

    pub fn update_chat(&self, device: &str, jid: &str, field: ChatField, value: i64) -> Result<()> {
        let column = match field {
            ChatField::Archived => "archived",
            ChatField::Pinned => "pinned",
            ChatField::MutedUntil => "muted_until",
            ChatField::Unread => "unread",
            ChatField::Ephemeral => "ephemeral",
        };
        let t = now();
        self.db().execute(
            &format!(
                "INSERT INTO chats(device_id, jid, {column}, created_at, updated_at) VALUES(?1,?2,?3,?4,?4)
                 ON CONFLICT(device_id, jid) DO UPDATE SET {column}=?3, updated_at=?4"
            ),
            params![device, jid, value, t],
        )?;
        Ok(())
    }

    pub fn chat(&self, device: &str, jid: &str) -> Result<Option<Chat>> {
        Ok(self
            .db()
            .query_row(&format!("SELECT {CHAT_COLS} FROM chats WHERE device_id=? AND jid=?"), [device, jid], chat_row)
            .optional()?)
    }

    pub fn delete_chat(&self, device: &str, jid: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM reactions WHERE device_id=? AND chat_jid=?", [device, jid])?;
        tx.execute("DELETE FROM messages WHERE device_id=? AND chat_jid=?", [device, jid])?;
        tx.execute("DELETE FROM chats WHERE device_id=? AND jid=?", [device, jid])?;
        tx.commit()?;
        Ok(())
    }

    pub fn chats(&self, device: &str, f: &ChatFilter, limit: i64, offset: i64) -> Result<(Vec<Chat>, i64)> {
        let mut clause = String::from("c.device_id=?");
        let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(device.to_owned())];
        if !f.search.is_empty() {
            clause += " AND (c.name LIKE ? ESCAPE '\\' OR c.jid LIKE ? ESCAPE '\\' OR EXISTS(SELECT 1 FROM contacts k WHERE k.device_id=c.device_id AND k.jid=c.jid AND (k.full_name LIKE ? ESCAPE '\\' OR k.push_name LIKE ? ESCAPE '\\')))";
            for _ in 0..4 {
                args.push(Box::new(like(&f.search)));
            }
        }
        if f.has_media {
            clause += " AND EXISTS(SELECT 1 FROM messages m WHERE m.device_id=c.device_id AND m.chat_jid=c.jid AND m.media_type<>'')";
        }
        if let Some(archived) = f.archived {
            clause += " AND c.archived=?";
            args.push(Box::new(archived));
        }
        if let Some(only) = &f.only {
            clause += " AND c.jid IN (SELECT value FROM json_each(?))";
            args.push(Box::new(json!(only).to_string()));
        }
        let db = self.db();
        let total = db.query_row(&format!("SELECT COUNT(*) FROM chats c WHERE {clause}"), params_from_iter(args.iter()), |r| r.get(0))?;
        args.push(Box::new(limit));
        args.push(Box::new(offset));
        let mut stmt = db.prepare(&format!(
            "SELECT {CHAT_COLS} FROM chats c WHERE {clause} ORDER BY pinned DESC, last_message_time DESC, jid LIMIT ? OFFSET ?"
        ))?;
        let rows = stmt.query_map(params_from_iter(args.iter()), chat_row)?.collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    /// Returns true when the message was not stored before.
    pub fn save_message(&self, device: &str, m: &Message) -> Result<bool> {
        let added = self.db().execute(
            &format!("INSERT OR IGNORE INTO messages(device_id, {MESSAGE_COLS}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"),
            params![
                device, m.chat_jid, m.id, m.sender, m.sender_name, m.content, m.timestamp, m.from_me, m.media_type, m.filename,
                m.url, m.file_length as i64, m.context, m.call_metadata, m.raw, m.status, now()
            ],
        )?;
        Ok(added > 0)
    }

    pub fn messages(&self, device: &str, chat: &str, f: &MessageFilter, limit: i64, offset: i64) -> Result<(Vec<Message>, i64)> {
        let mut clause = String::from("device_id=? AND chat_jid=?");
        let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(device.to_owned()), Box::new(chat.to_owned())];
        if !f.search.is_empty() {
            clause += " AND content LIKE ? ESCAPE '\\'";
            args.push(Box::new(like(&f.search)));
        }
        if let Some(start) = f.start {
            clause += " AND timestamp>=?";
            args.push(Box::new(start));
        }
        if let Some(end) = f.end {
            clause += " AND timestamp<=?";
            args.push(Box::new(end));
        }
        if f.media_only {
            clause += " AND media_type<>''";
        }
        if let Some(from_me) = f.from_me {
            clause += " AND from_me=?";
            args.push(Box::new(from_me));
        }
        let db = self.db();
        let total = db.query_row(&format!("SELECT COUNT(*) FROM messages WHERE {clause}"), params_from_iter(args.iter()), |r| r.get(0))?;
        args.push(Box::new(limit));
        args.push(Box::new(offset));
        let mut stmt = db.prepare(&format!(
            "SELECT {MESSAGE_COLS} FROM messages WHERE {clause} ORDER BY timestamp DESC, rowid DESC LIMIT ? OFFSET ?"
        ))?;
        let rows = stmt.query_map(params_from_iter(args.iter()), message_row)?.collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    /// Finds a message in one chat, or anywhere in the account when `chat` is None.
    pub fn message(&self, device: &str, chat: Option<&str>, id: &str) -> Result<Option<Message>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {MESSAGE_COLS} FROM messages WHERE device_id=?1 AND id=?2 AND (?3 IS NULL OR chat_jid=?3) LIMIT 1"),
                params![device, id, chat],
                message_row,
            )
            .optional()?)
    }

    pub fn oldest_message(&self, device: &str, chat: &str) -> Result<Option<Message>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {MESSAGE_COLS} FROM messages WHERE device_id=? AND chat_jid=? ORDER BY timestamp, rowid LIMIT 1"),
                [device, chat],
                message_row,
            )
            .optional()?)
    }

    pub fn edit_message(&self, device: &str, chat: &str, id: &str, content: &str) -> Result<()> {
        self.db().execute(
            "UPDATE messages SET content=?, updated_at=? WHERE device_id=? AND chat_jid=? AND id=?",
            params![content, now(), device, chat, id],
        )?;
        Ok(())
    }

    pub fn delete_message(&self, device: &str, chat: &str, id: &str) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM reactions WHERE device_id=? AND chat_jid=? AND message_id=?", [device, chat, id])?;
        db.execute("DELETE FROM messages WHERE device_id=? AND chat_jid=? AND id=?", [device, chat, id])?;
        Ok(())
    }

    /// Delivery ticks only move forward: a late "delivered" never replaces "read".
    pub fn set_status(&self, device: &str, id: &str, status: &str) -> Result<()> {
        const RANK: &str = "CASE {} WHEN 'played' THEN 4 WHEN 'read' THEN 3 WHEN 'delivered' THEN 2 WHEN 'sent' THEN 1 ELSE 0 END";
        self.db().execute(
            &format!(
                "UPDATE messages SET status=?1 WHERE device_id=?2 AND id=?3 AND from_me=1 AND {} < {}",
                RANK.replace("{}", "status"),
                RANK.replace("{}", "?1")
            ),
            [status, device, id],
        )?;
        Ok(())
    }

    /// Stores a reaction, or removes it when `emoji` is empty. Returns the one it replaced.
    pub fn react(&self, device: &str, chat: &str, id: &str, sender: &str, emoji: &str, from_me: bool, ts: i64) -> Result<Option<String>> {
        let db = self.db();
        let old = db
            .query_row(
                "SELECT emoji FROM reactions WHERE device_id=? AND chat_jid=? AND message_id=? AND sender=?",
                [device, chat, id, sender],
                |r| r.get(0),
            )
            .optional()?;
        if emoji.is_empty() {
            db.execute("DELETE FROM reactions WHERE device_id=? AND chat_jid=? AND message_id=? AND sender=?", [device, chat, id, sender])?;
        } else {
            db.execute(
                "INSERT OR REPLACE INTO reactions(device_id, chat_jid, message_id, sender, emoji, from_me, timestamp) VALUES(?,?,?,?,?,?,?)",
                params![device, chat, id, sender, emoji, from_me, ts],
            )?;
        }
        Ok(old)
    }

    /// Reactions of a page of messages, as (message id, sender, emoji, from_me, time).
    pub fn reactions(&self, device: &str, chat: &str, ids: &[&str]) -> Result<Vec<(String, String, String, bool, i64)>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT message_id, sender, emoji, from_me, timestamp FROM reactions WHERE device_id=? AND chat_jid=? AND message_id IN (SELECT value FROM json_each(?)) ORDER BY timestamp",
        )?;
        Ok(stmt
            .query_map(params![device, chat, json!(ids).to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    // ---- contacts ----

    /// Empty fields leave what is already known.
    pub fn save_contact(&self, device: &str, c: &Contact) -> Result<()> {
        self.db().execute(
            "INSERT INTO contacts(device_id, jid, lid, full_name, first_name, push_name, business_name) VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(device_id, jid) DO UPDATE SET lid=CASE WHEN ?3='' THEN lid ELSE ?3 END,
               full_name=CASE WHEN ?4='' THEN full_name ELSE ?4 END, first_name=CASE WHEN ?5='' THEN first_name ELSE ?5 END,
               push_name=CASE WHEN ?6='' THEN push_name ELSE ?6 END, business_name=CASE WHEN ?7='' THEN business_name ELSE ?7 END",
            params![device, c.jid, c.lid, c.full_name, c.first_name, c.push_name, c.business_name],
        )?;
        Ok(())
    }

    pub fn contact(&self, device: &str, jid: &str) -> Result<Option<Contact>> {
        Ok(self
            .db()
            .query_row(
                "SELECT jid, lid, full_name, first_name, push_name, business_name FROM contacts WHERE device_id=?1 AND (jid=?2 OR lid=?2) LIMIT 1",
                [device, jid],
                contact_row,
            )
            .optional()?)
    }

    pub fn contacts(&self, device: &str, limit: i64, offset: i64) -> Result<(Vec<Contact>, i64)> {
        let db = self.db();
        let total = db.query_row("SELECT COUNT(*) FROM contacts WHERE device_id=?", [device], |r| r.get(0))?;
        let mut stmt = db.prepare(
            "SELECT jid, lid, full_name, first_name, push_name, business_name FROM contacts WHERE device_id=?
             ORDER BY COALESCE(NULLIF(full_name,''), NULLIF(push_name,''), jid) COLLATE NOCASE LIMIT ? OFFSET ?",
        )?;
        let rows = stmt.query_map(params![device, limit, offset], contact_row)?.collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    // ---- schedules ----

    pub fn add_schedule(&self, s: &Schedule) -> Result<()> {
        self.db().execute(
            &format!("INSERT INTO schedules({SCHEDULE_COLS}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"),
            params![
                s.id, s.device_id, s.op, s.phone, s.summary, s.payload, s.spec, s.status, s.next_run_at, s.occurrence_count, s.attempts,
                s.message_id, s.last_run_at, s.last_message_id, s.last_error, s.created_at, s.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn schedule(&self, device: &str, id: &str) -> Result<Option<Schedule>> {
        Ok(self
            .db()
            .query_row(&format!("SELECT {SCHEDULE_COLS} FROM schedules WHERE device_id=? AND id=?"), [device, id], schedule_row)
            .optional()?)
    }

    pub fn schedules(&self, device: &str, status: &str, search: &str, op: &str, limit: i64, offset: i64) -> Result<(Vec<Schedule>, i64)> {
        const WHERE: &str = "device_id=?1 AND (?2='' OR status=?2) AND (?3='%%' OR phone LIKE ?3 ESCAPE '\\' OR summary LIKE ?3 ESCAPE '\\') AND (?4='' OR op=?4)";
        let term = like(search);
        let db = self.db();
        let total = db.query_row(&format!("SELECT COUNT(*) FROM schedules WHERE {WHERE}"), params![device, status, term, op], |r| r.get(0))?;
        let mut stmt = db.prepare(&format!(
            "SELECT {SCHEDULE_COLS} FROM schedules WHERE {WHERE} ORDER BY next_run_at IS NULL, next_run_at, created_at DESC LIMIT ?5 OFFSET ?6"
        ))?;
        let rows = stmt.query_map(params![device, status, term, op, limit, offset], schedule_row)?.collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    pub fn due_schedules(&self, at: i64) -> Result<Vec<Schedule>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT {SCHEDULE_COLS} FROM schedules WHERE status='active' AND next_run_at<=? ORDER BY next_run_at LIMIT 50"
        ))?;
        Ok(stmt.query_map([at], schedule_row)?.collect::<rusqlite::Result<_>>()?)
    }

    /// Saves a job's progress only while it still has the status the caller saw. False means
    /// someone paused, cancelled or claimed it in the meantime.
    pub fn move_schedule(&self, from: &str, s: &Schedule) -> Result<bool> {
        let changed = self.db().execute(
            "UPDATE schedules SET status=?, next_run_at=?, occurrence_count=?, attempts=?, message_id=?, last_run_at=?, last_message_id=?, last_error=?, updated_at=?
             WHERE id=? AND status=?",
            params![
                s.status, s.next_run_at, s.occurrence_count, s.attempts, s.message_id, s.last_run_at, s.last_message_id, s.last_error,
                now(), s.id, from
            ],
        )?;
        Ok(changed > 0)
    }

    /// Jobs cut off by a restart go again; they keep their message id, so WhatsApp drops a repeat.
    pub fn recover_schedules(&self) -> Result<usize> {
        Ok(self.db().execute("UPDATE schedules SET status='active' WHERE status='running'", [])?)
    }

    // ---- channel live updates, idempotency, settings ----

    pub fn save_live_update(&self, device: &str, newsletter: &str, duration: i64, error: &str) -> Result<()> {
        self.db().execute(
            "INSERT OR REPLACE INTO live_updates(device_id, newsletter_id, duration, renewed_at, last_error) VALUES(?,?,?,?,?)",
            params![device, newsletter, duration, now(), error],
        )?;
        Ok(())
    }

    pub fn remove_live_update(&self, device: &str, newsletter: &str) -> Result<()> {
        self.db().execute("DELETE FROM live_updates WHERE device_id=? AND newsletter_id=?", [device, newsletter])?;
        Ok(())
    }

    /// (newsletter, seconds granted, renewed at, last error)
    pub fn live_updates(&self, device: &str) -> Result<Vec<(String, i64, i64, String)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT newsletter_id, duration, renewed_at, last_error FROM live_updates WHERE device_id=? ORDER BY newsletter_id")?;
        Ok(stmt.query_map([device], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn idempotent(&self, device: &str, key: &str, fingerprint: &str) -> Result<Option<(String, Value)>> {
        let db = self.db();
        db.execute("DELETE FROM idempotency WHERE created_at<?", [now() - 86_400])?;
        let row: Option<(String, String, String)> = db
            .query_row("SELECT fingerprint, message, results FROM idempotency WHERE device_id=? AND key=?", [device, key], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        match row {
            Some((seen, ..)) if seen != fingerprint => {
                Err(ApiError::new(409, "IDEMPOTENCY_KEY_REUSED", "Idempotency-Key was already used for a different request"))
            }
            Some((_, message, results)) => Ok(Some((message, serde_json::from_str(&results)?))),
            None => Ok(None),
        }
    }

    pub fn remember(&self, device: &str, key: &str, fingerprint: &str, message: &str, results: &Value) -> Result<()> {
        self.db().execute(
            "INSERT OR REPLACE INTO idempotency(device_id, key, fingerprint, message, results, created_at) VALUES(?,?,?,?,?,?)",
            params![device, key, fingerprint, message, results.to_string(), now()],
        )?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> Result<Option<Value>> {
        let raw: Option<String> = self.db().query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get(0)).optional()?;
        Ok(raw.map(|v| serde_json::from_str(&v)).transpose()?)
    }

    pub fn save_setting(&self, key: &str, value: &Value) -> Result<()> {
        self.db().execute("INSERT OR REPLACE INTO settings(key, value) VALUES(?,?)", params![key, value.to_string()])?;
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.db().execute("DELETE FROM settings WHERE key=?", [key])?;
        Ok(())
    }
}

fn contact_row(r: &Row) -> rusqlite::Result<Contact> {
    Ok(Contact {
        jid: r.get(0)?,
        lid: r.get(1)?,
        full_name: r.get(2)?,
        first_name: r.get(3)?,
        push_name: r.get(4)?,
        business_name: r.get(5)?,
    })
}

pub enum DeviceField {
    DisplayName,
    Proxy,
    Webhook,
}

pub enum ChatField {
    Archived,
    Pinned,
    MutedUntil,
    Unread,
    Ephemeral,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(chat: &str, id: &str, ts: i64) -> Message {
        Message { chat_jid: chat.into(), id: id.into(), sender: chat.into(), content: format!("text {id}"), timestamp: ts, from_me: true, ..Default::default() }
    }

    fn store() -> Store {
        let s = Store::memory();
        s.add_device("a", 1, "", "", &DeviceWebhook::default()).unwrap();
        s.add_device("b", 2, "", "", &DeviceWebhook::default()).unwrap();
        s
    }

    #[test]
    fn accounts_never_see_each_others_messages() {
        let s = store();
        s.touch_chat("a", "1@s.whatsapp.net", "Ann", 10, true).unwrap();
        assert!(s.save_message("a", &message("1@s.whatsapp.net", "M1", 10)).unwrap());
        assert!(!s.save_message("a", &message("1@s.whatsapp.net", "M1", 10)).unwrap());
        assert_eq!(s.chats("b", &ChatFilter::default(), 10, 0).unwrap().1, 0);
        assert!(s.message("b", None, "M1").unwrap().is_none());
        s.remove_device("a").unwrap();
        assert!(s.message("a", None, "M1").unwrap().is_none());
    }

    #[test]
    fn linking_another_number_clears_history_and_queued_sends() {
        let s = store();
        s.set_identity("a", "1@s.whatsapp.net", "").unwrap();
        s.save_message("a", &message("9@s.whatsapp.net", "M1", 10)).unwrap();
        s.set_identity("a", "", "").unwrap();
        s.set_identity("a", "1@s.whatsapp.net", "").unwrap();
        assert!(s.message("a", None, "M1").unwrap().is_some());
        s.set_identity("a", "2@s.whatsapp.net", "").unwrap();
        assert!(s.message("a", None, "M1").unwrap().is_none());
    }

    #[test]
    fn status_only_moves_forward() {
        let s = store();
        s.save_message("a", &message("1@s.whatsapp.net", "M1", 10)).unwrap();
        for (next, want) in [("delivered", "delivered"), ("read", "read"), ("delivered", "read"), ("played", "played")] {
            s.set_status("a", "M1", next).unwrap();
            assert_eq!(s.message("a", None, "M1").unwrap().unwrap().status, want);
        }
    }

    #[test]
    fn search_treats_wildcards_literally() {
        let s = store();
        s.touch_chat("a", "1@s.whatsapp.net", "50% off", 1, false).unwrap();
        s.touch_chat("a", "2@s.whatsapp.net", "500 off", 1, false).unwrap();
        let f = ChatFilter { search: "50%".into(), ..Default::default() };
        assert_eq!(s.chats("a", &f, 10, 0).unwrap().1, 1);
    }

    #[test]
    fn idempotency_key_replays_and_rejects_reuse() {
        let s = store();
        s.remember("a", "k", "f1", "sent", &json!({"message_id": "M"})).unwrap();
        assert_eq!(s.idempotent("a", "k", "f1").unwrap().unwrap().1["message_id"], "M");
        assert_eq!(s.idempotent("a", "k", "f2").unwrap_err().code, "IDEMPOTENCY_KEY_REUSED");
        assert!(s.idempotent("b", "k", "f2").unwrap().is_none());
    }
}
