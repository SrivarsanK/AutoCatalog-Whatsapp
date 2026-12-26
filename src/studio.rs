use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;

use crate::ai::{AiAssistant, AiTestOutcome, VerifiedProductSummary};
use crate::catalog::{
    CatalogError, MAX_CATALOG_ITEMS, MAX_CSV_IMPORT_BODY_BYTES, MAX_SHEET_CSV_BYTES, Product,
    ProductInput, export_meta_commerce_csv, export_sheet_csv, fetch_sheet_csv_safe,
    parse_catalog_csv, validate_product_input,
};
use crate::config::{Config, RunMode};
use crate::http::{AppState, extract_client_ip, verify_token_constant_time};
use crate::i18n::Lang;
use crate::rate_limit::{FailurePenaltyLimiter, KeyedLimiter};
use crate::settings::{
    AiSettingsPatch, RuntimeSettings, SettingsError, WhatsAppSettingsPatch, validate_phone_number,
};
use crate::storage::{CatalogSnapshot, StorageError};
use crate::whatsapp::{TransportKind, verify_and_test_send_whatsapp_checked};

const MAX_SETTINGS_BODY_BYTES: usize = 32 * 1024;
const MAX_PRODUCT_BODY_BYTES: usize = 64 * 1024;

/// Shared runtime services for the Merchant Studio (WhatsApp Setup, Catalog CRUD, AI Assistant).
pub struct StudioRuntime {
    pub settings: Arc<RuntimeSettings>,
    pub ai: Arc<AiAssistant>,
    pub http_client: reqwest::Client,
    pub studio_limiter: KeyedLimiter,
    pub test_action_limiter: KeyedLimiter,
    pub auth_fail_limiter: FailurePenaltyLimiter,
    pub catalog_mutation_lock: AsyncMutex<()>,
    pub catalog_mutation_epoch: AtomicU64,
}

impl StudioRuntime {
    pub fn new(
        settings: Arc<RuntimeSettings>,
        ai: Arc<AiAssistant>,
        http_client: reqwest::Client,
    ) -> Arc<Self> {
        Arc::new(Self {
            settings,
            ai,
            http_client,
            studio_limiter: KeyedLimiter::per_minute(90),
            test_action_limiter: KeyedLimiter::per_minute(12),
            auth_fail_limiter: FailurePenaltyLimiter::per_minute(15),
            catalog_mutation_lock: AsyncMutex::new(()),
            catalog_mutation_epoch: AtomicU64::new(0),
        })
    }

    /// Convenience helper for unit and integration tests constructing `AppState` manually.
    pub fn for_test(config: &Config, transport_kind: TransportKind) -> Arc<Self> {
        let client = crate::build_http_client().unwrap_or_else(|_| reqwest::Client::new());
        let settings = Arc::new(RuntimeSettings::from_config_only(config, transport_kind));
        let ai = Arc::new(AiAssistant::new(
            client.clone(),
            config.gemini_api_base.clone(),
        ));
        Self::new(settings, ai, client)
    }
}

/// Mount all Studio API routes (WhatsApp Setup, Catalog Manager, AI Assistant).
pub fn studio_routes() -> Router<AppState> {
    Router::new()
        .route("/api/studio/status", get(studio_status_handler))
        .route(
            "/api/settings/whatsapp",
            get(get_whatsapp_settings_handler).put(update_whatsapp_settings_handler),
        )
        .route("/api/whatsapp/status", get(whatsapp_status_handler))
        .route(
            "/api/whatsapp/test-send",
            post(whatsapp_test_send_handler).layer(DefaultBodyLimit::max(MAX_SETTINGS_BODY_BYTES)),
        )
        .route(
            "/api/catalog/items",
            get(list_catalog_items_handler)
                .post(create_catalog_item_handler)
                .layer(DefaultBodyLimit::max(MAX_PRODUCT_BODY_BYTES)),
        )
        .route(
            "/api/catalog/items/{sku}",
            put(update_catalog_item_handler)
                .delete(delete_catalog_item_handler)
                .layer(DefaultBodyLimit::max(MAX_PRODUCT_BODY_BYTES)),
        )
        .route(
            "/api/catalog/sync-sheet",
            post(sync_sheet_handler).layer(DefaultBodyLimit::max(MAX_SETTINGS_BODY_BYTES)),
        )
        .route(
            "/api/catalog/import-csv",
            post(import_csv_handler).layer(DefaultBodyLimit::max(MAX_CSV_IMPORT_BODY_BYTES)),
        )
        .route("/api/catalog/export-meta-csv", get(export_meta_csv_handler))
        .route(
            "/api/catalog/export-sheet-csv",
            get(export_sheet_csv_handler),
        )
        .route(
            "/api/settings/ai",
            get(get_ai_settings_handler)
                .put(update_ai_settings_handler)
                .layer(DefaultBodyLimit::max(MAX_SETTINGS_BODY_BYTES)),
        )
        .route(
            "/api/ai/test",
            post(test_ai_handler).layer(DefaultBodyLimit::max(MAX_SETTINGS_BODY_BYTES)),
        )
}

#[derive(Clone, Copy)]
enum RateBucket {
    Standard,
    ExternalTest,
}

fn extract_admin_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(bearer) = auth.strip_prefix("Bearer ")
    {
        let trimmed = bearer.trim();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    headers
        .get("x-admin-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn check_csrf_fetch_metadata(headers: &HeaderMap) -> Result<(), Response> {
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        if !matches!(site, "same-origin" | "none") {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Cross-site state-changing request rejected" })),
            )
                .into_response());
        }
        return Ok(());
    }

    // Fallback Origin vs Host check for clients that omit Fetch Metadata headers.
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|o| !o.is_empty())
        && let Some(host) = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|h| !h.is_empty())
    {
        let origin_host_port = url::Url::parse(origin).ok().and_then(|u| {
            let h = u.host_str()?.to_ascii_lowercase();
            Some(match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h,
            })
        });
        if origin_host_port.as_deref() != Some(host.to_ascii_lowercase().as_str()) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Cross-origin state-changing request rejected" })),
            )
                .into_response());
        }
    }

    Ok(())
}

/// Lightweight admin check for auxiliary endpoints such as `/api/simulate` so unauthenticated
/// public visitors can never invoke paid external Gemini requests using the merchant's key.
/// Returns `true` ONLY when `ADMIN_DASHBOARD_TOKEN` is configured, same-origin CSRF checks pass,
/// and the caller supplied the matching constant-time token. Missing tokens simply return `false`
/// without penalizing normal public simulator visitors; invalid supplied tokens record a penalty.
pub(crate) fn is_studio_admin_authorized(
    state: &AppState,
    extensions: &Extensions,
    headers: &HeaderMap,
) -> bool {
    let Some(ref expected_token) = state.config.admin_dashboard_token else {
        return false;
    };
    let Some(provided) = extract_admin_token(headers) else {
        return false;
    };
    if check_csrf_fetch_metadata(headers).is_err() {
        return false;
    }
    let client_ip = extract_client_ip(
        headers,
        extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|c| c.0),
        state.config.trust_proxy_headers,
        state.config.client_ip_header.as_deref(),
    );
    if state.studio.auth_fail_limiter.is_blocked(&client_ip) {
        return false;
    }
    if verify_token_constant_time(provided, expected_token.expose()) {
        state.studio.auth_fail_limiter.record_verified(&client_ip);
        true
    } else {
        state.studio.auth_fail_limiter.record_failure(&client_ip);
        false
    }
}

/// Enforce the Studio read administrative boundary for shared catalog/simulator routes when
/// Studio is enabled in `RunMode::Production` so managed inventory is never exposed anonymously.
pub(crate) fn authorize_studio_read(
    state: &AppState,
    extensions: &Extensions,
    headers: &HeaderMap,
) -> Result<(), Response> {
    authorize_studio(state, extensions, headers, false, RateBucket::Standard)
}

/// Enforce the administrative boundary for Studio endpoints:
/// - Whenever `ADMIN_DASHBOARD_TOKEN` is set, ALL Studio endpoints (read + write) require a valid
///   constant-time verified token.
/// - When `ADMIN_DASHBOARD_TOKEN` is NOT set:
///   * In `Production` mode: ALL Studio endpoints fail closed (`403 Forbidden`).
///   * In `SimulatorOnly` mode (e.g. the public Render demo): ALL mutating and outbound
///     control-plane endpoints fail closed (`403 Forbidden`) so anonymous visitors cannot modify
///     shared catalog/settings or trigger outbound network requests; strictly masked read-only
///     views remain available for public demo exploration.
fn authorize_studio(
    state: &AppState,
    extensions: &Extensions,
    headers: &HeaderMap,
    mutating: bool,
    bucket: RateBucket,
) -> Result<(), Response> {
    if mutating {
        check_csrf_fetch_metadata(headers)?;
    }

    let client_ip = extract_client_ip(
        headers,
        extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|c| c.0),
        state.config.trust_proxy_headers,
        state.config.client_ip_header.as_deref(),
    );

    if let Some(ref expected_token) = state.config.admin_dashboard_token {
        if state.studio.auth_fail_limiter.is_blocked(&client_ip) {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "error": "Too many failed admin authentication attempts. Try again shortly." })),
            )
                .into_response());
        }
        let provided = extract_admin_token(headers);
        let ok =
            provided.is_some_and(|tok| verify_token_constant_time(tok, expected_token.expose()));
        if !ok {
            state.studio.auth_fail_limiter.record_failure(&client_ip);
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "Admin dashboard token required",
                    "auth_required": true,
                    "token_configured": true
                })),
            )
                .into_response());
        }
        state.studio.auth_fail_limiter.record_verified(&client_ip);
    } else if state.config.run_mode == RunMode::Production || mutating {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "Configure ADMIN_DASHBOARD_TOKEN on the server to authorize Studio control-plane changes",
                "auth_required": true,
                "token_configured": false
            })),
        )
            .into_response());
    }

    let allowed = match bucket {
        RateBucket::Standard => state.studio.studio_limiter.check(&client_ip),
        RateBucket::ExternalTest => state.studio.test_action_limiter.check(&client_ip),
    };
    if !allowed {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "Studio rate limit exceeded. Please wait a moment." })),
        )
            .into_response());
    }

    Ok(())
}

async fn studio_status_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    let token_configured = state.config.admin_dashboard_token.is_some();
    let live_mode_allowed = state.config.run_mode != RunMode::SimulatorOnly;

    let read_authorized =
        authorize_studio(&state, &extensions, &headers, false, RateBucket::Standard).is_ok();
    let write_authorized = token_configured
        && authorize_studio(&state, &extensions, &headers, true, RateBucket::Standard).is_ok();

    if !read_authorized {
        return Json(json!({
            "auth_required": true,
            "token_configured": token_configured,
            "unlocked": false,
            "admin_writable": false,
            "live_mode_allowed": live_mode_allowed,
            "run_mode": state.config.run_mode.as_str(),
        }))
        .into_response();
    }

    let wa = state.studio.settings.whatsapp_masked_view();
    let ai = state.studio.settings.ai_masked_view();
    let catalog = state.catalog.health_snapshot().await;

    Json(json!({
        "auth_required": token_configured || !write_authorized,
        "token_configured": token_configured,
        "unlocked": true,
        "admin_writable": write_authorized,
        "live_mode_allowed": live_mode_allowed,
        "run_mode": state.config.run_mode.as_str(),
        "shop_name": wa.shop_name,
        "whatsapp": {
            "live_mode": wa.live_mode,
            "effective_transport": wa.effective_transport,
            "ready_for_live": wa.ready_for_live,
            "missing_fields": wa.missing_fields,
            "meta_api_version": wa.meta_api_version,
            "webhook_path": wa.webhook_path,
        },
        "catalog": catalog,
        "ai": {
            "enabled": ai.enabled,
            "active": ai.active,
            "model": ai.model,
            "api_key_configured": ai.api_key_configured,
            "api_key_source": ai.api_key_source,
        }
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Pillar 1: WhatsApp Cloud API Setup, Status & Live Test Send
// ---------------------------------------------------------------------------

async fn get_whatsapp_settings_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, false, RateBucket::Standard)
    {
        return resp;
    }
    Json(state.studio.settings.whatsapp_masked_view()).into_response()
}

async fn update_whatsapp_settings_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(patch): Json<WhatsAppSettingsPatch>,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, true, RateBucket::Standard) {
        return resp;
    }

    // Run SQLite settings persistence + atomic fence/publish/recovery handoff inside a spawned
    // cancel-safe task so an HTTP client disconnect mid-save can never commit SQLite settings
    // without also publishing them in memory and applying the matching recovery transition.
    let settings = Arc::clone(&state.studio.settings);
    let storage = state.storage.clone();
    let dispatcher_prep = state.dispatcher.clone();
    let dispatcher_commit = state.dispatcher.clone();

    let result = match tokio::spawn(async move {
        settings
            .update_whatsapp_coordinated(
                &storage,
                patch,
                move |transition| {
                    let dispatcher = dispatcher_prep.clone();
                    let activating_live_owner = transition.next_live
                        && (!transition.prev_live
                            || transition.prev_phone_id != transition.next_phone_id
                            || transition.credentials_changed);
                    let next_phone_id = transition.next_phone_id.clone();
                    async move {
                        if activating_live_owner && let Some(ref owner_pid) = next_phone_id {
                            let pending =
                                dispatcher.inspect_live_recovery_pending(owner_pid).await?;
                            Ok(pending)
                        } else {
                            Ok(0usize)
                        }
                    }
                },
                move |transition, pending, publish| {
                    let activating_live_owner = transition.next_live
                        && (!transition.prev_live
                            || transition.prev_phone_id != transition.next_phone_id
                            || transition.credentials_changed);
                    let deactivating_live = transition.prev_live && !transition.next_live;

                    // Always run a fenced post-publication recovery scan whenever activating a
                    // live owner (even if the pre-persist count was 0, because a delayed webhook
                    // could commit while settings persistence awaits) so no pending row can ever
                    // be stranded. Raise/cancel generation fence BEFORE publishing new settings.
                    let fence_gen = if activating_live_owner {
                        Some(dispatcher_commit.raise_recovery_fence())
                    } else if deactivating_live {
                        dispatcher_commit.cancel_active_recovery();
                        None
                    } else {
                        None
                    };

                    publish();

                    if let (Some(recovery_gen), Some(owner_pid)) =
                        (fence_gen, transition.next_phone_id.as_deref())
                    {
                        dispatcher_commit.spawn_fenced_recovery(owner_pid, pending, recovery_gen);
                    }
                },
            )
            .await
    })
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "WhatsApp settings save task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save WhatsApp settings" })),
            )
                .into_response();
        }
    };

    match result {
        Ok((view, transition)) => {
            if transition.prev_live
                && (!transition.next_live || transition.prev_phone_id != transition.next_phone_id)
            {
                // Briefly wait for outgoing live workers to finish; any still-running worker
                // remains tracked in active_message_ids so reactivation never duplicates sends
                // and OwnerMismatch preserves queued messages for the new active owner.
                let _ = state.dispatcher.drain(Duration::from_secs(2)).await;
            }
            Json(view).into_response()
        }
        Err(SettingsError::Validation(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(SettingsError::Storage(StorageError::UnownedPendingMigration(count))) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!(
                    "Cannot activate live mode while {count} legacy unowned pending webhook row(s) exist in SQLite; assign or clear them first."
                )
            })),
        )
            .into_response(),
        Err(SettingsError::Storage(err)) => {
            tracing::error!(error = %err, "Failed to persist WhatsApp settings");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save WhatsApp settings" })),
            )
                .into_response()
        }
    }
}

async fn whatsapp_status_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, false, RateBucket::Standard)
    {
        return resp;
    }

    let wa = state.studio.settings.whatsapp_masked_view();
    let pending_messages = state.storage.count_pending_messages().await.ok();
    let failed_messages = state.storage.count_failed_messages().await.ok();
    let halted_senders = state.dispatcher.halted_sender_count();

    Json(json!({
        "live_mode": wa.live_mode,
        "live_mode_allowed": state.config.run_mode != RunMode::SimulatorOnly,
        "effective_transport": wa.effective_transport,
        "ready_for_live": wa.ready_for_live,
        "missing_fields": wa.missing_fields,
        "webhook_path": wa.webhook_path,
        "meta_api_version": wa.meta_api_version,
        "phone_id": wa.phone_id,
        "catalog_mode": state.studio.settings.effective_reply_mode().as_str(),
        "wa_token_configured": wa.wa_token_configured,
        "app_secret_configured": wa.app_secret_configured,
        "verify_token_configured": wa.verify_token_configured,
        "last_test_status": wa.last_test_status,
        "last_test_at": wa.last_test_at,
        "inbox": {
            "pending_messages": pending_messages,
            "failed_messages": failed_messages,
            "halted_senders": halted_senders,
        }
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct WhatsAppTestSendRequest {
    #[serde(default)]
    to: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    verify_only: bool,
}

async fn whatsapp_test_send_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(req): Json<WhatsAppTestSendRequest>,
) -> Response {
    if let Err(resp) = authorize_studio(
        &state,
        &extensions,
        &headers,
        true,
        RateBucket::ExternalTest,
    ) {
        return resp;
    }

    if state.config.run_mode == RunMode::SimulatorOnly {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "SIMULATOR_ONLY=true permanently disables outbound Meta WhatsApp API calls; deploy with SIMULATOR_ONLY=false and ADMIN_DASHBOARD_TOKEN."
            })),
        )
            .into_response();
    }

    let snap = state.studio.settings.whatsapp_snapshot();
    let Some(phone_id) = snap.phone_id.filter(|s| !s.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Save a Meta WhatsApp Phone Number ID first." })),
        )
            .into_response();
    };
    let Some(wa_token) = snap.wa_token.filter(|t| !t.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Save a Meta WhatsApp Access Token first." })),
        )
            .into_response();
    };

    let recipient = if req.verify_only || req.to.trim().is_empty() {
        None
    } else {
        match validate_phone_number("to", &req.to) {
            Ok(digits) => Some(digits),
            Err(SettingsError::Validation(msg)) => {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
            }
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Invalid recipient phone number" })),
                )
                    .into_response();
            }
        }
    };

    let body_text: String = req
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Hello from AutoCatalog WhatsApp! Your Meta Cloud API v22.0 connection is live.")
        .chars()
        .take(512)
        .collect();

    let api_version = snap.meta_api_version;
    let mut report = verify_and_test_send_whatsapp_checked(
        &state.studio.http_client,
        &state.config.meta_api_base,
        &api_version,
        &phone_id,
        &wa_token,
        recipient.as_deref(),
        &body_text,
        || {
            // Re-verify that the exact selected credentials remain active in Studio before
            // starting the Step 2 message POST (deliberately NOT rejecting automation pause
            // `live_mode == false`, since authorized admin tests remain allowed while paused).
            let (cur_run_mode, cur_snap) = state.studio.settings.whatsapp_authority_snapshot();
            let creds_still_selected = cur_run_mode != RunMode::SimulatorOnly
                && cur_snap.phone_id.as_deref() == Some(phone_id.as_str())
                && cur_snap.meta_api_version == api_version
                && cur_snap
                    .wa_token
                    .as_ref()
                    .is_some_and(|tok| verify_token_constant_time(tok.expose(), wa_token.expose()));
            if creds_still_selected {
                Ok(())
            } else {
                Err(
                    "WhatsApp credentials were rotated or cleared while verifying; aborted test message before sending."
                        .to_owned(),
                )
            }
        },
    )
    .await;

    // Re-check credential identity under `mutation_lock` before recording `last_test_status` so
    // neither a verify-only request nor an in-flight POST that finishes after a credential switch
    // can pollute the newly selected credentials' status; also mark superseded results clearly
    // and surface any storage write failure without misclassifying it as a credential change.
    if !report.credentials_changed {
        match state
            .studio
            .settings
            .record_whatsapp_test_if_matching(
                &state.storage,
                &phone_id,
                &api_version,
                &wa_token,
                report.summary.clone(),
            )
            .await
        {
            Ok(false) => {
                report.credentials_changed = true;
                report.summary = format!(
                    "{} (Superseded: WhatsApp credentials changed before test completed; status not saved to new selection.)",
                    report.summary
                );
            }
            Ok(true) => {}
            Err(err) => {
                tracing::error!(error = %err, "Failed to persist WhatsApp test status");
                report.summary = format!(
                    "{} (Test status was not saved: storage write failed.)",
                    report.summary
                );
            }
        }
    }

    let status = if report.credentials_changed {
        StatusCode::CONFLICT
    } else if report.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(report)).into_response()
}

// ---------------------------------------------------------------------------
// Pillar 2: Catalog Setup, CRUD, Google Sheets Live Sync & Meta CSV Export
// ---------------------------------------------------------------------------

async fn current_catalog_seed(state: &AppState) -> Result<Vec<Product>, CatalogError> {
    state
        .catalog
        .fetch_catalog()
        .await
        .map(|outcome| (*outcome.products).clone())
}

async fn publish_catalog_snapshot(state: &AppState, snapshot: &CatalogSnapshot) {
    let source_label = if snapshot.has_sheet_source {
        "google_sheet"
    } else {
        "sqlite_managed"
    };
    state
        .catalog
        .replace_cached_products_at_revision(
            snapshot.items.clone(),
            source_label,
            snapshot.revision,
        )
        .await;
}

#[derive(Serialize)]
struct CatalogItemsResponse {
    source: &'static str,
    sheet_csv_url: Option<String>,
    env_sheet_configured: bool,
    last_sheet_sync_at: Option<i64>,
    last_sheet_sync_count: Option<usize>,
    total_items: usize,
    items: Vec<Product>,
}

async fn list_catalog_items_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, false, RateBucket::Standard)
    {
        return resp;
    }

    let cat_settings = state.studio.settings.catalog_snapshot();
    match state.catalog.fetch_catalog().await {
        Ok(outcome) => {
            let health = state.catalog.health_snapshot().await;
            Json(CatalogItemsResponse {
                source: health.source,
                sheet_csv_url: cat_settings.sheet_csv_url,
                env_sheet_configured: cat_settings.env_sheet_configured,
                last_sheet_sync_at: cat_settings.last_sheet_sync_at,
                last_sheet_sync_count: cat_settings.last_sheet_sync_count,
                total_items: outcome.products.len(),
                items: (*outcome.products).clone(),
            })
            .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "Failed to load catalog items");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Catalog is temporarily unavailable" })),
            )
                .into_response()
        }
    }
}

async fn create_catalog_item_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(input): Json<ProductInput>,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, true, RateBucket::Standard) {
        return resp;
    }

    let product = match validate_product_input(input) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };

    // Run lock + SQLite commit + in-memory cache publication inside a spawned cancel-safe task so
    // an HTTP client disconnect mid-save can never commit SQLite edits without publishing cache.
    let state_bg = state.clone();
    let product_bg = product.clone();
    let result = match tokio::spawn(async move {
        let _mutation_guard = state_bg.studio.catalog_mutation_lock.lock().await;
        let seed = match current_catalog_seed(&state_bg).await {
            Ok(items) => items,
            Err(err) => {
                tracing::error!(error = %err, "Cannot seed catalog for create because active catalog fetch failed");
                return Err(Err(
                    "Active catalog is temporarily unavailable; please retry once it loads.",
                ));
            }
        };
        match state_bg
            .storage
            .create_catalog_item(&product_bg, Some(seed))
            .await
        {
            Ok(snapshot) => {
                state_bg
                    .studio
                    .catalog_mutation_epoch
                    .fetch_add(1, Ordering::SeqCst);
                publish_catalog_snapshot(&state_bg, &snapshot).await;
                Ok(snapshot)
            }
            Err(err) => Err(Ok(err)),
        }
    })
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "Catalog create task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save product" })),
            )
                .into_response();
        }
    };

    match result {
        Ok(snapshot) => (
            StatusCode::CREATED,
            Json(json!({
                "item": product,
                "total_items": snapshot.items.len()
            })),
        )
            .into_response(),
        Err(Err(msg)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": msg })),
        )
            .into_response(),
        Err(Ok(StorageError::CatalogFull(max))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("Catalog reached maximum limit of {max} products")
            })),
        )
            .into_response(),
        Err(Ok(StorageError::CatalogSizeExceeded(max))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "Catalog export would exceed maximum supported size of {} MiB; shorten descriptions or remove unused items",
                    max / (1024 * 1024)
                )
            })),
        )
            .into_response(),
        Err(Ok(StorageError::DuplicateSku(sku))) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": format!("Product SKU `{sku}` already exists") })),
        )
            .into_response(),
        Err(Ok(err)) => {
            tracing::error!(error = %err, "Failed to create catalog item");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save product" })),
            )
                .into_response()
        }
    }
}

async fn update_catalog_item_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Path(existing_sku): Path<String>,
    Json(input): Json<ProductInput>,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, true, RateBucket::Standard) {
        return resp;
    }

    let product = match validate_product_input(input) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let state_bg = state.clone();
    let product_bg = product.clone();
    let result = match tokio::spawn(async move {
        let _mutation_guard = state_bg.studio.catalog_mutation_lock.lock().await;
        let seed = match current_catalog_seed(&state_bg).await {
            Ok(items) => items,
            Err(err) => {
                tracing::error!(error = %err, "Cannot seed catalog for update because active catalog fetch failed");
                return Err(Err(
                    "Active catalog is temporarily unavailable; please retry once it loads.",
                ));
            }
        };
        match state_bg
            .storage
            .update_catalog_item(&existing_sku, &product_bg, Some(seed))
            .await
        {
            Ok(snapshot) => {
                state_bg
                    .studio
                    .catalog_mutation_epoch
                    .fetch_add(1, Ordering::SeqCst);
                publish_catalog_snapshot(&state_bg, &snapshot).await;
                Ok(snapshot)
            }
            Err(err) => Err(Ok(err)),
        }
    })
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "Catalog update task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to update product" })),
            )
                .into_response();
        }
    };

    match result {
        Ok(snapshot) => Json(json!({
            "item": product,
            "total_items": snapshot.items.len()
        }))
        .into_response(),
        Err(Err(msg)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": msg })),
        )
            .into_response(),
        Err(Ok(StorageError::NotFound(sku))) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("Product SKU `{sku}` was not found") })),
        )
            .into_response(),
        Err(Ok(StorageError::DuplicateSku(sku))) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": format!("Target SKU `{sku}` already exists") })),
        )
            .into_response(),
        Err(Ok(StorageError::CatalogSizeExceeded(max))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "Catalog export would exceed maximum supported size of {} MiB; shorten descriptions or remove unused items",
                    max / (1024 * 1024)
                )
            })),
        )
            .into_response(),
        Err(Ok(err)) => {
            tracing::error!(error = %err, "Failed to update catalog item");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to update product" })),
            )
                .into_response()
        }
    }
}

async fn delete_catalog_item_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Path(sku): Path<String>,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, true, RateBucket::Standard) {
        return resp;
    }

    let state_bg = state.clone();
    let sku_bg = sku.clone();
    let result = match tokio::spawn(async move {
        let _mutation_guard = state_bg.studio.catalog_mutation_lock.lock().await;
        let seed = match current_catalog_seed(&state_bg).await {
            Ok(items) => items,
            Err(err) => {
                tracing::error!(error = %err, "Cannot seed catalog for delete because active catalog fetch failed");
                return Err(Err(
                    "Active catalog is temporarily unavailable; please retry once it loads.",
                ));
            }
        };
        match state_bg.storage.delete_catalog_item(&sku_bg, Some(seed)).await {
            Ok(snapshot) => {
                state_bg
                    .studio
                    .catalog_mutation_epoch
                    .fetch_add(1, Ordering::SeqCst);
                publish_catalog_snapshot(&state_bg, &snapshot).await;
                Ok(snapshot)
            }
            Err(err) => Err(Ok(err)),
        }
    })
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "Catalog delete task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to delete product" })),
            )
                .into_response();
        }
    };

    match result {
        Ok(snapshot) => Json(json!({
            "deleted_sku": sku,
            "total_items": snapshot.items.len()
        }))
        .into_response(),
        Err(Err(msg)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": msg })),
        )
            .into_response(),
        Err(Ok(StorageError::NotFound(missing))) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("Product SKU `{missing}` was not found") })),
        )
            .into_response(),
        Err(Ok(StorageError::CatalogSizeExceeded(max))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "Seeded catalog export exceeds maximum supported size of {} MiB; migrate a trimmed CSV via Studio import first",
                    max / (1024 * 1024)
                )
            })),
        )
            .into_response(),
        Err(Ok(err)) => {
            tracing::error!(error = %err, "Failed to delete catalog item");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to delete product" })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct SyncSheetRequest {
    #[serde(default)]
    sheet_csv_url: Option<String>,
    #[serde(default)]
    allow_empty: bool,
}

async fn sync_sheet_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(req): Json<SyncSheetRequest>,
) -> Response {
    if let Err(resp) = authorize_studio(
        &state,
        &extensions,
        &headers,
        true,
        RateBucket::ExternalTest,
    ) {
        return resp;
    }

    // Capture catalog mutation epoch BEFORE network I/O so a slow or disconnected Sheet fetch
    // can never overwrite a newer storefront switch or edit committed while this fetch ran.
    let start_epoch = state.studio.catalog_mutation_epoch.load(Ordering::SeqCst);

    let requested_url = req
        .sheet_csv_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let (target_url, persist_url) = match requested_url {
        Some(url) => (url.clone(), Some(url)),
        None => {
            match state.studio.settings.catalog_snapshot().sheet_csv_url {
                Some(saved) => (saved.clone(), Some(saved)),
                None => match state.config.sheet_csv_url.clone() {
                    Some(env_url) => (env_url, None),
                    None => {
                        return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Provide a published Google Sheet CSV URL to sync." })),
                    )
                        .into_response();
                    }
                },
            }
        }
    };

    let products = match fetch_sheet_csv_safe(
        &target_url,
        state.config.allow_insecure_sheet_url,
        req.allow_empty,
    )
    .await
    {
        Ok(items) => items,
        Err(err @ (CatalogError::UnsafeUrl(_) | CatalogError::Validation(_))) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Err(err @ CatalogError::Parse(_)) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
        Err(CatalogError::Fetch(msg)) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": msg }))).into_response();
        }
    };

    let normalized_products = normalize_imported_skus(products, &[]);
    // Detach SQLite commit + metadata + cache publication together so an HTTP client disconnect
    // mid-sync never leaves SQLite ahead of the in-memory catalog or sync settings cache, while
    // rejecting stale commits if another catalog mutation landed during the network fetch.
    let state_bg = state.clone();
    let persist_url_bg = persist_url.clone();
    let commit_res = match tokio::spawn(async move {
        let _mutation_guard = state_bg.studio.catalog_mutation_lock.lock().await;
        if state_bg
            .studio
            .catalog_mutation_epoch
            .load(Ordering::SeqCst)
            != start_epoch
        {
            return Err(None);
        }
        let (synced_count, snapshot) = state_bg
            .storage
            .replace_all_catalog_items_with_sheet(normalized_products, persist_url_bg.clone())
            .await
            .map_err(Some)?;
        state_bg
            .studio
            .catalog_mutation_epoch
            .fetch_add(1, Ordering::SeqCst);
        state_bg
            .studio
            .settings
            .publish_sheet_sync_metadata(persist_url_bg, synced_count, snapshot.synced_at)
            .await;
        publish_catalog_snapshot(&state_bg, &snapshot).await;
        Ok::<(usize, CatalogSnapshot), Option<StorageError>>((synced_count, snapshot))
    })
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "Sheet sync commit task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Fetched Google Sheet but failed to commit catalog revision to SQLite" })),
            )
                .into_response();
        }
    };

    let (synced_count, snapshot) = match commit_res {
        Ok(res) => res,
        Err(None) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Catalog was updated by another operation while fetching the Google Sheet; retry sync to avoid overwriting newer changes."
                })),
            )
                .into_response();
        }
        Err(Some(StorageError::CatalogFull(max))) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("Sheet contains more than the maximum {max} distinct products")
                })),
            )
                .into_response();
        }
        Err(Some(StorageError::CatalogSizeExceeded(max))) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Synced catalog export exceeds maximum supported size of {} MiB",
                        max / (1024 * 1024)
                    )
                })),
            )
                .into_response();
        }
        Err(Some(err)) => {
            tracing::error!(error = %err, "Failed to atomically persist synced Google Sheet items and URL");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Fetched Google Sheet but failed to commit catalog revision to SQLite" })),
            )
                .into_response();
        }
    };

    let snap = state.studio.settings.catalog_snapshot();
    Json(json!({
        "ok": true,
        "source": "google_sheet",
        "synced_count": synced_count,
        "total_items": snapshot.items.len(),
        "sheet_csv_url": snap.sheet_csv_url,
        "last_sheet_sync_at": snap.last_sheet_sync_at,
        "items": snapshot.items
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ImportCsvRequest {
    csv: String,
    #[serde(default = "default_import_mode")]
    mode: String,
    #[serde(default)]
    allow_empty: bool,
}

fn default_import_mode() -> String {
    "replace".to_owned()
}

async fn import_csv_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(req): Json<ImportCsvRequest>,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, true, RateBucket::Standard) {
        return resp;
    }

    if req.csv.len() > MAX_SHEET_CSV_BYTES {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "CSV exceeds maximum supported size of {} MiB",
                    MAX_SHEET_CSV_BYTES / (1024 * 1024)
                )
            })),
        )
            .into_response();
    }

    let parsed = match parse_catalog_csv(&req.csv) {
        Ok(items) => items,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let normalized_mode = req.mode.trim().to_ascii_lowercase();
    let is_upsert = match normalized_mode.as_str() {
        "upsert" => true,
        "replace" => false,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Unsupported import mode `{other}` (expected `replace` or `upsert`)"
                    )
                })),
            )
                .into_response();
        }
    };
    if parsed.is_empty() && (is_upsert || !req.allow_empty) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "CSV contained 0 valid product rows (pass allow_empty: true with mode 'replace' to intentionally clear the storefront)"
            })),
        )
            .into_response();
    }
    if parsed.len() > MAX_CATALOG_ITEMS {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("CSV contains {} rows (max supported: {MAX_CATALOG_ITEMS})", parsed.len())
            })),
        )
            .into_response();
    }

    let state_bg = state.clone();
    let result = match tokio::spawn(async move {
        let _mutation_guard = state_bg.studio.catalog_mutation_lock.lock().await;
        let res = if is_upsert {
            let seed = match current_catalog_seed(&state_bg).await {
                Ok(items) => items,
                Err(err) => {
                    tracing::error!(error = %err, "Cannot upsert CSV because active catalog fetch failed");
                    return Err(Err(
                        "Active catalog is temporarily unavailable; please retry once it loads.",
                    ));
                }
            };
            let existing_skus: Vec<String> = seed.iter().map(|p| p.sku.clone()).collect();
            let normalized = normalize_imported_skus(parsed, &existing_skus);
            state_bg
                .storage
                .upsert_catalog_items(normalized, Some(seed))
                .await
        } else {
            let normalized = normalize_imported_skus(parsed, &[]);
            state_bg.storage.replace_all_catalog_items(normalized).await
        };
        match res {
            Ok((imported_count, snapshot)) => {
                state_bg
                    .studio
                    .catalog_mutation_epoch
                    .fetch_add(1, Ordering::SeqCst);
                publish_catalog_snapshot(&state_bg, &snapshot).await;
                Ok((imported_count, snapshot))
            }
            Err(err) => Err(Ok(err)),
        }
    })
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "Catalog CSV import task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save imported CSV products" })),
            )
                .into_response();
        }
    };

    match result {
        Ok((imported_count, snapshot)) => Json(json!({
            "ok": true,
            "mode": if is_upsert { "upsert" } else { "replace" },
            "imported_count": imported_count,
            "total_items": snapshot.items.len(),
            "items": snapshot.items
        }))
        .into_response(),
        Err(Err(msg)) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": msg }))).into_response(),
        Err(Ok(StorageError::CatalogFull(max))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("Import would exceed maximum catalog capacity of {max} distinct products")
            })),
        )
            .into_response(),
        Err(Ok(StorageError::CatalogSizeExceeded(max))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "Import would exceed maximum catalog export size of {} MiB",
                    max / (1024 * 1024)
                )
            })),
        )
            .into_response(),
        Err(Ok(err)) => {
            tracing::error!(error = %err, "Failed to import CSV into SQLite");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save imported CSV products" })),
            )
                .into_response()
        }
    }
}

async fn export_meta_csv_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, false, RateBucket::Standard)
    {
        return resp;
    }

    let products = match state.catalog.fetch_catalog().await {
        Ok(outcome) => outcome.products,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Catalog is temporarily unavailable" })),
            )
                .into_response();
        }
    };

    let brand = state.studio.settings.whatsapp_snapshot().shop_name;
    let csv_body = match export_meta_commerce_csv(&products, &brand, None) {
        Ok(body) => body,
        Err(err) => {
            tracing::error!(error = %err, "Failed to generate Meta Commerce CSV");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to export Meta Commerce CSV" })),
            )
                .into_response();
        }
    };

    csv_download_response(csv_body, "meta-commerce-catalog.csv")
}

async fn export_sheet_csv_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, false, RateBucket::Standard)
    {
        return resp;
    }

    let products = match state.catalog.fetch_catalog().await {
        Ok(outcome) => outcome.products,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Catalog is temporarily unavailable" })),
            )
                .into_response();
        }
    };

    let csv_body = match export_sheet_csv(&products) {
        Ok(body) => body,
        Err(err) => {
            tracing::error!(error = %err, "Failed to generate AutoCatalog CSV");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to export catalog CSV" })),
            )
                .into_response();
        }
    };

    csv_download_response(csv_body, "autocatalog-sheet.csv")
}

fn csv_download_response(body: String, filename: &str) -> Response {
    let mut resp = (StatusCode::OK, body).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(disp) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, disp);
    }
    resp
}

/// Reserve all explicit SKUs in the incoming batch AND any existing SKUs (for upserts) before
/// assigning generated `SKU-<n>` identifiers so auto-generated SKUs never collide with explicit ones.
fn normalize_imported_skus(products: Vec<Product>, existing_skus: &[String]) -> Vec<Product> {
    let mut reserved: HashSet<String> = existing_skus
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for p in &products {
        let trimmed = p.sku.trim();
        if !trimmed.is_empty() {
            reserved.insert(trimmed.to_ascii_lowercase());
        }
    }

    let mut next_seq = 1usize;
    products
        .into_iter()
        .map(|mut p| {
            if p.sku.trim().is_empty() {
                loop {
                    let candidate = format!("SKU-{next_seq}");
                    next_seq = next_seq.saturating_add(1);
                    if reserved.insert(candidate.to_ascii_lowercase()) {
                        p.sku = candidate;
                        break;
                    }
                }
            }
            if p.name.trim().is_empty() {
                p.name = p.sku.clone();
            }
            p
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Pillar 3: Gemini 2.5 Flash AI Sales Assistant Settings & Grounded Test
// ---------------------------------------------------------------------------

async fn get_ai_settings_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, false, RateBucket::Standard)
    {
        return resp;
    }
    Json(state.studio.settings.ai_masked_view()).into_response()
}

async fn update_ai_settings_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(patch): Json<AiSettingsPatch>,
) -> Response {
    if let Err(resp) = authorize_studio(&state, &extensions, &headers, true, RateBucket::Standard) {
        return resp;
    }

    let settings = Arc::clone(&state.studio.settings);
    let storage = state.storage.clone();
    let res = match tokio::spawn(async move { settings.update_ai(&storage, patch).await }).await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "AI settings save task failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save AI settings" })),
            )
                .into_response();
        }
    };

    match res {
        Ok(view) => Json(view).into_response(),
        Err(SettingsError::Validation(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(SettingsError::Storage(err)) => {
            tracing::error!(error = %err, "Failed to persist AI settings");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to save AI settings" })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct AiTestRequest {
    #[serde(default)]
    query: String,
    #[serde(default)]
    lang: Option<Lang>,
}

async fn test_ai_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(req): Json<AiTestRequest>,
) -> Response {
    if let Err(resp) = authorize_studio(
        &state,
        &extensions,
        &headers,
        true,
        RateBucket::ExternalTest,
    ) {
        return resp;
    }

    let ai_cfg = state.studio.settings.ai_snapshot();
    let Some(api_key) = ai_cfg.api_key.filter(|k| !k.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Configure a Gemini API key (or set GEMINI_API_KEY env var) before testing."
            })),
        )
            .into_response();
    };

    let query = if req.query.trim().is_empty() {
        "bhai 500 ke andar gift dikhao".to_owned()
    } else {
        req.query.trim().chars().take(120).collect()
    };

    let products = match state.catalog.fetch_catalog().await {
        Ok(outcome) => outcome.products,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Catalog unavailable for AI grounding test" })),
            )
                .into_response();
        }
    };

    let shop_name = state.studio.settings.whatsapp_snapshot().shop_name;
    let started = Instant::now();

    match state
        .studio
        .ai
        .recommend(
            &api_key,
            &ai_cfg.model,
            &ai_cfg.persona,
            &shop_name,
            &query,
            req.lang.unwrap_or(Lang::En),
            &products,
            ai_cfg.max_recommendations,
        )
        .await
    {
        Ok(grounded) => {
            let status_note = format!(
                "Verified {} ({}ms, {} verified SKU(s))",
                grounded.model,
                grounded.latency_ms,
                grounded.products.len()
            );
            let mut superseded = false;
            let mut save_note: Option<String> = None;
            match state
                .studio
                .settings
                .record_ai_status_if_matching(&state.storage, &api_key, &ai_cfg.model, status_note)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    superseded = true;
                    save_note = Some(
                        "Superseded: Gemini API key or model changed before test completed; status not saved to new selection."
                            .to_owned(),
                    );
                }
                Err(err) => {
                    tracing::error!(error = %err, "Failed to persist Gemini AI test status");
                    save_note = Some("Test status was not saved: storage write failed.".to_owned());
                }
            }

            let verified_products: Vec<VerifiedProductSummary> = grounded
                .products
                .iter()
                .map(|p| VerifiedProductSummary {
                    sku: p.sku.clone(),
                    name: p.name.clone(),
                    formatted_price: p.formatted_price(),
                    stock: p.stock,
                })
                .collect();

            let status = if superseded {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            };
            (
                status,
                Json(AiTestOutcome {
                    ok: !superseded,
                    superseded,
                    model: grounded.model,
                    latency_ms: grounded.latency_ms,
                    reply_preview: Some(grounded.intro_message),
                    recommended_skus: grounded.products.into_iter().map(|p| p.sku).collect(),
                    verified_products,
                    dropped_ungrounded_skus: grounded.dropped_ungrounded_skus,
                    skus_verified: true,
                    prose_guard_rewritten: grounded.price_check_rewritten,
                    detected_language: grounded.detected_language,
                    error: save_note,
                }),
            )
                .into_response()
        }
        Err(err) => {
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let mut msg = err.to_string();
            let mut superseded = false;
            match state
                .studio
                .settings
                .record_ai_status_if_matching(
                    &state.storage,
                    &api_key,
                    &ai_cfg.model,
                    format!("Test failed: {msg}"),
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    superseded = true;
                    msg = format!(
                        "{msg} (Superseded: Gemini API key or model changed before test completed; status not saved to new selection.)"
                    );
                }
                Err(save_err) => {
                    tracing::error!(error = %save_err, "Failed to persist Gemini AI test failure status");
                    msg = format!("{msg} (Test status was not saved: storage write failed.)");
                }
            }
            let status = if superseded {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_GATEWAY
            };
            (
                status,
                Json(AiTestOutcome {
                    ok: false,
                    superseded,
                    model: ai_cfg.model,
                    latency_ms: elapsed,
                    reply_preview: None,
                    recommended_skus: Vec::new(),
                    verified_products: Vec::new(),
                    dropped_ungrounded_skus: Vec::new(),
                    skus_verified: false,
                    prose_guard_rewritten: false,
                    detected_language: None,
                    error: Some(msg),
                }),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_imported_skus_reserves_explicit_and_existing_skus() {
        let items = vec![
            Product {
                sku: String::new(),
                name: "Tea".to_owned(),
                category: String::new(),
                description: String::new(),
                keywords: String::new(),
                price: Some(100.0),
                currency: "INR".to_owned(),
                stock: Some(5),
                image_url: None,
                upi_link: None,
            },
            Product {
                sku: "SKU-1".to_owned(),
                name: "Soap".to_owned(),
                category: String::new(),
                description: String::new(),
                keywords: String::new(),
                price: Some(50.0),
                currency: "INR".to_owned(),
                stock: Some(10),
                image_url: None,
                upi_link: None,
            },
        ];
        let normalized = normalize_imported_skus(items, &["SKU-2".to_owned()]);
        assert_eq!(normalized[0].sku, "SKU-3");
        assert_eq!(normalized[1].sku, "SKU-1");
    }
}
