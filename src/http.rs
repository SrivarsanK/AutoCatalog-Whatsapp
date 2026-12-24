use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore, mpsc};
use tower_http::trace::TraceLayer;

use crate::bot::{BotEngine, DispatchContext};
use crate::catalog::{CatalogHealth, CatalogStore, Product, parse_catalog_csv};
use crate::config::{Config, RunMode};
use crate::i18n::Lang;
use crate::rate_limit::KeyedLimiter;
use crate::storage::StateStore;
use crate::whatsapp::{
    MemoryTransport, OutboundReply, ReplyMode, TransportKind, WhatsAppTransport,
};

type HmacSha256 = Hmac<Sha256>;

const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;
const MAX_SIMULATOR_BODY_BYTES: usize = 256 * 1024;
const MESSAGE_DEDUP_TTL_SECS: i64 = 86_400;

const SIMULATOR_HTML: &str = include_str!("../assets/simulator.html");
const SIMULATOR_CSS: &str = include_str!("../assets/simulator.css");
const SIMULATOR_JS: &str = include_str!("../assets/simulator.js");

const SIMULATOR_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' https: data:; base-uri 'none'; frame-ancestors 'none'";

const COMPLETION_RETRY_BACKOFFS_MS: [u64; 3] = [50, 150, 300];

#[derive(Debug, Clone)]
struct QueuedMessage {
    message_id: Option<String>,
    sender: String,
    text: String,
    context: DispatchContext,
}

/// Ordered per-sender webhook dispatcher with cross-sender bounded concurrency,
/// durable SQLite `pending -> completed` recovery, and graceful shutdown draining.
///
/// Inbox contract: once a message finishes handling (including Meta Cloud transport retries
/// and localized fallback attempts), it is marked `completed` and cleared so terminal
/// recipient errors cannot trigger infinite restart loops.
#[derive(Clone)]
pub struct WebhookDispatcher {
    bot: Arc<BotEngine>,
    storage: StateStore,
    transport: Arc<dyn WhatsAppTransport>,
    semaphore: Arc<Semaphore>,
    sender_queues: Arc<StdMutex<HashMap<String, mpsc::UnboundedSender<QueuedMessage>>>>,
    sender_intake_locks: Arc<StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
    halted_senders: Arc<StdMutex<HashSet<String>>>,
    in_flight: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl WebhookDispatcher {
    pub fn new(
        bot: Arc<BotEngine>,
        storage: StateStore,
        transport: Arc<dyn WhatsAppTransport>,
        max_concurrency: usize,
    ) -> Self {
        Self {
            bot,
            storage,
            transport,
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            sender_queues: Arc::new(StdMutex::new(HashMap::new())),
            sender_intake_locks: Arc::new(StdMutex::new(HashMap::new())),
            halted_senders: Arc::new(StdMutex::new(HashSet::new())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
        }
    }

    /// Serialize SQLite inbox persistence and FIFO worker dispatch per sender so overlapping
    /// deliveries for the same customer always execute in exact committed insertion order.
    pub async fn enqueue_and_dispatch(
        &self,
        message_id: Option<String>,
        owner_phone_id: &str,
        sender: String,
        text: String,
        ttl_secs: i64,
    ) -> Result<bool, crate::storage::StorageError> {
        let sender_lock = {
            let mut locks = self
                .sender_intake_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(
                locks
                    .entry(sender.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };

        let _intake_guard = sender_lock.lock().await;

        let accepted = if let Some(ref msg_id) = message_id {
            self.storage
                .enqueue_webhook_message(msg_id, owner_phone_id, &sender, &text, ttl_secs)
                .await?
        } else {
            true
        };

        if accepted {
            self.dispatch_with_context(message_id, sender.clone(), text, DispatchContext::Live);
        }

        drop(_intake_guard);
        drop(sender_lock);

        // Clean up idle per-sender intake lock entry when no other concurrent caller holds it.
        let mut locks = self
            .sender_intake_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = locks.get(&sender)
            && Arc::strong_count(existing) == 1
        {
            locks.remove(&sender);
        }

        Ok(accepted)
    }

    /// Dispatch a live message in strict FIFO order for its sender while allowing distinct
    /// senders to process concurrently up to `max_concurrency`.
    pub fn dispatch(&self, message_id: Option<String>, sender: String, text: String) {
        self.dispatch_with_context(message_id, sender, text, DispatchContext::Live);
    }

    fn dispatch_with_context(
        &self,
        message_id: Option<String>,
        sender: String,
        text: String,
        context: DispatchContext,
    ) {
        let item = QueuedMessage {
            message_id,
            sender: sender.clone(),
            text,
            context,
        };

        let mut queues = self
            .sender_queues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // If an earlier completion write failed for this sender, defer later messages in SQLite
        // until restart recovery so newer commands can never overtake the pending row.
        {
            let halted = self
                .halted_senders
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if halted.contains(&sender) {
                tracing::warn!(
                    "Deferring message for halted sender in SQLite pending inbox until restart recovery"
                );
                return;
            }
        }

        self.in_flight.fetch_add(1, Ordering::SeqCst);

        if let Some(tx) = queues.get(&sender)
            && tx.send(item.clone()).is_ok()
        {
            return;
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<QueuedMessage>();
        let _ = tx.send(item);
        queues.insert(sender.clone(), tx);
        drop(queues);

        let dispatcher = self.clone();
        tokio::spawn(async move {
            let mut last_recovered_send: Option<Instant> = None;
            let recovery_gap = dispatcher.bot.recovery_send_interval();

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
                    break;
                };

                // Pace recovered messages from the actual completion time of the previous send
                // BEFORE acquiring a shared worker permit so sleeping never starves other senders.
                if msg.context == DispatchContext::Recovered
                    && let Some(prev) = last_recovered_send
                    && let Some(wait) = recovery_gap.checked_sub(prev.elapsed())
                {
                    tokio::time::sleep(wait).await;
                }

                let mut completion_failed = false;
                if let Ok(_permit) = Arc::clone(&dispatcher.semaphore).acquire_owned().await {
                    let _ = dispatcher
                        .bot
                        .handle_message_with_context(
                            &msg.sender,
                            &msg.text,
                            dispatcher.transport.as_ref(),
                            None,
                            None,
                            msg.context,
                        )
                        .await;
                    if msg.context == DispatchContext::Recovered {
                        last_recovered_send = Some(Instant::now());
                    }
                    if let Some(ref msg_id) = msg.message_id
                        && !dispatcher.mark_completed_with_retries(msg_id).await
                    {
                        completion_failed = true;
                    }
                }

                if completion_failed {
                    // Mark sender halted and remove its queue under lock so later live messages
                    // stay deferred in SQLite behind this pending row until restart recovery.
                    let mut dropped = 1usize;
                    {
                        let mut queues = dispatcher
                            .sender_queues
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let mut halted = dispatcher
                            .halted_senders
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        halted.insert(sender.clone());
                        queues.remove(&sender);
                        while rx.try_recv().is_ok() {
                            dropped += 1;
                        }
                    }
                    dispatcher.finish_in_flight(dropped);
                    break;
                }

                dispatcher.finish_in_flight(1);
            }
        });
    }

    async fn mark_completed_with_retries(&self, message_id: &str) -> bool {
        for (idx, delay_ms) in COMPLETION_RETRY_BACKOFFS_MS.iter().enumerate() {
            match self.storage.mark_message_completed(message_id).await {
                Ok(()) => return true,
                Err(err) => {
                    tracing::error!(
                        message_id = %message_id,
                        attempt = idx + 1,
                        error = %err,
                        "Failed to mark webhook message completed in SQLite"
                    );
                    tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                }
            }
        }
        self.storage
            .mark_message_completed(message_id)
            .await
            .is_ok()
    }

    fn finish_in_flight(&self, count: usize) {
        let prev = self.in_flight.fetch_sub(count, Ordering::SeqCst);
        if prev <= count {
            self.drained.notify_waiters();
        }
    }

    /// Resume unfinished (`status = 'pending'`) messages owned by `phone_id` in SQLite.
    /// Returns an error if SQLite cannot be read so startup fails fast instead of losing state.
    pub async fn resume_pending(
        &self,
        phone_id: &str,
    ) -> Result<usize, crate::storage::StorageError> {
        let pending = self.storage.load_pending_messages(phone_id).await?;
        let count = pending.len();
        if count > 0 {
            tracing::info!(
                pending_count = count,
                "Resuming unfinished webhook messages from SQLite"
            );
        }
        for msg in pending {
            self.dispatch_with_context(
                Some(msg.message_id),
                msg.sender,
                msg.text,
                DispatchContext::Recovered,
            );
        }
        Ok(count)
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

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub bot: Arc<BotEngine>,
    pub simulator_bot: Arc<BotEngine>,
    pub catalog: Arc<CatalogStore>,
    pub storage: StateStore,
    pub transport_kind: TransportKind,
    pub dispatcher: WebhookDispatcher,
    pub simulator_limiter: KeyedLimiter,
    pub simulator_global_limiter: KeyedLimiter,
    pub started_at: Instant,
}

/// Build the Axum application router with fail-closed webhook security and optional web simulator.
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
            );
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

/// Constant-time Meta `X-Hub-Signature-256` HMAC-SHA256 verification over raw body bytes.
pub fn verify_webhook_signature(
    secret: &str,
    signature_header: Option<&str>,
    raw_body: &[u8],
) -> bool {
    if secret.is_empty() {
        return false;
    }
    let Some(header_val) = signature_header else {
        return false;
    };
    let Some(hex_sig) = header_val.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(provided_bytes) = hex::decode(hex_sig) else {
        return false;
    };
    if provided_bytes.len() != 32 {
        return false;
    }

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(raw_body);
    let expected = mac.finalize().into_bytes();

    bool::from(expected.as_slice().ct_eq(&provided_bytes))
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
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    mode: &'static str,
    transport: &'static str,
    catalog_mode: &'static str,
    uptime_secs: u64,
    catalog: CatalogHealth,
}

async fn health_handler(State(state): State<AppState>) -> Response {
    let catalog = state.catalog.health_snapshot().await;
    let degraded = state.config.run_mode == RunMode::Production
        && state.transport_kind == TransportKind::DryRun
        && !state.config.allow_dry_run_transport;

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
            transport: state.transport_kind.as_str(),
            catalog_mode: state.bot.default_reply_mode().as_str(),
            uptime_secs: state.started_at.elapsed().as_secs(),
            catalog,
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
    Query(query): Query<WebhookVerifyQuery>,
) -> Response {
    let Some(expected_token) = state.config.verify_token.as_ref() else {
        tracing::warn!("Rejected GET /webhook because VERIFY_TOKEN is not configured");
        return StatusCode::FORBIDDEN.into_response();
    };

    let mode_ok = query.mode.as_deref() == Some("subscribe");
    let token_ok = query
        .verify_token
        .as_deref()
        .is_some_and(|t| verify_token_constant_time(t, expected_token.expose()));
    let Some(challenge) = query.challenge.filter(|c| !c.is_empty()) else {
        return StatusCode::FORBIDDEN.into_response();
    };

    if mode_ok && token_ok {
        tracing::info!("Meta webhook verified");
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
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let Some(app_secret) = state.config.app_secret.as_ref() else {
        tracing::warn!("Rejected POST /webhook because APP_SECRET is not configured");
        return StatusCode::FORBIDDEN.into_response();
    };

    let sig_header = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());

    if !verify_webhook_signature(app_secret.expose(), sig_header, &raw_body) {
        tracing::warn!("Webhook signature verification failed");
        return StatusCode::FORBIDDEN.into_response();
    }

    // Refuse live webhook intake before persisting to SQLite when transport cannot deliver
    // so non-delivery/dry-run instances never take ownership or suppress Meta retries.
    if state.transport_kind != TransportKind::MetaCloud {
        tracing::warn!("Rejected POST /webhook because active transport is dry_run (non-delivery)");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let payload: WebhookPayload = match serde_json::from_slice(&raw_body) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(error = %err, "Malformed JSON in signed webhook payload");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    let configured_phone_id = state.config.phone_id.as_deref();
    let messages = extract_messages(&payload);
    for msg in messages {
        // Enforce destination ownership: when PHONE_ID is configured, only accept events whose
        // Meta `metadata.phone_number_id` explicitly matches this server's configured business number.
        let owner_phone_id = match configured_phone_id {
            Some(expected) => match msg.destination_phone_id.as_deref() {
                Some(actual) if actual == expected => expected,
                Some(actual) => {
                    tracing::warn!(
                        expected_phone_id = expected,
                        actual_phone_id = actual,
                        "Ignoring webhook event addressed to a different WhatsApp business phone_number_id"
                    );
                    continue;
                }
                None => {
                    tracing::warn!(
                        expected_phone_id = expected,
                        "Ignoring webhook event missing metadata.phone_number_id"
                    );
                    continue;
                }
            },
            None => msg.destination_phone_id.as_deref().unwrap_or(""),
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

async fn catalog_preview_handler(State(state): State<AppState>) -> Response {
    match state.catalog.fetch_catalog().await {
        Ok(outcome) => {
            let items: Vec<Product> = outcome.products.iter().take(50).cloned().collect();
            Json(CatalogPreviewResponse {
                shop_name: state.config.shop_name.clone(),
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
    replies: Vec<SimulatedReplyView>,
}

async fn simulate_handler(
    State(state): State<AppState>,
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

    // Use the rightmost proxy-appended address when behind a single reverse proxy (Render/Fly).
    let client_key = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .unwrap_or("local-simulator");

    if !state.simulator_limiter.check(client_key) {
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
                .config
                .catalog_id
                .clone()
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

    let mem_transport = MemoryTransport::new();
    let outcome = state
        .simulator_bot
        .handle_message_with_context(
            &sender_key,
            &req.message,
            &mem_transport,
            mode_override,
            parsed_custom_catalog.as_deref(),
            DispatchContext::Simulated,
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
        replies,
    })
    .into_response()
}
