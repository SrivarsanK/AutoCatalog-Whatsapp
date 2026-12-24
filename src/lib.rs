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

use tokio::sync::Semaphore;

use crate::bot::BotEngine;
use crate::catalog::CatalogStore;
use crate::config::{Config, RunMode};
use crate::http::AppState;
use crate::rate_limit::KeyedLimiter;
use crate::storage::StateStore;
use crate::whatsapp::{
    AdminNotifier, DryRunTransport, MetaCloudTransport, ReplyMode, WhatsAppTransport,
};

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

    let storage = StateStore::open(&config.db_path)?;
    let admin = Arc::new(AdminNotifier::new(config.admin_phone.clone()));
    let sender_limiter = KeyedLimiter::per_minute(config.sender_rate_limit_per_min);
    let simulator_limiter = KeyedLimiter::per_minute(config.simulator_rate_limit_per_min);
    let simulator_global_limiter =
        KeyedLimiter::per_minute(config.simulator_rate_limit_per_min.saturating_mul(5));

    let default_reply_mode = match &config.catalog_id {
        Some(catalog_id) => ReplyMode::NativeMeta {
            catalog_id: catalog_id.clone(),
        },
        None => ReplyMode::TextCard,
    };

    let transport: Arc<dyn WhatsAppTransport> = match (&config.wa_token, &config.phone_id) {
        (Some(token), Some(phone_id)) => Arc::new(MetaCloudTransport::new(
            client,
            &config.meta_api_base,
            &config.meta_api_version,
            phone_id,
            token.clone(),
        )),
        _ => {
            if config.run_mode == RunMode::Production {
                tracing::warn!(
                    "WA_TOKEN or PHONE_ID is unset; outbound webhook replies will use dry-run transport"
                );
            }
            Arc::new(DryRunTransport)
        }
    };

    let bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        storage.clone(),
        admin,
        sender_limiter,
        default_reply_mode,
        config.support_contact.clone(),
    ));

    let webhook_semaphore = Arc::new(Semaphore::new(config.max_webhook_concurrency));

    Ok(AppState {
        config: Arc::new(config),
        bot,
        catalog,
        storage,
        transport,
        simulator_limiter,
        simulator_global_limiter,
        webhook_semaphore,
        started_at: Instant::now(),
    })
}
