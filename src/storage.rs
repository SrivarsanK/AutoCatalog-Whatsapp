use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::i18n::Lang;

const PRUNE_EVERY_N_CLAIMS: u64 = 64;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("storage worker failed: {0}")]
    Worker(String),
    #[error("failed to create database directory: {0}")]
    Io(#[from] std::io::Error),
}

/// Persistent SQLite store for hashed per-user language preferences and
/// atomic webhook `message.id` idempotency deduplication.
#[derive(Clone)]
pub struct StateStore {
    conn: Arc<Mutex<Connection>>,
    claim_counter: Arc<AtomicU64>,
}

impl StateStore {
    pub fn open(path: &str) -> Result<Self, StorageError> {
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
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS user_languages (
                 sender_hash TEXT PRIMARY KEY,
                 lang TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS processed_messages (
                 message_id TEXT PRIMARY KEY,
                 received_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_processed_messages_received_at
                 ON processed_messages(received_at);",
        )?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            claim_counter: Arc::new(AtomicU64::new(0)),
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
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StorageError::Worker("database lock poisoned".to_owned()))?;
            guard.execute(
                "INSERT INTO user_languages (sender_hash, lang, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(sender_hash) DO UPDATE SET
                     lang = excluded.lang,
                     updated_at = excluded.updated_at",
                params![key, lang.as_code(), now],
            )?;
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Atomically claim a Meta `message.id`. Returns `Ok(true)` the first time a message ID
    /// is observed and `Ok(false)` on any duplicate retry.
    pub async fn claim_message_id(
        &self,
        message_id: &str,
        ttl_secs: i64,
    ) -> Result<bool, StorageError> {
        let conn = Arc::clone(&self.conn);
        let msg_id = message_id.to_owned();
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
                    "DELETE FROM processed_messages WHERE received_at < ?1",
                    params![cutoff],
                )?;
            }

            let inserted = guard.execute(
                "INSERT OR IGNORE INTO processed_messages (message_id, received_at)
                 VALUES (?1, ?2)",
                params![msg_id, now],
            )?;
            Ok(inserted == 1)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }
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
