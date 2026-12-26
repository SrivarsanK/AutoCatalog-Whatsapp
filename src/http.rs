use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore, mpsc, watch};
use tower_http::trace::TraceLayer;

use crate::bot::{BotEngine, DeliveryDisposition, DispatchContext};
use crate::catalog::{CatalogHealth, CatalogStore, Product, parse_catalog_csv};
use crate::config::{Config, RunMode};
use crate::i18n::Lang;
use crate::rate_limit::{FailurePenaltyLimiter, KeyedLimiter};
use crate::storage::{StateStore, normalize_stored_message_body};
use crate::studio::{StudioRuntime, studio_routes};
use crate::whatsapp::{
    MemoryTransport, OutboundReply, ReplyMode, TransportKind, WhatsAppTransport,
};

type HmacSha256 = Hmac<Sha256>;
type HaltedSenderMap = HashMap<(String, String), Option<PendingCompletion>>;

const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;
const MAX_SIMULATOR_BODY_BYTES: usize = 256 * 1024;
const WEBHOOK_BODY_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MESSAGE_DEDUP_TTL_SECS: i64 = 86_400;

const SIMULATOR_HTML: &str = include_str!("../assets/simulator.html");
const SIMULATOR_CSS: &str = include_str!("../assets/simulator.css");
const SIMULATOR_JS: &str = include_str!("../assets/simulator.js");

const SIMULATOR_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' https: data:; base-uri 'none'; frame-ancestors 'none'";

const COMPLETION_RETRY_BACKOFFS_MS: [u64; 3] = [50, 150, 300];
const DEFAULT_RECOVERY_RETRY_BASE: Duration = Duration::from_secs(1);
const MAX_RECOVERY_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const MAX_TRACKED_RECOVERY_TIMESTAMPS: usize = 1_024;
const DEFAULT_MAX_DELIVERY_ATTEMPTS: u32 = 5;
const DEFAULT_MAX_CONFIG_RETRIES: u32 = 8;
const STARTUP_REPLAY_CHUNK_SIZE: usize = 128;

#[derive(Debug, Clone)]
struct PendingCompletion {
    message_id: String,
    delivery_failed: bool,
}

#[derive(Debug, Clone)]
enum HaltedReason {
    CompletionWrite {
        blocked_msg_id: String,
        delivery_failed: bool,
    },
    PendingReplay {
        initial_delay: Duration,
    },
}

#[derive(Debug, Clone)]
struct QueuedMessage {
    message_id: String,
    owner_phone_id: String,
    sender: String,
    text: String,
    context: DispatchContext,
}

#[derive(Debug, Default)]
struct RecoveryFenceState {
    active_gen: u64,
    rescan_needed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleRowRecoveryOutcome {
    Dispatched,
    DeferredToHalted,
    AlreadyFinished,
    AlreadyActive,
    Cancelled,
}

enum SingleDispatchAttempt {
    Dispatched,
    DeferredToHalted,
    AlreadyActive,
    Cancelled,
    ChannelFull(mpsc::Sender<QueuedMessage>),
}

struct RecoveryTimestampStore {
    per_sender: HashMap<String, Instant>,
    /// Conservative upper bound of timestamps evicted while still within `recovery_gap`,
    /// preserving recovery spacing under map capacity exhaustion while keeping memory bounded.
    evicted_watermark: Option<Instant>,
    max_entries: usize,
}

impl RecoveryTimestampStore {
    fn new(max_entries: usize) -> Self {
        Self {
            per_sender: HashMap::new(),
            evicted_watermark: None,
            max_entries: max_entries.max(1),
        }
    }

    fn get(&self, sender: &str, retention: Duration) -> Option<Instant> {
        if let Some(&ts) = self.per_sender.get(sender)
            && ts.elapsed() < retention
        {
            return Some(ts);
        }
        self.evicted_watermark.filter(|wm| wm.elapsed() < retention)
    }

    fn record(&mut self, sender: &str, at: Instant, retention: Duration) {
        if self
            .evicted_watermark
            .is_some_and(|wm| wm.elapsed() >= retention)
        {
            self.evicted_watermark = None;
        }
        if self.per_sender.len() >= self.max_entries && !self.per_sender.contains_key(sender) {
            self.per_sender.retain(|_, ts| ts.elapsed() < retention);
            if self.per_sender.len() >= self.max_entries
                && let Some((oldest_key, oldest_ts)) = self
                    .per_sender
                    .iter()
                    .min_by_key(|(_, ts)| **ts)
                    .map(|(k, ts)| (k.clone(), *ts))
            {
                self.per_sender.remove(&oldest_key);
                if oldest_ts.elapsed() < retention {
                    self.evicted_watermark = Some(match self.evicted_watermark {
                        Some(prev) => prev.max(oldest_ts),
                        None => oldest_ts,
                    });
                }
            }
        }
        self.per_sender.insert(sender.to_owned(), at);
    }

    fn prune_expired(&mut self, sender: &str, retention: Duration) {
        if self
            .per_sender
            .get(sender)
            .is_some_and(|ts| ts.elapsed() >= retention)
        {
            self.per_sender.remove(sender);
        }
        if self
            .evicted_watermark
            .is_some_and(|wm| wm.elapsed() >= retention)
        {
            self.evicted_watermark = None;
        }
    }
}

/// Ordered per-sender webhook dispatcher with cross-sender bounded concurrency,
/// durable SQLite `pending -> completed|failed` recovery, in-process self-healing after
/// transient completion-write failures, and graceful shutdown draining.
///
/// Inbox contract: every accepted message (including ID-less payloads via a durable surrogate ID)
/// is committed to SQLite before dispatch inside a cancel-safe task independent of the HTTP
/// request lifetime, and is marked `completed` (or `failed` when both reply and fallback fail)
/// with payload columns cleared once handling finishes.
#[derive(Clone)]
pub struct WebhookDispatcher {
    bot: Arc<BotEngine>,
    storage: StateStore,
    transport: Arc<dyn WhatsAppTransport>,
    semaphore: Arc<Semaphore>,
    sender_queues: Arc<StdMutex<HashMap<String, mpsc::Sender<QueuedMessage>>>>,
    sender_intake_locks: Arc<StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
    /// Map of currently halted `(owner_phone_id, sender)` pairs to any pending unpersisted
    /// completion write. Keying by owner ensures a halted legacy owner never blocks live intake
    /// for a successor business number serving the same shopper.
    halted_senders: Arc<StdMutex<HaltedSenderMap>>,
    /// Set of `message_id`s currently queued in or being executed by an active worker, held until
    /// after SQLite completion/failure persistence or deferral so runtime reactivation recovery
    /// can never enqueue a duplicate copy of an in-flight send.
    active_message_ids: Arc<StdMutex<HashSet<String>>>,
    active_msg_done: Arc<Notify>,
    last_recovered_sends: Arc<StdMutex<RecoveryTimestampStore>>,
    recovery_notify: Arc<Notify>,
    recovery_retry_base: Duration,
    max_delivery_attempts: u32,
    max_config_retries: u32,
    channel_capacity: usize,
    recovery_generation: Arc<AtomicU64>,
    /// Single synchronized state for the active recovery fence generation and deferred-webhook
    /// rescan flag so live deferral and recovery fence closure are mutually exclusive.
    recovery_fence: Arc<StdMutex<RecoveryFenceState>>,
    recovery_cancel_notify: Arc<Notify>,
    startup_recovery_error: Arc<AtomicBool>,
    startup_replay_done: Arc<Notify>,
    instance_nonce: Arc<str>,
    surrogate_seq: Arc<AtomicU64>,
    shutdown_tx: Arc<watch::Sender<bool>>,
    in_flight: Arc<AtomicUsize>,
    drained: Arc<Notify>,
    #[cfg(test)]
    test_active_overlap_notify: Arc<Notify>,
}

impl WebhookDispatcher {
    pub fn new(
        bot: Arc<BotEngine>,
        storage: StateStore,
        transport: Arc<dyn WhatsAppTransport>,
        max_concurrency: usize,
    ) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let instance_nonce: Arc<str> = format!("{}-{nanos}", std::process::id()).into();
        let channel_capacity = storage.max_pending_per_sender().saturating_add(4).max(8);
        Self {
            bot,
            storage,
            transport,
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            sender_queues: Arc::new(StdMutex::new(HashMap::new())),
            sender_intake_locks: Arc::new(StdMutex::new(HashMap::new())),
            halted_senders: Arc::new(StdMutex::new(HashMap::new())),
            active_message_ids: Arc::new(StdMutex::new(HashSet::new())),
            active_msg_done: Arc::new(Notify::new()),
            last_recovered_sends: Arc::new(StdMutex::new(RecoveryTimestampStore::new(
                MAX_TRACKED_RECOVERY_TIMESTAMPS,
            ))),
            recovery_notify: Arc::new(Notify::new()),
            recovery_retry_base: DEFAULT_RECOVERY_RETRY_BASE,
            max_delivery_attempts: DEFAULT_MAX_DELIVERY_ATTEMPTS,
            max_config_retries: DEFAULT_MAX_CONFIG_RETRIES,
            channel_capacity,
            recovery_generation: Arc::new(AtomicU64::new(0)),
            recovery_fence: Arc::new(StdMutex::new(RecoveryFenceState::default())),
            recovery_cancel_notify: Arc::new(Notify::new()),
            startup_recovery_error: Arc::new(AtomicBool::new(false)),
            startup_replay_done: Arc::new(Notify::new()),
            instance_nonce,
            surrogate_seq: Arc::new(AtomicU64::new(1)),
            shutdown_tx: Arc::new(shutdown_tx),
            in_flight: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
            #[cfg(test)]
            test_active_overlap_notify: Arc::new(Notify::new()),
        }
    }

    /// Override base retry delay for in-process halted-sender recovery (used in tests).
    pub fn with_recovery_retry_base(mut self, base: Duration) -> Self {
        self.recovery_retry_base = base.max(Duration::from_millis(5));
        self
    }

    /// Override max durable delivery attempts for transient transport failures (used in tests).
    pub fn with_max_delivery_attempts(mut self, attempts: u32) -> Self {
        self.max_delivery_attempts = attempts.max(1);
        self
    }

    /// Override max durable pre-send configuration retries (used in tests).
    pub fn with_max_config_retries(mut self, attempts: u32) -> Self {
        self.max_config_retries = attempts.max(1);
        self
    }

    /// True while background chunked startup/runtime inbox recovery is actively loading pre-existing rows.
    pub fn is_startup_replaying(&self) -> bool {
        self.recovery_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_gen
            != 0
    }

    fn is_recovery_superseded(&self, expected_gen: Option<u64>) -> bool {
        expected_gen.is_some_and(|g| self.recovery_generation.load(Ordering::SeqCst) != g)
    }

    fn release_active_message(&self, message_id: &str) {
        let mut active = self
            .active_message_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.remove(message_id);
        drop(active);
        self.active_msg_done.notify_waiters();
    }

    fn release_active_messages<I: IntoIterator<Item = String>>(&self, ids: I) {
        let mut active = self
            .active_message_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in ids {
            active.remove(&id);
        }
        drop(active);
        self.active_msg_done.notify_waiters();
    }

    /// True when background startup recovery encountered a SQLite read failure and is retrying.
    pub fn has_startup_recovery_error(&self) -> bool {
        self.startup_recovery_error.load(Ordering::SeqCst)
    }

    /// Number of senders currently awaiting self-healing after a transient SQLite completion failure.
    pub fn halted_sender_count(&self) -> usize {
        self.halted_senders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Signal background recovery loops and recovery pacing sleeps to stop cleanly on shutdown.
    /// Uses `send_replace` so late subscribers also observe shutdown even when 0 receivers exist.
    pub fn shutdown_recovery(&self) {
        let _ = self.shutdown_tx.send_replace(true);
    }

    fn next_surrogate_message_id(&self) -> String {
        let seq = self.surrogate_seq.fetch_add(1, Ordering::Relaxed);
        format!("surrogate.{}.{seq}", self.instance_nonce)
    }

    fn last_recovered_send(&self, sender: &str, retention: Duration) -> Option<Instant> {
        self.last_recovered_sends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(sender, retention)
    }

    fn record_recovered_send(&self, sender: &str, at: Instant, retention: Duration) {
        self.last_recovered_sends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record(sender, at, retention);
    }

    fn prune_expired_recovered_send(&self, sender: &str, retention: Duration) {
        self.last_recovered_sends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .prune_expired(sender, retention);
    }

    fn get_sender_intake_lock(&self, sender: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self
            .sender_intake_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(sender.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn cleanup_sender_intake_lock(&self, sender: &str) {
        let mut locks = self
            .sender_intake_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = locks.get(sender)
            && Arc::strong_count(existing) == 1
        {
            locks.remove(sender);
        }
    }

    /// Serialize SQLite inbox persistence and FIFO worker dispatch per sender inside a spawned
    /// cancel-safe task so HTTP request cancellation mid-commit can never orphan a pending row.
    /// Messages without an external ID are assigned a durable surrogate ID before dispatch.
    pub async fn enqueue_and_dispatch(
        &self,
        message_id: Option<String>,
        owner_phone_id: &str,
        sender: String,
        text: String,
        ttl_secs: i64,
    ) -> Result<bool, crate::storage::StorageError> {
        let dispatcher = self.clone();
        let owner_phone_id = owner_phone_id.to_owned();
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let handle = tokio::spawn(async move {
            dispatcher
                .enqueue_and_dispatch_cancel_safe(
                    message_id,
                    owner_phone_id,
                    sender,
                    text,
                    ttl_secs,
                )
                .await
        });
        handle
            .await
            .map_err(|err| crate::storage::StorageError::Worker(err.to_string()))?
    }

    async fn enqueue_and_dispatch_cancel_safe(
        &self,
        message_id: Option<String>,
        owner_phone_id: String,
        sender: String,
        text: String,
        ttl_secs: i64,
    ) -> Result<bool, crate::storage::StorageError> {
        let sender_lock = self.get_sender_intake_lock(&sender);
        let intake_guard = sender_lock.lock().await;

        // Re-check recovery fence & active owner under the per-sender intake lock BEFORE
        // persisting to SQLite so an in-flight webhook can never overtake pending rows or commit
        // work without an active verified owner.
        if owner_phone_id.trim().is_empty()
            || self.is_startup_replaying()
            || self
                .transport
                .check_owner_active(&owner_phone_id)
                .is_err_and(|err| err.is_deferred_ownership())
        {
            drop(intake_guard);
            drop(sender_lock);
            self.cleanup_sender_intake_lock(&sender);
            self.finish_in_flight(1);
            return Err(crate::storage::StorageError::RecoveryFenced);
        }

        let durable_id = message_id
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| self.next_surrogate_message_id());
        // Canonicalize once so live dispatch and durable SQLite replay always execute the exact
        // same bounded command (preventing leading-whitespace truncation drift on recovery).
        let canonical_text = normalize_stored_message_body(&text);

        let enqueue_result = self
            .storage
            .enqueue_webhook_message(
                &durable_id,
                &owner_phone_id,
                &sender,
                &canonical_text,
                ttl_secs,
            )
            .await;

        if matches!(enqueue_result, Ok(true)) {
            self.dispatch_with_context(
                durable_id,
                owner_phone_id,
                sender.clone(),
                canonical_text,
                DispatchContext::Live,
            );
        }

        drop(intake_guard);
        drop(sender_lock);

        // Clean up idle per-sender intake lock entry on both success and failure.
        self.cleanup_sender_intake_lock(&sender);
        self.finish_in_flight(1);

        enqueue_result
    }

    fn dispatch_with_context(
        &self,
        message_id: String,
        owner_phone_id: String,
        sender: String,
        text: String,
        context: DispatchContext,
    ) {
        let item = QueuedMessage {
            message_id,
            owner_phone_id,
            sender: sender.clone(),
            text,
            context,
        };

        let halt_key = (item.owner_phone_id.clone(), sender.clone());
        let mut queues = self
            .sender_queues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Synchronized fence handoff under `sender_queues` -> `recovery_fence` leaf lock:
        // if a recovery fence is currently active, atomically request a rescan and skip live
        // dispatch (guaranteed to be seen by recovery before fence closure); if the fence has
        // already closed, proceed straight to live dispatch so no committed row is ever orphaned.
        if item.context == DispatchContext::Live {
            let mut fence = self
                .recovery_fence
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if fence.active_gen != 0 {
                fence.rescan_needed = true;
                return;
            }
        }

        // If an earlier completion write or delivery failure halted this (owner, sender), keep
        // newer messages for that same owner deferred in SQLite until ordered recovery completes.
        let is_halted = {
            let halted = self
                .halted_senders
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            halted.contains_key(&halt_key)
        };
        if is_halted {
            drop(queues);
            tracing::warn!(
                "Deferring message for halted sender in SQLite pending inbox until ordered recovery completes"
            );
            self.recovery_notify.notify_waiters();
            return;
        }

        // Claim active_message_ids BEFORE calling try_send so an existing worker can never pop,
        // defer, and release the ID before it is registered (which would orphan the claim).
        if let Some(tx) = queues.get(&sender).cloned() {
            {
                let mut active = self
                    .active_message_ids
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !active.insert(item.message_id.clone()) {
                    return;
                }
            }
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            match tx.try_send(item.clone()) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.release_active_message(&item.message_id);
                    self.finish_in_flight(1);
                    // Row is already durably pending in SQLite: halt this (owner, sender) and
                    // schedule bounded FIFO replay once in-flight items drain.
                    let newly_halted = {
                        let mut halted = self
                            .halted_senders
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let existed = halted.contains_key(&halt_key);
                        halted.entry(halt_key).or_insert(None);
                        !existed
                    };
                    drop(queues);
                    if newly_halted {
                        let recovery_dispatcher = self.clone();
                        let owner_phone_id = item.owner_phone_id;
                        let halted_sender = sender;
                        let delay = self.recovery_retry_base;
                        tokio::spawn(async move {
                            recovery_dispatcher
                                .recover_halted_sender(
                                    owner_phone_id,
                                    halted_sender,
                                    HaltedReason::PendingReplay {
                                        initial_delay: delay,
                                    },
                                )
                                .await;
                        });
                    }
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.release_active_message(&item.message_id);
                    self.finish_in_flight(1);
                    // Worker exited cleanly; fall through to spawn a fresh bounded worker.
                }
            }
        }

        self.insert_and_spawn_worker(&mut queues, sender, vec![item]);
        drop(queues);
    }

    fn insert_and_spawn_worker(
        &self,
        queues: &mut HashMap<String, mpsc::Sender<QueuedMessage>>,
        sender: String,
        items: Vec<QueuedMessage>,
    ) {
        if items.is_empty() {
            return;
        }
        let mut claimed = Vec::with_capacity(items.len());
        {
            let mut active = self
                .active_message_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for item in items {
                if active.insert(item.message_id.clone()) {
                    claimed.push(item);
                }
            }
        }
        if claimed.is_empty() {
            return;
        }
        let capacity = self.channel_capacity.max(claimed.len());
        let (tx, rx) = mpsc::channel::<QueuedMessage>(capacity);
        let mut enqueued = 0usize;
        let mut failed_ids = Vec::new();
        for item in claimed {
            let msg_id = item.message_id.clone();
            if tx.try_send(item).is_ok() {
                enqueued += 1;
            } else {
                failed_ids.push(msg_id);
            }
        }
        if !failed_ids.is_empty() {
            self.release_active_messages(failed_ids);
        }
        if enqueued == 0 {
            return;
        }
        self.in_flight.fetch_add(enqueued, Ordering::SeqCst);
        queues.insert(sender.clone(), tx);
        self.spawn_worker_loop(sender, rx);
    }

    /// Atomically install a replacement bounded worker for items that are ALREADY claimed in
    /// `active_message_ids` and counted in `in_flight`, while holding `sender_queues` so no
    /// concurrent successor recovery scan can interleave ahead of preserved successor items.
    fn install_claimed_worker(
        &self,
        queues: &mut HashMap<String, mpsc::Sender<QueuedMessage>>,
        sender: String,
        already_claimed: Vec<QueuedMessage>,
    ) {
        if already_claimed.is_empty() {
            queues.remove(&sender);
            return;
        }
        let capacity = self.channel_capacity.max(already_claimed.len());
        let (tx, rx) = mpsc::channel::<QueuedMessage>(capacity);
        let mut enqueued = 0usize;
        let mut failed_ids = Vec::new();
        for item in already_claimed {
            let msg_id = item.message_id.clone();
            if tx.try_send(item).is_ok() {
                enqueued += 1;
            } else {
                failed_ids.push(msg_id);
            }
        }
        if !failed_ids.is_empty() {
            let failed_count = failed_ids.len();
            self.release_active_messages(failed_ids);
            self.finish_in_flight(failed_count);
        }
        if enqueued == 0 {
            queues.remove(&sender);
            return;
        }
        queues.insert(sender.clone(), tx);
        self.spawn_worker_loop(sender, rx);
    }

    /// When a worker defers a message because live delivery paused or its owner switched, drain
    /// ALL remaining queued items for that SAME owner back to SQLite alongside `current_msg_id`
    /// while atomically handing any queued successor-owner items to a replacement bounded worker
    /// under `sender_queues` lock. This prevents a later same-owner item already in the channel
    /// from executing ahead of the deferred earlier row if the same owner is quickly resumed.
    fn defer_same_owner_and_hand_off_other_owners(
        &self,
        sender: &str,
        owner_phone_id: &str,
        current_msg_id: String,
        rx: &mut mpsc::Receiver<QueuedMessage>,
    ) {
        let mut same_owner_ids = vec![current_msg_id];
        let mut other_owner_items: Vec<QueuedMessage> = Vec::new();
        {
            let mut queues = self
                .sender_queues
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while let Ok(drained) = rx.try_recv() {
                if drained.owner_phone_id != owner_phone_id {
                    other_owner_items.push(drained);
                } else {
                    same_owner_ids.push(drained.message_id);
                }
            }
            if other_owner_items.is_empty() {
                queues.remove(sender);
            } else {
                self.install_claimed_worker(&mut queues, sender.to_owned(), other_owner_items);
            }
        }
        let dropped = same_owner_ids.len();
        self.release_active_messages(same_owner_ids);
        self.finish_in_flight(dropped);
    }

    fn spawn_worker_loop(&self, sender: String, mut rx: mpsc::Receiver<QueuedMessage>) {
        let dispatcher = self.clone();
        tokio::spawn(async move {
            let recovery_gap = dispatcher.bot.recovery_send_interval();
            let mut shutdown_rx = dispatcher.shutdown_tx.subscribe();

            loop {
                let next_msg = match rx.try_recv() {
                    Ok(m) => Some(m),
                    Err(mpsc::error::TryRecvError::Empty) => {
                        // Remove idle queue under lock so no new messages are lost in the race.
                        let mut queues = dispatcher
                            .sender_queues
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        match rx.try_recv() {
                            Ok(m) => Some(m),
                            Err(_) => {
                                queues.remove(&sender);
                                None
                            }
                        }
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => None,
                };

                let Some(msg) = next_msg else {
                    dispatcher.prune_expired_recovered_send(&sender, recovery_gap);
                    break;
                };

                // Pre-flight owner check: if live delivery paused or active business phone_id
                // switched away from this message's owner, drain all remaining queued items for
                // this SAME owner back to SQLite (so rapid resume replays them in strict FIFO)
                // while atomically transferring any queued successor-owner items to a new worker.
                if let Err(err) = dispatcher.transport.check_owner_active(&msg.owner_phone_id)
                    && err.is_deferred_ownership()
                {
                    tracing::warn!(
                        message_id = %msg.message_id,
                        owner_phone_id = %msg.owner_phone_id,
                        "Live delivery paused or business phone_id changed; preserving pending rows in SQLite in strict FIFO order"
                    );
                    dispatcher.defer_same_owner_and_hand_off_other_owners(
                        &sender,
                        &msg.owner_phone_id,
                        msg.message_id,
                        &mut rx,
                    );
                    break;
                }

                // Pace recovered messages from the completion time of the previous send (preserved
                // per sender across worker replacement) AND consume from the shared per-sender
                // limiter BEFORE acquiring a worker permit so recovery and live traffic share one
                // sender quota without starving other senders.
                if msg.context == DispatchContext::Recovered {
                    let prev_send = dispatcher.last_recovered_send(&msg.sender, recovery_gap);
                    let cancelled = tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown_rx) => true,
                        _ = async {
                            if let Some(prev) = prev_send
                                && let Some(wait) = recovery_gap.checked_sub(prev.elapsed())
                            {
                                tokio::time::sleep(wait).await;
                            }
                            dispatcher.bot.await_sender_quota(&msg.sender).await;
                        } => false,
                    };
                    if cancelled {
                        let mut dropped = 1usize;
                        let mut drained_ids = vec![msg.message_id];
                        let mut queues = dispatcher
                            .sender_queues
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        queues.remove(&sender);
                        while let Ok(drained) = rx.try_recv() {
                            drained_ids.push(drained.message_id);
                            dropped += 1;
                        }
                        drop(queues);
                        dispatcher.release_active_messages(drained_ids);
                        dispatcher.finish_in_flight(dropped);
                        break;
                    }
                }

                let mut halt_reason: Option<HaltedReason> = None;
                let mut deferred_for_owner = false;
                if let Ok(_permit) = Arc::clone(&dispatcher.semaphore).acquire_owned().await {
                    let outcome = dispatcher
                        .bot
                        .handle_message_for_owner(
                            Some(&msg.owner_phone_id),
                            &msg.sender,
                            &msg.text,
                            dispatcher.transport.as_ref(),
                            None,
                            None,
                            msg.context,
                        )
                        .await;
                    if msg.context == DispatchContext::Recovered {
                        dispatcher.record_recovered_send(&msg.sender, Instant::now(), recovery_gap);
                    }
                    match outcome.disposition {
                        DeliveryDisposition::DeferredForOwner => {
                            tracing::warn!(
                                message_id = %msg.message_id,
                                owner_phone_id = %msg.owner_phone_id,
                                "Live delivery paused or business phone_id changed; preserving pending row in SQLite for future owner recovery"
                            );
                            deferred_for_owner = true;
                        }
                        DeliveryDisposition::Delivered => {
                            if !dispatcher
                                .mark_finished_with_retries(&msg.message_id, false)
                                .await
                            {
                                halt_reason = Some(HaltedReason::CompletionWrite {
                                    blocked_msg_id: msg.message_id.clone(),
                                    delivery_failed: false,
                                });
                            }
                        }
                        DeliveryDisposition::PermanentFailure => {
                            if !dispatcher
                                .mark_finished_with_retries(&msg.message_id, true)
                                .await
                            {
                                halt_reason = Some(HaltedReason::CompletionWrite {
                                    blocked_msg_id: msg.message_id.clone(),
                                    delivery_failed: true,
                                });
                            }
                        }
                        DeliveryDisposition::ConfigRetry => {
                            match dispatcher
                                .record_config_retry_with_retries(
                                    &msg.message_id,
                                    dispatcher.max_config_retries,
                                )
                                .await
                            {
                                Ok(Some(config_attempt)) => {
                                    let shift = config_attempt.saturating_sub(1).min(4);
                                    let delay = dispatcher
                                        .recovery_retry_base
                                        .saturating_mul(1u32 << shift)
                                        .min(MAX_RECOVERY_RETRY_BACKOFF);
                                    tracing::warn!(
                                        message_id = %msg.message_id,
                                        config_attempt,
                                        max_config_retries = dispatcher.max_config_retries,
                                        retry_ms = delay.as_millis() as u64,
                                        "Pre-send Meta catalog selection changed concurrently; halting sender for bounded ordered FIFO replay without consuming delivery failure budget"
                                    );
                                    halt_reason = Some(HaltedReason::PendingReplay {
                                        initial_delay: delay,
                                    });
                                }
                                Ok(None) => {
                                    tracing::error!(
                                        message_id = %msg.message_id,
                                        max_config_retries = dispatcher.max_config_retries,
                                        "Exhausted durable pre-send catalog configuration retries; finalized message as failed without consuming delivery failure budget"
                                    );
                                }
                                Err(()) => {
                                    halt_reason = Some(HaltedReason::PendingReplay {
                                        initial_delay: dispatcher.recovery_retry_base,
                                    });
                                }
                            }
                        }
                        DeliveryDisposition::RetryableFailure => {
                            match dispatcher
                                .record_retryable_failure_with_retries(
                                    &msg.message_id,
                                    dispatcher.max_delivery_attempts,
                                )
                                .await
                            {
                                Ok(Some(attempt_num)) => {
                                    let shift = attempt_num.saturating_sub(1).min(4);
                                    let delay = dispatcher
                                        .recovery_retry_base
                                        .saturating_mul(1u32 << shift)
                                        .min(MAX_RECOVERY_RETRY_BACKOFF);
                                    tracing::warn!(
                                        message_id = %msg.message_id,
                                        attempt = attempt_num,
                                        max_attempts = dispatcher.max_delivery_attempts,
                                        retry_ms = delay.as_millis() as u64,
                                        "Transient delivery failure on reply and fallback; keeping row pending for durable FIFO retry"
                                    );
                                    halt_reason = Some(HaltedReason::PendingReplay {
                                        initial_delay: delay,
                                    });
                                }
                                Ok(None) => {
                                    tracing::error!(
                                        message_id = %msg.message_id,
                                        max_attempts = dispatcher.max_delivery_attempts,
                                        "Exhausted durable delivery retry attempts; finalized message as failed"
                                    );
                                }
                                Err(()) => {
                                    halt_reason = Some(HaltedReason::PendingReplay {
                                        initial_delay: dispatcher.recovery_retry_base,
                                    });
                                }
                            }
                        }
                    }
                }

                if deferred_for_owner {
                    // Preserve strict FIFO ordering for this owner across pause/resume by draining
                    // any remaining same-owner items back to SQLite while atomically handing off
                    // any queued successor-owner items to a replacement bounded worker.
                    dispatcher.defer_same_owner_and_hand_off_other_owners(
                        &sender,
                        &msg.owner_phone_id,
                        msg.message_id,
                        &mut rx,
                    );
                    break;
                }

                if let Some(reason) = halt_reason {
                    // Mark (owner, sender) halted (transferring any CompletionWrite obligation
                    // even when an earlier PendingReplay halt already existed for this owner).
                    // Atomically transfer any already-queued successor-owner messages into a
                    // replacement worker while STILL holding `sender_queues` (keeping their claims
                    // and FIFO position intact) so no concurrent successor scan can reorder them.
                    let mut same_owner_ids = vec![msg.message_id.clone()];
                    let mut other_owner_items: Vec<QueuedMessage> = Vec::new();
                    let halt_key = (msg.owner_phone_id.clone(), sender.clone());
                    let newly_halted = {
                        let mut queues = dispatcher
                            .sender_queues
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let mut halted = dispatcher
                            .halted_senders
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let existed = halted.contains_key(&halt_key);
                        match &reason {
                            HaltedReason::CompletionWrite {
                                blocked_msg_id,
                                delivery_failed,
                            } => {
                                halted.insert(
                                    halt_key,
                                    Some(PendingCompletion {
                                        message_id: blocked_msg_id.clone(),
                                        delivery_failed: *delivery_failed,
                                    }),
                                );
                            }
                            HaltedReason::PendingReplay { .. } => {
                                halted.entry(halt_key).or_insert(None);
                            }
                        }
                        drop(halted);

                        while let Ok(drained) = rx.try_recv() {
                            if drained.owner_phone_id != msg.owner_phone_id {
                                other_owner_items.push(drained);
                            } else {
                                same_owner_ids.push(drained.message_id);
                            }
                        }
                        if other_owner_items.is_empty() {
                            queues.remove(&sender);
                        } else {
                            dispatcher.install_claimed_worker(
                                &mut queues,
                                sender.clone(),
                                other_owner_items,
                            );
                        }
                        !existed
                    };
                    let same_owner_dropped = same_owner_ids.len();
                    dispatcher.release_active_messages(same_owner_ids);
                    dispatcher.finish_in_flight(same_owner_dropped);
                    if newly_halted {
                        let recovery_dispatcher = dispatcher.clone();
                        let owner_phone_id = msg.owner_phone_id;
                        let halted_sender = sender.clone();
                        tokio::spawn(async move {
                            recovery_dispatcher
                                .recover_halted_sender(owner_phone_id, halted_sender, reason)
                                .await;
                        });
                    }
                    break;
                }

                dispatcher.release_active_message(&msg.message_id);
                dispatcher.finish_in_flight(1);
            }
        });
    }

    fn try_dispatch_recovered_once(
        &self,
        item: QueuedMessage,
        expected_gen: Option<u64>,
    ) -> SingleDispatchAttempt {
        let sender = item.sender.clone();
        let halt_key = (item.owner_phone_id.clone(), sender.clone());
        let mut queues = self
            .sender_queues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Re-check generation UNDER `sender_queues` lock right before claiming/enqueueing so a
        // superseded recovery task can NEVER dispatch a row after a newer generation took over.
        if self.is_recovery_superseded(expected_gen) {
            return SingleDispatchAttempt::Cancelled;
        }

        let is_halted = self
            .halted_senders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&halt_key);
        if is_halted {
            return SingleDispatchAttempt::DeferredToHalted;
        }

        if let Some(tx) = queues.get(&sender).cloned() {
            // Claim active_message_ids BEFORE calling try_send so an existing worker can never
            // pop, defer, and release the ID before it is registered.
            {
                let mut active = self
                    .active_message_ids
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !active.insert(item.message_id.clone()) {
                    return SingleDispatchAttempt::AlreadyActive;
                }
            }
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            match tx.try_send(item.clone()) {
                Ok(()) => SingleDispatchAttempt::Dispatched,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.release_active_message(&item.message_id);
                    self.finish_in_flight(1);
                    SingleDispatchAttempt::ChannelFull(tx)
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.release_active_message(&item.message_id);
                    self.finish_in_flight(1);
                    self.insert_and_spawn_worker(&mut queues, sender, vec![item]);
                    SingleDispatchAttempt::Dispatched
                }
            }
        } else {
            {
                let active = self
                    .active_message_ids
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if active.contains(&item.message_id) {
                    return SingleDispatchAttempt::AlreadyActive;
                }
            }
            self.insert_and_spawn_worker(&mut queues, sender, vec![item]);
            SingleDispatchAttempt::Dispatched
        }
    }

    /// Coordinate generation validity, per-sender ordering (`sender_intake_locks`), active worker
    /// tracking (`active_message_ids`), durable SQLite status (`load_pending_message_by_id`), and
    /// bounded channel handoff atomically for one pending row. Transient SQLite read failures are
    /// retried IN PLACE with backoff/cancellation so later rows for the same sender never overtake.
    async fn recover_single_pending_row(
        &self,
        phone_id: &str,
        sender: &str,
        msg_id: &str,
        retry_errors: bool,
        shutdown_rx: &mut watch::Receiver<bool>,
        expected_gen: Option<u64>,
    ) -> Result<SingleRowRecoveryOutcome, crate::storage::StorageError> {
        let mut backoff = self.recovery_retry_base;

        loop {
            if *shutdown_rx.borrow() || self.is_recovery_superseded(expected_gen) {
                return Ok(SingleRowRecoveryOutcome::Cancelled);
            }

            let sender_lock = self.get_sender_intake_lock(sender);
            let intake_guard = sender_lock.lock().await;

            if *shutdown_rx.borrow() || self.is_recovery_superseded(expected_gen) {
                drop(intake_guard);
                drop(sender_lock);
                self.cleanup_sender_intake_lock(sender);
                return Ok(SingleRowRecoveryOutcome::Cancelled);
            }

            // 1. Check active_message_ids FIRST (strictly before reading SQLite status).
            let is_active = self
                .active_message_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(msg_id);
            if is_active {
                #[cfg(test)]
                self.test_active_overlap_notify.notify_waiters();
                drop(intake_guard);
                drop(sender_lock);
                self.cleanup_sender_intake_lock(sender);
                return Ok(SingleRowRecoveryOutcome::AlreadyActive);
            }

            // 2. Re-verify persisted status in SQLite while holding `sender_intake_locks[sender]`
            //    so neither a superseded generation nor a concurrent live admission can race.
            let fresh_row = match self
                .storage
                .load_pending_message_by_id(phone_id, msg_id)
                .await
            {
                Ok(Some(row)) => {
                    if !self.is_recovery_superseded(expected_gen) {
                        self.startup_recovery_error.store(false, Ordering::SeqCst);
                    }
                    backoff = self.recovery_retry_base;
                    row
                }
                Ok(None) => {
                    drop(intake_guard);
                    drop(sender_lock);
                    self.cleanup_sender_intake_lock(sender);
                    return Ok(SingleRowRecoveryOutcome::AlreadyFinished);
                }
                Err(err) if retry_errors => {
                    drop(intake_guard);
                    drop(sender_lock);
                    self.cleanup_sender_intake_lock(sender);
                    if !self.is_recovery_superseded(expected_gen) {
                        self.startup_recovery_error.store(true, Ordering::SeqCst);
                    }
                    tracing::error!(
                        error = %err,
                        message_id = %msg_id,
                        retry_ms = backoff.as_millis() as u64,
                        "Failed to verify pending row status during recovery; retrying in place to preserve FIFO order"
                    );
                    let cancel_notified = self.recovery_cancel_notify.notified();
                    if self.is_recovery_superseded(expected_gen) {
                        return Ok(SingleRowRecoveryOutcome::Cancelled);
                    }
                    tokio::select! {
                        biased;
                        _ = wait_for_shutdown(shutdown_rx) => return Ok(SingleRowRecoveryOutcome::Cancelled),
                        _ = cancel_notified => {
                            if self.is_recovery_superseded(expected_gen) {
                                return Ok(SingleRowRecoveryOutcome::Cancelled);
                            }
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = backoff.saturating_mul(2).min(MAX_RECOVERY_RETRY_BACKOFF);
                    continue;
                }
                Err(err) => {
                    drop(intake_guard);
                    drop(sender_lock);
                    self.cleanup_sender_intake_lock(sender);
                    return Err(err);
                }
            };

            let item = QueuedMessage {
                message_id: fresh_row.message_id,
                owner_phone_id: phone_id.to_owned(),
                sender: fresh_row.sender,
                text: fresh_row.text,
                context: DispatchContext::Recovered,
            };

            let attempt = self.try_dispatch_recovered_once(item, expected_gen);
            drop(intake_guard);
            drop(sender_lock);
            self.cleanup_sender_intake_lock(sender);

            match attempt {
                SingleDispatchAttempt::Dispatched => {
                    return Ok(SingleRowRecoveryOutcome::Dispatched);
                }
                SingleDispatchAttempt::DeferredToHalted => {
                    return Ok(SingleRowRecoveryOutcome::DeferredToHalted);
                }
                SingleDispatchAttempt::AlreadyActive => {
                    return Ok(SingleRowRecoveryOutcome::AlreadyActive);
                }
                SingleDispatchAttempt::Cancelled => {
                    return Ok(SingleRowRecoveryOutcome::Cancelled);
                }
                SingleDispatchAttempt::ChannelFull(tx) => {
                    let cancel_notified = self.recovery_cancel_notify.notified();
                    if self.is_recovery_superseded(expected_gen) {
                        return Ok(SingleRowRecoveryOutcome::Cancelled);
                    }
                    let ready = tokio::select! {
                        biased;
                        _ = wait_for_shutdown(shutdown_rx) => return Ok(SingleRowRecoveryOutcome::Cancelled),
                        _ = cancel_notified => {
                            if self.is_recovery_superseded(expected_gen) {
                                return Ok(SingleRowRecoveryOutcome::Cancelled);
                            }
                            continue;
                        }
                        res = tx.reserve() => res,
                    };
                    drop(ready);
                }
            }
        }
    }

    async fn wait_for_startup_replay_complete(
        &self,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        loop {
            let notified = self.startup_replay_done.notified();
            if !self.is_startup_replaying() {
                return true;
            }
            if *shutdown_rx.borrow() {
                return false;
            }
            tokio::select! {
                biased;
                _ = wait_for_shutdown(shutdown_rx) => return false,
                _ = notified => {}
            }
        }
    }

    async fn recover_halted_sender(
        &self,
        owner_phone_id: String,
        sender: String,
        reason: HaltedReason,
    ) {
        let halt_key = (owner_phone_id.clone(), sender.clone());
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut backoff = match reason {
            HaltedReason::CompletionWrite { .. } => self.recovery_retry_base,
            HaltedReason::PendingReplay { initial_delay } => initial_delay,
        };

        loop {
            // Mutually exclude halted-sender replay from active startup chunk replay so a stale
            // startup snapshot can never duplicate or reorder rows already owned by sender recovery.
            if !self
                .wait_for_startup_replay_complete(&mut shutdown_rx)
                .await
            {
                return;
            }

            let pending_completion = self
                .halted_senders
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&halt_key)
                .cloned()
                .flatten();
            let wake_on_notify = pending_completion.is_some();

            if wake_on_notify {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => return,
                    _ = tokio::time::sleep(backoff) => {}
                    _ = self.recovery_notify.notified() => {}
                }
            } else {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
            }

            if *shutdown_rx.borrow() {
                return;
            }

            // Re-read any CompletionWrite transferred by the exited worker and persist it BEFORE
            // loading pending rows (or exiting on owner switch) so an already-delivered reply is
            // never resent.
            let pending_completion = self
                .halted_senders
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&halt_key)
                .cloned()
                .flatten();

            if let Some(PendingCompletion {
                message_id: blocked_msg_id,
                delivery_failed: blocked_delivery_failed,
            }) = pending_completion
            {
                match self
                    .storage
                    .mark_message_finished(&blocked_msg_id, blocked_delivery_failed)
                    .await
                {
                    Ok(()) => {
                        let mut halted = self
                            .halted_senders
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if let Some(slot) = halted.get_mut(&halt_key) {
                            *slot = None;
                        }
                        backoff = self.recovery_retry_base;
                    }
                    Err(err) => {
                        tracing::warn!(
                            message_id = %blocked_msg_id,
                            error = %err,
                            retry_ms = backoff.as_millis() as u64,
                            "Halted sender completion retry failed; keeping sender deferred"
                        );
                        backoff = backoff.saturating_mul(2).min(MAX_RECOVERY_RETRY_BACKOFF);
                        continue;
                    }
                }
            }

            // Serialize inactive-exit cleanup under the `halted_senders` lock against concurrent
            // reactivation AND any late CompletionWrite transferred by an exiting worker: only
            // remove `halt_key` and exit if NO completion obligation exists, NO fenced recovery is
            // active, and `owner_phone_id` is still inactive while holding `halted_senders`.
            enum InactiveExitCheck {
                Exit,
                FlushCompletion,
                Continue,
            }
            let exit_check = {
                let mut halted = self
                    .halted_senders
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if halted
                    .get(&halt_key)
                    .and_then(|slot| slot.as_ref())
                    .is_some()
                {
                    InactiveExitCheck::FlushCompletion
                } else if !self.is_startup_replaying()
                    && self
                        .transport
                        .check_owner_active(&owner_phone_id)
                        .is_err_and(|err| err.is_deferred_ownership())
                {
                    halted.remove(&halt_key);
                    InactiveExitCheck::Exit
                } else {
                    InactiveExitCheck::Continue
                }
            };
            match exit_check {
                InactiveExitCheck::Exit => return,
                InactiveExitCheck::FlushCompletion => continue,
                InactiveExitCheck::Continue => {}
            }
            if self.is_startup_replaying() {
                continue;
            }

            // Never replay while an earlier worker for this sender is still draining its
            // bounded channel (also ensures any CompletionWrite from that worker is recorded first).
            if self
                .sender_queues
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&sender)
            {
                continue;
            }

            let sender_lock = self.get_sender_intake_lock(&sender);
            let intake_guard = sender_lock.lock().await;

            // Load at most `channel_capacity + 1` rows so even a lowered MAX_PENDING_PER_SENDER
            // backlog drains in O(N) bounded chunks without overflowing the channel or re-halting.
            let chunk_limit = self.channel_capacity.saturating_add(1);
            match self
                .storage
                .load_pending_messages_for_sender_limit(&owner_phone_id, &sender, chunk_limit)
                .await
            {
                Ok(mut pending) => {
                    if *shutdown_rx.borrow() {
                        drop(intake_guard);
                        drop(sender_lock);
                        self.cleanup_sender_intake_lock(&sender);
                        return;
                    }
                    let has_more = pending.len() > self.channel_capacity;
                    pending.truncate(self.channel_capacity);
                    let replayed_count = pending.len();

                    let batch: Vec<QueuedMessage> = pending
                        .into_iter()
                        .map(|row| QueuedMessage {
                            message_id: row.message_id,
                            owner_phone_id: owner_phone_id.clone(),
                            sender: row.sender,
                            text: row.text,
                            context: DispatchContext::Recovered,
                        })
                        .collect();
                    let published = {
                        let mut queues = self
                            .sender_queues
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let mut halted = self
                            .halted_senders
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        // Re-verify under `sender_queues -> halted_senders` locks after the intake
                        // lock and SQLite awaits: if a late CompletionWrite obligation arrived
                        // (for either `has_more` state), an active worker exists, this owner became
                        // inactive, or fenced recovery restarted, return without starting a worker.
                        let has_completion_obligation = halted
                            .get(&halt_key)
                            .and_then(|slot| slot.as_ref())
                            .is_some();
                        let existing_live_worker =
                            queues.get(&sender).is_some_and(|tx| !tx.is_closed());
                        let owner_still_active =
                            self.transport.check_owner_active(&owner_phone_id).is_ok();
                        let replaying = self.is_startup_replaying();
                        if has_completion_obligation
                            || existing_live_worker
                            || !owner_still_active
                            || replaying
                        {
                            false
                        } else {
                            if !has_more {
                                halted.remove(&halt_key);
                            }
                            drop(halted);
                            self.insert_and_spawn_worker(&mut queues, sender.clone(), batch);
                            true
                        }
                    };

                    drop(intake_guard);
                    drop(sender_lock);
                    self.cleanup_sender_intake_lock(&sender);

                    if !published {
                        continue;
                    }
                    if !has_more {
                        tracing::info!(
                            replayed_count,
                            "Recovered halted sender in strict FIFO order without restart"
                        );
                        return;
                    }
                    backoff = self.recovery_retry_base;
                }
                Err(err) => {
                    drop(intake_guard);
                    drop(sender_lock);
                    self.cleanup_sender_intake_lock(&sender);
                    tracing::warn!(
                        error = %err,
                        retry_ms = backoff.as_millis() as u64,
                        "Failed to load deferred pending rows for halted sender; retrying"
                    );
                    backoff = backoff.saturating_mul(2).min(MAX_RECOVERY_RETRY_BACKOFF);
                }
            }
        }
    }

    async fn record_config_retry_with_retries(
        &self,
        message_id: &str,
        max_config_attempts: u32,
    ) -> Result<Option<u32>, ()> {
        for (idx, delay_ms) in COMPLETION_RETRY_BACKOFFS_MS.iter().enumerate() {
            match self
                .storage
                .record_config_retry(message_id, max_config_attempts)
                .await
            {
                Ok(res) => return Ok(res),
                Err(err) => {
                    tracing::error!(
                        message_id = %message_id,
                        attempt = idx + 1,
                        error = %err,
                        "Failed to record pre-send configuration retry attempt in SQLite"
                    );
                    tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                }
            }
        }
        self.storage
            .record_config_retry(message_id, max_config_attempts)
            .await
            .map_err(|_| ())
    }

    async fn record_retryable_failure_with_retries(
        &self,
        message_id: &str,
        max_attempts: u32,
    ) -> Result<Option<u32>, ()> {
        for (idx, delay_ms) in COMPLETION_RETRY_BACKOFFS_MS.iter().enumerate() {
            match self
                .storage
                .record_retryable_failure(message_id, max_attempts)
                .await
            {
                Ok(res) => return Ok(res),
                Err(err) => {
                    tracing::error!(
                        message_id = %message_id,
                        attempt = idx + 1,
                        error = %err,
                        "Failed to record retryable delivery failure attempt in SQLite"
                    );
                    tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                }
            }
        }
        self.storage
            .record_retryable_failure(message_id, max_attempts)
            .await
            .map_err(|_| ())
    }

    async fn mark_finished_with_retries(&self, message_id: &str, delivery_failed: bool) -> bool {
        for (idx, delay_ms) in COMPLETION_RETRY_BACKOFFS_MS.iter().enumerate() {
            match self
                .storage
                .mark_message_finished(message_id, delivery_failed)
                .await
            {
                Ok(()) => return true,
                Err(err) => {
                    tracing::error!(
                        message_id = %message_id,
                        attempt = idx + 1,
                        error = %err,
                        "Failed to record webhook message completion status in SQLite"
                    );
                    tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                }
            }
        }
        self.storage
            .mark_message_finished(message_id, delivery_failed)
            .await
            .is_ok()
    }

    fn finish_in_flight(&self, count: usize) {
        let prev = self.in_flight.fetch_sub(count, Ordering::SeqCst);
        if prev <= count {
            self.drained.notify_waiters();
        }
    }

    /// Resume unfinished (`status = 'pending'`) messages owned by `phone_id` in bounded SQLite
    /// chunks so memory remains strictly capped even when replaying a large pre-existing backlog.
    pub async fn resume_pending(
        &self,
        phone_id: &str,
    ) -> Result<usize, crate::storage::StorageError> {
        self.storage
            .check_unowned_pending_messages(phone_id)
            .await?;
        let recovery_gen = self.raise_recovery_fence();
        let res = self
            .resume_pending_chunked(phone_id, false, Some(recovery_gen))
            .await;
        if res.is_ok() {
            if !self.is_recovery_superseded(Some(recovery_gen)) {
                self.startup_replay_done.notify_waiters();
            }
        } else if self.recovery_generation.load(Ordering::SeqCst) == recovery_gen {
            self.startup_recovery_error.store(true, Ordering::SeqCst);
        }
        res
    }

    /// Validate unowned legacy rows fail-closed and count pending rows owned by `phone_id`
    /// without mutating fence state (safe to invoke before committing settings to SQLite).
    pub async fn inspect_live_recovery_pending(
        &self,
        phone_id: &str,
    ) -> Result<usize, crate::storage::StorageError> {
        self.storage
            .check_unowned_pending_messages(phone_id)
            .await?;
        self.storage.count_owned_pending_messages(phone_id).await
    }

    /// Advance the recovery generation (cancelling any older overlapping recovery task) and raise
    /// the intake replay fence atomically for the returned generation token.
    pub fn raise_recovery_fence(&self) -> u64 {
        let recovery_gen = self.recovery_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.startup_recovery_error.store(false, Ordering::SeqCst);
        {
            let mut fence = self
                .recovery_fence
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            fence.active_gen = recovery_gen;
            fence.rescan_needed = false;
        }
        self.recovery_cancel_notify.notify_waiters();
        recovery_gen
    }

    /// Cancel any active recovery task (e.g. when pausing live mode) so a stale background task
    /// cannot dispatch rows or mutate fence state.
    pub fn cancel_active_recovery(&self) {
        self.recovery_generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut fence = self
                .recovery_fence
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            fence.active_gen = 0;
            fence.rescan_needed = false;
        }
        self.startup_recovery_error.store(false, Ordering::SeqCst);
        self.recovery_cancel_notify.notify_waiters();
        self.startup_replay_done.notify_waiters();
    }

    /// Spawn bounded chunked recovery for a previously fenced generation `recovery_gen` of
    /// `phone_id`, keeping live webhook intake fenced (`503 Retry-After: 5`) until every
    /// pre-existing pending row has been handed off cleanly (or superseded by a newer transition).
    pub fn spawn_fenced_recovery(&self, phone_id: &str, initial_pending: usize, recovery_gen: u64) {
        if self.recovery_generation.load(Ordering::SeqCst) != recovery_gen {
            return;
        }
        tracing::info!(
            pending_count = initial_pending,
            recovery_gen,
            chunk_size = STARTUP_REPLAY_CHUNK_SIZE,
            "Starting bounded background recovery for pending SQLite webhook messages"
        );
        let dispatcher = self.clone();
        let owner = phone_id.to_owned();
        tokio::spawn(async move {
            match dispatcher
                .resume_pending_chunked(&owner, true, Some(recovery_gen))
                .await
            {
                Ok(_) if dispatcher.is_recovery_superseded(Some(recovery_gen)) => {
                    // Superseded by a newer mode/owner transition: never touch the newer fence!
                }
                Ok(_) => {
                    // Fence was already atomically closed inside `resume_pending_chunked` (unless
                    // shutdown kept it raised fail-closed); wake any waiters cleanly.
                    dispatcher.startup_replay_done.notify_waiters();
                }
                Err(err) => {
                    if !dispatcher.is_recovery_superseded(Some(recovery_gen)) {
                        tracing::error!(
                            error = %err,
                            recovery_gen,
                            "Background startup inbox recovery halted fail-closed"
                        );
                        dispatcher
                            .startup_recovery_error
                            .store(true, Ordering::SeqCst);
                    }
                }
            }
        });
    }

    /// Validate unowned legacy rows fail-closed, then kick off bounded chunked startup replay in
    /// the background so HTTP `/health` serves immediately without loading the full backlog upfront.
    /// Keeps live intake fenced and retries with backoff if a chunk read fails, only releasing the
    /// intake fence once the entire backlog has been handed off cleanly.
    pub async fn start_background_recovery(
        &self,
        phone_id: &str,
    ) -> Result<usize, crate::storage::StorageError> {
        let initial_pending = self.inspect_live_recovery_pending(phone_id).await?;
        if initial_pending == 0 {
            return Ok(0);
        }
        let recovery_gen = self.raise_recovery_fence();
        self.spawn_fenced_recovery(phone_id, initial_pending, recovery_gen);
        Ok(initial_pending)
    }

    async fn resume_pending_chunked(
        &self,
        phone_id: &str,
        retry_chunk_errors: bool,
        expected_gen: Option<u64>,
    ) -> Result<usize, crate::storage::StorageError> {
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut after_rowid = 0i64;
        let mut total_resumed = 0usize;
        let mut backoff = self.recovery_retry_base;
        // Preserve per-sender FIFO order for senders that currently have an active in-flight row:
        // later rows for the same sender are queued behind its active head until that head clears.
        let mut deferred_by_sender: HashMap<String, VecDeque<String>> = HashMap::new();

        'rescan: loop {
            loop {
                if *shutdown_rx.borrow() || self.is_recovery_superseded(expected_gen) {
                    return Ok(total_resumed);
                }
                let chunk = match self
                    .storage
                    .load_pending_messages_chunk(phone_id, after_rowid, STARTUP_REPLAY_CHUNK_SIZE)
                    .await
                {
                    Ok(rows) => {
                        if !self.is_recovery_superseded(expected_gen) {
                            self.startup_recovery_error.store(false, Ordering::SeqCst);
                        }
                        backoff = self.recovery_retry_base;
                        rows
                    }
                    Err(err) if retry_chunk_errors => {
                        if !self.is_recovery_superseded(expected_gen) {
                            self.startup_recovery_error.store(true, Ordering::SeqCst);
                        }
                        tracing::error!(
                            error = %err,
                            after_rowid,
                            retry_ms = backoff.as_millis() as u64,
                            "Startup inbox chunk read failed; keeping intake fenced and retrying"
                        );
                        let cancel_notified = self.recovery_cancel_notify.notified();
                        if self.is_recovery_superseded(expected_gen) {
                            return Ok(total_resumed);
                        }
                        tokio::select! {
                            biased;
                            _ = wait_for_shutdown(&mut shutdown_rx) => return Ok(total_resumed),
                            _ = cancel_notified => {
                                if self.is_recovery_superseded(expected_gen) {
                                    return Ok(total_resumed);
                                }
                            }
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = backoff.saturating_mul(2).min(MAX_RECOVERY_RETRY_BACKOFF);
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                if chunk.is_empty() {
                    break;
                }
                for (rowid, msg) in chunk {
                    after_rowid = rowid;
                    if let Some(queue) = deferred_by_sender.get_mut(&msg.sender) {
                        queue.push_back(msg.message_id);
                        continue;
                    }
                    match self
                        .recover_single_pending_row(
                            phone_id,
                            &msg.sender,
                            &msg.message_id,
                            retry_chunk_errors,
                            &mut shutdown_rx,
                            expected_gen,
                        )
                        .await?
                    {
                        SingleRowRecoveryOutcome::Dispatched
                        | SingleRowRecoveryOutcome::DeferredToHalted => {
                            total_resumed += 1;
                        }
                        SingleRowRecoveryOutcome::AlreadyFinished => {}
                        SingleRowRecoveryOutcome::AlreadyActive => {
                            deferred_by_sender
                                .entry(msg.sender)
                                .or_default()
                                .push_back(msg.message_id);
                        }
                        SingleRowRecoveryOutcome::Cancelled => {
                            return Ok(total_resumed);
                        }
                    }
                }
            }

            // Drain any senders deferred behind an active in-flight worker strictly head-first so
            // no later command for a sender can overtake an earlier active or deferred command.
            while !deferred_by_sender.is_empty() {
                if *shutdown_rx.borrow() || self.is_recovery_superseded(expected_gen) {
                    return Ok(total_resumed);
                }

                let active_notified = self.active_msg_done.notified();
                let cancel_notified = self.recovery_cancel_notify.notified();

                let ready_senders: Vec<String> = {
                    let active = self
                        .active_message_ids
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    deferred_by_sender
                        .iter()
                        .filter_map(|(sender, queue)| {
                            let head = queue.front()?;
                            (!active.contains(head)).then(|| sender.clone())
                        })
                        .collect()
                };

                if ready_senders.is_empty() {
                    if self.is_recovery_superseded(expected_gen) {
                        return Ok(total_resumed);
                    }
                    tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown_rx) => return Ok(total_resumed),
                        _ = cancel_notified => {
                            if self.is_recovery_superseded(expected_gen) {
                                return Ok(total_resumed);
                            }
                        }
                        _ = active_notified => {}
                    }
                    continue;
                }

                for sender in ready_senders {
                    while let Some(msg_id) = deferred_by_sender
                        .get(&sender)
                        .and_then(|q| q.front().cloned())
                    {
                        match self
                            .recover_single_pending_row(
                                phone_id,
                                &sender,
                                &msg_id,
                                retry_chunk_errors,
                                &mut shutdown_rx,
                                expected_gen,
                            )
                            .await?
                        {
                            SingleRowRecoveryOutcome::Dispatched
                            | SingleRowRecoveryOutcome::DeferredToHalted => {
                                total_resumed += 1;
                                if let Some(q) = deferred_by_sender.get_mut(&sender) {
                                    q.pop_front();
                                }
                            }
                            SingleRowRecoveryOutcome::AlreadyFinished => {
                                if let Some(q) = deferred_by_sender.get_mut(&sender) {
                                    q.pop_front();
                                }
                            }
                            SingleRowRecoveryOutcome::AlreadyActive => {
                                // Still active; wait before advancing past this sender's head.
                                break;
                            }
                            SingleRowRecoveryOutcome::Cancelled => {
                                return Ok(total_resumed);
                            }
                        }
                    }
                    if deferred_by_sender
                        .get(&sender)
                        .is_some_and(VecDeque::is_empty)
                    {
                        deferred_by_sender.remove(&sender);
                    }
                }
            }

            // Atomically check `rescan_needed` and close `active_gen` under the single
            // `recovery_fence` mutex so a live webhook deferring right before fence closure
            // ALWAYS forces another rescan, and a webhook arriving right after fence closure
            // ALWAYS dispatches live immediately.
            let should_rescan = {
                let mut fence = self
                    .recovery_fence
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if self.is_recovery_superseded(expected_gen) || *shutdown_rx.borrow() {
                    false
                } else if fence.rescan_needed {
                    fence.rescan_needed = false;
                    true
                } else {
                    if expected_gen.is_none_or(|g| fence.active_gen == g) {
                        fence.active_gen = 0;
                        self.startup_recovery_error.store(false, Ordering::SeqCst);
                    }
                    false
                }
            };
            if should_rescan {
                // Reset cursor to 0 because SQLite can reuse pruned implicit rowids;
                // `active_message_ids` + `load_pending_message_by_id` guarantee zero duplicates.
                after_rowid = 0;
                continue 'rescan;
            }
            break 'rescan;
        }

        Ok(total_resumed)
    }

    /// Wait until all tracked webhook workers complete, or until `timeout` elapses.
    pub async fn drain(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.drained.notified();
            if self.in_flight.load(Ordering::SeqCst) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.in_flight.load(Ordering::SeqCst) == 0;
            }
        }
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            return;
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub bot: Arc<BotEngine>,
    pub simulator_bot: Arc<BotEngine>,
    pub catalog: Arc<CatalogStore>,
    pub storage: StateStore,
    pub transport_kind: TransportKind,
    pub dispatcher: WebhookDispatcher,
    pub studio: Arc<StudioRuntime>,
    pub webhook_ingress_limiter: KeyedLimiter,
    pub webhook_auth_fail_limiter: FailurePenaltyLimiter,
    pub webhook_ingress_semaphore: Arc<Semaphore>,
    pub simulator_limiter: KeyedLimiter,
    pub simulator_global_limiter: KeyedLimiter,
    pub started_at: Instant,
}

/// Build the Axum application router with fail-closed webhook security and optional web studio.
pub fn build_router(state: AppState) -> Router {
    let mut router = Router::new().route("/health", get(health_handler)).route(
        "/webhook",
        get(verify_webhook_handler)
            .post(receive_webhook_handler)
            .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
    );

    if state.config.simulator_enabled {
        router = router
            .route("/", get(simulator_html_handler))
            .route("/assets/simulator.css", get(simulator_css_handler))
            .route("/assets/simulator.js", get(simulator_js_handler))
            .route("/api/catalog", get(catalog_preview_handler))
            .route(
                "/api/simulate",
                post(simulate_handler).layer(DefaultBodyLimit::max(MAX_SIMULATOR_BODY_BYTES)),
            )
            .merge(studio_routes());
    }

    router
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &axum::http::Request<_>| {
                // Log ONLY method and path (never query string or auth/signature headers).
                tracing::info_span!(
                    "http_request",
                    method = %request.method(),
                    path = %request.uri().path(),
                )
            }),
        )
        .with_state(state)
}

/// Constant-time token verification that does not leak token length.
pub fn verify_token_constant_time(provided: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let a = Sha256::digest(provided.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    bool::from(a.ct_eq(&b))
}

fn parse_signature_header(signature_header: Option<&str>) -> Option<[u8; 32]> {
    let hex_sig = signature_header?.strip_prefix("sha256=")?;
    let decoded = hex::decode(hex_sig).ok()?;
    decoded.try_into().ok()
}

/// Constant-time Meta `X-Hub-Signature-256` HMAC-SHA256 verification over raw body bytes.
pub fn verify_webhook_signature(
    secret: &str,
    signature_header: Option<&str>,
    raw_body: &[u8],
) -> bool {
    if secret.is_empty() {
        return false;
    }
    let Some(provided_bytes) = parse_signature_header(signature_header) else {
        return false;
    };

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(raw_body);
    let expected = mac.finalize().into_bytes();

    bool::from(expected.as_slice().ct_eq(&provided_bytes))
}

pub(crate) fn extract_client_ip(
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
    trust_proxy_headers: bool,
    client_ip_header: Option<&str>,
) -> String {
    if trust_proxy_headers {
        let header_ip = match client_ip_header {
            Some(name) if name != "x-forwarded-for" => headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .and_then(|s| s.parse::<IpAddr>().ok()),
            _ => headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.rsplit(',').next())
                .map(str::trim)
                .and_then(|s| s.parse::<IpAddr>().ok()),
        };
        if let Some(ip) = header_ip {
            return ip.to_string();
        }
    }

    peer_addr
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|| "local".to_owned())
}

/// Helper to compute a Meta-compatible `sha256=<hex>` HMAC signature (used by tests/tools).
pub fn sign_webhook_body(secret: &str, raw_body: &[u8]) -> String {
    // INFALLIBLE: HMAC-SHA256 accepts keys of any length per RFC 2104.
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA256 accepts keys of any length");
    mac.update(raw_body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[derive(Serialize)]
struct WebhookInboxHealth {
    replaying: bool,
    halted_senders: usize,
    pending_messages: Option<usize>,
    foreign_pending_messages: Option<usize>,
    failed_messages: Option<usize>,
}

#[derive(Serialize)]
struct AiHealthSummary {
    enabled: bool,
    active: bool,
    model: String,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    mode: &'static str,
    transport: &'static str,
    catalog_mode: &'static str,
    uptime_secs: u64,
    inbox: WebhookInboxHealth,
    catalog: CatalogHealth,
    ai: AiHealthSummary,
}

async fn health_handler(State(state): State<AppState>) -> Response {
    let catalog = state.catalog.health_snapshot().await;
    let halted_senders = state.dispatcher.halted_sender_count();
    let pending_messages = state.storage.count_pending_messages().await.ok();
    let effective_transport = state.studio.settings.effective_transport_kind();
    let wa_snap = state.studio.settings.whatsapp_snapshot();
    let ai_snap = state.studio.settings.ai_snapshot();
    let foreign_pending_messages = if effective_transport == TransportKind::MetaCloud
        && let Some(active_phone_id) = wa_snap.phone_id.as_deref()
    {
        state
            .storage
            .count_foreign_pending_messages(active_phone_id)
            .await
            .ok()
    } else {
        Some(0)
    };
    let failed_messages = state.storage.count_failed_messages().await.ok();
    let degraded = (state.config.run_mode == RunMode::Production
        && effective_transport == TransportKind::DryRun
        && !state.config.allow_dry_run_transport)
        || halted_senders > 0
        || state.dispatcher.has_startup_recovery_error()
        || pending_messages.is_none()
        || foreign_pending_messages.is_none_or(|n| n > 0);

    let status_code = if degraded {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };

    (
        status_code,
        Json(HealthResponse {
            status: if degraded { "degraded" } else { "ok" },
            version: env!("CARGO_PKG_VERSION"),
            mode: state.config.run_mode.as_str(),
            transport: effective_transport.as_str(),
            catalog_mode: state.bot.default_reply_mode().as_str(),
            uptime_secs: state.started_at.elapsed().as_secs(),
            inbox: WebhookInboxHealth {
                replaying: state.dispatcher.is_startup_replaying(),
                halted_senders,
                pending_messages,
                foreign_pending_messages,
                failed_messages,
            },
            catalog,
            ai: AiHealthSummary {
                enabled: ai_snap.enabled,
                active: ai_snap.is_active(),
                model: ai_snap.model,
            },
        }),
    )
        .into_response()
}

#[derive(Deserialize)]
struct WebhookVerifyQuery {
    #[serde(rename = "hub.mode")]
    mode: Option<String>,
    #[serde(rename = "hub.verify_token")]
    verify_token: Option<String>,
    #[serde(rename = "hub.challenge")]
    challenge: Option<String>,
}

async fn verify_webhook_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Query(query): Query<WebhookVerifyQuery>,
) -> Response {
    let client_ip = extract_client_ip(
        &headers,
        extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0),
        state.config.trust_proxy_headers,
        state.config.client_ip_header.as_deref(),
    );
    if state.webhook_auth_fail_limiter.is_blocked(&client_ip)
        || !state.webhook_ingress_limiter.check(&client_ip)
    {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }

    let wa_snap = state.studio.settings.whatsapp_snapshot();
    let Some(expected_token) = wa_snap.verify_token.as_ref() else {
        tracing::warn!("Rejected GET /webhook because VERIFY_TOKEN is not configured");
        state.webhook_auth_fail_limiter.record_failure(&client_ip);
        return StatusCode::FORBIDDEN.into_response();
    };

    let mode_ok = query.mode.as_deref() == Some("subscribe");
    let token_ok = query
        .verify_token
        .as_deref()
        .is_some_and(|t| verify_token_constant_time(t, expected_token.expose()));
    let Some(challenge) = query.challenge.filter(|c| !c.is_empty()) else {
        state.webhook_auth_fail_limiter.record_failure(&client_ip);
        return StatusCode::FORBIDDEN.into_response();
    };

    if mode_ok && token_ok {
        tracing::info!("Meta webhook verified");
        state.webhook_auth_fail_limiter.record_verified(&client_ip);
        let mut resp = (StatusCode::OK, challenge).into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        resp.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        resp
    } else {
        tracing::warn!("Webhook verification failed");
        state.webhook_auth_fail_limiter.record_failure(&client_ip);
        StatusCode::FORBIDDEN.into_response()
    }
}

#[derive(Debug, Deserialize)]
pub struct WebhookPayload {
    #[serde(default)]
    pub entry: Vec<WebhookEntry>,
}

#[derive(Debug, Deserialize)]
pub struct WebhookEntry {
    #[serde(default)]
    pub changes: Vec<WebhookChange>,
}

#[derive(Debug, Deserialize)]
pub struct WebhookChange {
    pub value: Option<WebhookValue>,
}

#[derive(Debug, Deserialize)]
pub struct WebhookValue {
    pub metadata: Option<WebhookMetadata>,
    #[serde(default)]
    pub messages: Vec<IncomingMessage>,
}

#[derive(Debug, Deserialize)]
pub struct WebhookMetadata {
    pub phone_number_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct IncomingMessage {
    pub id: Option<String>,
    pub from: Option<String>,
    #[serde(rename = "type")]
    pub msg_type: Option<String>,
    pub text: Option<IncomingText>,
}

#[derive(Debug, Deserialize)]
pub struct IncomingText {
    pub body: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExtractedMessage {
    pub id: Option<String>,
    pub destination_phone_id: Option<String>,
    pub from: String,
    pub text: String,
}

/// Extract ALL messages across ALL entries and changes (never dropping batched `messages[1..]`).
pub fn extract_messages(payload: &WebhookPayload) -> Vec<ExtractedMessage> {
    let mut out = Vec::new();
    for entry in &payload.entry {
        for change in &entry.changes {
            let Some(ref value) = change.value else {
                continue;
            };
            let dest_phone_id = value
                .metadata
                .as_ref()
                .and_then(|m| m.phone_number_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            for msg in &value.messages {
                let Some(ref from) = msg.from else {
                    continue;
                };
                if from.trim().is_empty() {
                    continue;
                }
                let text = if msg.msg_type.as_deref() == Some("text") {
                    msg.text
                        .as_ref()
                        .and_then(|t| t.body.clone())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                out.push(ExtractedMessage {
                    id: msg.id.clone().filter(|id| !id.trim().is_empty()),
                    destination_phone_id: dest_phone_id.clone(),
                    from: from.clone(),
                    text,
                });
            }
        }
    }
    out
}

async fn receive_webhook_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client_ip = extract_client_ip(
        &headers,
        extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0),
        state.config.trust_proxy_headers,
        state.config.client_ip_header.as_deref(),
    );

    // Pre-authentication protection BEFORE buffering body bytes or running HMAC:
    // - Per-IP failed-auth penalty rejects repeat invalid callers immediately without impacting Meta.
    // - High-ceiling per-IP ingress limiter + in-flight concurrency cap bound pre-auth work without
    //   applying single-customer quotas to Meta's shared egress IPs.
    if state.webhook_auth_fail_limiter.is_blocked(&client_ip)
        || !state.webhook_ingress_limiter.check(&client_ip)
    {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }

    let Ok(_ingress_permit) = state.webhook_ingress_semaphore.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };

    if state
        .studio
        .settings
        .whatsapp_snapshot()
        .app_secret
        .is_none()
    {
        tracing::warn!("Rejected POST /webhook because APP_SECRET is not configured");
        state.webhook_auth_fail_limiter.record_failure(&client_ip);
        return StatusCode::FORBIDDEN.into_response();
    }

    let sig_header = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());

    // Reject missing or syntactically malformed signatures BEFORE reading any request body bytes.
    if parse_signature_header(sig_header).is_none() {
        tracing::warn!("Webhook rejected before body read due to missing or malformed signature");
        state.webhook_auth_fail_limiter.record_failure(&client_ip);
        return StatusCode::FORBIDDEN.into_response();
    }

    let raw_body = match tokio::time::timeout(
        WEBHOOK_BODY_READ_TIMEOUT,
        axum::body::to_bytes(body, MAX_WEBHOOK_BODY_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err)) => {
            state.webhook_auth_fail_limiter.record_failure(&client_ip);
            if err.to_string().contains("length limit") {
                return StatusCode::PAYLOAD_TOO_LARGE.into_response();
            }
            return StatusCode::BAD_REQUEST.into_response();
        }
        Err(_) => {
            tracing::warn!("Timed out reading webhook request body");
            state.webhook_auth_fail_limiter.record_failure(&client_ip);
            return StatusCode::REQUEST_TIMEOUT.into_response();
        }
    };

    // Bind HMAC authorization, live transport readiness, and destination phone_id ownership to
    // ONE post-body authoritative snapshot so an event signed under an incomplete dry-run or
    // superseded configuration can never be admitted under a newly activated business number.
    let live_snap = state.studio.settings.whatsapp_snapshot();
    let Some(live_app_secret) = live_snap.app_secret.as_ref() else {
        tracing::warn!("Rejected POST /webhook because APP_SECRET is not configured");
        state.webhook_auth_fail_limiter.record_failure(&client_ip);
        return StatusCode::FORBIDDEN.into_response();
    };

    if !verify_webhook_signature(live_app_secret.expose(), sig_header, &raw_body) {
        tracing::warn!("Webhook signature verification failed");
        state.webhook_auth_fail_limiter.record_failure(&client_ip);
        return StatusCode::FORBIDDEN.into_response();
    }

    state.webhook_auth_fail_limiter.record_verified(&client_ip);
    drop(_ingress_permit);

    // Refuse live webhook intake before persisting to SQLite when transport cannot deliver or
    // when no verified owning phone_id is active.
    if state.studio.settings.effective_transport_kind() != TransportKind::MetaCloud
        || live_snap.effective_transport_kind() != TransportKind::MetaCloud
    {
        tracing::warn!("Rejected POST /webhook because active transport is dry_run (non-delivery)");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let Some(expected_phone_id) = live_snap.phone_id.as_deref().filter(|s| !s.is_empty()) else {
        tracing::warn!("Rejected POST /webhook because active PHONE_ID is missing");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };

    // Fence live intake briefly while chunked startup/runtime recovery loads pre-existing pending
    // rows so new messages cannot overtake crash-recovery rows in per-sender FIFO order.
    if state.dispatcher.is_startup_replaying() {
        tracing::warn!(
            "Deferring POST /webhook with 503 while background startup inbox recovery is active"
        );
        let mut resp = StatusCode::SERVICE_UNAVAILABLE.into_response();
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        return resp;
    }

    let payload: WebhookPayload = match serde_json::from_slice(&raw_body) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(error = %err, "Malformed JSON in signed webhook payload");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    let messages = extract_messages(&payload);
    for msg in messages {
        // Enforce strict destination ownership: only accept events whose Meta
        // `metadata.phone_number_id` explicitly matches the active live business phone_id.
        let owner_phone_id = match msg.destination_phone_id.as_deref() {
            Some(actual) if actual == expected_phone_id => expected_phone_id,
            Some(actual) => {
                tracing::warn!(
                    expected_phone_id,
                    actual_phone_id = actual,
                    "Ignoring webhook event addressed to a different WhatsApp business phone_number_id"
                );
                continue;
            }
            None => {
                tracing::warn!(
                    expected_phone_id,
                    "Ignoring webhook event missing metadata.phone_number_id"
                );
                continue;
            }
        };

        let msg_id_for_log = msg.id.clone();
        match state
            .dispatcher
            .enqueue_and_dispatch(
                msg.id,
                owner_phone_id,
                msg.from,
                msg.text,
                MESSAGE_DEDUP_TTL_SECS,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(
                    message_id = msg_id_for_log.as_deref().unwrap_or(""),
                    "Skipping duplicate retried message"
                );
            }
            Err(
                err @ (crate::storage::StorageError::InboxFull(_)
                | crate::storage::StorageError::SenderInboxFull(_)
                | crate::storage::StorageError::RecoveryFenced),
            ) => {
                tracing::warn!(
                    error = %err,
                    "Webhook inbox backpressure or recovery fence active; asking Meta to retry"
                );
                let mut resp = StatusCode::SERVICE_UNAVAILABLE.into_response();
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
                return resp;
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "Failed to persist pending webhook message; asking Meta to retry"
                );
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        }
    }

    // Acknowledge Meta immediately (<5ms) after durable SQLite enqueue and worker handoff.
    StatusCode::OK.into_response()
}

fn with_security_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SIMULATOR_CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

async fn simulator_html_handler() -> Response {
    let mut resp = (StatusCode::OK, SIMULATOR_HTML).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    with_security_headers(resp)
}

async fn simulator_css_handler() -> Response {
    let mut resp = (StatusCode::OK, SIMULATOR_CSS).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

async fn simulator_js_handler() -> Response {
    let mut resp = (StatusCode::OK, SIMULATOR_JS).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/javascript; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[derive(Serialize)]
struct CatalogPreviewResponse {
    shop_name: String,
    mode: &'static str,
    catalog_mode: &'static str,
    total_items: usize,
    items: Vec<Product>,
}

async fn catalog_preview_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    // When Studio is enabled in Production mode, gate managed catalog reads behind the exact
    // same ADMIN_DASHBOARD_TOKEN boundary as Studio management routes so anonymous callers cannot
    // inspect merchant-managed SQLite inventory or shop settings.
    if state.config.run_mode == crate::config::RunMode::Production
        && let Err(resp) = crate::studio::authorize_studio_read(&state, &extensions, &headers)
    {
        return resp;
    }

    let shop_name = state.studio.settings.whatsapp_snapshot().shop_name;
    match state.catalog.fetch_catalog().await {
        Ok(outcome) => {
            let items: Vec<Product> = outcome.products.iter().take(50).cloned().collect();
            Json(CatalogPreviewResponse {
                shop_name,
                mode: state.config.run_mode.as_str(),
                catalog_mode: state.bot.default_reply_mode().as_str(),
                total_items: outcome.products.len(),
                items,
            })
            .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "Failed to load catalog for simulator preview");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "Catalog is temporarily unavailable. Please try again." })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct SimulateRequest {
    #[serde(default)]
    session_id: String,
    message: String,
    #[serde(default)]
    reply_mode: Option<String>,
    #[serde(default)]
    custom_csv: Option<String>,
}

#[derive(Debug, Serialize)]
struct SimulatedReplyView {
    reply: OutboundReply,
    meta_wire_json: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct SimulateResponse {
    session_id: String,
    language: Lang,
    reply_mode: &'static str,
    rate_limited: bool,
    matched_count: usize,
    catalog_count: usize,
    ai_used: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ai_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ai_fallback_reason: Option<String>,
    replies: Vec<SimulatedReplyView>,
}

async fn simulate_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(req): Json<SimulateRequest>,
) -> Response {
    // Global ceiling prevents X-Forwarded-For spoofing from bypassing simulator throttling.
    if !state.simulator_global_limiter.check("global") {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(
                serde_json::json!({ "error": "Simulator is busy. Please try again in a moment." }),
            ),
        )
            .into_response();
    }

    let client_key = extract_client_ip(
        &headers,
        extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0),
        state.config.trust_proxy_headers,
        state.config.client_ip_header.as_deref(),
    );

    if !state.simulator_limiter.check(&client_key) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({ "error": "Simulator rate limit exceeded. Please wait a moment." })),
        )
            .into_response();
    }

    let clean_session: String = req
        .session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    let session_id = if clean_session.is_empty() {
        "demo-session".to_owned()
    } else {
        clean_session
    };
    let sender_key = format!("sim:{session_id}");

    let mode_override = match req.reply_mode.as_deref() {
        Some("native_meta") => Some(ReplyMode::NativeMeta {
            catalog_id: state
                .studio
                .settings
                .whatsapp_snapshot()
                .catalog_id
                .unwrap_or_else(|| "demo_catalog_id".to_owned()),
        }),
        Some("text_card") => Some(ReplyMode::TextCard),
        _ => None,
    };

    let parsed_custom_catalog = match req.custom_csv.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => match parse_catalog_csv(raw) {
            Ok(items) => Some(items),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response();
            }
        },
        _ => None,
    };

    if state.config.run_mode == crate::config::RunMode::Production
        && parsed_custom_catalog.is_none()
        && let Err(resp) = crate::studio::authorize_studio_read(&state, &extensions, &headers)
    {
        return resp;
    }

    // Only Studio-authorized admins (valid ADMIN_DASHBOARD_TOKEN + same-origin CSRF check) may
    // trigger external Gemini API calls from the public simulator endpoint, and those calls share
    // the exact Studio `test_action_limiter` (12/min per IP) bucket with `POST /api/ai/test`.
    let allow_ai = crate::studio::is_studio_admin_authorized(&state, &extensions, &headers);
    let external_ai_quota =
        allow_ai.then_some((&state.studio.test_action_limiter, client_key.as_str()));
    let mem_transport = MemoryTransport::new();
    let outcome = state
        .simulator_bot
        .handle_message_for_owner_with_ai(
            None,
            &sender_key,
            &req.message,
            &mem_transport,
            mode_override,
            parsed_custom_catalog.as_deref(),
            DispatchContext::Simulated,
            allow_ai,
            external_ai_quota,
        )
        .await;

    // Defense in depth: return ONLY replies addressed to this simulated caller.
    let replies = mem_transport
        .take_replies()
        .into_iter()
        .filter(|reply| reply.recipient() == sender_key)
        .map(|reply| {
            let meta_wire_json = reply.to_meta_json();
            SimulatedReplyView {
                reply,
                meta_wire_json,
            }
        })
        .collect();

    Json(SimulateResponse {
        session_id,
        language: outcome.language,
        reply_mode: outcome.reply_mode.as_str(),
        rate_limited: outcome.rate_limited,
        matched_count: outcome.matched_count,
        catalog_count: outcome.catalog_count,
        ai_used: outcome.ai_used,
        ai_model: outcome.ai_model,
        ai_fallback_reason: outcome.ai_fallback_reason,
        replies,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whatsapp::AdminNotifier;

    #[tokio::test]
    async fn enqueue_and_dispatch_cleans_up_intake_lock_entry_on_storage_error() {
        let tmp = tempfile::NamedTempFile::new().expect("temp db");
        let path = tmp.path().to_string_lossy().to_string();
        let storage = StateStore::open(&path).expect("open sqlite");

        // Block INSERT on processed_messages so enqueue_webhook_message returns StorageError.
        let conn = rusqlite::Connection::open(&path).expect("open control conn");
        conn.execute_batch(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON processed_messages
             BEGIN
                 SELECT RAISE(ABORT, 'simulated enqueue failure');
             END;",
        )
        .expect("create fail_insert trigger");

        let bot = Arc::new(BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(50),
            ReplyMode::TextCard,
            None,
        ));
        let transport = Arc::new(MemoryTransport::new());
        let dispatcher = WebhookDispatcher::new(bot, storage, transport.clone(), 4);

        let err = dispatcher
            .enqueue_and_dispatch(
                Some("wamid.fail.1".to_owned()),
                "phone_1",
                "919876543210".to_owned(),
                "hi".to_owned(),
                86_400,
            )
            .await
            .expect_err("enqueue must propagate storage error");
        assert!(err.to_string().contains("simulated enqueue failure"));

        assert!(
            dispatcher
                .sender_intake_locks
                .lock()
                .expect("intake lock map")
                .is_empty(),
            "failed enqueue must clean up idle sender_intake_locks entry"
        );
        assert!(
            transport.take_replies().is_empty(),
            "failed enqueue must not dispatch message"
        );
    }

    #[tokio::test]
    async fn shutdown_recovery_signal_persists_for_late_subscribers() {
        let storage = StateStore::open(":memory:").expect("open sqlite");
        let bot = Arc::new(BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(50),
            ReplyMode::TextCard,
            None,
        ));
        let dispatcher = WebhookDispatcher::new(bot, storage, Arc::new(MemoryTransport::new()), 4);

        // Call shutdown_recovery when 0 receivers exist -> send_replace(true) must persist the signal!
        dispatcher.shutdown_recovery();
        let late_rx = dispatcher.shutdown_tx.subscribe();
        assert!(
            *late_rx.borrow(),
            "late subscriber created after shutdown_recovery must observe shutdown=true"
        );
    }

    #[tokio::test]
    async fn cancelled_enqueue_future_still_dispatches_and_cleans_up() {
        let storage = StateStore::open(":memory:").expect("open sqlite");
        let bot = Arc::new(BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(50),
            ReplyMode::TextCard,
            None,
        ));
        let transport = Arc::new(MemoryTransport::new());
        let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4);

        // Drop the caller future immediately after spawning to simulate HTTP client disconnect.
        let caller = {
            let d = dispatcher.clone();
            tokio::spawn(async move {
                let _ = d
                    .enqueue_and_dispatch(
                        Some("wamid.cancel.1".to_owned()),
                        "phone_cancel",
                        "919777000111".to_owned(),
                        "hi".to_owned(),
                        86_400,
                    )
                    .await;
            })
        };
        tokio::task::yield_now().await;
        caller.abort();
        let _ = caller.await;

        assert!(dispatcher.drain(Duration::from_secs(3)).await);
        assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
        assert_eq!(
            transport.take_replies().len(),
            1,
            "detached cancel-safe admission must still dispatch committed message"
        );
        assert!(
            dispatcher
                .sender_intake_locks
                .lock()
                .expect("intake lock map")
                .is_empty()
        );
    }

    #[test]
    fn recovery_timestamp_store_preserves_pacing_on_eviction() {
        let mut store = RecoveryTimestampStore::new(1);
        let retention = Duration::from_secs(60);
        let t1 = Instant::now();
        store.record("sender_a", t1, retention);
        let t2 = Instant::now();
        store.record("sender_b", t2, retention);

        // Even though sender_a was evicted to enforce capacity=1, get("sender_a") falls back
        // conservatively to the unexpired watermark instead of returning None!
        assert!(store.per_sender.len() <= 1);
        assert!(store.get("sender_b", retention).is_some());
        assert!(
            store.get("sender_a", retention).is_some(),
            "evicted active sender must retain conservative recovery pacing watermark"
        );
    }

    #[tokio::test]
    async fn completion_write_failure_transfers_to_existing_pending_replay_without_resending() {
        let tmp = tempfile::NamedTempFile::new().expect("temp db");
        let path = tmp.path().to_string_lossy().to_string();
        let storage = StateStore::open(&path).expect("open sqlite");

        let control = rusqlite::Connection::open(&path).expect("control conn");
        control
            .execute_batch(
                "CREATE TRIGGER fail_upd_transfer BEFORE UPDATE ON processed_messages
                 BEGIN
                     SELECT RAISE(ABORT, 'transient completion write failure');
                 END;",
            )
            .expect("create trigger");

        let bot = Arc::new(BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(60),
            ReplyMode::TextCard,
            None,
        ));
        let transport = Arc::new(MemoryTransport::new());
        let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4)
            .with_recovery_retry_base(Duration::from_millis(20));

        assert!(
            storage
                .enqueue_webhook_message("wamid.xfer.1", "phone_x", "919888777666", "hi", 86_400)
                .await
                .unwrap()
        );
        // Simulate sender already halted under PendingReplay (e.g. from queue saturation) while
        // its worker is still running and about to hit a CompletionWrite failure!
        {
            let mut halted = dispatcher.halted_senders.lock().expect("halted lock");
            halted.insert(("phone_x".to_owned(), "919888777666".to_owned()), None);
        }
        {
            let d = dispatcher.clone();
            tokio::spawn(async move {
                d.recover_halted_sender(
                    "phone_x".to_owned(),
                    "919888777666".to_owned(),
                    HaltedReason::PendingReplay {
                        initial_delay: Duration::from_millis(20),
                    },
                )
                .await;
            });
        }
        {
            let mut queues = dispatcher.sender_queues.lock().expect("queues lock");
            dispatcher.insert_and_spawn_worker(
                &mut queues,
                "919888777666".to_owned(),
                vec![QueuedMessage {
                    message_id: "wamid.xfer.1".to_owned(),
                    owner_phone_id: "phone_x".to_owned(),
                    sender: "919888777666".to_owned(),
                    text: "hi".to_owned(),
                    context: DispatchContext::Recovered,
                }],
            );
        }

        // Wait until worker finishes delivering reply once and fails completion write.
        assert!(dispatcher.drain(Duration::from_secs(3)).await);
        assert_eq!(transport.snapshot().len(), 1);

        // Restore SQLite: existing recovery task must persist completion WITHOUT resending!
        control
            .execute_batch("DROP TRIGGER fail_upd_transfer;")
            .expect("drop trigger");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if dispatcher.halted_sender_count() == 0
                && storage.count_pending_messages().await.unwrap() == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(dispatcher.halted_sender_count(), 0);
        assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
        assert_eq!(
            transport.take_replies().len(),
            1,
            "transferred CompletionWrite must finalize row without resending already-delivered reply"
        );
        dispatcher.shutdown_recovery();
    }

    #[tokio::test]
    async fn predecessor_halt_atomically_transfers_successor_queue_in_fifo_order() {
        let storage = StateStore::open(":memory:").expect("sqlite");
        let bot = Arc::new(BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(60),
            ReplyMode::TextCard,
            None,
        ));
        let transport = Arc::new(MemoryTransport::new());
        let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4);

        assert!(
            storage
                .enqueue_webhook_message("wamid.succ.1", "phone_new", "919777666555", "hi", 86_400)
                .await
                .unwrap()
        );
        assert!(
            storage
                .enqueue_webhook_message(
                    "wamid.succ.2",
                    "phone_new",
                    "919777666555",
                    "hindi",
                    86_400
                )
                .await
                .unwrap()
        );

        // Pre-claim successor items (exactly as predecessor worker's channel holds them) and
        // install via `install_claimed_worker` under `sender_queues` lock.
        {
            let mut active = dispatcher.active_message_ids.lock().expect("active lock");
            assert!(active.insert("wamid.succ.1".to_owned()));
            assert!(active.insert("wamid.succ.2".to_owned()));
        }
        dispatcher.in_flight.fetch_add(2, Ordering::SeqCst);
        {
            let mut queues = dispatcher.sender_queues.lock().expect("queues lock");
            dispatcher.install_claimed_worker(
                &mut queues,
                "919777666555".to_owned(),
                vec![
                    QueuedMessage {
                        message_id: "wamid.succ.1".to_owned(),
                        owner_phone_id: "phone_new".to_owned(),
                        sender: "919777666555".to_owned(),
                        text: "hi".to_owned(),
                        context: DispatchContext::Recovered,
                    },
                    QueuedMessage {
                        message_id: "wamid.succ.2".to_owned(),
                        owner_phone_id: "phone_new".to_owned(),
                        sender: "919777666555".to_owned(),
                        text: "hindi".to_owned(),
                        context: DispatchContext::Recovered,
                    },
                ],
            );
            assert!(queues.contains_key("919777666555"));
        }

        assert!(dispatcher.drain(Duration::from_secs(3)).await);
        assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
        let replies = transport.take_replies();
        assert_eq!(replies.len(), 2);
        // Reply 0 must be English welcome ("hi"), Reply 1 must be Hindi switch ("hindi") in strict FIFO!
        let r0 = serde_json::to_string(&replies[0]).expect("json r0");
        let r1 = serde_json::to_string(&replies[1]).expect("json r1");
        assert!(r0.contains("Welcome") || r0.contains("Catalog"));
        assert!(r1.contains("हिंदी"));
        dispatcher.shutdown_recovery();
    }

    #[tokio::test]
    async fn pause_and_resume_same_owner_preserves_fifo_order_of_queued_messages() {
        use std::sync::atomic::AtomicBool;

        struct ToggleOwnerTransport {
            active: AtomicBool,
            replies: std::sync::Mutex<Vec<OutboundReply>>,
        }
        impl WhatsAppTransport for ToggleOwnerTransport {
            fn send<'a>(
                &'a self,
                reply: &'a OutboundReply,
            ) -> crate::whatsapp::BoxFuture<'a, Result<(), crate::whatsapp::TransportError>>
            {
                Box::pin(async move {
                    if !self.active.load(Ordering::SeqCst) {
                        return Err(crate::whatsapp::TransportError::LiveDeliveryPaused);
                    }
                    self.replies.lock().expect("replies").push(reply.clone());
                    Ok(())
                })
            }

            fn check_owner_active(
                &self,
                _owner_phone_id: &str,
            ) -> Result<(), crate::whatsapp::TransportError> {
                if self.active.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(crate::whatsapp::TransportError::LiveDeliveryPaused)
                }
            }
        }

        let storage = StateStore::open(":memory:").expect("sqlite");
        let bot = Arc::new(BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(60),
            ReplyMode::TextCard,
            None,
        ));
        let transport = Arc::new(ToggleOwnerTransport {
            active: AtomicBool::new(false),
            replies: std::sync::Mutex::new(Vec::new()),
        });
        let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4);

        assert!(
            storage
                .enqueue_webhook_message("wamid.fifo.1", "phone_same", "919666555444", "hi", 86_400)
                .await
                .unwrap()
        );
        assert!(
            storage
                .enqueue_webhook_message(
                    "wamid.fifo.2",
                    "phone_same",
                    "919666555444",
                    "hindi",
                    86_400
                )
                .await
                .unwrap()
        );

        // Queue [M1, M2] for the same owner while paused -> worker defers M1 AND drains M2 back
        // to SQLite instead of leaving M2 in the channel to jump ahead upon immediate resume!
        {
            let mut queues = dispatcher.sender_queues.lock().expect("queues lock");
            dispatcher.insert_and_spawn_worker(
                &mut queues,
                "919666555444".to_owned(),
                vec![
                    QueuedMessage {
                        message_id: "wamid.fifo.1".to_owned(),
                        owner_phone_id: "phone_same".to_owned(),
                        sender: "919666555444".to_owned(),
                        text: "hi".to_owned(),
                        context: DispatchContext::Live,
                    },
                    QueuedMessage {
                        message_id: "wamid.fifo.2".to_owned(),
                        owner_phone_id: "phone_same".to_owned(),
                        sender: "919666555444".to_owned(),
                        text: "hindi".to_owned(),
                        context: DispatchContext::Live,
                    },
                ],
            );
        }
        assert!(dispatcher.drain(Duration::from_secs(2)).await);
        assert_eq!(storage.count_pending_messages().await.unwrap(), 2);
        assert_eq!(transport.replies.lock().expect("replies").len(), 0);

        // Resume same owner and run recovery -> M1 MUST deliver strictly before M2!
        transport.active.store(true, Ordering::SeqCst);
        let resumed = dispatcher
            .resume_pending("phone_same")
            .await
            .expect("resume ok");
        assert_eq!(resumed, 2);
        assert!(dispatcher.drain(Duration::from_secs(3)).await);
        assert_eq!(storage.count_pending_messages().await.unwrap(), 0);

        let sent = transport.replies.lock().expect("replies").clone();
        assert_eq!(sent.len(), 2);
        let s0 = serde_json::to_string(&sent[0]).expect("s0");
        let s1 = serde_json::to_string(&sent[1]).expect("s1");
        assert!(s0.contains("Welcome") || s0.contains("Catalog"));
        assert!(s1.contains("हिंदी"));
        dispatcher.shutdown_recovery();
    }

    #[tokio::test]
    async fn pause_and_overlapping_resume_while_deferring_worker_is_active_preserves_fifo() {
        use std::sync::atomic::AtomicBool;

        struct BarrierDeferTransport {
            active: AtomicBool,
            in_send: tokio::sync::Notify,
            release_send: tokio::sync::Notify,
            replies: std::sync::Mutex<Vec<OutboundReply>>,
        }
        impl WhatsAppTransport for BarrierDeferTransport {
            fn send<'a>(
                &'a self,
                reply: &'a OutboundReply,
            ) -> crate::whatsapp::BoxFuture<'a, Result<(), crate::whatsapp::TransportError>>
            {
                Box::pin(async move {
                    if !self.active.load(Ordering::SeqCst) {
                        self.in_send.notify_one();
                        self.release_send.notified().await;
                        return Err(crate::whatsapp::TransportError::LiveDeliveryPaused);
                    }
                    self.replies.lock().expect("replies").push(reply.clone());
                    Ok(())
                })
            }

            fn check_owner_active(
                &self,
                _owner_phone_id: &str,
            ) -> Result<(), crate::whatsapp::TransportError> {
                Ok(())
            }
        }

        let storage = StateStore::open(":memory:").expect("sqlite");
        let bot = Arc::new(BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(60),
            ReplyMode::TextCard,
            None,
        ));
        let transport = Arc::new(BarrierDeferTransport {
            active: AtomicBool::new(false),
            in_send: tokio::sync::Notify::new(),
            release_send: tokio::sync::Notify::new(),
            replies: std::sync::Mutex::new(Vec::new()),
        });
        let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4)
            .with_recovery_retry_base(Duration::from_millis(15));

        assert!(
            storage
                .enqueue_webhook_message("wamid.ovl.1", "phone_ovl", "919555444333", "hi", 86_400)
                .await
                .unwrap()
        );
        assert!(
            storage
                .enqueue_webhook_message(
                    "wamid.ovl.2",
                    "phone_ovl",
                    "919555444333",
                    "hindi",
                    86_400
                )
                .await
                .unwrap()
        );

        {
            let mut queues = dispatcher.sender_queues.lock().expect("queues lock");
            dispatcher.insert_and_spawn_worker(
                &mut queues,
                "919555444333".to_owned(),
                vec![
                    QueuedMessage {
                        message_id: "wamid.ovl.1".to_owned(),
                        owner_phone_id: "phone_ovl".to_owned(),
                        sender: "919555444333".to_owned(),
                        text: "hi".to_owned(),
                        context: DispatchContext::Live,
                    },
                    QueuedMessage {
                        message_id: "wamid.ovl.2".to_owned(),
                        owner_phone_id: "phone_ovl".to_owned(),
                        sender: "919555444333".to_owned(),
                        text: "hindi".to_owned(),
                        context: DispatchContext::Live,
                    },
                ],
            );
        }

        // Wait until worker is actively mid-send on M1 (with M2 still queued behind it!), then
        // start overlapping `resume_pending` and deterministically await the checkpoint where
        // recovery observes M1 in `active_message_ids` BEFORE releasing the deferring worker!
        transport.in_send.notified().await;
        transport.active.store(true, Ordering::SeqCst);
        let overlap_observed = dispatcher.test_active_overlap_notify.notified();
        let d_resume = dispatcher.clone();
        let resume_handle = tokio::spawn(async move { d_resume.resume_pending("phone_ovl").await });
        overlap_observed.await;
        transport.release_send.notify_one();

        let resumed = resume_handle
            .await
            .expect("join resume")
            .expect("resume ok");
        assert!(resumed >= 2);
        assert!(dispatcher.drain(Duration::from_secs(3)).await);
        assert_eq!(storage.count_pending_messages().await.unwrap(), 0);

        let sent = transport.replies.lock().expect("replies").clone();
        assert_eq!(sent.len(), 2);
        let s0 = serde_json::to_string(&sent[0]).expect("s0");
        let s1 = serde_json::to_string(&sent[1]).expect("s1");
        assert!(s0.contains("Welcome") || s0.contains("Catalog"));
        assert!(s1.contains("हिंदी"));
        dispatcher.shutdown_recovery();
    }
}
