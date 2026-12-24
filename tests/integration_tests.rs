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
use tokio::sync::Semaphore;
use tower::ServiceExt;

use autocatalog_whatsapp::bot::BotEngine;
use autocatalog_whatsapp::build_http_client;
use autocatalog_whatsapp::catalog::{CatalogStore, parse_catalog_csv, search_products};
use autocatalog_whatsapp::config::{Config, ConfigError, RunMode, SecretString};
use autocatalog_whatsapp::http::{
    AppState, build_router, sign_webhook_body, verify_token_constant_time, verify_webhook_signature,
};
use autocatalog_whatsapp::i18n::Lang;
use autocatalog_whatsapp::rate_limit::KeyedLimiter;
use autocatalog_whatsapp::storage::StateStore;
use autocatalog_whatsapp::whatsapp::{
    AdminNotifier, MemoryTransport, MetaCloudTransport, OutboundReply, ReplyMode, WhatsAppTransport,
};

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
    // Serve the exact 4-row CSV from verify.js over loopback HTTP.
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

    // Test 8: Admin Notification & 1/min Rate Limiting on Catalog Failure (now localized in Hindi!)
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
    let user_msg = first_err_replies
        .iter()
        .find(|r| {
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

    // Switch to Tamil using Unicode script and trigger error.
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

    // Switch to Hindi and verify Hindi error fallback without contact.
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
async fn dual_mode_zero_commerce_manager_cards_and_smarter_search() {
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

    // Price filter query: "kurti under 500" -> single ₹449 Jaipur Cotton Kurti card!
    let outcome = bot
        .handle_message("919800000001", "kurti under 500", &transport, None, None)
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

    // Image card when image_url is a valid https URL and CATALOG_ID is absent.
    let img_csv = "sku,name,category,description,keywords,price,currency,stock,image_url\nIMG1,Masala Chai,Tea,Spiced Assam tea,tea chai,199,INR,5,https://example.com/chai.jpg\n";
    let custom = parse_catalog_csv(img_csv).expect("parse csv");
    let _ = transport.take_replies();
    bot.handle_message("919800000001", "chai", &transport, None, Some(&custom))
        .await;
    let img_replies = transport.take_replies();
    assert!(matches!(
        &img_replies[0],
        OutboundReply::ImageCard { image_url, caption, .. }
            if image_url == "https://example.com/chai.jpg" && caption.contains("₹199")
    ));

    // UTF-8 multi-byte > 100 char clamp must never panic.
    let long_tamil = "த".repeat(140);
    let outcome = bot
        .handle_message("919800000001", &long_tamil, &transport, None, None)
        .await;
    assert_eq!(outcome.matched_count, 0);
}

#[tokio::test]
async fn stale_cache_fallback_and_single_flight_coalescing() {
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

    let store = Arc::new(CatalogStore::remote(
        format!("{mock_url}/sheet.csv"),
        build_http_client().expect("http client"),
        1,
    ));

    // Fire 8 concurrent cold-cache requests -> single-flight must perform only 1 upstream fetch!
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
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "single-flight must coalesce concurrent refreshes"
    );

    // Expire TTL and fail upstream -> must serve stale cached data gracefully!
    tokio::time::sleep(Duration::from_millis(1100)).await;
    fail_now.store(true, Ordering::SeqCst);

    let stale_res = store
        .fetch_catalog()
        .await
        .expect("should fall back to stale cache");
    assert!(stale_res.served_stale);
    assert!(stale_res.fetch_error.is_some());
    assert_eq!(stale_res.products.len(), 4);
    assert!(store.health_snapshot().await.stale);
}

#[test]
fn config_fails_closed_in_production_and_redacts_secrets() {
    let missing_secret = test_config_with(&[("VERIFY_TOKEN", "tok")]);
    assert!(matches!(
        missing_secret,
        Err(ConfigError::MissingRequired("APP_SECRET"))
    ));

    let blank_verify = test_config_with(&[("APP_SECRET", "sec"), ("VERIFY_TOKEN", "   ")]);
    assert!(matches!(
        blank_verify,
        Err(ConfigError::MissingRequired("VERIFY_TOKEN"))
    ));

    let sim_ok = test_config_with(&[("SIMULATOR_ONLY", "true")]).expect("simulator_only allowed");
    assert_eq!(sim_ok.run_mode, RunMode::SimulatorOnly);
    assert!(sim_ok.app_secret.is_none());

    let prod_ok = test_config_with(&[
        ("APP_SECRET", "super-secret"),
        ("VERIFY_TOKEN", "verify-tok"),
    ])
    .expect("prod config valid");
    let dbg = format!("{prod_ok:?}");
    assert!(!dbg.contains("super-secret"));
    assert!(!dbg.contains("verify-tok"));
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
async fn sqlite_persists_user_language_across_restarts_without_plaintext_phone() {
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
    }

    // Reopen fresh connection from disk.
    let reopened = StateStore::open(&path).expect("reopen sqlite");
    assert_eq!(
        reopened.get_user_language("919876543210").await.unwrap(),
        Lang::Ta
    );

    // Ensure raw phone number is hashed, never stored in plaintext.
    let raw_bytes = std::fs::read(&path).expect("read db file");
    let raw_str = String::from_utf8_lossy(&raw_bytes);
    assert!(!raw_str.contains("919876543210"));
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

    // Distinct sender_b MUST NOT be blocked by sender_a's quota!
    let rb = bot
        .handle_message("sender_b", "hi", &transport, None, None)
        .await;
    assert!(!rb.rate_limited);
    assert_eq!(transport.take_replies().len(), 3);
}

#[tokio::test]
async fn webhook_routes_enforce_security_batched_messages_and_idempotent_dedup() {
    let cfg = test_config_with(&[
        ("APP_SECRET", "test-app-secret"),
        ("VERIFY_TOKEN", "test-verify-token"),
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

    let state = AppState {
        config: Arc::new(cfg),
        bot,
        catalog,
        storage,
        transport: transport.clone(),
        simulator_limiter: KeyedLimiter::per_minute(60),
        simulator_global_limiter: KeyedLimiter::per_minute(300),
        webhook_semaphore: Arc::new(Semaphore::new(16)),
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

    // 3. POST /webhook rejects unsigned payload with 403
    let batched_payload = json!({
        "entry": [
            {
                "changes": [
                    {
                        "value": {
                            "messages": [
                                { "id": "wamid.1", "from": "911111111111", "type": "text", "text": { "body": "hi" } },
                                { "id": "wamid.2", "from": "912222222222", "type": "text", "text": { "body": "basmati" } }
                            ]
                        }
                    }
                ]
            },
            {
                "changes": [
                    {
                        "value": {
                            "messages": [
                                { "id": "wamid.3", "from": "913333333333", "type": "text", "text": { "body": "SKU-105" } }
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

    // 4. POST /webhook accepts valid HMAC signature and processes ALL 3 batched messages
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

    // Wait briefly for spawned webhook worker tasks to complete.
    for _ in 0..40 {
        if transport.snapshot().len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        transport.snapshot().len(),
        3,
        "all 3 batched messages across 2 entries must be processed"
    );

    // 5. Replay exact same signed webhook (Meta retry) -> 0 duplicate replies!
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
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        transport.snapshot().len(),
        3,
        "duplicate message IDs must be deduplicated"
    );
}

#[tokio::test]
async fn simulator_ui_health_and_api_work_without_meta_credentials() {
    let cfg = test_config_with(&[("SIMULATOR_ONLY", "true"), ("DB_PATH", ":memory:")])
        .expect("simulator_only config");
    let state = autocatalog_whatsapp::build_app_state(cfg).expect("app state");
    let app = build_router(state);

    // GET / returns embedded HTML with strict CSP (no unsafe-inline).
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

    // GET /health returns status ok without secrets.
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

    // POST /webhook MUST STILL fail closed (403) in simulator_only mode when APP_SECRET is unset!
    let wh = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"entry":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh.status(), StatusCode::FORBIDDEN);

    // POST /api/simulate switches to Tamil and persists across turns in same session.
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

    // POST /api/simulate supports pasting a custom CSV inline.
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
