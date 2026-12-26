use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::catalog::Product;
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

#[derive(Debug, Clone)]
pub struct CatalogSnapshot {
    pub items: Vec<Product>,
    pub revision: u64,
    pub has_sheet_source: bool,
    pub synced_at: i64,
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
    #[error("live webhook intake deferred while inbox recovery or mode transition is active")]
    RecoveryFenced,
    #[error("product SKU `{0}` already exists")]
    DuplicateSku(String),
    #[error("product SKU `{0}` was not found")]
    NotFound(String),
    #[error("catalog reached maximum capacity ({0} products)")]
    CatalogFull(usize),
    #[error("catalog export exceeds maximum supported size ({0} bytes)")]
    CatalogSizeExceeded(usize),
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
                 config_attempts INTEGER NOT NULL DEFAULT 0,
                 received_at INTEGER NOT NULL,
                 completed_at INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_processed_messages_received_at
                 ON processed_messages(received_at);
             CREATE TABLE IF NOT EXISTS merchant_settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS catalog_items (
                 sku TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 category TEXT NOT NULL DEFAULT '',
                 description TEXT NOT NULL DEFAULT '',
                 keywords TEXT NOT NULL DEFAULT '',
                 price REAL,
                 currency TEXT NOT NULL DEFAULT 'INR',
                 stock INTEGER,
                 image_url TEXT,
                 upi_link TEXT,
                 sort_order INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_catalog_items_sort
                 ON catalog_items(sort_order, sku);",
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
                "INSERT OR IGNORE INTO processed_messages (message_id, phone_id, sender, body, status, attempts, config_attempts, received_at)
                 VALUES (?1, ?2, ?3, ?4, 'pending', 0, 0, ?5)",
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
        self.record_bounded_attempt(message_id, AttemptColumn::Delivery, max_attempts)
            .await
    }

    /// Record a pre-send configuration replay (`config_attempts`) separately from attempted
    /// delivery failures (`attempts`) so repeated concurrent catalog switches stay strictly
    /// bounded across recovery without consuming the attempted-delivery budget. Returns
    /// `Ok(Some(config_attempts))` while retryable, or `Ok(None)` once exhausted and finalized
    /// as `failed` (with payload fields wiped).
    pub async fn record_config_retry(
        &self,
        message_id: &str,
        max_config_attempts: u32,
    ) -> Result<Option<u32>, StorageError> {
        self.record_bounded_attempt(message_id, AttemptColumn::Config, max_config_attempts)
            .await
    }

    async fn record_bounded_attempt(
        &self,
        message_id: &str,
        column: AttemptColumn,
        max_attempts: u32,
    ) -> Result<Option<u32>, StorageError> {
        let conn = Arc::clone(&self.conn);
        let msg_id = message_id.to_owned();
        let cap = max_attempts.max(1);
        let now = unix_now_secs();
        let (update_sql, select_sql) = match column {
            AttemptColumn::Delivery => (
                "UPDATE processed_messages
                 SET attempts = attempts + 1
                 WHERE message_id = ?1 AND status = 'pending'",
                "SELECT attempts FROM processed_messages WHERE message_id = ?1 AND status = 'pending'",
            ),
            AttemptColumn::Config => (
                "UPDATE processed_messages
                 SET config_attempts = config_attempts + 1
                 WHERE message_id = ?1 AND status = 'pending'",
                "SELECT config_attempts FROM processed_messages WHERE message_id = ?1 AND status = 'pending'",
            ),
        };
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            tx.execute(update_sql, params![msg_id])?;
            let attempts: Option<i64> = tx
                .query_row(select_sql, params![msg_id], |row| row.get(0))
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

    /// Load a single webhook row only if it is still `status = 'pending'` and owned by `phone_id`.
    /// Used by runtime reactivation recovery after waiting on an in-flight worker so completed
    /// rows are never replayed while deferred rows are cleanly resumed.
    pub async fn load_pending_message_by_id(
        &self,
        phone_id: &str,
        message_id: &str,
    ) -> Result<Option<PendingWebhookMessage>, StorageError> {
        let conn = Arc::clone(&self.conn);
        let owner_phone_id = phone_id.to_owned();
        let msg_id = message_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let row = guard
                .query_row(
                    "SELECT message_id, sender, body
                     FROM processed_messages
                     WHERE message_id = ?1 AND status = 'pending' AND phone_id = ?2 AND sender != ''",
                    params![msg_id, owner_phone_id],
                    |row| {
                        Ok(PendingWebhookMessage {
                            message_id: row.get(0)?,
                            sender: row.get(1)?,
                            text: row.get(2)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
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

    /// Synchronously read all persisted merchant settings (used once during startup wiring).
    pub fn get_all_settings_blocking(&self) -> Result<HashMap<String, String>, StorageError> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
        let mut stmt = guard.prepare("SELECT key, value FROM merchant_settings")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<HashMap<_, _>, _>>()?;
        Ok(rows)
    }

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        let conn = Arc::clone(&self.conn);
        let key_owned = key.to_owned();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let val: Option<String> = guard
                .query_row(
                    "SELECT value FROM merchant_settings WHERE key = ?1",
                    params![key_owned],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(val)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    pub async fn get_all_settings(&self) -> Result<HashMap<String, String>, StorageError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.get_all_settings_blocking())
            .await
            .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Atomically upsert or delete a batch of `merchant_settings` key-value pairs.
    pub async fn set_settings_batch(
        &self,
        updates: Vec<(String, Option<String>)>,
    ) -> Result<(), StorageError> {
        if updates.is_empty() {
            return Ok(());
        }
        let conn = Arc::clone(&self.conn);
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            for (key, value) in updates {
                match value {
                    Some(v) => {
                        tx.execute(
                            "INSERT OR REPLACE INTO merchant_settings (key, value, updated_at)
                             VALUES (?1, ?2, ?3)",
                            params![key, v, now],
                        )?;
                    }
                    None => {
                        tx.execute("DELETE FROM merchant_settings WHERE key = ?1", params![key])?;
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    pub async fn is_catalog_initialized(&self) -> Result<bool, StorageError> {
        Ok(self.get_setting("catalog_initialized").await?.as_deref() == Some("1"))
    }

    /// Atomically read all merchant-managed catalog items alongside their committed monotonic
    /// `catalog_revision` and Sheet source flag under a single SQLite lock.
    pub async fn load_managed_catalog_snapshot(
        &self,
    ) -> Result<Option<CatalogSnapshot>, StorageError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let initialized: Option<String> = guard
                .query_row(
                    "SELECT value FROM merchant_settings WHERE key = 'catalog_initialized'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if initialized.as_deref() != Some("1") {
                return Ok(None);
            }
            let snapshot = read_catalog_snapshot_conn(&guard, unix_now_secs())?;
            Ok(Some(snapshot))
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Load all merchant-managed catalog products from SQLite in stable order.
    pub async fn list_catalog_items(&self) -> Result<Vec<Product>, StorageError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            read_catalog_items_conn(&guard)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Create a new product in SQLite `catalog_items` and return the committed post-write
    /// snapshot + monotonic revision from inside the same transaction.
    pub async fn create_catalog_item(
        &self,
        product: &Product,
        seed_if_empty: Option<Vec<Product>>,
    ) -> Result<CatalogSnapshot, StorageError> {
        let conn = Arc::clone(&self.conn);
        let item = product.clone();
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            ensure_catalog_seeded_tx(&tx, seed_if_empty.as_deref(), now)?;

            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM catalog_items WHERE lower(sku) = lower(?1)",
                    params![item.sku],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                return Err(StorageError::DuplicateSku(item.sku));
            }

            let current_count: i64 =
                tx.query_row("SELECT COUNT(*) FROM catalog_items", [], |row| row.get(0))?;
            if usize::try_from(current_count).unwrap_or(usize::MAX)
                >= crate::catalog::MAX_CATALOG_ITEMS
            {
                return Err(StorageError::CatalogFull(crate::catalog::MAX_CATALOG_ITEMS));
            }

            let next_order: i64 = tx.query_row(
                "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM catalog_items",
                [],
                |row| row.get(0),
            )?;
            insert_catalog_row_tx(&tx, &item, next_order, now)?;
            let rev = bump_catalog_revision_tx(&tx, now)?;
            let snapshot = read_catalog_snapshot_tx(&tx, rev, now)?;
            validate_snapshot_export_size(&snapshot.items)?;
            tx.commit()?;
            Ok(snapshot)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Update an existing product by `existing_sku` (supports optional SKU rename) and return
    /// the committed post-write snapshot + monotonic revision from inside the same transaction.
    pub async fn update_catalog_item(
        &self,
        existing_sku: &str,
        updated: &Product,
        seed_if_empty: Option<Vec<Product>>,
    ) -> Result<CatalogSnapshot, StorageError> {
        let conn = Arc::clone(&self.conn);
        let target_sku = existing_sku.trim().to_owned();
        let item = updated.clone();
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            ensure_catalog_seeded_tx(&tx, seed_if_empty.as_deref(), now)?;

            let existing_row: Option<(String, i64)> = tx
                .query_row(
                    "SELECT sku, sort_order FROM catalog_items WHERE lower(sku) = lower(?1)",
                    params![target_sku],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((canonical_old_sku, sort_order)) = existing_row else {
                return Err(StorageError::NotFound(target_sku));
            };

            if !canonical_old_sku.eq_ignore_ascii_case(&item.sku) {
                let conflict: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM catalog_items WHERE lower(sku) = lower(?1)",
                        params![item.sku],
                        |row| row.get(0),
                    )
                    .optional()?;
                if conflict.is_some() {
                    return Err(StorageError::DuplicateSku(item.sku));
                }
                tx.execute(
                    "DELETE FROM catalog_items WHERE sku = ?1",
                    params![canonical_old_sku],
                )?;
                insert_catalog_row_tx(&tx, &item, sort_order, now)?;
            } else {
                tx.execute(
                    "UPDATE catalog_items
                     SET sku = ?1, name = ?2, category = ?3, description = ?4, keywords = ?5,
                         price = ?6, currency = ?7, stock = ?8, image_url = ?9, upi_link = ?10,
                         updated_at = ?11
                     WHERE sku = ?12",
                    params![
                        item.sku,
                        item.name,
                        item.category,
                        item.description,
                        item.keywords,
                        item.price,
                        item.currency,
                        item.stock,
                        item.image_url,
                        item.upi_link,
                        now,
                        canonical_old_sku
                    ],
                )?;
            }

            let rev = bump_catalog_revision_tx(&tx, now)?;
            let snapshot = read_catalog_snapshot_tx(&tx, rev, now)?;
            validate_snapshot_export_size(&snapshot.items)?;
            tx.commit()?;
            Ok(snapshot)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Delete a product by SKU from SQLite `catalog_items` and return the committed post-write
    /// snapshot + monotonic revision from inside the same transaction.
    pub async fn delete_catalog_item(
        &self,
        sku: &str,
        seed_if_empty: Option<Vec<Product>>,
    ) -> Result<CatalogSnapshot, StorageError> {
        let conn = Arc::clone(&self.conn);
        let target_sku = sku.trim().to_owned();
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            ensure_catalog_seeded_tx(&tx, seed_if_empty.as_deref(), now)?;

            let deleted = tx.execute(
                "DELETE FROM catalog_items WHERE lower(sku) = lower(?1)",
                params![target_sku],
            )?;
            if deleted == 0 {
                return Err(StorageError::NotFound(target_sku));
            }
            let rev = bump_catalog_revision_tx(&tx, now)?;
            let snapshot = read_catalog_snapshot_tx(&tx, rev, now)?;
            validate_snapshot_export_size(&snapshot.items)?;
            tx.commit()?;
            Ok(snapshot)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Atomically replace all SQLite `catalog_items` (and persist Google Sheet sync metadata
    /// in the exact same transaction, even when `SHEET_CSV_URL` comes from the environment and
    /// `sheet_url` is `None`).
    pub async fn replace_all_catalog_items_with_sheet(
        &self,
        products: Vec<Product>,
        sheet_url: Option<String>,
    ) -> Result<(usize, CatalogSnapshot), StorageError> {
        self.replace_all_catalog_items_inner(products, sheet_url, true)
            .await
    }

    pub async fn replace_all_catalog_items(
        &self,
        products: Vec<Product>,
    ) -> Result<(usize, CatalogSnapshot), StorageError> {
        self.replace_all_catalog_items_inner(products, None, false)
            .await
    }

    async fn replace_all_catalog_items_inner(
        &self,
        products: Vec<Product>,
        sheet_url: Option<String>,
        record_sheet_sync: bool,
    ) -> Result<(usize, CatalogSnapshot), StorageError> {
        let conn = Arc::clone(&self.conn);
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            tx.execute("DELETE FROM catalog_items", [])?;
            let mut distinct: HashSet<String> = HashSet::new();
            for product in &products {
                distinct.insert(product.sku.trim().to_ascii_lowercase());
            }
            if distinct.len() > crate::catalog::MAX_CATALOG_ITEMS {
                return Err(StorageError::CatalogFull(crate::catalog::MAX_CATALOG_ITEMS));
            }
            let mut inserted = 0usize;
            for (idx, product) in products.iter().enumerate() {
                let order = i64::try_from(idx).unwrap_or(i64::MAX);
                tx.execute(
                    "DELETE FROM catalog_items WHERE lower(sku) = lower(?1)",
                    params![product.sku],
                )?;
                insert_catalog_row_tx(&tx, product, order, now)?;
                inserted += 1;
            }
            tx.execute(
                "INSERT OR REPLACE INTO merchant_settings (key, value, updated_at)
                 VALUES ('catalog_initialized', '1', ?1)",
                params![now],
            )?;
            if let Some(ref url) = sheet_url {
                tx.execute(
                    "INSERT OR REPLACE INTO merchant_settings (key, value, updated_at)
                     VALUES ('sheet_csv_url', ?1, ?2)",
                    params![url, now],
                )?;
            }
            if record_sheet_sync {
                tx.execute(
                    "INSERT OR REPLACE INTO merchant_settings (key, value, updated_at)
                     VALUES ('sheet_last_sync_at', ?1, ?2)",
                    params![now.to_string(), now],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO merchant_settings (key, value, updated_at)
                     VALUES ('sheet_last_sync_count', ?1, ?2)",
                    params![inserted.to_string(), now],
                )?;
            }
            let rev = bump_catalog_revision_tx(&tx, now)?;
            let snapshot = read_catalog_snapshot_tx(&tx, rev, now)?;
            validate_snapshot_export_size(&snapshot.items)?;
            tx.commit()?;
            Ok((inserted, snapshot))
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Atomically upsert a batch of products by SKU into SQLite `catalog_items`, enforcing
    /// total distinct-SKU capacity before committing so updates remain allowed while over-capacity
    /// additions fail cleanly without partial writes.
    pub async fn upsert_catalog_items(
        &self,
        products: Vec<Product>,
        seed_if_empty: Option<Vec<Product>>,
    ) -> Result<(usize, CatalogSnapshot), StorageError> {
        let conn = Arc::clone(&self.conn);
        let now = unix_now_secs();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            let tx = guard.transaction()?;
            ensure_catalog_seeded_tx(&tx, seed_if_empty.as_deref(), now)?;

            // Enforce resulting distinct-SKU capacity BEFORE mutating any row.
            let mut distinct_skus: HashSet<String> = {
                let mut stmt = tx.prepare("SELECT lower(sku) FROM catalog_items")?;
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<HashSet<_>, _>>()?
            };
            for product in &products {
                distinct_skus.insert(product.sku.trim().to_ascii_lowercase());
            }
            if distinct_skus.len() > crate::catalog::MAX_CATALOG_ITEMS {
                return Err(StorageError::CatalogFull(crate::catalog::MAX_CATALOG_ITEMS));
            }

            let mut next_order: i64 = tx.query_row(
                "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM catalog_items",
                [],
                |row| row.get(0),
            )?;

            let mut count = 0usize;
            for product in &products {
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT sku, sort_order FROM catalog_items WHERE lower(sku) = lower(?1)",
                        params![product.sku],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((old_sku, order)) = existing {
                    tx.execute("DELETE FROM catalog_items WHERE sku = ?1", params![old_sku])?;
                    insert_catalog_row_tx(&tx, product, order, now)?;
                } else {
                    insert_catalog_row_tx(&tx, product, next_order, now)?;
                    next_order = next_order.saturating_add(1);
                }
                count += 1;
            }
            let rev = bump_catalog_revision_tx(&tx, now)?;
            let snapshot = read_catalog_snapshot_tx(&tx, rev, now)?;
            validate_snapshot_export_size(&snapshot.items)?;
            tx.commit()?;
            Ok((count, snapshot))
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }
}

/// Enforce strict round-trip size agreement across Studio CRUD, Sheet CSV export, Studio CSV
/// import, and Google Sheet sync: every stored managed catalog must serialize within
/// `MAX_SHEET_CSV_BYTES` (2 MiB) AND its JSON-escaped import representation (including 6-byte
/// `\u00XX` control-character escapes) plus envelope must fit inside `MAX_CSV_IMPORT_BODY_BYTES`,
/// guaranteeing that any exported catalog can always be restored in a single operation.
fn validate_snapshot_export_size(items: &[Product]) -> Result<(), StorageError> {
    let csv = crate::catalog::export_sheet_csv(items).map_err(|e| {
        StorageError::Worker(format!("catalog CSV serialization check failed: {e}"))
    })?;
    let json_import_bytes = crate::catalog::json_encoded_string_bytes(&csv)
        .saturating_add(crate::catalog::MAX_CSV_IMPORT_JSON_ENVELOPE_BYTES);
    if csv.len() > crate::catalog::MAX_SHEET_CSV_BYTES
        || json_import_bytes > crate::catalog::MAX_CSV_IMPORT_BODY_BYTES
    {
        return Err(StorageError::CatalogSizeExceeded(
            crate::catalog::MAX_SHEET_CSV_BYTES,
        ));
    }
    Ok(())
}

fn bump_catalog_revision_tx(tx: &rusqlite::Transaction<'_>, now: i64) -> Result<u64, StorageError> {
    let current: u64 = tx
        .query_row(
            "SELECT value FROM merchant_settings WHERE key = 'catalog_revision'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let next = current.saturating_add(1);
    tx.execute(
        "INSERT OR REPLACE INTO merchant_settings (key, value, updated_at)
         VALUES ('catalog_revision', ?1, ?2)",
        params![next.to_string(), now],
    )?;
    Ok(next)
}

fn read_catalog_items_conn(conn: &Connection) -> Result<Vec<Product>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT sku, name, category, description, keywords, price, currency, stock, image_url, upi_link
         FROM catalog_items
         ORDER BY sort_order ASC, sku ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(Product {
                sku: row.get(0)?,
                name: row.get(1)?,
                category: row.get(2)?,
                description: row.get(3)?,
                keywords: row.get(4)?,
                price: row.get(5)?,
                currency: row.get(6)?,
                stock: row.get(7)?,
                image_url: row.get(8)?,
                upi_link: row.get(9)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn read_catalog_snapshot_conn(
    conn: &Connection,
    now: i64,
) -> Result<CatalogSnapshot, StorageError> {
    let items = read_catalog_items_conn(conn)?;
    let revision: u64 = conn
        .query_row(
            "SELECT value FROM merchant_settings WHERE key = 'catalog_revision'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let has_sheet_source = conn
        .query_row(
            "SELECT value FROM merchant_settings WHERE key = 'sheet_csv_url'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some_and(|u| !u.trim().is_empty());
    Ok(CatalogSnapshot {
        items,
        revision,
        has_sheet_source,
        synced_at: now,
    })
}

fn read_catalog_snapshot_tx(
    tx: &rusqlite::Transaction<'_>,
    revision: u64,
    now: i64,
) -> Result<CatalogSnapshot, StorageError> {
    let items = read_catalog_items_conn(tx)?;
    let has_sheet_source = tx
        .query_row(
            "SELECT value FROM merchant_settings WHERE key = 'sheet_csv_url'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some_and(|u| !u.trim().is_empty());
    Ok(CatalogSnapshot {
        items,
        revision,
        has_sheet_source,
        synced_at: now,
    })
}

fn ensure_catalog_seeded_tx(
    tx: &rusqlite::Transaction<'_>,
    seed_if_empty: Option<&[Product]>,
    now: i64,
) -> Result<(), StorageError> {
    let initialized: Option<String> = tx
        .query_row(
            "SELECT value FROM merchant_settings WHERE key = 'catalog_initialized'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if initialized.as_deref() == Some("1") {
        return Ok(());
    }
    if let Some(seed) = seed_if_empty {
        for (idx, product) in seed.iter().enumerate() {
            let order = i64::try_from(idx).unwrap_or(i64::MAX);
            tx.execute(
                "INSERT OR IGNORE INTO catalog_items
                 (sku, name, category, description, keywords, price, currency, stock, image_url, upi_link, sort_order, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    product.sku,
                    product.name,
                    product.category,
                    product.description,
                    product.keywords,
                    product.price,
                    product.currency,
                    product.stock,
                    product.image_url,
                    product.upi_link,
                    order,
                    now
                ],
            )?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO merchant_settings (key, value, updated_at)
         VALUES ('catalog_initialized', '1', ?1)",
        params![now],
    )?;
    Ok(())
}

fn insert_catalog_row_tx(
    tx: &rusqlite::Transaction<'_>,
    product: &Product,
    sort_order: i64,
    now: i64,
) -> Result<(), StorageError> {
    tx.execute(
        "INSERT INTO catalog_items
         (sku, name, category, description, keywords, price, currency, stock, image_url, upi_link, sort_order, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            product.sku,
            product.name,
            product.category,
            product.description,
            product.keywords,
            product.price,
            product.currency,
            product.stock,
            product.image_url,
            product.upi_link,
            sort_order,
            now
        ],
    )?;
    Ok(())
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
    if !cols.iter().any(|c| c == "config_attempts") {
        conn.execute(
            "ALTER TABLE processed_messages ADD COLUMN config_attempts INTEGER NOT NULL DEFAULT 0",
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

#[derive(Debug, Clone, Copy)]
enum AttemptColumn {
    Delivery,
    Config,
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

    #[tokio::test]
    async fn record_config_retry_tracks_separate_budget_and_migrates_legacy_schema() {
        let tmp = tempfile::NamedTempFile::new().expect("temp db");
        let path = tmp.path().to_string_lossy().to_string();

        // Seed a legacy DB without `config_attempts` column to verify idempotent migration.
        {
            let legacy = Connection::open(&path).expect("legacy conn");
            legacy
                .execute_batch(
                    "CREATE TABLE processed_messages (
                         message_id TEXT PRIMARY KEY,
                         phone_id TEXT NOT NULL DEFAULT '',
                         sender TEXT NOT NULL DEFAULT '',
                         body TEXT NOT NULL DEFAULT '',
                         status TEXT NOT NULL DEFAULT 'completed',
                         attempts INTEGER NOT NULL DEFAULT 0,
                         received_at INTEGER NOT NULL,
                         completed_at INTEGER
                     );
                     INSERT INTO processed_messages (message_id, phone_id, sender, body, status, attempts, received_at)
                     VALUES ('wamid.cfg.legacy', 'phone_cfg', '919111111111', 'kurti', 'pending', 0, 1700000000);",
                )
                .expect("seed legacy schema");
        }

        let store = StateStore::open(&path).expect("open migrated sqlite");
        assert_eq!(
            store
                .record_config_retry("wamid.cfg.legacy", 2)
                .await
                .unwrap(),
            Some(1)
        );
        // Reopening (simulated restart/recovery) must preserve `config_attempts = 1` and `attempts = 0`.
        drop(store);
        let reopened = StateStore::open(&path).expect("reopen sqlite");
        assert_eq!(
            reopened
                .record_config_retry("wamid.cfg.legacy", 2)
                .await
                .unwrap(),
            None,
            "second config retry must exhaust max_config_attempts=2 across restart"
        );

        let verify = Connection::open(&path).expect("verify conn");
        let (status, attempts, config_attempts, sender, body): (String, i64, i64, String, String) =
            verify
                .query_row(
                    "SELECT status, attempts, config_attempts, sender, body
                     FROM processed_messages WHERE message_id = 'wamid.cfg.legacy'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .expect("read finalized row");
        assert_eq!(status, "failed");
        assert_eq!(
            attempts, 0,
            "config retry exhaustion must never consume delivery attempts budget"
        );
        assert_eq!(config_attempts, 2);
        assert!(sender.is_empty());
        assert!(body.is_empty());
    }

    #[test]
    fn normalize_stored_message_body_trims_leading_spaces_before_clamping() {
        let padded = format!("{}tamil", " ".repeat(300));
        assert_eq!(normalize_stored_message_body(&padded), "tamil");
    }
}
