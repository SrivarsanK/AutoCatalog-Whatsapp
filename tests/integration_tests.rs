use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use autocatalog_whatsapp::bot::BotEngine;
use autocatalog_whatsapp::build_http_client;
use autocatalog_whatsapp::catalog::{CatalogStore, parse_catalog_csv, search_products};
use autocatalog_whatsapp::config::{Config, ConfigError, RunMode, SecretString};
use autocatalog_whatsapp::http::{
    AppState, WebhookDispatcher, build_router, sign_webhook_body, verify_token_constant_time,
    verify_webhook_signature,
};
use autocatalog_whatsapp::i18n::Lang;
use autocatalog_whatsapp::rate_limit::{FailurePenaltyLimiter, KeyedLimiter};
use autocatalog_whatsapp::storage::StateStore;
use autocatalog_whatsapp::studio::StudioRuntime;
use autocatalog_whatsapp::whatsapp::{
    AdminNotifier, MemoryTransport, MetaCloudTransport, OutboundReply, ReplyMode, TransportKind,
    WhatsAppTransport,
};
use tokio::sync::Semaphore;

const PARITY_CSV: &str = "\
sku,name,category,description,keywords
SKU001,Blue Shirt,Apparel,A nice blue shirt,shirt casual
SKU002,Red Shirt,Apparel,A bright red shirt,shirt vibrant
SKU003,Pants,Apparel,Comfy jeans,pants casual
SKU004,Shoes,Footwear,Running shoes,shoes sports
";

fn test_config_with(overrides: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in overrides {
        map.insert((*k).to_owned(), (*v).to_owned());
    }
    Config::from_lookup(|key| map.get(key).cloned())
}

async fn spawn_mock_server(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback test port");
    let addr = listener.local_addr().expect("read local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn parity_suite_matches_all_original_verify_js_cases() {
    let mock_url =
        spawn_mock_server(Router::new().route("/csv", get(|| async { PARITY_CSV }))).await;
    let client = build_http_client().expect("http client");
    let catalog = Arc::new(CatalogStore::remote(format!("{mock_url}/csv"), client, 300));
    let storage = StateStore::open(":memory:").expect("in-memory sqlite");
    let admin = Arc::new(AdminNotifier::new(Some("9999999999".to_owned())));
    let transport = MemoryTransport::new();
    let bot = BotEngine::new(
        Arc::clone(&catalog),
        storage,
        admin,
        KeyedLimiter::per_minute(100),
        ReplyMode::NativeMeta {
            catalog_id: "mock_catalog_id".to_owned(),
        },
        Some("support@test.com".to_owned()),
    );

    // Test 1: Fetch Catalog
    let fetched = catalog.fetch_catalog().await.expect("fetch catalog");
    assert_eq!(fetched.products.len(), 4);
    assert_eq!(fetched.products[0].sku, "SKU001");

    // Test 2: Search Catalog ("shirt")
    let shirts = search_products(&fetched.products, "shirt");
    assert_eq!(shirts.len(), 2);

    // Test 3: Handler (No match)
    bot.handle_message("12345", "xyz", &transport, None, None)
        .await;
    let replies = transport.take_replies();
    assert_eq!(replies.len(), 1);
    let wire = replies[0].to_meta_json();
    assert_eq!(wire["type"], "text");
    assert!(
        wire["text"]["body"]
            .as_str()
            .unwrap()
            .contains("No products found")
    );

    // Test 4: Handler (Single match)
    bot.handle_message("12345", "shoes", &transport, None, None)
        .await;
    let replies = transport.take_replies();
    let wire = replies[0].to_meta_json();
    assert_eq!(wire["type"], "interactive");
    assert_eq!(wire["interactive"]["type"], "product");
    assert_eq!(
        wire["interactive"]["action"]["product_retailer_id"],
        "SKU004"
    );

    // Test 5: Handler (Multiple match)
    bot.handle_message("12345", "shirt", &transport, None, None)
        .await;
    let replies = transport.take_replies();
    let wire = replies[0].to_meta_json();
    assert_eq!(wire["interactive"]["type"], "product_list");
    assert_eq!(
        wire["interactive"]["action"]["sections"][0]["product_items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Test 6: Handler (Language switch to Hindi)
    bot.handle_message("12345", "hindi", &transport, None, None)
        .await;
    let replies = transport.take_replies();
    assert!(
        replies[0].to_meta_json()["text"]["body"]
            .as_str()
            .unwrap()
            .contains("हिंदी")
    );

    // Test 7: Handler (Greeting in Hindi)
    bot.handle_message("12345", "hi", &transport, None, None)
        .await;
    let replies = transport.take_replies();
    assert!(
        replies[0].to_meta_json()["text"]["body"]
            .as_str()
            .unwrap()
            .contains("स्वागत")
    );

    // Test 8: Admin Notification & 1/min Rate Limiting on Catalog Failure
    let failing_url = spawn_mock_server(
        Router::new().route("/fail", get(|| async { StatusCode::INTERNAL_SERVER_ERROR })),
    )
    .await;
    let failing_catalog = Arc::new(CatalogStore::remote(
        format!("{failing_url}/fail"),
        build_http_client().expect("http client"),
        300,
    ));
    let failing_storage = StateStore::open(":memory:").expect("sqlite");
    let failing_admin = Arc::new(AdminNotifier::new(Some("9999999999".to_owned())));
    let failing_bot = BotEngine::new(
        failing_catalog,
        failing_storage,
        failing_admin,
        KeyedLimiter::per_minute(100),
        ReplyMode::NativeMeta {
            catalog_id: "mock_catalog_id".to_owned(),
        },
        Some("support@test.com".to_owned()),
    );

    failing_bot
        .handle_message("12345", "shirt", &transport, None, None)
        .await;
    let first_err_replies = transport.take_replies();
    assert_eq!(
        first_err_replies.len(),
        3,
        "2 admin alerts + 1 user error message"
    );
    let admin_msgs: Vec<_> = first_err_replies
        .iter()
        .filter(|r| matches!(r, OutboundReply::Text { body, .. } if body.contains("System Error")))
        .collect();
    assert_eq!(admin_msgs.len(), 2);
    let user_msg = first_err_replies.iter().find(|r| {
        matches!(r, OutboundReply::Text { to, body } if to == "12345" && body.contains("experiencing a temporary issue") && body.contains("support@test.com"))
    });
    assert!(user_msg.is_some());

    // Second error within 60s must throttle both admin alerts and ONLY send the user error reply.
    failing_bot
        .handle_message("12345", "shirt", &transport, None, None)
        .await;
    let second_err_replies = transport.take_replies();
    assert_eq!(
        second_err_replies.len(),
        1,
        "admin alerts must be rate-limited to 1/min per error type"
    );
}

#[tokio::test]
async fn tamil_and_hindi_localized_errors_omit_undefined_when_support_contact_unset() {
    let failing_url =
        spawn_mock_server(Router::new().route("/fail", get(|| async { StatusCode::BAD_GATEWAY })))
            .await;
    let catalog = Arc::new(CatalogStore::remote(
        format!("{failing_url}/fail"),
        build_http_client().expect("http client"),
        300,
    ));
    let storage = StateStore::open(":memory:").expect("sqlite");
    let bot = BotEngine::new(
        catalog,
        storage,
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(100),
        ReplyMode::TextCard,
        None,
    );
    let transport = MemoryTransport::new();

    bot.handle_message("919900001111", "தமிழ்", &transport, None, None)
        .await;
    let switch_replies = transport.take_replies();
    assert!(matches!(
        &switch_replies[0],
        OutboundReply::Text { body, .. } if body.contains("தமிழுக்கு")
    ));

    bot.handle_message("919900001111", "kurti", &transport, None, None)
        .await;
    let err_replies = transport.take_replies();
    let OutboundReply::Text { body, .. } = &err_replies[0] else {
        panic!("expected text error reply");
    };
    assert!(body.contains("தற்காலிக"));
    assert!(!body.contains("undefined"));

    bot.handle_message("919900002222", "हिंदी", &transport, None, None)
        .await;
    let _ = transport.take_replies();
    bot.handle_message("919900002222", "kurti", &transport, None, None)
        .await;
    let hi_err = transport.take_replies();
    let OutboundReply::Text { body, .. } = &hi_err[0] else {
        panic!("expected text error reply");
    };
    assert!(body.contains("अस्थायी"));
    assert!(!body.contains("undefined"));
}

#[tokio::test]
async fn dual_mode_zero_commerce_manager_cards_smarter_search_and_length_bounds() {
    let catalog = Arc::new(CatalogStore::bundled(300));
    let storage = StateStore::open(":memory:").expect("sqlite");
    let bot = BotEngine::new(
        catalog,
        storage,
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(100),
        ReplyMode::TextCard,
        None,
    );
    let transport = MemoryTransport::new();

    // Price filter query: "kurti <= 500" -> single ₹449 Jaipur Cotton Kurti card.
    let outcome = bot
        .handle_message("919800000001", "kurti <= 500", &transport, None, None)
        .await;
    assert_eq!(outcome.matched_count, 1);
    let replies = transport.take_replies();
    let OutboundReply::Text { body, .. } = &replies[0] else {
        panic!("expected zero-setup formatted text card");
    };
    assert!(body.contains("Jaipur Cotton Kurti"));
    assert!(body.contains("₹449"));
    assert!(body.contains("SKU-101"));
    assert!(body.contains("upi://pay"));

    // Typo tolerance: "shrt" -> matches 2 shirts as numbered text list.
    let outcome = bot
        .handle_message("919800000001", "shrt", &transport, None, None)
        .await;
    assert_eq!(outcome.matched_count, 2);
    let replies = transport.take_replies();
    let OutboundReply::Text { body, .. } = &replies[0] else {
        panic!("expected formatted list card");
    };
    assert!(body.contains("Found 2 products"));
    assert!(body.contains("SKU-103"));
    assert!(body.contains("SKU-104"));

    // "all" caps at 10 items even though bundled catalog has 12.
    let outcome = bot
        .handle_message("919800000001", "all", &transport, None, None)
        .await;
    assert_eq!(outcome.matched_count, 10);

    // Oversized descriptions must stay within Meta's 1024-char image caption and 4096-char text limits.
    let huge_desc = "अ".repeat(3000);
    let img_csv = format!(
        "sku,name,category,description,keywords,price,currency,stock,image_url\nIMG1,Masala Chai,Tea,{huge_desc},tea chai,199,INR,5,https://example.com/chai.jpg\n"
    );
    let custom = parse_catalog_csv(&img_csv).expect("parse csv");
    let _ = transport.take_replies();
    bot.handle_message("919800000001", "chai", &transport, None, Some(&custom))
        .await;
    let img_replies = transport.take_replies();
    match &img_replies[0] {
        OutboundReply::ImageCard {
            image_url, caption, ..
        } => {
            assert_eq!(image_url, "https://example.com/chai.jpg");
            assert!(caption.contains("₹199"));
            assert!(caption.chars().count() <= 1024);
        }
        other => panic!("expected ImageCard, got {other:?}"),
    }

    // UTF-8 multi-byte > 100 char clamp must never panic.
    let long_tamil = "த".repeat(140);
    let outcome = bot
        .handle_message("919800000001", &long_tamil, &transport, None, None)
        .await;
    assert_eq!(outcome.matched_count, 0);
}

#[tokio::test]
async fn stale_cache_fallback_single_flight_and_failed_refresh_backoff() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_now = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let calls_c = Arc::clone(&calls);
    let fail_c = Arc::clone(&fail_now);

    let mock_url = spawn_mock_server(Router::new().route(
        "/sheet.csv",
        get(move || {
            let calls = Arc::clone(&calls_c);
            let fail = Arc::clone(&fail_c);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                if fail.load(Ordering::SeqCst) {
                    (StatusCode::SERVICE_UNAVAILABLE, "sheets down")
                } else {
                    (StatusCode::OK, PARITY_CSV)
                }
            }
        }),
    ))
    .await;

    let store = Arc::new(
        CatalogStore::remote(
            format!("{mock_url}/sheet.csv"),
            build_http_client().expect("http client"),
            1,
        )
        .with_failure_backoff(Duration::from_secs(10)),
    );

    // 8 concurrent cold-cache requests -> exactly 1 upstream GET.
    let mut handles = Vec::new();
    for _ in 0..8 {
        let s = Arc::clone(&store);
        handles.push(tokio::spawn(async move { s.fetch_catalog().await }));
    }
    for h in handles {
        let res = h.await.expect("join").expect("catalog ok");
        assert_eq!(res.products.len(), 4);
        assert!(!res.served_stale);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Expire TTL, break upstream, and fire 6 concurrent expired-cache requests:
    // failure backoff must coalesce waiters so upstream is hit ONLY ONCE more (total = 2)!
    tokio::time::sleep(Duration::from_millis(1100)).await;
    fail_now.store(true, Ordering::SeqCst);

    let mut fail_handles = Vec::new();
    for _ in 0..6 {
        let s = Arc::clone(&store);
        fail_handles.push(tokio::spawn(async move { s.fetch_catalog().await }));
    }
    for h in fail_handles {
        let res = h
            .await
            .expect("join")
            .expect("should fall back to stale cache");
        assert!(res.served_stale);
        assert!(res.fetch_error.is_some());
        assert_eq!(res.products.len(), 4);
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "failed expired-cache refresh must coalesce waiting callers via retry backoff"
    );
    let snap = store.health_snapshot().await;
    assert!(snap.stale);
    assert!(snap.cache_age_secs.unwrap_or(0) >= 1);
}

#[test]
fn config_fails_closed_on_secrets_transport_and_http_meta_base() {
    assert!(matches!(
        test_config_with(&[("VERIFY_TOKEN", "tok")]),
        Err(ConfigError::MissingRequired("APP_SECRET"))
    ));

    assert!(matches!(
        test_config_with(&[("APP_SECRET", "sec"), ("VERIFY_TOKEN", "   ")]),
        Err(ConfigError::MissingRequired("VERIFY_TOKEN"))
    ));

    // Production without WA_TOKEN or PHONE_ID must fail closed unless ALLOW_DRY_RUN_TRANSPORT=true.
    assert!(matches!(
        test_config_with(&[("APP_SECRET", "sec"), ("VERIFY_TOKEN", "tok")]),
        Err(ConfigError::MissingRequired("WA_TOKEN"))
    ));
    assert!(matches!(
        test_config_with(&[
            ("APP_SECRET", "sec"),
            ("VERIFY_TOKEN", "tok"),
            ("WA_TOKEN", "wa")
        ]),
        Err(ConfigError::MissingRequired("PHONE_ID"))
    ));

    // Production rejects cleartext http:// META_API_BASE (CWE-319).
    assert!(matches!(
        test_config_with(&[
            ("APP_SECRET", "sec"),
            ("VERIFY_TOKEN", "tok"),
            ("WA_TOKEN", "wa"),
            ("PHONE_ID", "pid"),
            ("META_API_BASE", "http://graph.example.com"),
        ]),
        Err(ConfigError::InvalidValue {
            key: "META_API_BASE",
            ..
        })
    ));

    let sim_ok = test_config_with(&[("SIMULATOR_ONLY", "true")]).expect("simulator_only allowed");
    assert_eq!(sim_ok.run_mode, RunMode::SimulatorOnly);
    assert!(sim_ok.simulator_enabled);
    assert!(sim_ok.app_secret.is_none());

    let prod_ok = test_config_with(&[
        ("APP_SECRET", "super-secret"),
        ("VERIFY_TOKEN", "verify-tok"),
        ("WA_TOKEN", "wa-secret-token"),
        ("PHONE_ID", "100200300"),
    ])
    .expect("prod config valid");
    assert!(
        !prod_ok.simulator_enabled,
        "SIMULATOR_ENABLED must default to false in production mode"
    );
    let dbg = format!("{prod_ok:?}");
    assert!(!dbg.contains("super-secret"));
    assert!(!dbg.contains("verify-tok"));
    assert!(!dbg.contains("wa-secret-token"));
    assert!(dbg.contains("[REDACTED]"));
}

#[test]
fn hmac_and_verify_token_helpers_are_fail_closed() {
    assert!(!verify_token_constant_time("", ""));
    assert!(!verify_token_constant_time("abc", ""));
    assert!(!verify_token_constant_time("wrong", "expected"));
    assert!(verify_token_constant_time("expected", "expected"));

    let body = br#"{"entry":[]}"#;
    let valid_sig = sign_webhook_body("my-secret", body);
    assert!(verify_webhook_signature(
        "my-secret",
        Some(&valid_sig),
        body
    ));
    assert!(!verify_webhook_signature("", Some(&valid_sig), body));
    assert!(!verify_webhook_signature("my-secret", None, body));
    assert!(!verify_webhook_signature(
        "my-secret",
        Some("badprefix"),
        body
    ));
    assert!(!verify_webhook_signature(
        "my-secret",
        Some("sha256=zzzz"),
        body
    ));
    assert!(!verify_webhook_signature(
        "my-secret",
        Some("sha256=abcd"),
        body
    ));
    assert!(!verify_webhook_signature(
        "wrong-secret",
        Some(&valid_sig),
        body
    ));
    assert!(!verify_webhook_signature(
        "my-secret",
        Some(&valid_sig),
        br#"{"entry":[1]}"#
    ));
}

#[tokio::test]
async fn sqlite_persists_languages_without_plaintext_phone_and_recovers_pending_webhooks() {
    let tmp = tempfile::NamedTempFile::new().expect("temp db file");
    let path = tmp.path().to_string_lossy().to_string();

    {
        let store = StateStore::open(&path).expect("open sqlite");
        assert_eq!(
            store.get_user_language("919876543210").await.unwrap(),
            Lang::En
        );
        store
            .set_user_language("919876543210", Lang::Ta)
            .await
            .expect("save lang");
        store
            .set_user_language("919700001111", Lang::Ta)
            .await
            .expect("save pending sender lang");

        // Simulate a webhook message enqueued before an unexpected crash.
        let inserted = store
            .enqueue_webhook_message(
                "wamid.crash.1",
                "phone_owner_a",
                "919700001111",
                "hi",
                86_400,
            )
            .await
            .expect("enqueue pending");
        assert!(inserted);
    }

    // Reopen fresh connection from disk -> another phone_id MUST NOT claim phone_owner_a's pending work!
    let reopened = StateStore::open(&path).expect("reopen sqlite");
    assert_eq!(
        reopened.get_user_language("919876543210").await.unwrap(),
        Lang::Ta
    );

    let catalog = Arc::new(CatalogStore::bundled(300));
    let bot = Arc::new(BotEngine::new(
        catalog,
        reopened.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(50),
        ReplyMode::TextCard,
        None,
    ));
    let transport = Arc::new(MemoryTransport::new());
    let dispatcher = WebhookDispatcher::new(bot, reopened.clone(), transport.clone(), 8);

    let wrong_owner = dispatcher.resume_pending("phone_owner_b").await.unwrap();
    assert_eq!(
        wrong_owner, 0,
        "different PHONE_ID must never replay another business number's pending messages"
    );

    let resumed = dispatcher.resume_pending("phone_owner_a").await.unwrap();
    assert_eq!(resumed, 1, "pending message must be recovered on restart");
    assert!(dispatcher.drain(Duration::from_secs(3)).await);

    let replies = transport.take_replies();
    assert_eq!(replies.len(), 1);
    assert!(matches!(
        &replies[0],
        OutboundReply::Text { body, .. } if body.contains("பட்டியலுக்கு வருக")
    ));

    // Pending queue is now empty and duplicate redelivery is skipped.
    assert!(
        reopened
            .load_pending_messages("phone_owner_a")
            .await
            .unwrap()
            .is_empty()
    );
    let dup = reopened
        .enqueue_webhook_message(
            "wamid.crash.1",
            "phone_owner_a",
            "919700001111",
            "hi",
            86_400,
        )
        .await
        .unwrap();
    assert!(!dup);

    // Ensure user_languages never writes plaintext phone numbers to disk.
    let raw_bytes = std::fs::read(&path).expect("read db file");
    let raw_str = String::from_utf8_lossy(&raw_bytes);
    assert!(
        !raw_str.contains("919876543210"),
        "user_languages must store SHA-256 hashes, never plaintext phone numbers"
    );
}

#[tokio::test]
async fn sqlite_migrates_legacy_schema_and_paces_recovered_messages() {
    let tmp = tempfile::NamedTempFile::new().expect("temp db file");
    let path = tmp.path().to_string_lossy().to_string();

    // Seed an earlier 2-column processed_messages table WITHOUT status/phone_id/sender/body.
    {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_secs() as i64;
        let conn = rusqlite::Connection::open(&path).expect("open legacy sqlite");
        conn.execute_batch(
            "CREATE TABLE user_languages (
                 sender_hash TEXT PRIMARY KEY,
                 lang TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE processed_messages (
                 message_id TEXT PRIMARY KEY,
                 received_at INTEGER NOT NULL
             );",
        )
        .expect("seed legacy schema");
        conn.execute(
            "INSERT INTO processed_messages (message_id, received_at) VALUES (?1, ?2)",
            rusqlite::params!["wamid.legacy.1", now_secs],
        )
        .expect("seed recent legacy row");
    }

    // Opening StateStore on the legacy DB MUST migrate columns BEFORE creating idx_processed_messages_status!
    let store = StateStore::open(&path).expect("migrate legacy sqlite cleanly");

    // Existing legacy ID must still be deduplicated.
    let dup = store
        .enqueue_webhook_message("wamid.legacy.1", "phone_1", "919111111111", "hi", 86_400)
        .await
        .expect("check legacy dedup");
    assert!(!dup);

    // Enqueue 2 pending commands for one sender under a tight 1-token / 30ms rate limiter:
    // recovery must PACE them instead of dropping the 2nd command!
    assert!(
        store
            .enqueue_webhook_message("wamid.pace.1", "phone_1", "919222222222", "hindi", 86_400)
            .await
            .unwrap()
    );
    assert!(
        store
            .enqueue_webhook_message("wamid.pace.2", "phone_1", "919222222222", "tamil", 86_400)
            .await
            .unwrap()
    );

    let catalog = Arc::new(CatalogStore::bundled(300));
    let bot = Arc::new(BotEngine::new(
        catalog,
        store.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::with_interval(Duration::from_millis(30)),
        ReplyMode::TextCard,
        None,
    ));
    let transport = Arc::new(MemoryTransport::new());
    let dispatcher = WebhookDispatcher::new(bot, store.clone(), transport.clone(), 4);

    let resumed = dispatcher.resume_pending("phone_1").await.unwrap();
    assert_eq!(resumed, 2);
    assert!(dispatcher.drain(Duration::from_secs(3)).await);

    // Both commands were applied in order -> final persisted language MUST be Tamil (not dropped!).
    assert_eq!(
        store.get_user_language("919222222222").await.unwrap(),
        Lang::Ta
    );
    assert_eq!(transport.take_replies().len(), 2);

    // Verify non-replaying startup opens a DB containing unowned legacy pending rows cleanly,
    // while live MetaCloud recovery refuses startup with explicit UnownedPendingMigration guidance.
    {
        let tmp_unowned = tempfile::NamedTempFile::new().expect("temp unowned db");
        let unowned_path = tmp_unowned.path().to_string_lossy().to_string();
        let conn = rusqlite::Connection::open(&unowned_path).expect("open unowned legacy db");
        conn.execute_batch(
            "CREATE TABLE processed_messages (
                 message_id TEXT PRIMARY KEY,
                 sender TEXT NOT NULL DEFAULT '',
                 body TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL DEFAULT 'pending',
                 received_at INTEGER NOT NULL
             );
             INSERT INTO processed_messages (message_id, sender, body, status, received_at)
             VALUES ('wamid.unowned.1', '919333333333', 'hi', 'pending', 1700000000);",
        )
        .expect("seed unowned pending row");
        drop(conn);

        let opened = StateStore::open(&unowned_path)
            .expect("non-replaying open must succeed even when unowned rows exist");
        let err = opened.load_pending_messages("phone_1").await.expect_err(
            "live recovery must refuse silent exclusion of unowned legacy pending rows",
        );
        assert!(matches!(
            err,
            autocatalog_whatsapp::storage::StorageError::UnownedPendingMigration(1)
        ));
    }
}

#[tokio::test]
async fn per_sender_rate_limiter_isolates_senders() {
    let catalog = Arc::new(CatalogStore::bundled(300));
    let storage = StateStore::open(":memory:").expect("sqlite");
    let bot = BotEngine::new(
        catalog,
        storage,
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(2),
        ReplyMode::TextCard,
        None,
    );
    let transport = MemoryTransport::new();

    let r1 = bot
        .handle_message("sender_a", "hi", &transport, None, None)
        .await;
    let r2 = bot
        .handle_message("sender_a", "hi", &transport, None, None)
        .await;
    let r3 = bot
        .handle_message("sender_a", "hi", &transport, None, None)
        .await;
    assert!(!r1.rate_limited);
    assert!(!r2.rate_limited);
    assert!(r3.rate_limited);

    let rb = bot
        .handle_message("sender_b", "hi", &transport, None, None)
        .await;
    assert!(!rb.rate_limited);
    assert_eq!(transport.take_replies().len(), 3);
}

#[tokio::test]
async fn webhook_routes_enforce_security_ordered_batch_and_idempotent_dedup() {
    let cfg = test_config_with(&[
        ("APP_SECRET", "test-app-secret"),
        ("VERIFY_TOKEN", "test-verify-token"),
        ("WA_TOKEN", "test-wa-token"),
        ("PHONE_ID", "test-phone-id"),
        ("DB_PATH", ":memory:"),
        ("SIMULATOR_ENABLED", "true"),
    ])
    .expect("config");

    let catalog = Arc::new(CatalogStore::bundled(300));
    let storage = StateStore::open(":memory:").expect("sqlite");
    let transport = Arc::new(MemoryTransport::new());
    let bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        storage.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(50),
        ReplyMode::TextCard,
        None,
    ));
    let dispatcher =
        WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), transport.clone(), 16);

    let studio = StudioRuntime::for_test(&cfg, TransportKind::MetaCloud);
    let state = AppState {
        config: Arc::new(cfg),
        bot: Arc::clone(&bot),
        simulator_bot: bot,
        catalog,
        storage,
        transport_kind: TransportKind::MetaCloud,
        dispatcher: dispatcher.clone(),
        studio,
        webhook_ingress_limiter: KeyedLimiter::per_minute(600),
        webhook_auth_fail_limiter: FailurePenaltyLimiter::per_minute(30),
        webhook_ingress_semaphore: Arc::new(Semaphore::new(64)),
        simulator_limiter: KeyedLimiter::per_minute(60),
        simulator_global_limiter: KeyedLimiter::per_minute(300),
        started_at: Instant::now(),
    };
    let app = build_router(state);

    // 1. GET /webhook fails closed on wrong token
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/webhook?hub.mode=subscribe&hub.verify_token=wrong&hub.challenge=hello123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 2. GET /webhook succeeds with text/plain + nosniff
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/webhook?hub.mode=subscribe&hub.verify_token=test-verify-token&hub.challenge=challenge_xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body_bytes[..], b"challenge_xyz");

    // 3. Same sender sends `tamil` then `hi` in ONE batch -> strict FIFO order must reply in Tamil!
    // Plus a second distinct sender in entry[1], AND a foreign business phone_number_id in entry[2] that MUST be ignored!
    let batched_payload = json!({
        "entry": [
            {
                "changes": [
                    {
                        "value": {
                            "metadata": { "phone_number_id": "test-phone-id" },
                            "messages": [
                                { "id": "wamid.1", "from": "911111111111", "type": "text", "text": { "body": "tamil" } },
                                { "id": "wamid.2", "from": "911111111111", "type": "text", "text": { "body": "hi" } }
                            ]
                        }
                    }
                ]
            },
            {
                "changes": [
                    {
                        "value": {
                            "metadata": { "phone_number_id": "test-phone-id" },
                            "messages": [
                                { "id": "wamid.3", "from": "913333333333", "type": "text", "text": { "body": "SKU-105" } }
                            ]
                        }
                    }
                ]
            },
            {
                "changes": [
                    {
                        "value": {
                            "metadata": { "phone_number_id": "foreign-business-999" },
                            "messages": [
                                { "id": "wamid.foreign", "from": "914444444444", "type": "text", "text": { "body": "hi" } }
                            ]
                        }
                    }
                ]
            }
        ]
    })
    .to_string();

    let unsigned_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(batched_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unsigned_resp.status(), StatusCode::FORBIDDEN);

    let sig = sign_webhook_body("test-app-secret", batched_payload.as_bytes());
    let signed_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(batched_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(signed_resp.status(), StatusCode::OK);

    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    let replies = transport.snapshot();
    assert_eq!(replies.len(), 3, "all 3 batched messages must be processed");

    let sender1_replies: Vec<&str> = replies
        .iter()
        .filter_map(|r| match r {
            OutboundReply::Text { to, body } if to == "911111111111" => Some(body.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sender1_replies.len(), 2);
    assert!(sender1_replies[0].contains("தமிழுக்கு"));
    assert!(
        sender1_replies[1].contains("பட்டியலுக்கு வருக"),
        "second message from same sender must observe persisted Tamil preference in FIFO order"
    );

    // 4. Replay exact same signed webhook (Meta retry) -> 0 duplicate replies!
    let retry_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(batched_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(retry_resp.status(), StatusCode::OK);
    assert!(dispatcher.drain(Duration::from_secs(2)).await);
    assert_eq!(
        transport.snapshot().len(),
        3,
        "duplicate message IDs must be deduplicated"
    );
}

#[tokio::test]
async fn simulator_isolates_admin_alerts_and_hides_upstream_sheet_url() {
    let failing_url = spawn_mock_server(Router::new().route(
        "/secret-token-path/csv",
        get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
    ))
    .await;

    let cfg = test_config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ADMIN_PHONE", "919000012345"),
        (
            "SHEET_CSV_URL",
            &format!("{failing_url}/secret-token-path/csv"),
        ),
    ])
    .expect("config");

    let catalog = Arc::new(CatalogStore::remote(
        format!("{failing_url}/secret-token-path/csv"),
        build_http_client().expect("http client"),
        300,
    ));
    let storage = StateStore::open(":memory:").expect("sqlite");
    let admin = Arc::new(AdminNotifier::new(Some("919000012345".to_owned())));
    let bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        storage.clone(),
        admin,
        KeyedLimiter::per_minute(50),
        ReplyMode::TextCard,
        None,
    ));
    let live_transport = Arc::new(MemoryTransport::new());
    let dispatcher =
        WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), live_transport.clone(), 8);

    let studio = StudioRuntime::for_test(&cfg, TransportKind::DryRun);
    let state = AppState {
        config: Arc::new(cfg),
        bot: Arc::clone(&bot),
        simulator_bot: Arc::clone(&bot),
        catalog,
        storage,
        transport_kind: TransportKind::DryRun,
        dispatcher,
        studio,
        webhook_ingress_limiter: KeyedLimiter::per_minute(600),
        webhook_auth_fail_limiter: FailurePenaltyLimiter::per_minute(30),
        webhook_ingress_semaphore: Arc::new(Semaphore::new(64)),
        simulator_limiter: KeyedLimiter::per_minute(60),
        simulator_global_limiter: KeyedLimiter::per_minute(300),
        started_at: Instant::now(),
    };
    let app = build_router(state);

    // 1. /api/catalog failure must NOT leak SHEET_CSV_URL or secret path.
    let cat_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/catalog")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cat_res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let cat_body = String::from_utf8(
        cat_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(!cat_body.contains("secret-token-path"));

    // 2. Simulated failure must NEVER leak ADMIN_PHONE or consume the live AdminNotifier cooldown.
    let sim_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "session_id": "pub-caller", "message": "all" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_res.status(), StatusCode::OK);
    let sim_body = String::from_utf8(
        sim_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        !sim_body.contains("919000012345"),
        "simulator response must never expose ADMIN_PHONE"
    );
    assert!(
        !sim_body.contains("System Error"),
        "simulator response must never include admin alert text"
    );

    // 3. Subsequent LIVE message failure MUST still receive its admin alerts (cooldown untouched!).
    bot.handle_message("919888888888", "all", live_transport.as_ref(), None, None)
        .await;
    let live_replies = live_transport.take_replies();
    let admin_alerts = live_replies
        .iter()
        .filter(|r| r.recipient() == "919000012345")
        .count();
    assert_eq!(
        admin_alerts, 2,
        "live admin alerts must not be suppressed by earlier simulator failures"
    );
}

#[tokio::test]
async fn simulator_ui_health_and_api_work_without_meta_credentials() {
    // Even if stale WA_TOKEN/PHONE_ID remain in env, SIMULATOR_ONLY must enforce DryRunTransport
    // and never touch the production DB or send live Meta requests.
    let tmp_prod_db = tempfile::NamedTempFile::new().expect("temp prod db");
    let prod_db_path = tmp_prod_db.path().to_string_lossy().to_string();
    let cfg = test_config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", &prod_db_path),
        ("APP_SECRET", "sim-only-secret"),
        ("WA_TOKEN", "stale-live-token"),
        ("PHONE_ID", "stale-phone-id"),
    ])
    .expect("simulator_only config");
    let state = autocatalog_whatsapp::build_app_state(cfg).expect("app state");
    assert_eq!(
        state.transport_kind,
        TransportKind::DryRun,
        "SIMULATOR_ONLY must never acquire live MetaCloud transport"
    );
    let prod_storage_ref = state.storage.clone();
    let app = build_router(state);

    let root = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    let csp = root
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(!csp.contains("unsafe-inline"));

    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let h_json: Value =
        serde_json::from_slice(&health.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(h_json["status"], "ok");
    assert_eq!(h_json["mode"], "simulator_only");
    assert_eq!(h_json["transport"], "dry_run");

    // Signed POST /webhook in DryRun mode MUST reject with 503 BEFORE enqueuing into SQLite!
    let signed_payload = r#"{"entry":[{"changes":[{"value":{"metadata":{"phone_number_id":"stale-phone-id"},"messages":[{"id":"wamid.dryrun.1","from":"919999999999","type":"text","text":{"body":"hi"}}]}}]}]}"#;
    let sig = sign_webhook_body("sim-only-secret", signed_payload.as_bytes());
    let wh = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(signed_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(prod_storage_ref.count_pending_messages().await.unwrap(), 0);

    let sim1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "session_id": "test-sim", "message": "tamil" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim1.status(), StatusCode::OK);
    let s1_json: Value =
        serde_json::from_slice(&sim1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(s1_json["language"], "ta");
    // Unauthenticated simulator session language MUST NOT write to the live production SQLite DB!
    assert_eq!(
        prod_storage_ref
            .get_user_language("sim:test-sim")
            .await
            .unwrap(),
        Lang::En
    );

    let sim2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "session_id": "test-sim",
                        "message": "all",
                        "reply_mode": "native_meta"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim2.status(), StatusCode::OK);
    let s2_json: Value =
        serde_json::from_slice(&sim2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(s2_json["language"], "ta");
    assert_eq!(s2_json["matched_count"], 10);
    assert_eq!(
        s2_json["replies"][0]["meta_wire_json"]["interactive"]["header"]["text"],
        "முழு தயாரிப்பு பட்டியல்"
    );

    let sim_custom = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "session_id": "custom-csv-sim",
                        "message": "masala",
                        "reply_mode": "text_card",
                        "custom_csv": "sku,name,category,description,keywords,price,currency,stock\nCHAI-9,Assam Masala Chai,Tea,Fresh CTC blend,tea chai masala,210,INR,15"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_custom.status(), StatusCode::OK);
    let sc_json: Value =
        serde_json::from_slice(&sim_custom.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(sc_json["catalog_count"], 1);
    assert_eq!(sc_json["matched_count"], 1);
    assert!(
        sc_json["replies"][0]["reply"]["body"]
            .as_str()
            .unwrap()
            .contains("Assam Masala Chai")
    );
}

#[tokio::test]
async fn meta_cloud_transport_retries_transient_503_and_calls_v22() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let captured_auth = Arc::new(tokio::sync::Mutex::new(String::new()));

    let mock_router = Router::new()
        .route(
            "/v22.0/phone_42/messages",
            post(
                |AxumState((cnt, auth_store)): AxumState<(
                    Arc<AtomicUsize>,
                    Arc<tokio::sync::Mutex<String>>,
                )>,
                 headers: axum::http::HeaderMap,
                 axum::Json(body): axum::Json<Value>| async move {
                    let n = cnt.fetch_add(1, Ordering::SeqCst);
                    if let Some(a) = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                    {
                        *auth_store.lock().await = a.to_owned();
                    }
                    assert_eq!(body["messaging_product"], "whatsapp");
                    if n == 0 {
                        (StatusCode::SERVICE_UNAVAILABLE, "temporary meta outage")
                    } else {
                        (StatusCode::OK, r#"{"messages":[{"id":"wamid.ok"}]}"#)
                    }
                },
            ),
        )
        .with_state((Arc::clone(&attempts), Arc::clone(&captured_auth)));

    let base_url = spawn_mock_server(mock_router).await;
    let transport = MetaCloudTransport::new(
        build_http_client().expect("client"),
        &base_url,
        "v22.0",
        "phone_42",
        SecretString::new("meta_secret_token"),
    )
    .with_retry_policy(2, Duration::from_millis(10));

    let reply = OutboundReply::Text {
        to: "919876543210".to_owned(),
        body: "Hello".to_owned(),
    };
    transport
        .send(&reply)
        .await
        .expect("should succeed on retry");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        captured_auth.lock().await.as_str(),
        "Bearer meta_secret_token"
    );
}

#[tokio::test]
async fn recovered_and_live_dispatch_share_single_per_sender_quota() {
    let storage = StateStore::open(":memory:").expect("sqlite");
    assert!(
        storage
            .enqueue_webhook_message("wamid.rec.1", "phone_1", "sender_shared", "hi", 86_400)
            .await
            .unwrap()
    );

    let bot = Arc::new(BotEngine::new(
        Arc::new(CatalogStore::bundled(300)),
        storage.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(1),
        ReplyMode::TextCard,
        None,
    ));
    let transport = Arc::new(MemoryTransport::new());
    let dispatcher =
        WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), transport.clone(), 4);

    // Recover 1 message under SENDER_RATE_LIMIT_PER_MIN=1 -> consumes the shared token!
    assert_eq!(dispatcher.resume_pending("phone_1").await.unwrap(), 1);
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(transport.take_replies().len(), 1);

    // An immediate live message for the SAME sender within 60s MUST be rate-limited!
    let live_same = bot
        .handle_message("sender_shared", "hi", transport.as_ref(), None, None)
        .await;
    assert!(
        live_same.rate_limited,
        "live dispatch must observe quota consumed by recovered dispatch for the same sender"
    );
    assert!(transport.take_replies().is_empty());

    // A distinct sender remains unaffected.
    let live_other = bot
        .handle_message("sender_other", "hi", transport.as_ref(), None, None)
        .await;
    assert!(!live_other.rate_limited);
    assert_eq!(transport.take_replies().len(), 1);
}

#[tokio::test]
async fn sqlite_uses_wal_and_prunes_bounded_languages_by_write_order() {
    // 1. Verify disk-backed SQLite persists WAL mode (connection-local PRAGMA synchronous = FULL
    //    is verified directly on StateStore.conn inside storage::tests).
    let tmp = tempfile::NamedTempFile::new().expect("temp db");
    let path = tmp.path().to_string_lossy().to_string();
    let _disk_store = StateStore::open(&path).expect("open disk sqlite");

    let conn = rusqlite::Connection::open(&path).expect("inspect pragmas");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("query journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    drop(conn);

    // 2. Verify bounded language store survives a backward wall-clock step and preserves write order.
    let bounded = StateStore::open_ephemeral_bounded(2).expect("bounded store");
    bounded.set_user_language("s1", Lang::Hi).await.unwrap();
    bounded.set_user_language("s2", Lang::Ta).await.unwrap();
    // Refresh s1 via INSERT OR REPLACE -> s1 becomes strictly newer by rowid than s2!
    bounded.set_user_language("s1", Lang::Hi).await.unwrap();
    // Insert s3 -> s2 (oldest write) must be evicted while s1 and s3 survive!
    bounded.set_user_language("s3", Lang::Ta).await.unwrap();

    assert_eq!(bounded.get_user_language("s3").await.unwrap(), Lang::Ta);
    assert_eq!(bounded.get_user_language("s1").await.unwrap(), Lang::Hi);
    assert_eq!(
        bounded.get_user_language("s2").await.unwrap(),
        Lang::En,
        "oldest written sender s2 should be evicted when cap=2"
    );
}

#[tokio::test]
async fn halted_sender_surfaces_on_health_and_self_heals_in_order_without_restart() {
    let tmp = tempfile::NamedTempFile::new().expect("temp db");
    let path = tmp.path().to_string_lossy().to_string();

    let cfg = test_config_with(&[
        ("APP_SECRET", "halt-secret"),
        ("VERIFY_TOKEN", "halt-verify"),
        ("WA_TOKEN", "halt-wa"),
        ("PHONE_ID", "phone_heal"),
        ("DB_PATH", &path),
    ])
    .expect("config");

    let storage = StateStore::open(&path).expect("open sqlite");
    let catalog = Arc::new(CatalogStore::bundled(300));
    let transport = Arc::new(MemoryTransport::new());
    let bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        storage.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(50),
        ReplyMode::TextCard,
        None,
    ));
    let dispatcher =
        WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), transport.clone(), 4)
            .with_recovery_retry_base(Duration::from_millis(25));

    let studio = StudioRuntime::for_test(&cfg, TransportKind::MetaCloud);
    let state = AppState {
        config: Arc::new(cfg),
        bot: Arc::clone(&bot),
        simulator_bot: bot,
        catalog,
        storage: storage.clone(),
        transport_kind: TransportKind::MetaCloud,
        dispatcher: dispatcher.clone(),
        studio,
        webhook_ingress_limiter: KeyedLimiter::per_minute(600),
        webhook_auth_fail_limiter: FailurePenaltyLimiter::per_minute(30),
        webhook_ingress_semaphore: Arc::new(Semaphore::new(64)),
        simulator_limiter: KeyedLimiter::per_minute(60),
        simulator_global_limiter: KeyedLimiter::per_minute(300),
        started_at: Instant::now(),
    };
    let app = build_router(state);

    // Block UPDATE on processed_messages so mark_message_completed fails while INSERT still works.
    let control = rusqlite::Connection::open(&path).expect("control sqlite");
    control
        .execute_batch(
            "CREATE TRIGGER fail_completion BEFORE UPDATE ON processed_messages
             BEGIN
                 SELECT RAISE(ABORT, 'simulated transient sqlite write failure');
             END;",
        )
        .expect("create trigger");

    // 1. Send msg1 ("tamil") -> reply sends, completion write fails -> sender halts.
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.heal.1".to_owned()),
                "phone_heal",
                "919555000111".to_owned(),
                "tamil".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(dispatcher.halted_sender_count(), 1);

    // 2. GET /health must surface degraded status + halted_senders == 1 + pending_messages == 1.
    let degraded_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(degraded_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let d_json: Value = serde_json::from_slice(
        &degraded_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(d_json["status"], "degraded");
    assert_eq!(d_json["inbox"]["halted_senders"], 1);
    assert_eq!(d_json["inbox"]["pending_messages"], 1);

    // 3. Send msg2 ("hi") while sender is halted -> persisted in SQLite, deferred behind msg1.
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.heal.2".to_owned()),
                "phone_heal",
                "919555000111".to_owned(),
                "hi".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    assert_eq!(
        transport.snapshot().len(),
        1,
        "msg2 must stay deferred while msg1 completion is blocked"
    );

    // 4. Restore SQLite writability -> in-process recovery must self-heal WITHOUT restart!
    control
        .execute_batch("DROP TRIGGER fail_completion;")
        .expect("drop trigger");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if dispatcher.halted_sender_count() == 0
            && storage.count_pending_messages().await.unwrap() == 0
            && transport.snapshot().len() == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(dispatcher.halted_sender_count(), 0);
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);

    let replies = transport.take_replies();
    assert_eq!(replies.len(), 2, "msg2 must be replayed automatically");
    assert!(matches!(
        &replies[1],
        OutboundReply::Text { body, .. } if body.contains("பட்டியலுக்கு வருக")
    ));

    // 5. GET /health automatically returns 200 OK with clean inbox counters.
    let healthy_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(healthy_resp.status(), StatusCode::OK);
    let h_json: Value =
        serde_json::from_slice(&healthy_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(h_json["status"], "ok");
    assert_eq!(h_json["inbox"]["halted_senders"], 0);
    assert_eq!(h_json["inbox"]["pending_messages"], 0);

    dispatcher.shutdown_recovery();
}

#[tokio::test]
async fn pre_auth_webhook_protection_throttles_bad_ip_without_blocking_meta_shared_egress() {
    let cfg = test_config_with(&[
        ("APP_SECRET", "meta-app-secret"),
        ("VERIFY_TOKEN", "meta-verify-token"),
        ("WA_TOKEN", "meta-wa-token"),
        ("PHONE_ID", "meta-phone-1"),
        ("DB_PATH", ":memory:"),
        ("TRUST_PROXY_HEADERS", "true"),
        ("SENDER_RATE_LIMIT_PER_MIN", "1"),
        ("WEBHOOK_AUTH_FAIL_LIMIT_PER_MIN", "2"),
        ("WEBHOOK_INGRESS_RATE_LIMIT_PER_MIN", "20"),
    ])
    .expect("config");

    let catalog = Arc::new(CatalogStore::bundled(300));
    let storage = StateStore::open(":memory:").expect("sqlite");
    let transport = Arc::new(MemoryTransport::new());
    let bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        storage.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(cfg.sender_rate_limit_per_min),
        ReplyMode::TextCard,
        None,
    ));
    let dispatcher =
        WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), transport.clone(), 8);

    let studio = StudioRuntime::for_test(&cfg, TransportKind::MetaCloud);
    let state = AppState {
        config: Arc::new(cfg.clone()),
        bot: Arc::clone(&bot),
        simulator_bot: bot,
        catalog,
        storage,
        transport_kind: TransportKind::MetaCloud,
        dispatcher: dispatcher.clone(),
        studio,
        webhook_ingress_limiter: KeyedLimiter::per_minute(cfg.webhook_ingress_rate_limit_per_min),
        webhook_auth_fail_limiter: FailurePenaltyLimiter::per_minute(
            cfg.webhook_auth_fail_limit_per_min,
        ),
        webhook_ingress_semaphore: Arc::new(Semaphore::new(16)),
        simulator_limiter: KeyedLimiter::per_minute(60),
        simulator_global_limiter: KeyedLimiter::per_minute(300),
        started_at: Instant::now(),
    };
    let app = build_router(state);

    // 1. Attacker IP sends 2 unsigned POSTs -> 403, then 3rd request immediately returns 429!
    for expected in [
        StatusCode::FORBIDDEN,
        StatusCode::FORBIDDEN,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhook")
                    .header("x-forwarded-for", "198.51.100.77")
                    .body(Body::from(r#"{"entry":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected);
    }

    // 2. Legitimate Meta shared egress IP sending for 3 DISTINCT customers succeeds even though
    // SENDER_RATE_LIMIT_PER_MIN=1 and attacker IP is blocked!
    for idx in 1..=3 {
        let payload = json!({
            "entry": [{
                "changes": [{
                    "value": {
                        "metadata": { "phone_number_id": "meta-phone-1" },
                        "messages": [{
                            "id": format!("wamid.meta.{idx}"),
                            "from": format!("91990000000{idx}"),
                            "type": "text",
                            "text": { "body": "hi" }
                        }]
                    }
                }]
            }]
        })
        .to_string();
        let sig = sign_webhook_body("meta-app-secret", payload.as_bytes());
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhook")
                    .header("x-forwarded-for", "173.252.87.10")
                    .header("x-hub-signature-256", &sig)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(transport.take_replies().len(), 3);

    // 3. When TRUST_PROXY_HEADERS=false, spoofed X-Forwarded-For MUST NOT bypass penalty lockout.
    let direct_cfg = test_config_with(&[
        ("APP_SECRET", "meta-app-secret"),
        ("VERIFY_TOKEN", "meta-verify-token"),
        ("WA_TOKEN", "meta-wa-token"),
        ("PHONE_ID", "meta-phone-1"),
        ("DB_PATH", ":memory:"),
        ("TRUST_PROXY_HEADERS", "false"),
        ("WEBHOOK_AUTH_FAIL_LIMIT_PER_MIN", "2"),
    ])
    .expect("direct config");
    let direct_state = autocatalog_whatsapp::build_app_state(direct_cfg).expect("direct state");
    let direct_app = build_router(direct_state);

    for (spoof_ip, expected) in [
        ("203.0.113.1", StatusCode::FORBIDDEN),
        ("203.0.113.2", StatusCode::FORBIDDEN),
        ("203.0.113.3", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let resp = direct_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhook")
                    .header("x-forwarded-for", spoof_ip)
                    .body(Body::from(r#"{"entry":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected);
    }

    // 4. Verify CLIENT_IP_HEADER (e.g. Render/Cloudflare True-Client-IP) takes precedence over
    // X-Forwarded-For proxy hops when TRUST_PROXY_HEADERS=true, and invalid headers fail closed.
    assert!(matches!(
        test_config_with(&[
            ("SIMULATOR_ONLY", "true"),
            ("CLIENT_IP_HEADER", "bad header!"),
        ]),
        Err(ConfigError::InvalidValue {
            key: "CLIENT_IP_HEADER",
            ..
        })
    ));

    let render_cfg = test_config_with(&[
        ("APP_SECRET", "meta-app-secret"),
        ("VERIFY_TOKEN", "meta-verify-token"),
        ("WA_TOKEN", "meta-wa-token"),
        ("PHONE_ID", "meta-phone-1"),
        ("DB_PATH", ":memory:"),
        ("TRUST_PROXY_HEADERS", "true"),
        ("CLIENT_IP_HEADER", "true-client-ip"),
        ("WEBHOOK_AUTH_FAIL_LIMIT_PER_MIN", "2"),
    ])
    .expect("render proxy config");
    let render_state = autocatalog_whatsapp::build_app_state(render_cfg).expect("render state");
    let render_app = build_router(render_state);

    // Attacker sends bad requests behind shared Cloudflare proxy hop in XFF: blocked by True-Client-IP.
    for expected in [
        StatusCode::FORBIDDEN,
        StatusCode::FORBIDDEN,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let resp = render_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhook")
                    .header("x-forwarded-for", "198.51.100.77, 172.70.1.5")
                    .header("true-client-ip", "198.51.100.77")
                    .body(Body::from(r#"{"entry":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected);
    }

    // Legitimate Meta request through the EXACT SAME shared proxy hop (172.70.1.5 in XFF) passes!
    let valid_payload = r#"{"entry":[]}"#;
    let valid_sig = sign_webhook_body("meta-app-secret", valid_payload.as_bytes());
    let meta_resp = render_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header("x-forwarded-for", "173.252.87.10, 172.70.1.5")
                .header("true-client-ip", "173.252.87.10")
                .header("x-hub-signature-256", &valid_sig)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(valid_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn idless_messages_persist_in_fifo_order_and_worker_replacement_preserves_recovery_interval()
{
    let tmp = tempfile::NamedTempFile::new().expect("temp db");
    let path = tmp.path().to_string_lossy().to_string();
    let storage = StateStore::open(&path).expect("open sqlite");

    // 1. Persist ID-bearing A ("hindi"), ID-less B ("tamil"), and ID-bearing C ("hi") while
    // A's completion write fails -> self-healing must preserve A -> B -> C FIFO order (replying in Tamil!).
    let control = rusqlite::Connection::open(&path).expect("control conn");
    control
        .execute_batch(
            "CREATE TRIGGER fail_upd BEFORE UPDATE ON processed_messages
             BEGIN
                 SELECT RAISE(ABORT, 'transient completion write failure');
             END;",
        )
        .expect("create fail_upd trigger");

    let bot = Arc::new(BotEngine::new(
        Arc::new(CatalogStore::bundled(300)),
        storage.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::with_interval(Duration::from_millis(80)),
        ReplyMode::TextCard,
        None,
    ));
    let transport = Arc::new(MemoryTransport::new());
    let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4)
        .with_recovery_retry_base(Duration::from_millis(20));

    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.ord.a".to_owned()),
                "phone_ord",
                "919666000111".to_owned(),
                "hindi".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(dispatcher.halted_sender_count(), 1);

    // Enqueue ID-less B ("tamil") then ID-bearing C ("hi") while sender is halted!
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                None,
                "phone_ord",
                "919666000111".to_owned(),
                "tamil".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.ord.c".to_owned()),
                "phone_ord",
                "919666000111".to_owned(),
                "hi".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    // All 3 rows (A + surrogate B + C) are durably persisted in SQLite!
    assert_eq!(storage.count_pending_messages().await.unwrap(), 3);

    let heal_start = Instant::now();
    control
        .execute_batch("DROP TRIGGER fail_upd;")
        .expect("drop trigger");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if dispatcher.halted_sender_count() == 0
            && storage.count_pending_messages().await.unwrap() == 0
            && transport.snapshot().len() == 3
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    assert_eq!(dispatcher.halted_sender_count(), 0);
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
    assert!(
        heal_start.elapsed() >= Duration::from_millis(75),
        "recovered B and C must observe the configured 80ms recovery interval"
    );

    let replies = transport.take_replies();
    assert_eq!(replies.len(), 3);
    assert!(matches!(
        &replies[2],
        OutboundReply::Text { body, .. } if body.contains("பட்டியலுக்கு வருக")
    ));

    // 2. Verify recovery send-completion timestamp survives worker replacement when a Recovered
    //    message itself halts on completion write and self-heals into a replacement worker!
    let tmp2 = tempfile::NamedTempFile::new().expect("temp db 2");
    let path2 = tmp2.path().to_string_lossy().to_string();
    let storage2 = StateStore::open(&path2).expect("open sqlite 2");
    assert!(
        storage2
            .enqueue_webhook_message("wamid.rep.1", "phone_rep", "919666000222", "hi", 86_400)
            .await
            .unwrap()
    );
    assert!(
        storage2
            .enqueue_webhook_message("wamid.rep.2", "phone_rep", "919666000222", "hi", 86_400)
            .await
            .unwrap()
    );

    let control2 = rusqlite::Connection::open(&path2).expect("control conn 2");
    control2
        .execute_batch(
            "CREATE TRIGGER fail_upd2 BEFORE UPDATE ON processed_messages
             BEGIN
                 SELECT RAISE(ABORT, 'block first recovered completion');
             END;",
        )
        .expect("create fail_upd2 trigger");

    // per_minute(60) has burst=60 and recovery_gap=1000ms: measure send-to-send timestamps
    // directly on a custom transport so retry overhead cannot mask a missing spacing sleep!
    #[derive(Clone, Default)]
    struct TimestampedTransport {
        sent_at: Arc<std::sync::Mutex<Vec<Instant>>>,
    }
    impl WhatsAppTransport for TimestampedTransport {
        fn send<'a>(
            &'a self,
            _reply: &'a OutboundReply,
        ) -> autocatalog_whatsapp::whatsapp::BoxFuture<
            'a,
            Result<(), autocatalog_whatsapp::whatsapp::TransportError>,
        > {
            Box::pin(async move {
                self.sent_at
                    .lock()
                    .expect("timestamps lock")
                    .push(Instant::now());
                Ok(())
            })
        }
    }

    let bot2 = Arc::new(BotEngine::new(
        Arc::new(CatalogStore::bundled(300)),
        storage2.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(60),
        ReplyMode::TextCard,
        None,
    ));
    let transport2 = Arc::new(TimestampedTransport::default());
    let dispatcher2 = WebhookDispatcher::new(bot2, storage2.clone(), transport2.clone(), 4)
        .with_recovery_retry_base(Duration::from_millis(15));

    assert_eq!(dispatcher2.resume_pending("phone_rep").await.unwrap(), 2);
    // Wait until msg 1 sends and halts (fail_upd2 blocks its completion after ~500ms retries).
    assert!(dispatcher2.drain(Duration::from_secs(3)).await);
    assert_eq!(dispatcher2.halted_sender_count(), 1);
    assert_eq!(transport2.sent_at.lock().expect("ts").len(), 1);

    // Restore DB immediately -> replacement worker for msg 2 MUST wait the remaining ~500ms!
    control2
        .execute_batch("DROP TRIGGER fail_upd2;")
        .expect("drop fail_upd2");
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline2 {
        if dispatcher2.halted_sender_count() == 0
            && storage2.count_pending_messages().await.unwrap() == 0
            && transport2.sent_at.lock().expect("ts").len() == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let timestamps = transport2.sent_at.lock().expect("ts").clone();
    assert_eq!(timestamps.len(), 2);
    let reply_gap = timestamps[1].duration_since(timestamps[0]);
    assert!(
        reply_gap >= Duration::from_millis(950),
        "replacement worker must enforce >=1000ms gap between recovered replies directly (observed {reply_gap:?})"
    );

    dispatcher.shutdown_recovery();
    dispatcher2.shutdown_recovery();
}

#[tokio::test]
async fn failed_deliveries_and_foreign_phone_pending_rows_surface_on_health() {
    struct PermanentFailTransport;
    impl WhatsAppTransport for PermanentFailTransport {
        fn send<'a>(
            &'a self,
            _reply: &'a OutboundReply,
        ) -> autocatalog_whatsapp::whatsapp::BoxFuture<
            'a,
            Result<(), autocatalog_whatsapp::whatsapp::TransportError>,
        > {
            Box::pin(async move {
                Err(autocatalog_whatsapp::whatsapp::TransportError::ApiStatus {
                    status: 400,
                    body: "invalid recipient".to_owned(),
                })
            })
        }
    }

    let storage = StateStore::open(":memory:").expect("sqlite");
    // Seed a pending message belonging to an outgoing old PHONE_ID.
    assert!(
        storage
            .enqueue_webhook_message("wamid.old.1", "old_phone_id", "919111222333", "hi", 86_400)
            .await
            .unwrap()
    );

    let cfg = test_config_with(&[
        ("APP_SECRET", "s"),
        ("VERIFY_TOKEN", "v"),
        ("WA_TOKEN", "w"),
        ("PHONE_ID", "new_phone_id"),
        ("DB_PATH", ":memory:"),
    ])
    .expect("config");

    let catalog = Arc::new(CatalogStore::bundled(300));
    let bot = Arc::new(BotEngine::new(
        Arc::clone(&catalog),
        storage.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(50),
        ReplyMode::TextCard,
        None,
    ));
    let dispatcher = WebhookDispatcher::new(
        Arc::clone(&bot),
        storage.clone(),
        Arc::new(PermanentFailTransport),
        4,
    );

    // Permanent 400 failure on both primary + fallback immediately finalizes row as 'failed' (no retry loop).
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.faildeliv.1".to_owned()),
                "new_phone_id",
                "919444555666".to_owned(),
                "hi".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(storage.count_failed_messages().await.unwrap(), 1);
    assert_eq!(
        storage
            .count_foreign_pending_messages("new_phone_id")
            .await
            .unwrap(),
        1
    );

    let studio = StudioRuntime::for_test(&cfg, TransportKind::MetaCloud);
    let state = AppState {
        config: Arc::new(cfg),
        bot: Arc::clone(&bot),
        simulator_bot: bot,
        catalog,
        storage,
        transport_kind: TransportKind::MetaCloud,
        dispatcher,
        studio,
        webhook_ingress_limiter: KeyedLimiter::per_minute(600),
        webhook_auth_fail_limiter: FailurePenaltyLimiter::per_minute(30),
        webhook_ingress_semaphore: Arc::new(Semaphore::new(64)),
        simulator_limiter: KeyedLimiter::per_minute(60),
        simulator_global_limiter: KeyedLimiter::per_minute(300),
        started_at: Instant::now(),
    };
    let app = build_router(state);

    // 1. Default production mode keeps `/` and `/api/catalog` unmounted (404).
    let root_resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::NOT_FOUND);

    // 2. GET /health reports degraded (503) because foreign_pending_messages == 1, and exposes failed_messages == 1.
    let health_resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let h_json: Value =
        serde_json::from_slice(&health_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(h_json["status"], "degraded");
    assert_eq!(h_json["inbox"]["foreign_pending_messages"], 1);
    assert_eq!(h_json["inbox"]["failed_messages"], 1);
}

#[tokio::test]
async fn transient_delivery_outage_retains_pending_payload_and_recovers_in_fifo_order() {
    #[derive(Clone)]
    struct FlakyMetaTransport {
        outage_active: Arc<std::sync::atomic::AtomicBool>,
        delivered: Arc<std::sync::Mutex<Vec<OutboundReply>>>,
    }
    impl WhatsAppTransport for FlakyMetaTransport {
        fn send<'a>(
            &'a self,
            reply: &'a OutboundReply,
        ) -> autocatalog_whatsapp::whatsapp::BoxFuture<
            'a,
            Result<(), autocatalog_whatsapp::whatsapp::TransportError>,
        > {
            Box::pin(async move {
                if self.outage_active.load(Ordering::SeqCst) {
                    return Err(autocatalog_whatsapp::whatsapp::TransportError::ApiStatus {
                        status: 503,
                        body: "meta outage".to_owned(),
                    });
                }
                self.delivered
                    .lock()
                    .expect("delivered lock")
                    .push(reply.clone());
                Ok(())
            })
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
    let outage = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let transport = Arc::new(FlakyMetaTransport {
        outage_active: Arc::clone(&outage),
        delivered: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4)
        .with_recovery_retry_base(Duration::from_millis(25))
        .with_max_delivery_attempts(4);

    // 1. Send "tamil" then "hi" during a transient Meta 503 outage -> primary + fallback both fail ->
    //    both rows MUST stay pending in SQLite with payloads intact and sender halted in FIFO order!
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.outage.1".to_owned()),
                "phone_outage",
                "919777888999".to_owned(),
                "tamil".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(dispatcher.halted_sender_count(), 1);
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.outage.2".to_owned()),
                "phone_outage",
                "919777888999".to_owned(),
                "hi".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    assert_eq!(storage.count_pending_messages().await.unwrap(), 2);
    assert_eq!(storage.count_failed_messages().await.unwrap(), 0);

    // 2. End outage -> automatic durable retry delivers "tamil" FIRST, then "hi" (in Tamil) SECOND!
    outage.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if dispatcher.halted_sender_count() == 0
            && storage.count_pending_messages().await.unwrap() == 0
            && transport.delivered.lock().expect("d").len() == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(dispatcher.halted_sender_count(), 0);
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
    assert_eq!(storage.count_failed_messages().await.unwrap(), 0);
    let replies = transport.delivered.lock().expect("d").clone();
    assert_eq!(replies.len(), 2);
    assert!(matches!(
        &replies[0],
        OutboundReply::Text { body, .. } if body.contains("தமிழுக்கு")
    ));
    assert!(matches!(
        &replies[1],
        OutboundReply::Text { body, .. } if body.contains("பட்டியலுக்கு வருக")
    ));

    dispatcher.shutdown_recovery();
}

#[tokio::test]
async fn durable_inbox_enforces_per_sender_and_global_backpressure_and_truncates_stored_body() {
    let storage = StateStore::open(":memory:")
        .expect("sqlite")
        .with_inbox_limits(3, 2);

    // Oversized message body (>256 chars) is clamped before durable SQLite insertion.
    let huge_body = "x".repeat(5_000);
    assert!(
        storage
            .enqueue_webhook_message("wamid.cap.1", "phone_cap", "sender_a", &huge_body, 86_400)
            .await
            .unwrap()
    );
    let pending_a = storage
        .load_pending_messages_for_sender("phone_cap", "sender_a")
        .await
        .unwrap();
    assert_eq!(pending_a[0].text.chars().count(), 256);

    assert!(
        storage
            .enqueue_webhook_message("wamid.cap.2", "phone_cap", "sender_a", "hi", 86_400)
            .await
            .unwrap()
    );

    // 3rd pending message for sender_a hits per-sender cap (2), while duplicate retry still returns Ok(false)!
    assert!(matches!(
        storage
            .enqueue_webhook_message("wamid.cap.3", "phone_cap", "sender_a", "hi", 86_400)
            .await,
        Err(autocatalog_whatsapp::storage::StorageError::SenderInboxFull(2))
    ));
    assert!(
        !storage
            .enqueue_webhook_message("wamid.cap.1", "phone_cap", "sender_a", "hi", 86_400)
            .await
            .unwrap(),
        "duplicate retries must still deduplicate cleanly even when sender inbox is full"
    );

    // Distinct sender_b can still enqueue 1 message up to global cap (3), then 4th hits global InboxFull(3).
    assert!(
        storage
            .enqueue_webhook_message("wamid.cap.4", "phone_cap", "sender_b", "hi", 86_400)
            .await
            .unwrap()
    );
    assert!(matches!(
        storage
            .enqueue_webhook_message("wamid.cap.5", "phone_cap", "sender_c", "hi", 86_400)
            .await,
        Err(autocatalog_whatsapp::storage::StorageError::InboxFull(3))
    ));

    // Verify chunked background recovery recovers all 3 pending rows cleanly.
    let bot = Arc::new(BotEngine::new(
        Arc::new(CatalogStore::bundled(300)),
        storage.clone(),
        Arc::new(AdminNotifier::new(None)),
        KeyedLimiter::per_minute(120),
        ReplyMode::TextCard,
        None,
    ));
    let transport = Arc::new(MemoryTransport::new());
    let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport.clone(), 4);
    assert_eq!(
        dispatcher
            .start_background_recovery("phone_cap")
            .await
            .unwrap(),
        3
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !dispatcher.is_startup_replaying()
            && storage.count_pending_messages().await.unwrap() == 0
            && transport.snapshot().len() == 3
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(!dispatcher.is_startup_replaying());
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
    assert_eq!(transport.take_replies().len(), 3);
}
