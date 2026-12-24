use std::sync::Arc;
use std::time::Instant;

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
use tokio::sync::Semaphore;
use tower_http::trace::TraceLayer;

use crate::bot::BotEngine;
use crate::catalog::{CatalogHealth, CatalogStore, Product, parse_catalog_csv};
use crate::config::Config;
use crate::i18n::Lang;
use crate::rate_limit::KeyedLimiter;
use crate::storage::StateStore;
use crate::whatsapp::{MemoryTransport, OutboundReply, ReplyMode, WhatsAppTransport};

type HmacSha256 = Hmac<Sha256>;

const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;
const MAX_SIMULATOR_BODY_BYTES: usize = 256 * 1024;
const MESSAGE_DEDUP_TTL_SECS: i64 = 86_400;

const SIMULATOR_HTML: &str = include_str!("../assets/simulator.html");
const SIMULATOR_CSS: &str = include_str!("../assets/simulator.css");
const SIMULATOR_JS: &str = include_str!("../assets/simulator.js");

const SIMULATOR_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' https: data:; base-uri 'none'; frame-ancestors 'none'";

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub bot: Arc<BotEngine>,
    pub catalog: Arc<CatalogStore>,
    pub storage: StateStore,
    pub transport: Arc<dyn WhatsAppTransport>,
    pub simulator_limiter: KeyedLimiter,
    pub simulator_global_limiter: KeyedLimiter,
    pub webhook_semaphore: Arc<Semaphore>,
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
                // Log ONLY method and path (never query string or auth/signature headers!).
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
    catalog_mode: &'static str,
    uptime_secs: u64,
    catalog: CatalogHealth,
}

async fn health_handler(State(state): State<AppState>) -> Json<HealthResponse> {
    let catalog = state.catalog.health_snapshot().await;
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        mode: state.config.run_mode.as_str(),
        catalog_mode: state.bot.default_reply_mode().as_str(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        catalog,
    })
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
    #[serde(default)]
    pub messages: Vec<IncomingMessage>,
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

    let payload: WebhookPayload = match serde_json::from_slice(&raw_body) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(error = %err, "Malformed JSON in signed webhook payload");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    let messages = extract_messages(&payload);
    for msg in messages {
        if let Some(ref msg_id) = msg.id {
            match state
                .storage
                .claim_message_id(msg_id, MESSAGE_DEDUP_TTL_SECS)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::debug!(message_id = %msg_id, "Skipping duplicate retried message");
                    continue;
                }
                Err(err) => {
                    tracing::error!(error = %err, "Dedup storage error; proceeding with message");
                }
            }
        }

        let bot = Arc::clone(&state.bot);
        let transport = Arc::clone(&state.transport);
        let sem = Arc::clone(&state.webhook_semaphore);
        tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let _ = bot
                .handle_message(&msg.from, &msg.text, transport.as_ref(), None, None)
                .await;
        });
    }

    // Acknowledge Meta immediately (<5ms) after signature verification & enqueueing.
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
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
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
        .bot
        .handle_message(
            &sender_key,
            &req.message,
            &mem_transport,
            mode_override,
            parsed_custom_catalog.as_deref(),
        )
        .await;

    let replies = mem_transport
        .take_replies()
        .into_iter()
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
