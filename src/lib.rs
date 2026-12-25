#![forbid(unsafe_code)]

pub mod bot;
pub mod catalog;
pub mod config;
pub mod http;
pub mod i18n;
pub mod rate_limit;
pub mod storage;
pub mod whatsapp;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bot::BotEngine;
use crate::catalog::CatalogStore;
use crate::config::{Config, RunMode};
use crate::http::{AppState, WebhookDispatcher};
use crate::rate_limit::{FailurePenaltyLimiter, KeyedLimiter};
use crate::storage::StateStore;
use crate::whatsapp::{
    AdminNotifier, DryRunTransport, MetaCloudTransport, ReplyMode, TransportKind, WhatsAppTransport,
};
use tokio::sync::Semaphore;

pub fn build_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(8))
        .user_agent(concat!("autocatalog-whatsapp/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Wire application dependencies from validated `Config`.
pub fn build_app_state(config: Config) -> Result<AppState, Box<dyn std::error::Error>> {
    let client = build_http_client()?;

    let catalog = match &config.sheet_csv_url {
        Some(url) => Arc::new(CatalogStore::remote(
            url.clone(),
            client.clone(),
            config.cache_ttl_secs,
        )),
        None => {
            if config.run_mode == RunMode::Production {
                tracing::warn!(
                    "SHEET_CSV_URL is not set; using bundled sample Indian SMB catalog CSV"
                );
            }
            Arc::new(CatalogStore::bundled(config.cache_ttl_secs))
        }
    };

    let storage = StateStore::open(&config.db_path)?.with_inbox_limits(
        config.max_pending_inbox_messages,
        config.max_pending_per_sender,
    );
    // Isolate unauthenticated simulator session language rows in a bounded in-memory SQLite store
    // so public simulator traffic can never consume live database storage.
    let simulator_storage = StateStore::open_ephemeral_bounded(500)?;
    let admin = Arc::new(AdminNotifier::new(config.admin_phone.clone()));
    let sender_limiter = KeyedLimiter::per_minute(config.sender_rate_limit_per_min);
    let simulator_sender_limiter = KeyedLimiter::per_minute(config.sender_rate_limit_per_min);
    let webhook_ingress_limiter =
        KeyedLimiter::per_minute(config.webhook_ingress_rate_limit_per_min);
    let webhook_auth_fail_limiter =
        FailurePenaltyLimiter::per_minute(config.webhook_auth_fail_limit_per_min);
    let webhook_ingress_semaphore = Arc::new(Semaphore::new(
        config.max_webhook_concurrency.saturating_mul(2).max(16),
    ));
    let simulator_limiter = KeyedLimiter::per_minute(config.simulator_rate_limit_per_min);
    let simulator_global_limiter =
        KeyedLimiter::per_minute(config.simulator_rate_limit_per_min.saturating_mul(5));

    let default_reply_mode = match &config.catalog_id {
        Some(catalog_id) => ReplyMode::NativeMeta {
            catalog_id: catalog_id.clone(),
        },
        None => ReplyMode::TextCard,
    };

    // SIMULATOR_ONLY mode is strictly incapable of acquiring live MetaCloud transport authority,
    // even if stale WA_TOKEN/PHONE_ID environment variables remain set.
    let (transport, transport_kind): (Arc<dyn WhatsAppTransport>, TransportKind) = if config
        .run_mode
        == RunMode::SimulatorOnly
    {
        if config.has_live_transport_credentials() {
            tracing::warn!(
                "SIMULATOR_ONLY=true ignores WA_TOKEN/PHONE_ID and enforces DryRunTransport"
            );
        }
        (Arc::new(DryRunTransport), TransportKind::DryRun)
    } else {
        match (&config.wa_token, &config.phone_id) {
            (Some(token), Some(phone_id)) => (
                Arc::new(MetaCloudTransport::new(
                    client,
                    &config.meta_api_base,
                    &config.meta_api_version,
                    phone_id,
                    token.clone(),
                )),
                TransportKind::MetaCloud,
            ),
            _ if config.allow_dry_run_transport => {
                tracing::warn!(
                    "ALLOW_DRY_RUN_TRANSPORT=true without WA_TOKEN/PHONE_ID; live POST /webhook intake will reject with 503"
                );
                (Arc::new(DryRunTransport), TransportKind::DryRun)
            }
            _ => {
                return Err(
                        "Production mode requires WA_TOKEN and PHONE_ID (set SIMULATOR_ONLY=true or ALLOW_DRY_RUN_TRANSPORT=true for non-delivery runs)".into(),
                    );
            }
        }
    };

    let bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        storage.clone(),
        admin,
        sender_limiter,
        default_reply_mode.clone(),
        config.support_contact.clone(),
    ));

    let simulator_bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        simulator_storage,
        Arc::new(AdminNotifier::new(None)),
        simulator_sender_limiter,
        default_reply_mode,
        config.support_contact.clone(),
    ));

    let dispatcher = WebhookDispatcher::new(
        Arc::clone(&bot),
        storage.clone(),
        transport,
        config.max_webhook_concurrency,
    );

    Ok(AppState {
        config: Arc::new(config),
        bot,
        simulator_bot,
        catalog,
        storage,
        transport_kind,
        dispatcher,
        webhook_ingress_limiter,
        webhook_auth_fail_limiter,
        webhook_ingress_semaphore,
        simulator_limiter,
        simulator_global_limiter,
        started_at: Instant::now(),
    })
}
