use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::i18n::Lang;

const PRUNE_EVERY_N_CLAIMS: u64 = 64;
const DEFAULT_MAX_PENDING_INBOX: usize = 1_000;
const DEFAULT_MAX_PENDING_PER_SENDER: usize = 32;
pub const MAX_STORED_MESSAGE_CHARS: usize = 256;

/// Canonicalize and bound an incoming message body once so live dispatch and durable SQLite
/// recovery always observe the exact same command (preventing leading-whitespace truncation drift).
pub fn normalize_stored_message_body(body: &str) -> String {
    body.trim().chars().take(MAX_STORED_MESSAGE_CHARS).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWebhookMessage {
    pub message_id: String,
    pub sender: String,
    pub text: String,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("storage worker failed: {0}")]
    Worker(String),
    #[error("failed to create database directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("durable webhook inbox reached configured capacity ({0} pending rows)")]
    InboxFull(usize),
    #[error("sender reached configured pending inbox limit ({0} pending rows)")]
    SenderInboxFull(usize),
    #[error(
        "found {0} legacy pending webhook message(s) without an owning phone_id; either assign their verified owner (`UPDATE processed_messages SET phone_id = '<PHONE_ID>' WHERE status = 'pending' AND phone_id = ''`) or clear abandoned test rows (`DELETE FROM processed_messages WHERE status = 'pending' AND phone_id = ''`) before starting live recovery"
    )]
    UnownedPendingMigration(usize),
}

/// Persistent SQLite store for hashed per-user language preferences and
/// bounded durable webhook `message.id` inbox/idempotency tracking (`pending` -> `completed|failed`).
#[derive(Clone)]
pub struct StateStore {
    conn: Arc<Mutex<Connection>>,
    claim_counter: Arc<AtomicU64>,
    max_language_rows: Option<usize>,
    max_pending_messages: usize,
    max_pending_per_sender: usize,
}

impl StateStore {
    pub fn open(path: &str) -> Result<Self, StorageError> {
        Self::open_with_language_cap(path, None)
    }

    /// Configure global and per-sender pending inbox backpressure caps.
    pub fn with_inbox_limits(
        mut self,
        max_pending_messages: usize,
        max_pending_per_sender: usize,
    ) -> Self {
        self.max_pending_messages = max_pending_messages.max(1);
        self.max_pending_per_sender = max_pending_per_sender.max(1).min(self.max_pending_messages);
        self
    }

    pub const fn max_pending_per_sender(&self) -> usize {
        self.max_pending_per_sender
    }

    /// Open a bounded in-memory SQLite store (used to isolate unauthenticated simulator
    /// sessions from the live production database while capping total retained rows).
    pub fn open_ephemeral_bounded(max_language_rows: usize) -> Result<Self, StorageError> {
        Self::open_with_language_cap(":memory:", Some(max_language_rows.max(1)))
    }

    fn open_with_language_cap(
        path: &str,
        max_language_rows: Option<usize>,
    ) -> Result<Self, StorageError> {
        let conn = if path == ":memory:" {
            Connection::open_in_memory()?
        } else {
            let db_path = Path::new(path);
            if let Some(parent) = db_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            Connection::open(db_path)?
        };

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA secure_delete = ON;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS user_languages (
                 sender_hash TEXT PRIMARY KEY,
                 lang TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS processed_messages (
                 message_id TEXT PRIMARY KEY,
                 phone_id TEXT NOT NULL DEFAULT '',
                 sender TEXT NOT NULL DEFAULT '',
                 body TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL DEFAULT 'completed',
                 attempts INTEGER NOT NULL DEFAULT 0,
                 received_at INTEGER NOT NULL,
                 completed_at INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_processed_messages_received_at
                 ON processed_messages(received_at);",
        )?;

        // Migrate legacy schemas BEFORE creating indexes that reference newly added columns.
        migrate_legacy_processed_messages(&conn)?;

        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_processed_messages_status
                 ON processed_messages(status, phone_id);
             CREATE INDEX IF NOT EXISTS idx_processed_messages_pending_sender
                 ON processed_messages(status, sender);",
        )?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            claim_counter: Arc::new(AtomicU64::new(0)),
            max_language_rows,
            max_pending_messages: DEFAULT_MAX_PENDING_INBOX,
            max_pending_per_sender: DEFAULT_MAX_PENDING_PER_SENDER,
        })
    }

    pub async fn get_user_language(&self, sender: &str) -> Result<Lang, StorageError> {
        let conn = Arc::clone(&self.conn);
        let key = hash_sender(sender);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let code: Option<String> = guard
                .query_row(
                    "SELECT lang FROM user_languages WHERE sender_hash = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(code
                .as_deref()
                .and_then(Lang::from_code)
                .unwrap_or_default())
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    pub async fn set_user_language(&self, sender: &str, lang: Lang) -> Result<(), StorageError> {
        let conn = Arc::clone(&self.conn);
        let key = hash_sender(sender);
        let now = unix_now_secs();
        let max_rows = self.max_language_rows;
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            guard.execute(
                "INSERT OR REPLACE INTO user_languages (sender_hash, lang, updated_at)
                 VALUES (?1, ?2, ?3)",
                params![key, lang.as_code(), now],
            )?;
            if let Some(cap) = max_rows {
                let cap_i64 = i64::try_from(cap).unwrap_or(i64::MAX);
                let _ = guard.execute(
                    "DELETE FROM user_languages
                     WHERE rowid NOT IN (
                         SELECT rowid FROM user_languages
                         ORDER BY rowid DESC
                         LIMIT ?1
                     )",
                    params![cap_i64],
                )?;
            }
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Atomically persist a new Meta webhook message as `pending` scoped to `phone_id`
    /// before returning HTTP 200, clamping stored body length and enforcing per-sender and
    /// global pending caps so sustained lag cannot exhaust SQLite storage or RAM.
    /// Returns `Ok(true)` if newly enqueued and `Ok(false)` on duplicate (even if inbox is full).
    pub async fn enqueue_webhook_message(
        &self,
        message_id: &str,
        phone_id: &str,
        sender: &str,
        body: &str,
        ttl_secs: i64,
    ) -> Result<bool, StorageError> {
        let conn = Arc::clone(&self.conn);
        let msg_id = message_id.to_owned();
        let phone_id_owned = phone_id.to_owned();
        let sender_owned = sender.to_owned();
        let body_owned = normalize_stored_message_body(body);
        let max_pending = self.max_pending_messages;
        let max_per_sender = self.max_pending_per_sender;
        let now = unix_now_secs();
        let should_prune = self
            .claim_counter
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(PRUNE_EVERY_N_CLAIMS);

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;

            if should_prune && ttl_secs > 0 {
                let cutoff = now.saturating_sub(ttl_secs);
                let _ = guard.execute(
                    "DELETE FROM processed_messages WHERE status IN ('completed', 'failed') AND received_at < ?1",
                    params![cutoff],
                )?;
            }

            let exists: Option<i64> = guard
                .query_row(
                    "SELECT 1 FROM processed_messages WHERE message_id = ?1",
                    params![msg_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                return Ok(false);
            }

            let sender_pending: i64 = guard.query_row(
                "SELECT COUNT(*) FROM processed_messages WHERE status = 'pending' AND sender = ?1",
                params![sender_owned],
                |row| row.get(0),
            )?;
            if usize::try_from(sender_pending).unwrap_or(usize::MAX) >= max_per_sender {
                return Err(StorageError::SenderInboxFull(max_per_sender));
            }

            let total_pending: i64 = guard.query_row(
                "SELECT COUNT(*) FROM processed_messages WHERE status = 'pending' AND sender != ''",
                [],
                |row| row.get(0),
            )?;
            if usize::try_from(total_pending).unwrap_or(usize::MAX) >= max_pending {
                return Err(StorageError::InboxFull(max_pending));
            }

            let inserted = guard.execute(
                "INSERT OR IGNORE INTO processed_messages (message_id, phone_id, sender, body, status, attempts, received_at)
                 VALUES (?1, ?2, ?3, ?4, 'pending', 0, ?5)",
                params![msg_id, phone_id_owned, sender_owned, body_owned, now],
            )?;
            Ok(inserted == 1)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Record a retryable delivery failure while preserving the durable `pending` row and payload
    /// until `max_attempts` is exhausted. Returns `Ok(Some(attempts))` while the row remains
    /// retryable, or `Ok(None)` once attempts hit `max_attempts` and the row is finalized as
    /// `failed` (with payload fields wiped).
    pub async fn record_retryable_failure(
        &self,
        message_id: &str,
        max_attempts: u32,
    ) -> Result<Option<u32>, StorageError> {
        let conn = Arc::clone(&self.conn);
        let msg_id = message_id.to_owned();
        let cap = max_attempts.max(1);
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            tx.execute(
                "UPDATE processed_messages
                 SET attempts = attempts + 1
                 WHERE message_id = ?1 AND status = 'pending'",
                params![msg_id],
            )?;
            let attempts: Option<i64> = tx
                .query_row(
                    "SELECT attempts FROM processed_messages WHERE message_id = ?1 AND status = 'pending'",
                    params![msg_id],
                    |row| row.get(0),
                )
                .optional()?;
            let result = match attempts {
                Some(n) => {
                    let count = u32::try_from(n).unwrap_or(u32::MAX);
                    if count < cap {
                        Some(count)
                    } else {
                        tx.execute(
                            "UPDATE processed_messages
                             SET status = 'failed', sender = '', body = '', completed_at = ?2
                             WHERE message_id = ?1",
                            params![msg_id, now],
                        )?;
                        None
                    }
                }
                None => None,
            };
            tx.commit()?;
            Ok(result)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Mark an enqueued webhook message as `completed` (or `failed` when both the primary reply
    /// and localized fallback failed to deliver) and clear its payload fields under
    /// `PRAGMA secure_delete = ON` so customer numbers and text are not retained after handling.
    pub async fn mark_message_finished(
        &self,
        message_id: &str,
        delivery_failed: bool,
    ) -> Result<(), StorageError> {
        let conn = Arc::clone(&self.conn);
        let msg_id = message_id.to_owned();
        let final_status = if delivery_failed {
            "failed"
        } else {
            "completed"
        };
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            guard.execute(
                "UPDATE processed_messages
                 SET status = ?2, sender = '', body = '', completed_at = ?3
                 WHERE message_id = ?1",
                params![msg_id, final_status, now],
            )?;
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    pub async fn mark_message_completed(&self, message_id: &str) -> Result<(), StorageError> {
        self.mark_message_finished(message_id, false).await
    }

    /// Verify that no legacy unowned (`phone_id = ''`) pending rows exist before live recovery.
    pub async fn check_unowned_pending_messages(&self, phone_id: &str) -> Result<(), StorageError> {
        if phone_id.is_empty() {
            return Ok(());
        }
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let unowned_pending: i64 = guard.query_row(
                "SELECT COUNT(*) FROM processed_messages
                 WHERE status = 'pending' AND phone_id = '' AND sender != ''",
                [],
                |row| row.get(0),
            )?;
            if unowned_pending > 0 {
                return Err(StorageError::UnownedPendingMigration(
                    usize::try_from(unowned_pending).unwrap_or(usize::MAX),
                ));
            }
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Count pending rows owned specifically by `phone_id`.
    pub async fn count_owned_pending_messages(
        &self,
        phone_id: &str,
    ) -> Result<usize, StorageError> {
        let conn = Arc::clone(&self.conn);
        let owner = phone_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let count: i64 = guard.query_row(
                "SELECT COUNT(*) FROM processed_messages
                 WHERE status = 'pending' AND phone_id = ?1 AND sender != ''",
                params![owner],
                |row| row.get(0),
            )?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Load up to `limit` unfinished (`status = 'pending'`) rows owned by `phone_id` strictly after
    /// `after_rowid` in insertion order so startup recovery stays strictly bounded in memory.
    pub async fn load_pending_messages_chunk(
        &self,
        phone_id: &str,
        after_rowid: i64,
        limit: usize,
    ) -> Result<Vec<(i64, PendingWebhookMessage)>, StorageError> {
        let conn = Arc::clone(&self.conn);
        let owner_phone_id = phone_id.to_owned();
        let limit_i64 = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let mut stmt = guard.prepare(
                "SELECT rowid, message_id, sender, body
                 FROM processed_messages
                 WHERE status = 'pending' AND phone_id = ?1 AND sender != '' AND rowid > ?2
                 ORDER BY rowid ASC
                 LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![owner_phone_id, after_rowid, limit_i64], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        PendingWebhookMessage {
                            message_id: row.get(1)?,
                            sender: row.get(2)?,
                            text: row.get(3)?,
                        },
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Load unfinished (`status = 'pending'`) webhook messages belonging strictly to `phone_id`
    /// in insertion order so a restart recovers only this business number's accepted work.
    /// Fails closed if legacy pending rows exist with an empty `phone_id` so they are never silently excluded.
    pub async fn load_pending_messages(
        &self,
        phone_id: &str,
    ) -> Result<Vec<PendingWebhookMessage>, StorageError> {
        self.check_unowned_pending_messages(phone_id).await?;
        let conn = Arc::clone(&self.conn);
        let owner_phone_id = phone_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;

            let mut stmt = guard.prepare(
                "SELECT message_id, sender, body
                 FROM processed_messages
                 WHERE status = 'pending' AND phone_id = ?1 AND sender != ''
                 ORDER BY rowid ASC",
            )?;
            let rows = stmt
                .query_map(params![owner_phone_id], |row| {
                    Ok(PendingWebhookMessage {
                        message_id: row.get(0)?,
                        sender: row.get(1)?,
                        text: row.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Load up to `limit` unfinished (`status = 'pending'`) webhook messages for a single sender
    /// owned by `phone_id` in exact insertion (`rowid ASC`) order for bounded halted-sender recovery.
    pub async fn load_pending_messages_for_sender_limit(
        &self,
        phone_id: &str,
        sender: &str,
        limit: usize,
    ) -> Result<Vec<PendingWebhookMessage>, StorageError> {
        let conn = Arc::clone(&self.conn);
        let owner_phone_id = phone_id.to_owned();
        let sender_owned = sender.to_owned();
        let limit_i64 = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let mut stmt = guard.prepare(
                "SELECT message_id, sender, body
                 FROM processed_messages
                 WHERE status = 'pending' AND phone_id = ?1 AND sender = ?2
                 ORDER BY rowid ASC
                 LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![owner_phone_id, sender_owned, limit_i64], |row| {
                    Ok(PendingWebhookMessage {
                        message_id: row.get(0)?,
                        sender: row.get(1)?,
                        text: row.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Load unfinished (`status = 'pending'`) webhook messages for a single sender owned by
    /// `phone_id` in exact insertion (`rowid ASC`) order.
    pub async fn load_pending_messages_for_sender(
        &self,
        phone_id: &str,
        sender: &str,
    ) -> Result<Vec<PendingWebhookMessage>, StorageError> {
        self.load_pending_messages_for_sender_limit(phone_id, sender, usize::MAX)
            .await
    }

    /// Count all pending rows across any phone_id (used for health reporting and dry-run warnings).
    pub async fn count_pending_messages(&self) -> Result<usize, StorageError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let count: i64 = guard.query_row(
                "SELECT COUNT(*) FROM processed_messages WHERE status = 'pending' AND sender != ''",
                [],
                |row| row.get(0),
            )?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Count pending rows owned by a different business `phone_id` so switching `PHONE_ID` with
    /// unfinished rows for the outgoing number surfaces clearly at startup and on `/health`.
    pub async fn count_foreign_pending_messages(
        &self,
        active_phone_id: &str,
    ) -> Result<usize, StorageError> {
        if active_phone_id.is_empty() {
            return Ok(0);
        }
        let conn = Arc::clone(&self.conn);
        let owner = active_phone_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let count: i64 = guard.query_row(
                "SELECT COUNT(*) FROM processed_messages
                 WHERE status = 'pending' AND phone_id != '' AND phone_id != ?1 AND sender != ''",
                params![owner],
                |row| row.get(0),
            )?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Count retained webhook rows whose primary reply and localized fallback both failed.
    pub async fn count_failed_messages(&self) -> Result<usize, StorageError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let count: i64 = guard.query_row(
                "SELECT COUNT(*) FROM processed_messages WHERE status = 'failed'",
                [],
                |row| row.get(0),
            )?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }
}

fn migrate_legacy_processed_messages(conn: &Connection) -> Result<(), StorageError> {
    let mut stmt = conn.prepare("PRAGMA table_info(processed_messages)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;

    if !cols.iter().any(|c| c == "phone_id") {
        conn.execute(
            "ALTER TABLE processed_messages ADD COLUMN phone_id TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !cols.iter().any(|c| c == "sender") {
        conn.execute(
            "ALTER TABLE processed_messages ADD COLUMN sender TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !cols.iter().any(|c| c == "body") {
        conn.execute(
            "ALTER TABLE processed_messages ADD COLUMN body TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !cols.iter().any(|c| c == "status") {
        conn.execute(
            "ALTER TABLE processed_messages ADD COLUMN status TEXT NOT NULL DEFAULT 'completed'",
            [],
        )?;
    }
    if !cols.iter().any(|c| c == "attempts") {
        conn.execute(
            "ALTER TABLE processed_messages ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !cols.iter().any(|c| c == "completed_at") {
        conn.execute(
            "ALTER TABLE processed_messages ADD COLUMN completed_at INTEGER",
            [],
        )?;
    }
    Ok(())
}

fn hash_sender(sender: &str) -> String {
    let digest = Sha256::digest(sender.trim().as_bytes());
    hex::encode(digest)
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_store_connection_enforces_synchronous_full_and_wal() {
        let tmp = tempfile::NamedTempFile::new().expect("temp db");
        let path = tmp.path().to_string_lossy().to_string();
        let store = StateStore::open(&path).expect("open disk sqlite");

        let guard = store.conn.lock().expect("conn lock");
        let journal_mode: String = guard
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("query journal_mode");
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        let sync_mode: i64 = guard
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .expect("query synchronous");
        assert_eq!(
            sync_mode, 2,
            "StateStore connection itself must enforce PRAGMA synchronous = FULL (2)"
        );
    }

    #[tokio::test]
    async fn bounded_language_prune_survives_backward_clock_step() {
        let store = StateStore::open_ephemeral_bounded(2).expect("bounded store");
        store.set_user_language("old_a", Lang::Hi).await.unwrap();
        store.set_user_language("old_b", Lang::Ta).await.unwrap();

        // Simulate a wall-clock step backward by pushing existing rows' updated_at far into the future.
        {
            let guard = store.conn.lock().expect("conn lock");
            guard
                .execute("UPDATE user_languages SET updated_at = 4102444800", [])
                .expect("set future updated_at");
        }

        // Newly written sender must still survive pruning by monotonic rowid order.
        store.set_user_language("fresh_c", Lang::Ta).await.unwrap();
        assert_eq!(store.get_user_language("fresh_c").await.unwrap(), Lang::Ta);
        assert_eq!(store.get_user_language("old_b").await.unwrap(), Lang::Ta);
        assert_eq!(store.get_user_language("old_a").await.unwrap(), Lang::En);
    }

    #[tokio::test]
    async fn record_retryable_failure_rolls_back_attempt_increment_on_terminal_update_error() {
        let tmp = tempfile::NamedTempFile::new().expect("temp db");
        let path = tmp.path().to_string_lossy().to_string();
        let store = StateStore::open(&path).expect("open sqlite");

        assert!(
            store
                .enqueue_webhook_message("wamid.tx.1", "phone_tx", "919123456789", "hi", 86_400)
                .await
                .unwrap()
        );
        // Advance to attempts = 4 (one below max_attempts = 5).
        for expected in 1..=4 {
            assert_eq!(
                store
                    .record_retryable_failure("wamid.tx.1", 5)
                    .await
                    .unwrap(),
                Some(expected)
            );
        }

        // Reject only the terminal status='failed' update; the transaction MUST roll back attempts=5 back to 4!
        let control = Connection::open(&path).expect("control conn");
        control
            .execute_batch(
                "CREATE TRIGGER fail_terminal BEFORE UPDATE OF status ON processed_messages
                 WHEN NEW.status = 'failed'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated terminal finalization error');
                 END;",
            )
            .expect("create trigger");

        let err = store
            .record_retryable_failure("wamid.tx.1", 5)
            .await
            .expect_err("terminal failure must propagate error");
        assert!(
            err.to_string()
                .contains("simulated terminal finalization error")
        );

        let (status, attempts): (String, i64) = control
            .query_row(
                "SELECT status, attempts FROM processed_messages WHERE message_id = 'wamid.tx.1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read row");
        assert_eq!(status, "pending");
        assert_eq!(
            attempts, 4,
            "failed terminal update must roll back attempt increment atomically"
        );
    }

    #[test]
    fn normalize_stored_message_body_trims_leading_spaces_before_clamping() {
        let padded = format!("{}tamil", " ".repeat(300));
        assert_eq!(normalize_stored_message_body(&padded), "tamil");
    }
}
