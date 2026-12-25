#![forbid(unsafe_code)]

pub mod ai;
pub mod bot;
pub mod catalog;
pub mod config;
pub mod http;
pub mod i18n;
pub mod rate_limit;
pub mod settings;
pub mod storage;
pub mod studio;
pub mod whatsapp;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ai::AiAssistant;
use crate::bot::BotEngine;
use crate::catalog::CatalogStore;
use crate::config::{Config, RunMode};
use crate::http::{AppState, WebhookDispatcher};
use crate::rate_limit::{FailurePenaltyLimiter, KeyedLimiter};
use crate::settings::RuntimeSettings;
use crate::storage::StateStore;
use crate::studio::StudioRuntime;
use crate::whatsapp::{
    AdminNotifier, DynamicWhatsAppTransport, ReplyMode, TransportKind, WhatsAppTransport,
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

    let storage = StateStore::open(&config.db_path)?.with_inbox_limits(
        config.max_pending_inbox_messages,
        config.max_pending_per_sender,
    );

    let fallback_remote = match &config.sheet_csv_url {
        Some(url) => Some((url.clone(), client.clone())),
        None => {
            if config.run_mode == RunMode::Production {
                tracing::warn!(
                    "SHEET_CSV_URL is not set; using bundled sample Indian SMB catalog CSV (or SQLite catalog_items once configured)"
                );
            }
            None
        }
    };
    let catalog = Arc::new(CatalogStore::managed(
        storage.clone(),
        fallback_remote,
        config.cache_ttl_secs,
    ));

    // Isolate unauthenticated simulator session language rows in a bounded in-memory SQLite store
    // so public simulator traffic can never consume live database storage.
    let simulator_storage = StateStore::open_ephemeral_bounded(500)?;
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

    // SIMULATOR_ONLY mode is strictly incapable of acquiring live MetaCloud transport authority
    // from stale environment variables at startup; explicit SQLite merchant settings can hot-switch
    // transport cleanly without restart.
    let startup_transport_kind = if config.run_mode == RunMode::SimulatorOnly {
        if config.has_live_transport_credentials() {
            tracing::warn!(
                "SIMULATOR_ONLY=true ignores WA_TOKEN/PHONE_ID and enforces DryRunTransport at startup"
            );
        }
        TransportKind::DryRun
    } else if config.has_live_transport_credentials() {
        TransportKind::MetaCloud
    } else if config.allow_dry_run_transport {
        tracing::warn!(
            "ALLOW_DRY_RUN_TRANSPORT=true without WA_TOKEN/PHONE_ID; live POST /webhook intake will reject with 503"
        );
        TransportKind::DryRun
    } else {
        return Err(
            "Production mode requires WA_TOKEN and PHONE_ID (set SIMULATOR_ONLY=true or ALLOW_DRY_RUN_TRANSPORT=true for non-delivery runs)".into(),
        );
    };

    let runtime_settings = Arc::new(RuntimeSettings::load(
        &config,
        &storage,
        startup_transport_kind,
    )?);
    let admin = Arc::new(
        AdminNotifier::new(config.admin_phone.clone())
            .with_runtime_settings(Arc::clone(&runtime_settings)),
    );
    let transport_kind = runtime_settings.effective_transport_kind();
    let ai_assistant = Arc::new(AiAssistant::new(
        client.clone(),
        config.gemini_api_base.clone(),
    ));
    let studio = StudioRuntime::new(
        Arc::clone(&runtime_settings),
        Arc::clone(&ai_assistant),
        client.clone(),
    );

    let transport: Arc<dyn WhatsAppTransport> = Arc::new(DynamicWhatsAppTransport::new(
        client,
        config.meta_api_base.clone(),
        Arc::clone(&runtime_settings),
    ));

    let default_reply_mode: ReplyMode = runtime_settings.effective_reply_mode();

    let bot = Arc::new(
        BotEngine::new(
            Arc::clone(&catalog),
            storage.clone(),
            admin,
            sender_limiter,
            default_reply_mode.clone(),
            config.support_contact.clone(),
        )
        .with_runtime_settings(Arc::clone(&runtime_settings))
        .with_ai_assistant(Arc::clone(&ai_assistant)),
    );

    let simulator_bot = Arc::new(
        BotEngine::new(
            Arc::clone(&catalog),
            simulator_storage,
            Arc::new(AdminNotifier::new(None)),
            simulator_sender_limiter,
            default_reply_mode,
            config.support_contact.clone(),
        )
        .with_runtime_settings(runtime_settings)
        .with_ai_assistant(ai_assistant),
    );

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
        studio,
        webhook_ingress_limiter,
        webhook_auth_fail_limiter,
        webhook_ingress_semaphore,
        simulator_limiter,
        simulator_global_limiter,
        started_at: Instant::now(),
    })
}
