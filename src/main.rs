#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::time::Duration;

use autocatalog_whatsapp::build_app_state;
use autocatalog_whatsapp::config::Config;
use autocatalog_whatsapp::http::build_router;
use tracing_subscriber::EnvFilter;

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();
    init_tracing();

    let config = match Config::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::error!(error = %err, "Startup configuration validation failed");
            std::process::exit(1);
        }
    };

    let bind_addr = format!("{}:{}", config.host, config.port);
    let addr: SocketAddr = match bind_addr.parse() {
        Ok(a) => a,
        Err(err) => {
            tracing::error!(bind_addr = %bind_addr, error = %err, "Invalid HOST:PORT bind address");
            std::process::exit(1);
        }
    };

    let mode_str = config.run_mode.as_str();

    let state = match build_app_state(config) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(error = %err, "Failed to initialize AutoCatalog application state");
            std::process::exit(1);
        }
    };

    let transport_kind = state.studio.settings.effective_transport_kind();
    let transport_str = transport_kind.as_str();
    let catalog_mode = state.studio.settings.effective_reply_mode().as_str();
    let owner_phone_id = state
        .studio
        .settings
        .whatsapp_snapshot()
        .phone_id
        .unwrap_or_default();
    let dispatcher = state.dispatcher.clone();
    let storage = state.storage.clone();

    // Warm the catalog cache in the background without blocking startup.
    let warm_catalog = state.catalog.clone();
    tokio::spawn(async move {
        if let Err(err) = warm_catalog.fetch_catalog().await {
            tracing::warn!(error = %err, "Initial background catalog warm-up failed");
        }
    });

    let app = build_router(state);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(addr = %addr, error = %err, "Failed to bind TCP listener");
            std::process::exit(1);
        }
    };

    // Validate unowned legacy rows fail-closed, then start bounded chunked recovery in the
    // background so HTTP /health is immediately responsive even with a large backlog.
    if transport_kind == autocatalog_whatsapp::whatsapp::TransportKind::MetaCloud {
        if let Err(err) = dispatcher.start_background_recovery(&owner_phone_id).await {
            tracing::error!(
                error = %err,
                "Failed to initialize startup webhook inbox recovery from SQLite; refusing to start"
            );
            std::process::exit(1);
        }
        match storage
            .count_foreign_pending_messages(&owner_phone_id)
            .await
        {
            Ok(foreign) if foreign > 0 => {
                tracing::error!(
                    foreign_pending_count = foreign,
                    active_phone_id = %owner_phone_id,
                    "SQLite contains pending webhook messages belonging to a different PHONE_ID; /health will report degraded until replayed under that outgoing number's credentials or cleared"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Failed to inspect foreign pending webhook messages at startup"
                );
            }
            _ => {}
        }
    } else if let Ok(pending) = storage.count_pending_messages().await
        && pending > 0
    {
        tracing::warn!(
            pending_count = pending,
            "Skipping startup replay of pending SQLite webhook messages in dry-run transport mode"
        );
    }

    tracing::info!(
        addr = %addr,
        mode = mode_str,
        transport = transport_str,
        catalog_mode = catalog_mode,
        "AutoCatalog WhatsApp server listening"
    );

    let serve_result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;

    // Stop recovery loops/sleeps cleanly, then drain in-flight webhook workers before exiting.
    dispatcher.shutdown_recovery();
    let drained = dispatcher.drain(SHUTDOWN_DRAIN_TIMEOUT).await;
    if !drained {
        tracing::warn!(
            timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
            "Timed out waiting for webhook workers to drain; remaining pending messages will resume on restart"
        );
    }

    // Always report remaining SQLite pending count explicitly (even when worker drain returns true,
    // because cancelled recovery waits remain durably pending and must hit 0 before legacy rollback).
    match storage.count_pending_messages().await {
        Ok(0) => {
            tracing::info!("Shutdown complete with 0 pending SQLite webhook messages remaining");
        }
        Ok(remaining) => {
            tracing::warn!(
                pending_count = remaining,
                drained = drained,
                "Shutdown complete with pending SQLite webhook messages remaining; they will resume on restart (wait until pending_count reaches 0 before rolling back to a release without inbox recovery)"
            );
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Failed to verify remaining pending SQLite webhook messages during shutdown"
            );
        }
    }

    if let Err(err) = serve_result {
        tracing::error!(error = %err, "HTTP server terminated with error");
        std::process::exit(1);
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        let level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_owned());
        EnvFilter::new(format!("autocatalog_whatsapp={level},tower_http={level}"))
    });

    let json_logs = matches!(
        std::env::var("LOG_FORMAT")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "json"
    );

    if json_logs {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("Received Ctrl+C; shutting down gracefully"),
        _ = terminate => tracing::info!("Received SIGTERM; shutting down gracefully"),
    }
}
