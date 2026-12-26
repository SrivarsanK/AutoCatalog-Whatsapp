use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use autocatalog_whatsapp::build_app_state;
use autocatalog_whatsapp::config::Config;
use autocatalog_whatsapp::http::{build_router, sign_webhook_body};
use autocatalog_whatsapp::whatsapp::{OutboundReply, WhatsAppTransport};

fn config_with(overrides: &[(&str, &str)]) -> Config {
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in overrides {
        map.insert((*k).to_owned(), (*v).to_owned());
    }
    Config::from_lookup(|key| map.get(key).cloned()).expect("valid test config")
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

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("valid json body")
}

#[derive(Clone, Default)]
struct MockMetaState {
    sent_messages: Arc<tokio::sync::Mutex<Vec<Value>>>,
    captured_auths: Arc<tokio::sync::Mutex<Vec<String>>>,
}

#[derive(Clone, Default)]
struct MockGeminiState {
    mode: Arc<AtomicUsize>,
    call_count: Arc<AtomicUsize>,
    key_header: Arc<tokio::sync::Mutex<String>>,
    query_string: Arc<tokio::sync::Mutex<String>>,
}

#[tokio::test]
async fn simulator_only_public_demo_is_read_only_and_never_gains_live_whatsapp_authority() {
    // Matches the shipped Render Free Blueprint: SIMULATOR_ONLY=true without ADMIN_DASHBOARD_TOKEN.
    let cfg = config_with(&[("SIMULATOR_ONLY", "true"), ("DB_PATH", ":memory:")]);
    let app = build_router(build_app_state(cfg).expect("app state"));

    // 1. Read-only masked Studio views work cleanly for public demo visitors.
    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/studio/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let st = body_json(status_resp).await;
    assert_eq!(st["admin_writable"], false);
    assert_eq!(st["live_mode_allowed"], false);

    let wa_get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/settings/whatsapp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wa_get.status(), StatusCode::OK);

    let export_get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/catalog/export-meta-csv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(export_get.status(), StatusCode::OK);

    // 2. ALL mutating & outbound endpoints fail closed with 403 when ADMIN_DASHBOARD_TOKEN is unset.
    for (method, uri, body) in [
        ("PUT", "/api/settings/whatsapp", r#"{"shop_name":"Hacked"}"#),
        ("POST", "/api/whatsapp/test-send", r#"{"verify_only":true}"#),
        (
            "POST",
            "/api/catalog/items",
            r#"{"sku":"EVIL-1","name":"Injected"}"#,
        ),
        (
            "POST",
            "/api/catalog/sync-sheet",
            r#"{"sheet_csv_url":"https://example.com/a.csv"}"#,
        ),
        ("PUT", "/api/settings/ai", r#"{"enabled":true}"#),
        ("POST", "/api/ai/test", r#"{"query":"hi"}"#),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "Unauthenticated {method} {uri} must fail closed on public demo"
        );
    }

    // 3. Even WITH ADMIN_DASHBOARD_TOKEN set, SIMULATOR_ONLY permanently blocks live_mode & test-send!
    let sim_authed_cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ADMIN_DASHBOARD_TOKEN", "sim-admin-123"),
    ]);
    let sim_authed_app = build_router(build_app_state(sim_authed_cfg).expect("state"));

    let live_blocked = sim_authed_app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "sim-admin-123")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "phone_id": "123456",
                        "wa_token": "mock_tok_12345678",
                        "app_secret": "mock_sec_12345678",
                        "verify_token": "mock_ver_12345678",
                        "live_mode": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(live_blocked.status(), StatusCode::BAD_REQUEST);

    let test_send_blocked = sim_authed_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/whatsapp/test-send")
                .header("x-admin-token", "sim-admin-123")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"verify_only":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_send_blocked.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn whatsapp_settings_mask_secrets_hot_switch_live_recovery_and_owner_binding() {
    let mock_state = MockMetaState::default();

    let mock_meta = Router::new()
        .route(
            "/v22.0/9988776655",
            get(
                |AxumState(st): AxumState<MockMetaState>, headers: axum::http::HeaderMap| async move {
                    if let Some(a) = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                    {
                        st.captured_auths.lock().await.push(a.to_owned());
                    }
                    (
                        StatusCode::OK,
                        JsonResponse(json!({
                            "id": "9988776655",
                            "display_phone_number": "+91 98765 43210",
                            "verified_name": "Kanchipuram Craft House",
                            "quality_rating": "GREEN"
                        })),
                    )
                },
            ),
        )
        .route(
            "/v22.0/9988776655/messages",
            post(
                |AxumState(st): AxumState<MockMetaState>,
                 headers: axum::http::HeaderMap,
                 axum::Json(body): axum::Json<Value>| async move {
                    if let Some(a) = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                    {
                        st.captured_auths.lock().await.push(a.to_owned());
                    }
                    st.sent_messages.lock().await.push(body);
                    (
                        StatusCode::OK,
                        JsonResponse(json!({
                            "messaging_product": "whatsapp",
                            "messages": [{ "id": "wamid.test.live.1" }]
                        })),
                    )
                },
            ),
        )
        .with_state(mock_state.clone());
    let sent_messages = Arc::clone(&mock_state.sent_messages);

    let meta_base = spawn_mock_server(mock_meta).await;
    let tmp_db = tempfile::NamedTempFile::new().expect("temp db");
    let db_path = tmp_db.path().to_string_lossy().to_string();

    // Production mode started in dry-run with ADMIN_DASHBOARD_TOKEN so Studio can hot-switch live!
    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "false"),
        ("SIMULATOR_ENABLED", "true"),
        ("ALLOW_DRY_RUN_TRANSPORT", "true"),
        ("ALLOW_INSECURE_META_API_BASE", "true"),
        ("APP_SECRET", "startup_app_secret_0000"),
        ("VERIFY_TOKEN", "startup_verify_0000"),
        ("DB_PATH", &db_path),
        ("META_API_BASE", &meta_base),
        ("ADMIN_DASHBOARD_TOKEN", "super-admin-token-99"),
    ]);
    let state = build_app_state(cfg.clone()).expect("app state");
    let dispatcher = state.dispatcher.clone();
    let storage_ref = state.storage.clone();
    let settings_ref = Arc::clone(&state.studio.settings);

    // Seed a pre-existing pending row for phone 9988776655 before live mode activates!
    assert!(
        storage_ref
            .enqueue_webhook_message(
                "wamid.preexisting.1",
                "9988776655",
                "919777111222",
                "SKU-101",
                86_400,
            )
            .await
            .unwrap()
    );

    let app = build_router(state);

    // 1. Admin token required when ADMIN_DASHBOARD_TOKEN is set.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/settings/whatsapp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Cross-site CSRF Fetch Metadata rejected even with valid token.
    let csrf_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "super-admin-token-99")
                .header("sec-fetch-site", "cross-site")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"shop_name":"Evil"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csrf_resp.status(), StatusCode::FORBIDDEN);

    // 3. Cannot enable live mode before all 4 required credentials are saved.
    let bad_live = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("authorization", "Bearer super-admin-token-99")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"live_mode":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_live.status(), StatusCode::BAD_REQUEST);

    // 4. Save all WhatsApp Cloud API credentials + activate live mode without restart.
    let raw_token = "mock_wa_token_fixture_9876";
    let raw_app_secret = "meta_app_secret_abcd1234";
    let raw_verify = "verify_hook_token_5566";
    let save_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "super-admin-token-99")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "phone_id": "9988776655",
                        "wa_token": raw_token,
                        "app_secret": raw_app_secret,
                        "verify_token": raw_verify,
                        "meta_api_version": "v22.0",
                        "shop_name": "Kanchipuram Craft House",
                        "live_mode": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_resp.status(), StatusCode::OK);
    let save_bytes = save_resp.into_body().collect().await.unwrap().to_bytes();
    let save_text = String::from_utf8(save_bytes.to_vec()).unwrap();
    assert!(
        !save_text.contains(raw_token),
        "raw WA token must NEVER be echoed"
    );
    assert!(
        !save_text.contains(raw_app_secret),
        "raw APP_SECRET must NEVER be echoed"
    );
    assert!(
        !save_text.contains(raw_verify),
        "raw VERIFY_TOKEN must NEVER be echoed"
    );
    let save_json: Value = serde_json::from_str(&save_text).unwrap();
    assert_eq!(save_json["live_mode"], true);
    assert_eq!(save_json["effective_transport"], "meta_cloud");
    assert_eq!(save_json["wa_token_masked"], "••••••9876");
    assert_eq!(save_json["app_secret_masked"], "••••••1234");
    assert_eq!(save_json["verify_token_masked"], "••••••5566");

    // 4b. Pre-existing pending row for 9988776655 MUST be recovered automatically on runtime live activation!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if !dispatcher.is_startup_replaying()
            && storage_ref.count_pending_messages().await.unwrap() == 0
            && sent_messages.lock().await.len() == 1
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!dispatcher.is_startup_replaying());
    assert_eq!(storage_ref.count_pending_messages().await.unwrap(), 0);
    assert!(
        sent_messages.lock().await[0]["text"]["body"]
            .as_str()
            .unwrap()
            .contains("Jaipur Cotton Kurti"),
        "runtime live activation must replay pending SQLite rows for the active phone_id"
    );

    // 5. GET /health immediately reflects hot-switched MetaCloud transport!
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
    let h_json = body_json(health).await;
    assert_eq!(h_json["transport"], "meta_cloud");

    // 6. GET /webhook immediately verifies against hot-saved VERIFY_TOKEN!
    let verify_hook = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/webhook?hub.mode=subscribe&hub.verify_token={raw_verify}&hub.challenge=live_ok_99"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(verify_hook.status(), StatusCode::OK);

    // 7. POST /webhook immediately accepts HMAC-signed payload & delivers via DynamicWhatsAppTransport!
    let hook_payload = json!({
        "entry": [{
            "changes": [{
                "value": {
                    "metadata": { "phone_number_id": "9988776655" },
                    "messages": [{
                        "id": "wamid.hotswitch.1",
                        "from": "919876543210",
                        "type": "text",
                        "text": { "body": "SKU-105" }
                    }]
                }
            }]
        }]
    })
    .to_string();
    let sig = sign_webhook_body(raw_app_secret, hook_payload.as_bytes());
    let hook_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(hook_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hook_resp.status(), StatusCode::OK);
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(sent_messages.lock().await.len(), 2);

    // 7b. DynamicWhatsAppTransport enforces owner_phone_id binding (rejects mismatched owner)!
    let dyn_transport = autocatalog_whatsapp::whatsapp::DynamicWhatsAppTransport::new(
        autocatalog_whatsapp::build_http_client().expect("client"),
        meta_base.clone(),
        Arc::clone(&settings_ref),
    );
    let owner_err = dyn_transport
        .send_for_owner(
            "different_phone_111",
            &OutboundReply::Text {
                to: "919876543210".to_owned(),
                body: "hello".to_owned(),
            },
        )
        .await
        .expect_err("mismatched owner_phone_id must refuse outbound send");
    assert!(owner_err.is_deferred_ownership());

    // 8. POST /api/whatsapp/test-send verifies Meta Graph API v22.0 and reports API acceptance cleanly!
    let test_send = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/whatsapp/test-send")
                .header("x-admin-token", "super-admin-token-99")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "to": "+91 98765-43210",
                        "message": "Hello live verification!"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_send.status(), StatusCode::OK);
    let ts_text = String::from_utf8(
        test_send
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(!ts_text.contains(raw_token));
    let ts_json: Value = serde_json::from_str(&ts_text).unwrap();
    assert_eq!(ts_json["ok"], true);
    assert_eq!(ts_json["verified_connection"], true);
    assert_eq!(ts_json["api_accepted"], true);
    assert_eq!(ts_json["message_sent"], true);
    assert_eq!(ts_json["message_id"], "wamid.test.live.1");
    assert!(
        ts_json["summary"].as_str().unwrap().contains("accepted"),
        "summary must distinguish API acceptance from confirmed recipient delivery"
    );

    // 9. Hot-switch back to Simulator Mode -> POST /webhook returns 503 AND DynamicWhatsAppTransport
    //    refuses to silently complete accepted live work (returns LiveDeliveryPaused)!
    let sim_switch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "super-admin-token-99")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"live_mode":false,"clear_app_secret":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_switch.status(), StatusCode::OK);

    let pause_err = dyn_transport
        .send_for_owner(
            "9988776655",
            &OutboundReply::Text {
                to: "919876543210".to_owned(),
                body: "hello".to_owned(),
            },
        )
        .await
        .expect_err("dry-run switch must never silently mark live work delivered");
    assert!(pause_err.is_deferred_ownership());

    // 10. Explicitly cleared app_secret MUST stay cleared across server restart (not restored from env!).
    let restarted = build_app_state(cfg).expect("restarted state");
    assert!(
        restarted
            .studio
            .settings
            .whatsapp_snapshot()
            .app_secret
            .is_none(),
        "explicitly cleared WhatsApp credential must survive restart without reverting to env"
    );
}

#[tokio::test]
async fn production_studio_fails_closed_when_admin_token_unset() {
    let cfg = config_with(&[
        ("APP_SECRET", "s"),
        ("VERIFY_TOKEN", "v"),
        ("WA_TOKEN", "w"),
        ("PHONE_ID", "12345"),
        ("DB_PATH", ":memory:"),
        ("SIMULATOR_ENABLED", "true"),
    ]);
    let state = build_app_state(cfg).expect("app state");
    let app = build_router(state);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/settings/whatsapp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn catalog_crud_sheet_sync_ssrf_protection_and_meta_csv_export() {
    let mock_sheet = Router::new()
        .route(
            "/published.csv",
            get(|| async {
                "\
sku,name,category,description,keywords,price,currency,stock,image_url,upi_link
SHEET-1,=Malicious Formula Tea,Groceries,Assam CTC tea blend,tea chai assam,250,INR,15,https://cdn.example.com/tea.jpg,upi://pay?pa=tea@upi&am=250
SHEET-2,Mysore Sandal Soap,Personal Care,Traditional sandalwood soap,soap sandal mysore,95,INR,0,,
"
            }),
        )
        .route(
            "/html-login",
            get(|| async { "<!DOCTYPE html><html><body>Sign in to Google</body></html>" }),
        );
    let sheet_base = spawn_mock_server(mock_sheet).await;

    // Part A: Strict SSRF rejection when ALLOW_INSECURE_SHEET_URL is false (default)!
    let secure_cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ADMIN_DASHBOARD_TOKEN", "cat-admin-tok"),
    ]);
    let secure_app = build_router(build_app_state(secure_cfg).expect("state"));

    let url_with_userinfo = format!("https://{}:{}@docs.google.com/sheet.csv", "demo", "cred");
    for blocked_url in [
        "http://127.0.0.1/sheet.csv",
        "https://169.254.169.254/latest/meta-data/",
        "https://localhost/sheet.csv",
        "https://10.0.0.5/sheet.csv",
        "https://192.168.1.10/sheet.csv",
        "https://[::1]/sheet.csv",
        "https://[::ffff:127.0.0.1]/sheet.csv",
        url_with_userinfo.as_str(),
        "file:///etc/passwd",
    ] {
        let resp = secure_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/catalog/sync-sheet")
                    .header("x-admin-token", "cat-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "sheet_csv_url": blocked_url }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "SSRF validator MUST reject {blocked_url}"
        );
    }

    // Part B: Full CRUD + live Simulator reflection + Sheet Sync + Meta Commerce CSV export!
    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ALLOW_INSECURE_SHEET_URL", "true"),
        ("ADMIN_DASHBOARD_TOKEN", "cat-admin-tok"),
        ("SHOP_NAME", "Madras Mart"),
    ]);
    let app = build_router(build_app_state(cfg).expect("state"));

    // 1. Add a product -> seeds bundled 12 items + creates 13th item cleanly!
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/items")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "sku": "SKU-901",
                        "name": "Madurai Jasmine Attar",
                        "category": "Fragrance",
                        "description": "Alcohol-free jasmine roll-on perfume",
                        "keywords": "perfume attar jasmine gift",
                        "price": 399,
                        "currency": "INR",
                        "stock": 12,
                        "upi_link": "upi://pay?pa=madras@upi&am=399"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let c_json = body_json(create_resp).await;
    assert_eq!(c_json["total_items"], 13);

    // Duplicate SKU returns 409 Conflict.
    let dup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/items")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "sku": "sku-901", "name": "Duplicate" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_resp.status(), StatusCode::CONFLICT);

    // Invalid image URL scheme rejected with 400.
    let bad_img = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/items")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "sku": "SKU-BAD",
                        "name": "Bad Image",
                        "image_url": "javascript:alert(1)"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_img.status(), StatusCode::BAD_REQUEST);

    // 2. Edit the newly added product -> Simulator immediately returns updated price!
    let edit_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/catalog/items/SKU-901")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "sku": "SKU-901",
                        "name": "Madurai Jasmine Attar Deluxe",
                        "category": "Fragrance",
                        "description": "Pure mallipoo attar 10ml",
                        "keywords": "perfume attar jasmine mallipoo",
                        "price": 349,
                        "currency": "INR",
                        "stock": 8
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(edit_resp.status(), StatusCode::OK);

    let sim_check = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "session_id": "crud-sim", "message": "mallipoo" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_check.status(), StatusCode::OK);
    let sim_json = body_json(sim_check).await;
    assert_eq!(sim_json["matched_count"], 1);
    let body_str = sim_json["replies"][0]["reply"]["body"].as_str().unwrap();
    assert!(body_str.contains("Madurai Jasmine Attar Deluxe"));
    assert!(body_str.contains("₹349"));

    // 3. Delete product -> total drops to 12.
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/catalog/items/SKU-901")
                .header("x-admin-token", "cat-admin-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    assert_eq!(body_json(del_resp).await["total_items"], 12);

    // 4. Sync HTML Google login URL -> returns 422 actionable CSV guidance.
    let html_sync = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/sync-sheet")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "sheet_csv_url": format!("{sheet_base}/html-login") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html_sync.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 5. Sync real published CSV -> atomically replaces catalog & persists URL in one transaction.
    let sheet_sync = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/sync-sheet")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "sheet_csv_url": format!("{sheet_base}/published.csv") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sheet_sync.status(), StatusCode::OK);
    let sync_json = body_json(sheet_sync).await;
    assert_eq!(sync_json["synced_count"], 2);
    assert_eq!(sync_json["source"], "google_sheet");

    // 6. Export Meta Commerce Manager CSV -> valid columns, availability, currency & formula neutralization!
    let export_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/catalog/export-meta-csv")
                .header("x-admin-token", "cat-admin-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(export_resp.status(), StatusCode::OK);
    assert_eq!(
        export_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/csv; charset=utf-8"
    );
    let csv_body = String::from_utf8(
        export_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        csv_body
            .starts_with("id,title,description,availability,condition,price,link,image_link,brand")
    );
    assert!(csv_body.contains("'=Malicious Formula Tea"));
    assert!(csv_body.contains("250.00 INR"));
    assert!(csv_body.contains("in stock"));
    assert!(csv_body.contains("out of stock"));
    assert!(csv_body.contains("Madras Mart"));

    // 7. Bulk CSV import (upsert mode) with blank SKU + colliding explicit SKU preserves BOTH items!
    let import_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "upsert",
                        "csv": "sku,name,category,description,keywords,price,currency,stock\n,Nilgiri Green Tea,Groceries,Whole leaf green tea,tea green nilgiri,310,INR,20\nSKU-1,Darjeeling Oolong,Groceries,First flush oolong,tea oolong,420,INR,12"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(import_resp.status(), StatusCode::OK);
    let imp_json = body_json(import_resp).await;
    assert_eq!(
        imp_json["total_items"], 4,
        "generated SKU for blank row must not collide with explicit SKU-1"
    );

    // 8. Failed remote Sheet fetch MUST NOT silently seed bundled sample catalog on CRUD!
    let failing_remote = spawn_mock_server(
        Router::new().route("/broken.csv", get(|| async { StatusCode::BAD_GATEWAY })),
    )
    .await;
    let broken_cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ADMIN_DASHBOARD_TOKEN", "cat-admin-tok"),
        ("SHEET_CSV_URL", &format!("{failing_remote}/broken.csv")),
    ]);
    let broken_app = build_router(build_app_state(broken_cfg).expect("broken state"));
    let broken_create = broken_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/items")
                .header("x-admin-token", "cat-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "sku": "NEW-1", "name": "Test Item" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        broken_create.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "failed remote catalog fetch must propagate 503 rather than seeding sample items"
    );
}

#[tokio::test]
async fn gemini_ai_grounded_rag_post_check_and_deterministic_fallback() {
    let mock_state = MockGeminiState::default();
    let mode_flag = Arc::clone(&mock_state.mode);
    let gemini_call_count = Arc::clone(&mock_state.call_count);
    let seen_key_header = Arc::clone(&mock_state.key_header);
    let seen_query_string = Arc::clone(&mock_state.query_string);

    let mock_gemini = Router::new()
        .route(
            "/v1beta/models/gemini-2.5-flash:generateContent",
            post(
                |AxumState(st): AxumState<MockGeminiState>,
                 uri: axum::http::Uri,
                 headers: axum::http::HeaderMap,
                 axum::Json(body): axum::Json<Value>| async move {
                    st.call_count.fetch_add(1, Ordering::SeqCst);
                    *st.query_string.lock().await = uri.query().unwrap_or("").to_owned();
                    if let Some(k) = headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()) {
                        *st.key_header.lock().await = k.to_owned();
                    }
                    // Verify prompt-injection isolation structure.
                    assert!(body["systemInstruction"]["parts"][0]["text"].is_string());
                    let user_txt = body["contents"][0]["parts"][0]["text"].as_str().unwrap();
                    assert!(user_txt.contains("<catalog_json>"));
                    assert!(user_txt.contains("<customer_message>"));

                    match st.mode.load(Ordering::SeqCst) {
                        0 => {
                            // Mode 0: Valid grounded Hinglish response.
                            let content = json!({
                                "reply_message": "Bhai ₹500 ke andar yeh 2 badhiya gift options hain:",
                                "recommended_skus": ["SKU-101", "SKU-112"],
                                "detected_language": "hinglish"
                            })
                            .to_string();
                            (
                                StatusCode::OK,
                                JsonResponse(json!({
                                    "candidates": [{
                                        "content": { "parts": [{ "text": content }] }
                                    }]
                                })),
                            )
                        }
                        1 => {
                            // Mode 1: Hallucinated SKU + fake price -> must be caught by post-check!
                            let content = json!({
                                "reply_message": "Grab SKU-FAKE-999 or Cotton Kurti for only ₹19!",
                                "recommended_skus": ["SKU-FAKE-999", "SKU-101"],
                                "detected_language": "en"
                            })
                            .to_string();
                            (
                                StatusCode::OK,
                                JsonResponse(json!({
                                    "candidates": [{
                                        "content": { "parts": [{ "text": content }] }
                                    }]
                                })),
                            )
                        }
                        _ => {
                            // Mode 2: Upstream outage -> must fall back seamlessly to deterministic search!
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                JsonResponse(json!({
                                    "error": { "message": "Gemini overloaded" }
                                })),
                            )
                        }
                    }
                },
            ),
        )
        .with_state(mock_state);

    let gemini_base = spawn_mock_server(mock_gemini).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ADMIN_DASHBOARD_TOKEN", "ai-admin-tok"),
        ("GEMINI_API_BASE", &gemini_base),
        ("GEMINI_API_KEY", "mock_gemini_env_key_1111"),
    ]);
    let app = build_router(build_app_state(cfg).expect("state"));

    // 1. Env key auto-detected & masked on GET /api/settings/ai.
    let get_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-admin-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_ai.status(), StatusCode::OK);
    let ai_view = body_json(get_ai).await;
    assert_eq!(ai_view["active"], true);
    assert_eq!(ai_view["api_key_source"], "env");
    assert_eq!(ai_view["api_key_masked"], "••••••1111");

    // 2. Override with merchant SQLite Gemini key & verify rejected unsupported model.
    let bad_model = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "model": "../evil-model" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_model.status(), StatusCode::BAD_REQUEST);

    let put_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "enabled": true,
                        "api_key": "mock_gemini_db_key_9999",
                        "model": "gemini-2.5-flash"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_ai.status(), StatusCode::OK);
    let put_ai_json = body_json(put_ai).await;
    assert_eq!(put_ai_json["api_key_source"], "database");
    assert_eq!(put_ai_json["api_key_masked"], "••••••9999");

    // 2b. Unauthenticated public POST /api/simulate MUST NOT invoke paid Gemini requests!
    let public_sim = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "session_id": "public-visitor",
                        "message": "kurti under 500"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(public_sim.status(), StatusCode::OK);
    let pub_json = body_json(public_sim).await;
    assert_eq!(pub_json["ai_used"], false);
    assert_eq!(
        gemini_call_count.load(Ordering::SeqCst),
        0,
        "unauthenticated public simulator requests must never invoke merchant Gemini quota"
    );
    assert_eq!(pub_json["matched_count"], 1);

    // 3. Admin-authorized Hinglish simulator query -> Gemini 2.5 Flash grounded reply + real catalog cards!
    let sim_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header("x-admin-token", "ai-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "session_id": "hinglish-buyer",
                        "message": "bhai 500 ke andar gift dikhao"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_ai.status(), StatusCode::OK);
    let sim_ai_json = body_json(sim_ai).await;
    assert_eq!(sim_ai_json["ai_used"], true);
    assert_eq!(sim_ai_json["ai_model"], "gemini-2.5-flash");
    assert_eq!(sim_ai_json["matched_count"], 2);
    let reply_body = sim_ai_json["replies"][0]["reply"]["body"].as_str().unwrap();
    assert!(reply_body.contains("Bhai ₹500 ke andar"));
    assert!(reply_body.contains("Jaipur Cotton Kurti"));
    assert!(reply_body.contains("₹449"));
    assert!(reply_body.contains("Brass Pooja Diya Set"));
    assert!(reply_body.contains("₹320"));

    // Verify API key passed strictly via header, NEVER query string!
    assert_eq!(
        seen_key_header.lock().await.as_str(),
        "mock_gemini_db_key_9999"
    );
    assert!(
        seen_query_string.lock().await.is_empty(),
        "Gemini API key must never be placed in URL query string"
    );

    // 4. Hallucination post-check via POST /api/ai/test -> drops fake SKU & rewrites fake price!
    mode_flag.store(1, Ordering::SeqCst);
    let ai_test = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/test")
                .header("x-admin-token", "ai-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "query": "summer cotton kurta" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ai_test.status(), StatusCode::OK);
    let test_json = body_json(ai_test).await;
    assert_eq!(test_json["ok"], true);
    assert_eq!(test_json["skus_verified"], true);
    assert_eq!(test_json["prose_guard_rewritten"], true);
    assert_eq!(test_json["recommended_skus"], json!(["SKU-101"]));
    assert_eq!(
        test_json["dropped_ungrounded_skus"],
        json!(["SKU-FAKE-999"])
    );
    assert!(!test_json["reply_preview"].as_str().unwrap().contains("₹19"));

    // 5. Gemini outage -> seamless fallback to fast deterministic keyword/price search!
    mode_flag.store(2, Ordering::SeqCst);
    let fallback_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header("x-admin-token", "ai-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "session_id": "fallback-buyer",
                        "message": "kurti under 500"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fallback_resp.status(), StatusCode::OK);
    let fb_json = body_json(fallback_resp).await;
    assert_eq!(fb_json["ai_used"], false);
    assert!(fb_json["ai_fallback_reason"].is_string());
    assert_eq!(fb_json["matched_count"], 1);
    assert!(
        fb_json["replies"][0]["reply"]["body"]
            .as_str()
            .unwrap()
            .contains("Jaipur Cotton Kurti")
    );

    // 6. NativeMeta mode with active AI returns BOTH grounded multilingual intro + native ProductList!
    mode_flag.store(0, Ordering::SeqCst);
    let native_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header("x-admin-token", "ai-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "session_id": "native-ai-buyer",
                        "message": "bhai 500 ke andar gift dikhao",
                        "reply_mode": "native_meta"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(native_ai.status(), StatusCode::OK);
    let na_json = body_json(native_ai).await;
    assert_eq!(na_json["ai_used"], true);
    assert_eq!(na_json["replies"].as_array().unwrap().len(), 1);
    assert_eq!(na_json["replies"][0]["reply"]["kind"], "product_list");
    assert!(
        na_json["replies"][0]["reply"]["body_text"]
            .as_str()
            .unwrap_or("")
            .contains("500"),
        "single atomic native Meta product_list should carry Gemini intro inside body_text"
    );

    // 7. Clearing SQLite Gemini key reverts cleanly to GEMINI_API_KEY env fallback.
    let clear_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "clear_api_key": true }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(clear_ai.status(), StatusCode::OK);
    let cleared_json = body_json(clear_ai).await;
    assert_eq!(cleared_json["api_key_source"], "env");
    assert_eq!(cleared_json["api_key_masked"], "••••••1111");
}

#[tokio::test]
async fn env_sheet_sync_persists_metadata_across_restart_while_csv_replace_does_not() {
    let mock_sheet = Router::new().route(
        "/env-sheet.csv",
        get(|| async {
            "\
sku,name,category,price,currency
ENV-1,Darjeeling First Flush Tea,Groceries,480,INR
ENV-2,Handloom Cotton Towel,Home,220,INR
"
        }),
    );
    let sheet_base = spawn_mock_server(mock_sheet).await;
    let env_url = format!("{sheet_base}/env-sheet.csv");

    let tmp_db = tempfile::NamedTempFile::new().expect("temp sqlite");
    let db_path = tmp_db.path().to_string_lossy().to_string();

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", &db_path),
        ("ADMIN_DASHBOARD_TOKEN", "sheet-meta-tok"),
        ("ALLOW_INSECURE_SHEET_URL", "true"),
        ("SHEET_CSV_URL", &env_url),
    ]);
    let app = build_router(build_app_state(cfg.clone()).expect("state"));

    // Sync using env SHEET_CSV_URL (sheet_csv_url omitted -> persist_url is None).
    let sync_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/sync-sheet")
                .header("x-admin-token", "sheet-meta-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sync_resp.status(), StatusCode::OK);

    // Reload from SQLite -> last_sheet_sync_at and last_sheet_sync_count MUST survive restart!
    let restarted = build_app_state(cfg).expect("restarted state");
    let cat_snap = restarted.studio.settings.catalog_snapshot();
    assert!(
        cat_snap.last_sheet_sync_at.is_some(),
        "env SHEET_CSV_URL sync timestamp must survive SQLite restart"
    );
    assert_eq!(cat_snap.last_sheet_sync_count, Some(2));

    // Ordinary CSV replace on a fresh DB must NOT record Sheet sync metadata.
    let tmp_db2 = tempfile::NamedTempFile::new().expect("temp sqlite 2");
    let db_path2 = tmp_db2.path().to_string_lossy().to_string();
    let cfg2 = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", &db_path2),
        ("ADMIN_DASHBOARD_TOKEN", "sheet-meta-tok"),
    ]);
    let app2 = build_router(build_app_state(cfg2.clone()).expect("state2"));
    let imp = app2
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "sheet-meta-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "replace",
                        "csv": "sku,name,price\nCSV-1,Filter Coffee,260\n"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(imp.status(), StatusCode::OK);
    let restarted2 = build_app_state(cfg2).expect("restarted state2");
    assert!(
        restarted2
            .studio
            .settings
            .catalog_snapshot()
            .last_sheet_sync_at
            .is_none(),
        "ordinary CSV replace must not fabricate a Google Sheet sync timestamp"
    );
}

#[tokio::test]
async fn owner_switch_preserves_new_owner_queue_and_suppresses_stale_admin_alerts() {
    use autocatalog_whatsapp::bot::BotEngine;
    use autocatalog_whatsapp::catalog::CatalogStore;
    use autocatalog_whatsapp::http::WebhookDispatcher;
    use autocatalog_whatsapp::rate_limit::KeyedLimiter;
    use autocatalog_whatsapp::settings::{RuntimeSettings, WhatsAppSettingsPatch};
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::{
        AdminNotifier, DynamicWhatsAppTransport, ReplyMode, TransportKind,
    };

    let sent_a = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let sent_b = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let gate_a_entered = Arc::new(tokio::sync::Notify::new());
    let gate_a_release = Arc::new(tokio::sync::Notify::new());

    let sa = Arc::clone(&sent_a);
    let sb = Arc::clone(&sent_b);
    let entered = Arc::clone(&gate_a_entered);
    let release = Arc::clone(&gate_a_release);

    let mock_meta = Router::new()
        .route(
            "/v22.0/phone_A/messages",
            post(move |axum::Json(body): axum::Json<Value>| {
                let sa = Arc::clone(&sa);
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    sa.lock().await.push(body);
                    (
                        StatusCode::OK,
                        JsonResponse(json!({ "messages": [{ "id": "wamid.a" }] })),
                    )
                }
            }),
        )
        .route(
            "/v22.0/phone_B/messages",
            post(move |axum::Json(body): axum::Json<Value>| {
                let sb = Arc::clone(&sb);
                async move {
                    sb.lock().await.push(body);
                    (
                        StatusCode::OK,
                        JsonResponse(json!({ "messages": [{ "id": "wamid.b" }] })),
                    )
                }
            }),
        );
    let meta_base = spawn_mock_server(mock_meta).await;

    let cfg = config_with(&[
        ("APP_SECRET", "sec"),
        ("VERIFY_TOKEN", "ver"),
        ("WA_TOKEN", "mock_token_a"),
        ("PHONE_ID", "phone_A"),
        ("ADMIN_PHONE", "919999000011"),
        ("META_API_BASE", &meta_base),
        ("ALLOW_INSECURE_META_API_BASE", "true"),
        ("DB_PATH", ":memory:"),
    ]);
    let storage = StateStore::open(":memory:").expect("sqlite");
    let settings = Arc::new(
        RuntimeSettings::load(&cfg, &storage, TransportKind::MetaCloud).expect("settings"),
    );
    let admin = Arc::new(
        AdminNotifier::with_cooldown(Some("919999000011".to_owned()), Duration::from_secs(60))
            .with_runtime_settings(Arc::clone(&settings)),
    );
    let transport: Arc<dyn WhatsAppTransport> = Arc::new(DynamicWhatsAppTransport::new(
        autocatalog_whatsapp::build_http_client().expect("http"),
        meta_base,
        Arc::clone(&settings),
    ));
    let bot = Arc::new(
        BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::clone(&admin),
            KeyedLimiter::per_minute(100),
            ReplyMode::TextCard,
            None,
        )
        .with_runtime_settings(Arc::clone(&settings)),
    );
    let dispatcher = WebhookDispatcher::new(bot, storage.clone(), Arc::clone(&transport), 4);

    // 1. Enqueue 2 messages for phone_A from the same shopper; first holds the worker in flight.
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.a1".to_owned()),
                "phone_A",
                "919876543210".to_owned(),
                "SKU-101".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    gate_a_entered.notified().await;

    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.a2".to_owned()),
                "phone_A",
                "919876543210".to_owned(),
                "SKU-102".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );

    // 2. Switch active owner from phone_A -> phone_B while wamid.a1 still runs!
    settings
        .update_whatsapp(
            &storage,
            WhatsAppSettingsPatch {
                phone_id: Some("phone_B".to_owned()),
                wa_token: Some("mock_token_b".to_owned()),
                admin_phone: Some("919999000022".to_owned()),
                live_mode: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("switch to phone_B");

    // 3. Same shopper contacts phone_B while phone_A's worker still owns the sender queue!
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.b1".to_owned()),
                "phone_B",
                "919876543210".to_owned(),
                "SKU-105".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );

    // 4. Stale owner-A admin alert must be suppressed (never sent via phone_B to B's admin!).
    admin
        .notify_for_owner(
            Some("phone_A"),
            "StorageError",
            "stale owner A error",
            transport.as_ref(),
        )
        .await;

    // 5. Release wamid.a1 -> worker processes wamid.a2 (deferred for phone_A!) AND MUST preserve
    //    and deliver wamid.b1 under active phone_B!
    gate_a_release.notify_one();
    assert!(dispatcher.drain(Duration::from_secs(5)).await);

    // wamid.a2 stayed durably pending for phone_A, while wamid.b1 completed via phone_B!
    assert_eq!(
        storage
            .count_owned_pending_messages("phone_A")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        storage
            .count_owned_pending_messages("phone_B")
            .await
            .unwrap(),
        0
    );
    let b_messages = sent_b.lock().await;
    assert_eq!(
        b_messages.len(),
        1,
        "phone_B must deliver shopper message wamid.b1 and NEVER transmit stale phone_A admin alert"
    );
    assert_eq!(b_messages[0]["to"], "919876543210");
}

#[tokio::test]
async fn reactivation_recovery_never_duplicates_active_send_and_fences_overlapping_generations() {
    use autocatalog_whatsapp::bot::BotEngine;
    use autocatalog_whatsapp::catalog::CatalogStore;
    use autocatalog_whatsapp::http::WebhookDispatcher;
    use autocatalog_whatsapp::rate_limit::KeyedLimiter;
    use autocatalog_whatsapp::settings::RuntimeSettings;
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::{
        AdminNotifier, DynamicWhatsAppTransport, ReplyMode, TransportKind,
    };

    let send_count = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let sc = Arc::clone(&send_count);
    let en = Arc::clone(&entered);
    let rel = Arc::clone(&release);

    let mock_meta = Router::new().route(
        "/v22.0/phone_A/messages",
        post(move || {
            let sc = Arc::clone(&sc);
            let en = Arc::clone(&en);
            let rel = Arc::clone(&rel);
            async move {
                sc.fetch_add(1, Ordering::SeqCst);
                en.notify_one();
                rel.notified().await;
                (
                    StatusCode::OK,
                    JsonResponse(json!({ "messages": [{ "id": "wamid.once" }] })),
                )
            }
        }),
    );
    let meta_base = spawn_mock_server(mock_meta).await;

    let cfg = config_with(&[
        ("APP_SECRET", "sec"),
        ("VERIFY_TOKEN", "ver"),
        ("WA_TOKEN", "mock_token_a"),
        ("PHONE_ID", "phone_A"),
        ("META_API_BASE", &meta_base),
        ("ALLOW_INSECURE_META_API_BASE", "true"),
        ("DB_PATH", ":memory:"),
    ]);
    let storage = StateStore::open(":memory:").expect("sqlite");
    let settings = Arc::new(
        RuntimeSettings::load(&cfg, &storage, TransportKind::MetaCloud).expect("settings"),
    );
    let transport: Arc<dyn WhatsAppTransport> = Arc::new(DynamicWhatsAppTransport::new(
        autocatalog_whatsapp::build_http_client().expect("http"),
        meta_base,
        Arc::clone(&settings),
    ));
    let bot = Arc::new(
        BotEngine::new(
            Arc::new(CatalogStore::bundled(300)),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(100),
            ReplyMode::TextCard,
            None,
        )
        .with_runtime_settings(Arc::clone(&settings)),
    );
    let dispatcher = WebhookDispatcher::new(bot, storage.clone(), transport, 4);

    // 1. Start a live send for phone_A and pause it mid-flight inside Meta HTTP request.
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.inflight.1".to_owned()),
                "phone_A",
                "919876543210".to_owned(),
                "SKU-101".to_owned(),
                86_400,
            )
            .await
            .unwrap()
    );
    entered.notified().await;

    // 2. Simulate reactivation recovery starting while wamid.inflight.1 is still pending & active!
    let gen1 = dispatcher.raise_recovery_fence();
    dispatcher.spawn_fenced_recovery("phone_A", 1, gen1);

    // Give recovery time to scan SQLite and observe wamid.inflight.1 in active_message_ids.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        dispatcher.is_startup_replaying(),
        "intake fence must stay up while active message is still in flight"
    );

    // 3. Test overlapping generation supersede: raising gen2 prevents gen1 from clearing gen2's fence!
    let gen2 = dispatcher.raise_recovery_fence();
    assert!(gen2 > gen1);
    dispatcher.spawn_fenced_recovery("phone_A", 1, gen2);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        dispatcher.is_startup_replaying(),
        "superseded gen1 exiting must never clear gen2's active intake fence"
    );

    // 4. Release the single in-flight Meta send -> completes SQLite row -> gen2 sees completed
    //    and releases fence cleanly with EXACTLY ONE outbound send (ZERO duplicates)!
    release.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if !dispatcher.is_startup_replaying()
            && storage.count_pending_messages().await.unwrap() == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert!(!dispatcher.is_startup_replaying());
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
    assert_eq!(
        send_count.load(Ordering::SeqCst),
        1,
        "reactivation recovery must NEVER duplicate a message still owned by an active worker"
    );
}

#[tokio::test]
async fn admin_alert_cooldown_is_scoped_per_owner_and_simulator_ai_shares_external_test_quota() {
    use autocatalog_whatsapp::settings::{RuntimeSettings, WhatsAppSettingsPatch};
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::{AdminNotifier, MemoryTransport, TransportKind};

    // Part A: Per-owner cooldown isolation on AdminNotifier.
    let cfg = config_with(&[
        ("APP_SECRET", "sec"),
        ("VERIFY_TOKEN", "ver"),
        ("WA_TOKEN", "mock_token_a"),
        ("PHONE_ID", "phone_A"),
        ("ADMIN_PHONE", "919999000011"),
        ("DB_PATH", ":memory:"),
    ]);
    let storage = StateStore::open(":memory:").expect("sqlite");
    let settings = Arc::new(
        RuntimeSettings::load(&cfg, &storage, TransportKind::MetaCloud).expect("settings"),
    );
    let admin =
        AdminNotifier::with_cooldown(Some("919999000011".to_owned()), Duration::from_secs(300))
            .with_runtime_settings(Arc::clone(&settings));
    let mem = MemoryTransport::new();

    // Owner A fires StorageError alert (sent) -> second A alert suppressed by A's cooldown.
    admin
        .notify_for_owner(Some("phone_A"), "StorageError", "err A1", &mem)
        .await;
    admin
        .notify_for_owner(Some("phone_A"), "StorageError", "err A2", &mem)
        .await;
    assert_eq!(mem.snapshot().len(), 1);

    // Switch to Owner B -> Owner B's first StorageError alert MUST NOT be suppressed by A!
    settings
        .update_whatsapp(
            &storage,
            WhatsAppSettingsPatch {
                phone_id: Some("phone_B".to_owned()),
                wa_token: Some("mock_token_b".to_owned()),
                admin_phone: Some("919999000022".to_owned()),
                live_mode: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("switch to phone_B");

    admin
        .notify_for_owner(Some("phone_B"), "StorageError", "err B1", &mem)
        .await;
    assert_eq!(
        mem.snapshot().len(),
        2,
        "owner B must have an independent alert cooldown from owner A"
    );

    // Part B: Authorized POST /api/simulate shares the 12/min Studio external-test limiter
    // with POST /api/ai/test so simulator Gemini usage cannot bypass Studio quota.
    let mock_state = MockGeminiState::default();
    let call_count = Arc::clone(&mock_state.call_count);
    let mock_gemini = Router::new()
        .route(
            "/v1beta/models/gemini-2.5-flash:generateContent",
            post(|AxumState(st): AxumState<MockGeminiState>| async move {
                st.call_count.fetch_add(1, Ordering::SeqCst);
                let content = json!({
                    "reply_message": "Great cotton kurti option!",
                    "recommended_skus": ["SKU-101"],
                    "detected_language": "en"
                })
                .to_string();
                (
                    StatusCode::OK,
                    JsonResponse(json!({
                        "candidates": [{ "content": { "parts": [{ "text": content }] } }]
                    })),
                )
            }),
        )
        .with_state(mock_state);
    let gemini_base = spawn_mock_server(mock_gemini).await;

    let sim_cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ADMIN_DASHBOARD_TOKEN", "quota-admin-tok"),
        ("GEMINI_API_BASE", &gemini_base),
        ("GEMINI_API_KEY", "mock_gemini_quota_key_1234"),
    ]);
    let app = build_router(build_app_state(sim_cfg).expect("state"));

    // Exhaust all 12 external-test slots via POST /api/ai/test.
    for _ in 0..12 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/ai/test")
                    .header("x-admin-token", "quota-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"cotton kurti"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(call_count.load(Ordering::SeqCst), 12);

    // Next authorized POST /api/simulate MUST respect the shared external-test limit (no 13th
    // Gemini call) and fall back cleanly to deterministic search!
    let sim_after_limit = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header("x-admin-token", "quota-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "session_id": "quota-sess",
                        "message": "kurti under 500"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_after_limit.status(), StatusCode::OK);
    let body = body_json(sim_after_limit).await;
    assert_eq!(body["ai_used"], false);
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        12,
        "simulator Gemini requests must honor the shared 12/min external-test rate limiter"
    );
    assert_eq!(body["matched_count"], 1);
}

#[tokio::test]
async fn managed_catalog_revision_fence_rejects_stale_uninitialized_fallback() {
    use autocatalog_whatsapp::catalog::{CatalogStore, Product};
    use autocatalog_whatsapp::storage::StateStore;

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let en = Arc::clone(&entered);
    let rel = Arc::clone(&release);

    let slow_sheet = Router::new().route(
        "/slow.csv",
        get(move || {
            let en = Arc::clone(&en);
            let rel = Arc::clone(&rel);
            async move {
                en.notify_one();
                rel.notified().await;
                "sku,name,price,currency\nOLD-1,Stale Sheet Item,100,INR\n"
            }
        }),
    );
    let base = spawn_mock_server(slow_sheet).await;

    let storage = StateStore::open(":memory:").expect("sqlite");
    let client = autocatalog_whatsapp::build_http_client().expect("http");
    let catalog = Arc::new(CatalogStore::managed(
        storage.clone(),
        Some((format!("{base}/slow.csv"), client)),
        300,
    ));

    // Start initial fetch while SQLite managed catalog is uninitialized (triggers slow fallback).
    let cat_task = Arc::clone(&catalog);
    let fetch_handle = tokio::spawn(async move { cat_task.fetch_catalog().await });
    entered.notified().await;

    // Concurrently commit a managed SQLite CSV replacement (revision >= 1) and publish cache!
    let imported = Product {
        sku: "NEW-1".to_owned(),
        name: "Fresh SQLite Item".to_owned(),
        category: "Home".to_owned(),
        description: String::new(),
        keywords: "fresh".to_owned(),
        price: Some(299.0),
        currency: "INR".to_owned(),
        stock: Some(5),
        image_url: None,
        upi_link: None,
    };
    let (_, snap) = storage
        .replace_all_catalog_items(vec![imported])
        .await
        .expect("replace");
    assert!(snap.revision >= 1);
    catalog
        .replace_cached_products_at_revision(snap.items, "sqlite_managed", snap.revision)
        .await;

    // Release slow fallback fetch (loaded_revision = Some(0)) -> revision fence MUST reject it!
    release.notify_one();
    let outcome = fetch_handle.await.expect("join").expect("fetch ok");
    assert_eq!(outcome.products.len(), 1);
    assert_eq!(
        outcome.products[0].sku, "NEW-1",
        "stale uninitialized fallback (rev 0) must never overwrite committed managed revision"
    );

    // Part B: Obsolete failed fallback refresh must NOT mark a newer committed snapshot stale or
    // return an obsolete fetch_error!
    let entered_err = Arc::new(tokio::sync::Notify::new());
    let release_err = Arc::new(tokio::sync::Notify::new());
    let en2 = Arc::clone(&entered_err);
    let rel2 = Arc::clone(&release_err);
    let failing_sheet = Router::new().route(
        "/fail.csv",
        get(move || {
            let en2 = Arc::clone(&en2);
            let rel2 = Arc::clone(&rel2);
            async move {
                en2.notify_one();
                rel2.notified().await;
                StatusCode::BAD_GATEWAY
            }
        }),
    );
    let fail_base = spawn_mock_server(failing_sheet).await;
    let storage2 = StateStore::open(":memory:").expect("sqlite 2");
    let client2 = autocatalog_whatsapp::build_http_client().expect("http 2");
    let catalog2 = Arc::new(CatalogStore::managed(
        storage2.clone(),
        Some((format!("{fail_base}/fail.csv"), client2)),
        300,
    ));

    let cat_task2 = Arc::clone(&catalog2);
    let fail_handle = tokio::spawn(async move { cat_task2.fetch_catalog().await });
    entered_err.notified().await;

    let imported2 = Product {
        sku: "FRESH-2".to_owned(),
        name: "Committed Item".to_owned(),
        category: "Home".to_owned(),
        description: String::new(),
        keywords: "fresh".to_owned(),
        price: Some(199.0),
        currency: "INR".to_owned(),
        stock: Some(4),
        image_url: None,
        upi_link: None,
    };
    let (_, snap2) = storage2
        .replace_all_catalog_items(vec![imported2])
        .await
        .expect("replace 2");
    catalog2
        .replace_cached_products_at_revision(snap2.items, "sqlite_managed", snap2.revision)
        .await;

    release_err.notify_one();
    let outcome2 = fail_handle.await.expect("join 2").expect("fresh ok");
    assert_eq!(outcome2.products[0].sku, "FRESH-2");
    assert!(!outcome2.served_stale);
    assert!(outcome2.fetch_error.is_none());
    assert!(!catalog2.health_snapshot().await.stale);
}

#[tokio::test]
async fn pause_during_meta_retry_aborts_before_next_post() {
    use autocatalog_whatsapp::settings::{RuntimeSettings, WhatsAppSettingsPatch};
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::{
        DynamicWhatsAppTransport, OutboundReply, TransportError, TransportKind, WhatsAppTransport,
    };

    let hits = Arc::new(AtomicUsize::new(0));
    let first_hit = Arc::new(tokio::sync::Notify::new());
    let hits_srv = Arc::clone(&hits);
    let first_hit_srv = Arc::clone(&first_hit);
    let meta_mock = Router::new().route(
        "/v22.0/{phone_id}/messages",
        post(move || {
            let hits_srv = Arc::clone(&hits_srv);
            let first_hit_srv = Arc::clone(&first_hit_srv);
            async move {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                first_hit_srv.notify_one();
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    JsonResponse(json!({ "error": { "message": "temporary 500" } })),
                )
            }
        }),
    );
    let meta_base = spawn_mock_server(meta_mock).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "false"),
        ("DB_PATH", ":memory:"),
        ("ALLOW_INSECURE_META_API_BASE", "true"),
        ("META_API_BASE", &meta_base),
        ("PHONE_ID", "100200300"),
        ("WA_TOKEN", "test-wa-token"),
        ("APP_SECRET", "test-app-secret"),
        ("VERIFY_TOKEN", "test-verify-token"),
    ]);
    let storage = StateStore::open(":memory:").expect("sqlite");
    let settings = Arc::new(
        RuntimeSettings::load(&cfg, &storage, TransportKind::MetaCloud).expect("settings"),
    );
    let client = autocatalog_whatsapp::build_http_client().expect("http");
    let transport = Arc::new(DynamicWhatsAppTransport::new(
        client,
        &meta_base,
        Arc::clone(&settings),
    ));

    let reply = OutboundReply::Text {
        to: "919876543210".to_owned(),
        body: "Hello from retry guard".to_owned(),
    };
    let send_transport = Arc::clone(&transport);
    let send_task =
        tokio::spawn(async move { send_transport.send_for_owner("100200300", &reply).await });

    // Wait for attempt 0 to receive HTTP 500, then pause live delivery during the 200ms backoff!
    first_hit.notified().await;
    settings
        .update_whatsapp(
            &storage,
            WhatsAppSettingsPatch {
                live_mode: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("pause settings");

    let res = send_task.await.expect("join send task");
    assert!(
        matches!(res, Err(TransportError::LiveDeliveryPaused)),
        "expected LiveDeliveryPaused when paused during backoff, got: {res:?}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "must not issue retry POST after live delivery is paused"
    );
}

#[tokio::test]
async fn admin_notifier_rejects_aba_rotation_stale_generation() {
    use autocatalog_whatsapp::settings::{RuntimeSettings, WhatsAppSettingsPatch};
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::{
        DynamicWhatsAppTransport, OutboundReply, TransportError, TransportKind, WhatsAppTransport,
    };

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let meta_mock = Router::new().route(
        "/v22.0/{phone_id}/messages",
        post(move || {
            let hits_srv = Arc::clone(&hits_srv);
            async move {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::OK,
                    JsonResponse(json!({ "messages": [{ "id": "wamid.ok" }] })),
                )
            }
        }),
    );
    let meta_base = spawn_mock_server(meta_mock).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "false"),
        ("DB_PATH", ":memory:"),
        ("ALLOW_INSECURE_META_API_BASE", "true"),
        ("META_API_BASE", &meta_base),
        ("PHONE_ID", "111000"),
        ("WA_TOKEN", "test-wa-token"),
        ("APP_SECRET", "test-app-secret"),
        ("VERIFY_TOKEN", "test-verify-token"),
        ("ADMIN_PHONE", "919111111111"),
    ]);
    let storage = StateStore::open(":memory:").expect("sqlite");
    let settings = Arc::new(
        RuntimeSettings::load(&cfg, &storage, TransportKind::MetaCloud).expect("settings"),
    );
    let client = autocatalog_whatsapp::build_http_client().expect("http");
    let transport = DynamicWhatsAppTransport::new(client, &meta_base, Arc::clone(&settings));

    // Capture owner A's generation (gen 1), then rotate A -> B -> A with a different admin_phone.
    let (_, gen_a1, _) = settings.whatsapp_authority_snapshot_with_gen();
    settings
        .update_whatsapp(
            &storage,
            WhatsAppSettingsPatch {
                phone_id: Some("222000".to_owned()),
                admin_phone: Some("919222222222".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("switch to B");
    settings
        .update_whatsapp(
            &storage,
            WhatsAppSettingsPatch {
                phone_id: Some("111000".to_owned()),
                admin_phone: Some("919333333333".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("restore A");

    let stale_alert = OutboundReply::Text {
        to: "919222222222".to_owned(),
        body: "stale admin alert".to_owned(),
    };
    let err = transport
        .send_for_owner_generation("111000", Some(gen_a1), &stale_alert)
        .await;
    assert!(
        matches!(err, Err(TransportError::LiveDeliveryPaused)),
        "ABA rotation must reject send with stale authority generation, got: {err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn catalog_2mib_export_size_enforced_across_crud_and_import() {
    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ADMIN_DASHBOARD_TOKEN", "size-admin-tok"),
    ]);
    let state = build_app_state(cfg).expect("state");
    let app = build_router(state);

    // Build an import CSV whose exported managed Sheet CSV exceeds MAX_SHEET_CSV_BYTES (2 MiB):
    // 1,800 rows * ~1,270 bytes/row ~= 2.28 MiB (> 2 MiB), within MAX_CATALOG_ITEMS (2,000).
    let long_desc = "a".repeat(950);
    let long_kw = "k".repeat(280);
    let mut big_csv = String::from("sku,name,category,description,keywords,price,currency,stock\n");
    for i in 0..1_800 {
        big_csv.push_str(&format!(
            "BIG-{i:04},Item {i:04},Cat,{long_desc},{long_kw},499,INR,10\n"
        ));
    }
    assert!(big_csv.len() > 2 * 1024 * 1024);

    let oversize_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "size-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": big_csv, "mode": "replace" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oversize_resp.status(), StatusCode::BAD_REQUEST);

    // Fill catalog just below 2 MiB (~1,648 rows * 1,271 bytes ~= 2,094,600 bytes) and prove
    // that CRUD POST /api/catalog/items also refuses pushing exported CSV size over 2 MiB.
    let mut near_limit_csv =
        String::from("sku,name,category,description,keywords,price,currency,stock\n");
    for i in 0..1_648 {
        near_limit_csv.push_str(&format!(
            "NEAR-{i:04},Item {i:04},Cat,{long_desc},{long_kw},499,INR,10\n"
        ));
    }
    let near_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "size-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": near_limit_csv, "mode": "replace" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(near_resp.status(), StatusCode::OK);

    // Push past 2 MiB via CRUD POST -> must fail with 400 and leave SQLite unchanged.
    let mut rejected = false;
    for extra in 0..6 {
        let create_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/catalog/items")
                    .header("x-admin-token", "size-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "sku": format!("OVER-{extra}"),
                            "name": format!("Overflow Item {extra}"),
                            "category": "Cat",
                            "description": long_desc,
                            "keywords": long_kw,
                            "price": 499,
                            "currency": "INR",
                            "stock": 10
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        if create_resp.status() == StatusCode::BAD_REQUEST {
            rejected = true;
            break;
        }
        assert_eq!(create_resp.status(), StatusCode::CREATED);
    }
    assert!(
        rejected,
        "CRUD POST must reject crossing the 2 MiB managed catalog export limit"
    );

    // Now import a valid catalog right under 2 MiB containing quotes (which expand in JSON),
    // export it via /api/catalog/export-sheet-csv, and verify one-shot re-import succeeds!
    let quoted_desc = "\"pure cotton\" ".repeat(60);
    let mut valid_csv =
        String::from("sku,name,category,description,keywords,price,currency,stock\n");
    for i in 0..100 {
        valid_csv.push_str(&format!(
            "OK-{i:04},Kurta {i:04},Apparel,\"{}\",cotton,499,INR,5\n",
            quoted_desc.replace('"', "\"\"")
        ));
    }
    let ok_import = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "size-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": valid_csv, "mode": "replace" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_import.status(), StatusCode::OK);

    let export_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/catalog/export-sheet-csv")
                .header("x-admin-token", "size-admin-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(export_resp.status(), StatusCode::OK);
    let exported_bytes = export_resp
        .into_body()
        .collect()
        .await
        .expect("collect export body")
        .to_bytes();
    let exported = String::from_utf8(exported_bytes.to_vec()).expect("utf8 csv");
    assert!(exported.len() <= 2 * 1024 * 1024);

    let reimport_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "size-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": exported, "mode": "replace" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reimport_resp.status(), StatusCode::OK);
    let reimport_json = body_json(reimport_resp).await;
    assert_eq!(reimport_json["total_items"], 100);

    // Control characters like U+0001 expand 6x in JSON (`\u0001`): two 500-row upserts whose
    // combined CSV is ~1.03 MiB would exceed MAX_CSV_IMPORT_BODY_BYTES (~4.06 MiB) once wrapped
    // in JSON, so the second upsert MUST be rejected at storage commit time!
    let ctrl_desc = format!("a{}a", "\u{0001}".repeat(998));
    let mut batch1 = String::from("sku,name,category,description,keywords,price,currency,stock\n");
    for i in 0..500 {
        batch1.push_str(&format!(
            "CTRLA-{i:03},Item {i:03},Cat,{ctrl_desc},kw,100,INR,5\n"
        ));
    }
    let b1_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "size-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": batch1, "mode": "replace" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(b1_resp.status(), StatusCode::OK);

    let mut batch2 = String::from("sku,name,category,description,keywords,price,currency,stock\n");
    for i in 0..500 {
        batch2.push_str(&format!(
            "CTRLB-{i:03},Item {i:03},Cat,{ctrl_desc},kw,100,INR,5\n"
        ));
    }
    let b2_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "size-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": batch2, "mode": "upsert" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        b2_resp.status(),
        StatusCode::BAD_REQUEST,
        "upsert pushing JSON-escaped CSV export past MAX_CSV_IMPORT_BODY_BYTES must be rejected"
    );
}

#[tokio::test]
async fn production_studio_gates_catalog_preview_and_simulate_behind_admin_token() {
    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "false"),
        ("SIMULATOR_ENABLED", "true"),
        ("ALLOW_DRY_RUN_TRANSPORT", "true"),
        ("APP_SECRET", "test-app-secret"),
        ("VERIFY_TOKEN", "test-verify-token"),
        ("ADMIN_DASHBOARD_TOKEN", "prod-preview-tok"),
        ("DB_PATH", ":memory:"),
    ]);
    let app = build_router(build_app_state(cfg).expect("state"));

    // Anonymous callers MUST NOT inspect managed catalog preview or simulate against managed inventory.
    let unauth_cat = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/catalog")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_cat.status(), StatusCode::UNAUTHORIZED);

    let unauth_sim = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "session_id": "anon", "message": "kurta" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_sim.status(), StatusCode::UNAUTHORIZED);

    // Authorized admin succeeds on both endpoints.
    let auth_cat = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/catalog")
                .header("x-admin-token", "prod-preview-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth_cat.status(), StatusCode::OK);

    let auth_sim = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
                .header("x-admin-token", "prod-preview-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "session_id": "admin", "message": "kurta" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth_sim.status(), StatusCode::OK);
}

#[tokio::test]
async fn intentional_empty_storefront_restore_requires_explicit_allow_empty() {
    let empty_sheet_mock = Router::new().route(
        "/empty.csv",
        get(|| async {
            "sku,name,category,description,keywords,price,currency,stock,image_url,upi_link,autocatalog_escaped_v1\n"
        }),
    );
    let sheet_base = spawn_mock_server(empty_sheet_mock).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ALLOW_INSECURE_SHEET_URL", "true"),
        ("ADMIN_DASHBOARD_TOKEN", "empty-admin-tok"),
    ]);
    let app = build_router(build_app_state(cfg).expect("state"));

    let header_only_csv = "sku,name,category,description,keywords,price,currency,stock,image_url,upi_link,autocatalog_escaped_v1\n";

    // Default import (allow_empty omitted/false) fails safe on 0 rows.
    let reject_import = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "empty-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": header_only_csv, "mode": "replace" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reject_import.status(), StatusCode::BAD_REQUEST);

    // Explicit allow_empty: true with mode: "replace" restores empty storefront cleanly.
    let ok_import = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "empty-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "csv": header_only_csv, "mode": "replace", "allow_empty": true })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_import.status(), StatusCode::OK);
    let ok_import_json = body_json(ok_import).await;
    assert_eq!(ok_import_json["total_items"], 0);

    // Default sheet sync fails safe on header-only Sheet; allow_empty: true restores empty state.
    let reject_sync = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/sync-sheet")
                .header("x-admin-token", "empty-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "sheet_csv_url": format!("{sheet_base}/empty.csv") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reject_sync.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let ok_sync = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/sync-sheet")
                .header("x-admin-token", "empty-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "sheet_csv_url": format!("{sheet_base}/empty.csv"),
                        "allow_empty": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_sync.status(), StatusCode::OK);
    let ok_sync_json = body_json(ok_sync).await;
    assert_eq!(ok_sync_json["total_items"], 0);

    // Unknown import mode must be rejected with 400 (never fall through to destructive replace!).
    let bad_mode = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "empty-admin-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "csv": header_only_csv,
                        "mode": "upsrt",
                        "allow_empty": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_mode.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn slow_sheet_sync_returns_conflict_when_storefront_changed_mid_fetch() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_srv = Arc::clone(&entered);
    let release_srv = Arc::clone(&release);
    let slow_sheet = Router::new().route(
        "/slow-sheet.csv",
        get(move || {
            let entered_srv = Arc::clone(&entered_srv);
            let release_srv = Arc::clone(&release_srv);
            async move {
                entered_srv.notify_one();
                release_srv.notified().await;
                "sku,name,price,currency\nOLD-1,Stale Sheet Item,100,INR\n"
            }
        }),
    );
    let sheet_base = spawn_mock_server(slow_sheet).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ALLOW_INSECURE_SHEET_URL", "true"),
        ("ADMIN_DASHBOARD_TOKEN", "sync-conflict-tok"),
    ]);
    let app = build_router(build_app_state(cfg).expect("state"));

    let app_sync = app.clone();
    let sheet_url = format!("{sheet_base}/slow-sheet.csv");
    let sync_task = tokio::spawn(async move {
        app_sync
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/catalog/sync-sheet")
                    .header("x-admin-token", "sync-conflict-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "sheet_csv_url": sheet_url }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    });

    // Wait until slow Sheet fetch is in flight, then commit a newer CSV replacement!
    entered.notified().await;
    let newer_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header("x-admin-token", "sync-conflict-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "csv": "sku,name,price,currency\nNEW-99,Fresh Storefront,999,INR\n",
                        "mode": "replace"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(newer_resp.status(), StatusCode::OK);

    // Release slow fetch -> MUST fail with 409 Conflict without overwriting NEW-99!
    release.notify_one();
    let stale_resp = sync_task.await.expect("join sync task");
    assert_eq!(stale_resp.status(), StatusCode::CONFLICT);

    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/catalog/items")
                .header("x-admin-token", "sync-conflict-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json = body_json(list_resp).await;
    assert_eq!(list_json["total_items"], 1);
    assert_eq!(list_json["items"][0]["sku"], "NEW-99");
    assert!(
        list_json["sheet_csv_url"].is_null(),
        "aborted stale Sheet sync must not persist its stale sheet_csv_url"
    );
}

#[tokio::test]
async fn deleting_from_oversized_inherited_sheet_rejects_without_initializing_sqlite() {
    let huge_desc = "x".repeat(2_200_000);
    let oversized_csv = format!(
        "sku,name,category,description,keywords,price,currency,stock\nSMALL-1,Small Item,Cat,ok,kw,100,INR,5\nHUGE-1,Huge Item,Cat,{huge_desc},kw,200,INR,5\n"
    );
    let csv_for_srv = oversized_csv.clone();
    let sheet_srv = Router::new().route("/big.csv", get(move || async move { csv_for_srv }));
    let sheet_base = spawn_mock_server(sheet_srv).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("SHEET_CSV_URL", &format!("{sheet_base}/big.csv")),
        ("ADMIN_DASHBOARD_TOKEN", "del-size-tok"),
    ]);
    let state = build_app_state(cfg).expect("state");
    let storage = state.storage.clone();
    let app = build_router(state);

    // Inherited SHEET_CSV_URL (> 2 MiB, <= 16 MiB) loads cleanly on read without Studio init.
    let list_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/catalog/items")
                .header("x-admin-token", "del-size-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_ok.status(), StatusCode::OK);
    let list_json = body_json(list_ok).await;
    assert_eq!(list_json["total_items"], 2);

    // Attempting to delete SMALL-1 would leave HUGE-1 (> 2 MiB) in SQLite -> must fail with 400
    // AND must NOT initialize SQLite catalog_initialized!
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/catalog/items/SMALL-1")
                .header("x-admin-token", "del-size-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        !storage.is_catalog_initialized().await.expect("check init"),
        "rejected oversized delete must roll back without initializing SQLite"
    );
}

#[tokio::test]
async fn test_send_aborts_before_post_when_credentials_rotate_during_verification() {
    let verify_entered = Arc::new(tokio::sync::Notify::new());
    let verify_release = Arc::new(tokio::sync::Notify::new());
    let post_hits = Arc::new(AtomicUsize::new(0));

    let ve = Arc::clone(&verify_entered);
    let vr = Arc::clone(&verify_release);
    let ph = Arc::clone(&post_hits);

    let meta_mock = Router::new()
        .route(
            "/v22.0/{phone_id}",
            get(move || {
                let ve = Arc::clone(&ve);
                let vr = Arc::clone(&vr);
                async move {
                    ve.notify_one();
                    vr.notified().await;
                    (
                        StatusCode::OK,
                        JsonResponse(json!({
                            "display_phone_number": "+91 98765 43210",
                            "verified_name": "Shop Old",
                            "quality_rating": "GREEN"
                        })),
                    )
                }
            }),
        )
        .route(
            "/v22.0/{phone_id}/messages",
            post(move || {
                let ph = Arc::clone(&ph);
                async move {
                    ph.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        JsonResponse(json!({ "messages": [{ "id": "wamid.test.ok" }] })),
                    )
                }
            }),
        );
    let meta_base = spawn_mock_server(meta_mock).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "false"),
        ("SIMULATOR_ENABLED", "true"),
        ("ALLOW_DRY_RUN_TRANSPORT", "true"),
        ("ALLOW_INSECURE_META_API_BASE", "true"),
        ("META_API_BASE", &meta_base),
        ("APP_SECRET", "test-app-secret"),
        ("VERIFY_TOKEN", "test-verify-token"),
        ("PHONE_ID", "100111"),
        ("WA_TOKEN", "test-wa-token-old"),
        ("ADMIN_DASHBOARD_TOKEN", "test-send-tok"),
        ("DB_PATH", ":memory:"),
    ]);
    let app = build_router(build_app_state(cfg).expect("state"));

    // Start test-send with recipient while Step 1 GET profile verification pauses at barrier.
    let app_req = app.clone();
    let test_task = tokio::spawn(async move {
        app_req
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/whatsapp/test-send")
                    .header("x-admin-token", "test-send-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "to": "919876543210", "message": "hello" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    });

    verify_entered.notified().await;

    // Rotate WA_TOKEN while Step 1 is in flight -> Step 2 POST /messages MUST NOT fire!
    let rotate_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "test-send-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "wa_token": "test-wa-token-new" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rotate_resp.status(), StatusCode::OK);

    verify_release.notify_one();
    let test_resp = test_task.await.expect("join test-send");
    assert_eq!(test_resp.status(), StatusCode::CONFLICT);
    let report = body_json(test_resp).await;
    assert_eq!(report["credentials_changed"], true);
    assert_eq!(report["message_sent"], false);
    assert_eq!(
        post_hits.load(Ordering::SeqCst),
        0,
        "rotated credentials must abort test-send before POST /messages"
    );

    // Pausing live_mode (without rotating credentials) MUST still allow deliberate admin test-send.
    let app_req2 = app.clone();
    let test_task2 = tokio::spawn(async move {
        app_req2
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/whatsapp/test-send")
                    .header("x-admin-token", "test-send-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "to": "919876543210", "message": "paused ok" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    });
    verify_entered.notified().await;
    let pause_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "test-send-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "live_mode": false }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pause_resp.status(), StatusCode::OK);
    verify_release.notify_one();
    let test_resp2 = test_task2.await.expect("join test-send 2");
    assert_eq!(test_resp2.status(), StatusCode::OK);
    assert_eq!(post_hits.load(Ordering::SeqCst), 1);

    // Verify-only test where credentials rotate mid-GET MUST NOT record stale last_test_status
    // onto the new credentials and must return 409 Conflict with credentials_changed=true!
    let app_req3 = app.clone();
    let test_task3 = tokio::spawn(async move {
        app_req3
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/whatsapp/test-send")
                    .header("x-admin-token", "test-send-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "verify_only": true }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    });
    verify_entered.notified().await;
    let rotate_resp3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "test-send-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "wa_token": "test-wa-token-v3" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rotate_resp3.status(), StatusCode::OK);
    verify_release.notify_one();
    let test_resp3 = test_task3.await.expect("join verify-only");
    assert_eq!(test_resp3.status(), StatusCode::CONFLICT);
    let report3 = body_json(test_resp3).await;
    assert_eq!(report3["credentials_changed"], true);

    // Status of newly selected credentials must NOT contain the superseded verify-only summary.
    let status_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/whatsapp/status")
                .header("x-admin-token", "test-send-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status_json = body_json(status_after).await;
    assert!(
        !status_json["last_test_status"]
            .as_str()
            .unwrap_or("")
            .contains("Shop Old"),
        "superseded verify-only test must not overwrite new credentials' last_test_status"
    );
}

#[tokio::test]
async fn saving_ai_key_without_enabled_flag_stays_disabled_across_restart() {
    use autocatalog_whatsapp::settings::{AiSettingsPatch, RuntimeSettings};
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::TransportKind;

    let tmp = tempfile::NamedTempFile::new().expect("temp db");
    let db_path = tmp.path().to_string_lossy().to_string();
    let cfg = config_with(&[("SIMULATOR_ONLY", "true"), ("DB_PATH", &db_path)]);
    let storage = StateStore::open(&db_path).expect("open sqlite");

    let settings1 =
        RuntimeSettings::load(&cfg, &storage, TransportKind::DryRun).expect("load initial");
    assert!(!settings1.ai_snapshot().enabled);

    // Save only an api_key (omitting `enabled`): must remain disabled now AND after reload!
    let view = settings1
        .update_ai(
            &storage,
            AiSettingsPatch {
                api_key: Some("test-gemini-key".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("update_ai");
    assert!(!view.enabled);
    assert!(!view.active);

    let settings2 =
        RuntimeSettings::load(&cfg, &storage, TransportKind::DryRun).expect("reload sqlite");
    assert!(
        !settings2.ai_snapshot().enabled,
        "restarting after saving api_key without enabled flag must not flip AI to enabled"
    );
    assert!(!settings2.ai_snapshot().is_active());
}

#[tokio::test]
async fn stale_native_catalog_id_rejected_and_replayed_with_fresh_selection() {
    use autocatalog_whatsapp::bot::{BotEngine, DeliveryDisposition, DispatchContext};
    use autocatalog_whatsapp::catalog::{CatalogStore, Product};
    use autocatalog_whatsapp::http::WebhookDispatcher;
    use autocatalog_whatsapp::rate_limit::KeyedLimiter;
    use autocatalog_whatsapp::settings::{RuntimeSettings, WhatsAppSettingsPatch};
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::{
        AdminNotifier, BoxFuture, DynamicWhatsAppTransport, OutboundReply, ReplyMode,
        TransportError, TransportKind, WhatsAppTransport,
    };

    /// Wraps `DynamicWhatsAppTransport` and performs scripted `(catalog_id, optional_replacement_sku)`
    /// switches right before `send_for_owner` executes so `BotEngine` experiences real mid-flight
    /// catalog switches after selecting products.
    struct CatalogSwitchInterceptor {
        inner: DynamicWhatsAppTransport,
        settings: Arc<RuntimeSettings>,
        storage: StateStore,
        catalog: Arc<CatalogStore>,
        switches: std::sync::Mutex<std::collections::VecDeque<(String, Option<String>)>>,
        always_rotate_prefix: Option<String>,
        rotate_seq: std::sync::atomic::AtomicUsize,
    }

    impl WhatsAppTransport for CatalogSwitchInterceptor {
        fn send<'a>(
            &'a self,
            reply: &'a OutboundReply,
        ) -> BoxFuture<'a, Result<(), TransportError>> {
            self.send_for_owner("100555", reply)
        }

        fn check_owner_active(&self, owner_phone_id: &str) -> Result<(), TransportError> {
            self.inner.check_owner_active(owner_phone_id)
        }

        fn send_for_owner<'a>(
            &'a self,
            owner_phone_id: &'a str,
            reply: &'a OutboundReply,
        ) -> BoxFuture<'a, Result<(), TransportError>> {
            Box::pin(async move {
                // Only trigger catalog switches on native catalog product replies so plain text
                // follow-up messages (like M2 "hindi") are unaffected.
                if reply.native_catalog_id().is_some() {
                    let scripted = self.switches.lock().expect("switches").pop_front();
                    let next_switch = match scripted {
                        Some(s) => Some(s),
                        None => self.always_rotate_prefix.as_ref().map(|prefix| {
                            let n = self
                                .rotate_seq
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                + 1;
                            (format!("{prefix}_{n}"), None)
                        }),
                    };
                    if let Some((cat_id, new_sku)) = next_switch {
                        if let Some(sku) = new_sku {
                            let replacement = Product {
                                sku,
                                name: "Jaipur Cotton Kurti".to_owned(),
                                category: "Ethnic".to_owned(),
                                description: "Updated catalog kurti".to_owned(),
                                keywords: "jaipur cotton kurti".to_owned(),
                                price: Some(899.0),
                                currency: "INR".to_owned(),
                                stock: Some(12),
                                image_url: None,
                                upi_link: None,
                            };
                            let (_, snap) = self
                                .storage
                                .replace_all_catalog_items(vec![replacement])
                                .await
                                .expect("replace catalog");
                            self.catalog
                                .replace_cached_products_at_revision(
                                    snap.items,
                                    "sqlite_studio",
                                    snap.revision,
                                )
                                .await;
                        }
                        self.settings
                            .update_whatsapp(
                                &self.storage,
                                WhatsAppSettingsPatch {
                                    catalog_id: Some(cat_id),
                                    ..Default::default()
                                },
                            )
                            .await
                            .expect("switch catalog_id");
                    }
                }
                self.inner.send_for_owner(owner_phone_id, reply).await
            })
        }
    }

    let sent_payloads = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let fail_next_503_and_rotate_to: Arc<tokio::sync::Mutex<Option<String>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let storage = StateStore::open(":memory:").expect("sqlite");
    let initial_item = Product {
        sku: "SKU-OLD-1".to_owned(),
        name: "Jaipur Cotton Kurti".to_owned(),
        category: "Ethnic".to_owned(),
        description: "Original catalog kurti".to_owned(),
        keywords: "jaipur cotton kurti".to_owned(),
        price: Some(799.0),
        currency: "INR".to_owned(),
        stock: Some(10),
        image_url: None,
        upi_link: None,
    };
    let (_, init_snap) = storage
        .replace_all_catalog_items(vec![initial_item])
        .await
        .expect("seed initial catalog");
    let catalog = Arc::new(CatalogStore::managed(storage.clone(), None, 300));
    catalog
        .replace_cached_products_at_revision(init_snap.items, "sqlite_studio", init_snap.revision)
        .await;

    let settings_slot: Arc<tokio::sync::OnceCell<Arc<RuntimeSettings>>> =
        Arc::new(tokio::sync::OnceCell::new());
    let sp = Arc::clone(&sent_payloads);
    let f503 = Arc::clone(&fail_next_503_and_rotate_to);
    let ss_mock = Arc::clone(&settings_slot);
    let st_mock = storage.clone();
    let meta_mock = Router::new().route(
        "/v22.0/{phone_id}/messages",
        post(move |axum::Json(payload): axum::Json<Value>| {
            let sp = Arc::clone(&sp);
            let f503 = Arc::clone(&f503);
            let ss_mock = Arc::clone(&ss_mock);
            let st_mock = st_mock.clone();
            async move {
                sp.lock().await.push(payload);
                if let Some(rotate_cat) = f503.lock().await.take() {
                    // Rotate catalog_id AFTER the HTTP POST reached Meta and BEFORE returning 503
                    // so MetaCloudTransport's pre-retry authority check sees CatalogChanged with
                    // `delivery_attempted == true` deterministically.
                    let settings = ss_mock.get().expect("settings initialized");
                    settings
                        .update_whatsapp(
                            &st_mock,
                            WhatsAppSettingsPatch {
                                catalog_id: Some(rotate_cat),
                                ..Default::default()
                            },
                        )
                        .await
                        .expect("rotate catalog after 503");
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        JsonResponse(json!({ "error": { "message": "transient meta 503" } })),
                    );
                }
                (
                    StatusCode::OK,
                    JsonResponse(json!({ "messages": [{ "id": "wamid.cat.ok" }] })),
                )
            }
        }),
    );
    let meta_base = spawn_mock_server(meta_mock).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "false"),
        ("DB_PATH", ":memory:"),
        ("ALLOW_INSECURE_META_API_BASE", "true"),
        ("META_API_BASE", &meta_base),
        ("PHONE_ID", "100555"),
        ("WA_TOKEN", "test-wa-token"),
        ("APP_SECRET", "test-app-secret"),
        ("VERIFY_TOKEN", "test-verify-token"),
        ("CATALOG_ID", "cat_old_111"),
    ]);
    let settings = Arc::new(
        RuntimeSettings::load(&cfg, &storage, TransportKind::MetaCloud).expect("settings"),
    );
    assert!(settings_slot.set(Arc::clone(&settings)).is_ok());

    let client = autocatalog_whatsapp::build_http_client().expect("http");
    let bot = Arc::new(
        BotEngine::new(
            Arc::clone(&catalog),
            storage.clone(),
            Arc::new(AdminNotifier::new(None)),
            KeyedLimiter::per_minute(60),
            ReplyMode::NativeMeta {
                catalog_id: "cat_old_111".to_owned(),
            },
            None,
        )
        .with_runtime_settings(Arc::clone(&settings)),
    );

    // Part A (No stale SKU relabeling): A single mid-flight switch replacing BOTH the catalog
    // item (`SKU-OLD-1` -> `SKU-NEW-2`) and `catalog_id` (`cat_old_111` -> `cat_new_222`) MUST
    // return `ConfigRetry` directly (0 Meta POSTs, NEVER relabeling `SKU-OLD-1` under `cat_new_222`),
    // and through `WebhookDispatcher` MUST re-execute product selection on ordered FIFO replay so
    // M1 delivers `SKU-NEW-2` under `cat_new_222` strictly before M2 ("hindi")!
    let interceptor_direct = CatalogSwitchInterceptor {
        inner: DynamicWhatsAppTransport::new(client.clone(), &meta_base, Arc::clone(&settings)),
        settings: Arc::clone(&settings),
        storage: storage.clone(),
        catalog: Arc::clone(&catalog),
        switches: std::sync::Mutex::new(std::collections::VecDeque::from([(
            "cat_new_222".to_owned(),
            Some("SKU-NEW-2".to_owned()),
        )])),
        always_rotate_prefix: None,
        rotate_seq: std::sync::atomic::AtomicUsize::new(0),
    };
    let outcome_direct = bot
        .handle_message_for_owner(
            Some("100555"),
            "919876543210",
            "jaipur cotton kurti",
            &interceptor_direct,
            None,
            None,
            DispatchContext::Live,
        )
        .await;
    assert_eq!(
        outcome_direct.disposition,
        DeliveryDisposition::ConfigRetry,
        "BotEngine must defer for fresh re-selection instead of relabeling stale SKUs under cat_new_222"
    );
    assert_eq!(
        sent_payloads.lock().await.len(),
        0,
        "no Meta POST or fallback text may be sent on pre-send CatalogChanged"
    );

    // Dispatcher FIFO replay with fresh catalog + SKU re-selection (`cat_new_222`/`SKU-NEW-2` ->
    // `cat_v3_333`/`SKU-NEW-3`).
    let disp_interceptor = Arc::new(CatalogSwitchInterceptor {
        inner: DynamicWhatsAppTransport::new(client.clone(), &meta_base, Arc::clone(&settings)),
        settings: Arc::clone(&settings),
        storage: storage.clone(),
        catalog: Arc::clone(&catalog),
        switches: std::sync::Mutex::new(std::collections::VecDeque::from([(
            "cat_v3_333".to_owned(),
            Some("SKU-NEW-3".to_owned()),
        )])),
        always_rotate_prefix: None,
        rotate_seq: std::sync::atomic::AtomicUsize::new(0),
    });
    let dispatcher = WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), disp_interceptor, 4)
        .with_recovery_retry_base(Duration::from_millis(20))
        .with_max_delivery_attempts(1)
        .with_max_config_retries(4);

    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.catfifo.1".to_owned()),
                "100555",
                "919876543212".to_owned(),
                "jaipur cotton kurti".to_owned(),
                86_400,
            )
            .await
            .expect("enqueue m1")
    );
    assert!(
        dispatcher
            .enqueue_and_dispatch(
                Some("wamid.catfifo.2".to_owned()),
                "100555",
                "919876543212".to_owned(),
                "hindi".to_owned(),
                86_400,
            )
            .await
            .expect("enqueue m2")
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if storage.count_pending_messages().await.unwrap() == 0
            && dispatcher.halted_sender_count() == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
    assert_eq!(
        storage.count_failed_messages().await.unwrap(),
        0,
        "pre-send CatalogChanged ConfigRetry must never consume delivery failure budget even with max_attempts=1"
    );
    {
        let payloads = sent_payloads.lock().await;
        assert_eq!(payloads.len(), 2);
        assert_eq!(
            payloads[0]["interactive"]["action"]["catalog_id"], "cat_v3_333",
            "replayed M1 must use stabilized cat_v3_333"
        );
        assert_eq!(
            payloads[0]["interactive"]["action"]["product_retailer_id"], "SKU-NEW-3",
            "replayed M1 must re-select SKU-NEW-3 from the new catalog rather than relabeling SKU-NEW-2"
        );
        assert!(
            payloads[1]["text"]["body"]
                .as_str()
                .unwrap_or("")
                .contains("हिंदी"),
            "M2 must deliver strictly after replayed M1 in FIFO order"
        );
    }
    dispatcher.shutdown_recovery();

    // Part B (Preserve delivery retry budget when CatalogChanged happens AFTER an HTTP POST):
    // Attempt 0 POST reaches Meta and returns 503 while catalog rotates `cat_v3_333` -> `cat_post_444`.
    // Retry 1 pre-send authority check sees `CatalogChanged { delivery_attempted: true }`.
    // BotEngine MUST classify as `RetryableFailure` (NO fallback text!), and with
    // `max_delivery_attempts=1` the dispatcher MUST consume the budget, finalize M1 as `failed`,
    // and advance the sender's queue to deliver M2!
    *fail_next_503_and_rotate_to.lock().await = Some("cat_post_444".to_owned());
    let plain_transport = Arc::new(DynamicWhatsAppTransport::new(
        client.clone(),
        &meta_base,
        Arc::clone(&settings),
    ));
    let post_budget_dispatcher =
        WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), plain_transport, 4)
            .with_recovery_retry_base(Duration::from_millis(20))
            .with_max_delivery_attempts(1)
            .with_max_config_retries(5);

    assert!(
        post_budget_dispatcher
            .enqueue_and_dispatch(
                Some("wamid.post503.1".to_owned()),
                "100555",
                "919876543213".to_owned(),
                "jaipur cotton kurti".to_owned(),
                86_400,
            )
            .await
            .expect("enqueue post503 m1")
    );
    assert!(
        post_budget_dispatcher
            .enqueue_and_dispatch(
                Some("wamid.post503.2".to_owned()),
                "100555",
                "919876543213".to_owned(),
                "tamil".to_owned(),
                86_400,
            )
            .await
            .expect("enqueue post503 m2")
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if storage.count_pending_messages().await.unwrap() == 0
            && post_budget_dispatcher.halted_sender_count() == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(post_budget_dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
    assert_eq!(
        storage.count_failed_messages().await.unwrap(),
        1,
        "CatalogChanged after an attempted HTTP 503 POST must consume max_delivery_attempts=1 and finalize M1 as failed"
    );
    {
        let payloads = sent_payloads.lock().await;
        // 2 prior + 1 attempted 503 POST for M1 + 1 delivered M2 ("tamil"); 0 fallback text!
        assert_eq!(
            payloads.len(),
            4,
            "CatalogChanged after attempted POST must not send fallback text or replay past max_delivery_attempts=1"
        );
        assert_eq!(
            payloads[2]["interactive"]["action"]["catalog_id"],
            "cat_v3_333"
        );
        assert!(
            payloads[3]["text"]["body"]
                .as_str()
                .unwrap_or("")
                .contains("தமிழுக்கு"),
            "M2 must deliver once M1 exhausts its delivery budget"
        );
    }
    post_budget_dispatcher.shutdown_recovery();

    // Part C (Separate bounded pre-send `config_attempts` limit): Continuous catalog switches on
    // every native send MUST hit `max_config_retries(2)`, finalize M1 as `failed` without sending
    // any Meta payload or fallback text, and allow M2 from the same sender to advance and deliver!
    let endless_churn = Arc::new(CatalogSwitchInterceptor {
        inner: DynamicWhatsAppTransport::new(client, &meta_base, Arc::clone(&settings)),
        settings: Arc::clone(&settings),
        storage: storage.clone(),
        catalog: Arc::clone(&catalog),
        switches: std::sync::Mutex::new(std::collections::VecDeque::new()),
        always_rotate_prefix: Some("cat_churn".to_owned()),
        rotate_seq: std::sync::atomic::AtomicUsize::new(0),
    });
    let churn_dispatcher =
        WebhookDispatcher::new(Arc::clone(&bot), storage.clone(), endless_churn, 4)
            .with_recovery_retry_base(Duration::from_millis(20))
            .with_max_delivery_attempts(5)
            .with_max_config_retries(2);

    assert!(
        churn_dispatcher
            .enqueue_and_dispatch(
                Some("wamid.churn.1".to_owned()),
                "100555",
                "919876543214".to_owned(),
                "jaipur cotton kurti".to_owned(),
                86_400,
            )
            .await
            .expect("enqueue churn m1")
    );
    assert!(
        churn_dispatcher
            .enqueue_and_dispatch(
                Some("wamid.churn.2".to_owned()),
                "100555",
                "919876543214".to_owned(),
                "hindi".to_owned(),
                86_400,
            )
            .await
            .expect("enqueue churn m2")
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if storage.count_pending_messages().await.unwrap() == 0
            && churn_dispatcher.halted_sender_count() == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(churn_dispatcher.drain(Duration::from_secs(3)).await);
    assert_eq!(storage.count_pending_messages().await.unwrap(), 0);
    assert_eq!(
        storage.count_failed_messages().await.unwrap(),
        2,
        "repeated pre-send CatalogChanged must finalize M1 as failed upon exhausting max_config_retries=2"
    );
    {
        let payloads = sent_payloads.lock().await;
        // 4 prior + 0 for exhausted M1 + 1 delivered M2 ("hindi") = 5 total.
        assert_eq!(
            payloads.len(),
            5,
            "exhausted pre-send ConfigRetry must not send stale payloads or fallback text"
        );
        assert!(
            payloads[4]["text"]["body"]
                .as_str()
                .unwrap_or("")
                .contains("हिंदी"),
            "sender queue must advance and deliver M2 after M1 exhausts config_attempts"
        );
    }
    churn_dispatcher.shutdown_recovery();
}

#[tokio::test]
async fn ai_test_status_is_bound_to_tested_key_and_model_and_invalidated_on_change() {
    use autocatalog_whatsapp::config::SecretString;
    use autocatalog_whatsapp::settings::RuntimeSettings;
    use autocatalog_whatsapp::storage::StateStore;
    use autocatalog_whatsapp::whatsapp::TransportKind;

    let gate_next_request = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gemini_entered = Arc::new(tokio::sync::Notify::new());
    let gemini_release = Arc::new(tokio::sync::Notify::new());
    let gnr = Arc::clone(&gate_next_request);
    let ge = Arc::clone(&gemini_entered);
    let gr = Arc::clone(&gemini_release);
    let gemini_mock = Router::new().route(
        "/v1beta/models/{model_action}",
        post(move || {
            let gnr = Arc::clone(&gnr);
            let ge = Arc::clone(&ge);
            let gr = Arc::clone(&gr);
            async move {
                if gnr.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    ge.notify_one();
                    gr.notified().await;
                }
                (
                    StatusCode::OK,
                    JsonResponse(json!({
                        "candidates": [{
                            "content": {
                                "parts": [{
                                    "text": "{\"intro\":\"Top pick for you!\",\"recommended_skus\":[\"SKU-101\"],\"detected_language\":\"en\"}"
                                }]
                            }
                        }]
                    })),
                )
            }
        }),
    );
    let gemini_base = spawn_mock_server(gemini_mock).await;

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("ALLOW_INSECURE_GEMINI_API_BASE", "true"),
        ("GEMINI_API_BASE", &gemini_base),
        ("GEMINI_API_KEY", "test-gemini-key-v1"),
        ("ADMIN_DASHBOARD_TOKEN", "ai-bind-tok"),
    ]);
    let app = build_router(build_app_state(cfg).expect("state"));

    // Part 1: Complete a real AI test first so `last_status` and `last_tested_at` are populated,
    // then verify changing the model invalidates BOTH persisted fields to null!
    let ok_test = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/test")
                .header("x-admin-token", "ai-bind-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "query": "kurti" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_test.status(), StatusCode::OK);

    let populated_view = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-bind-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let populated_json = body_json(populated_view).await;
    assert!(
        populated_json["last_status"]
            .as_str()
            .is_some_and(|s| s.contains("Verified")),
        "completed AI test must populate last_status"
    );
    assert!(
        populated_json["last_tested_at"]
            .as_i64()
            .is_some_and(|ts| ts > 0),
        "completed AI test must populate last_tested_at"
    );

    let change_model = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-bind-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "model": "gemini-2.5-flash-lite" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(change_model.status(), StatusCode::OK);
    let cleared_json = body_json(change_model).await;
    assert!(
        cleared_json["last_status"].is_null(),
        "changing AI model must invalidate previously recorded last_status"
    );
    assert!(
        cleared_json["last_tested_at"].is_null(),
        "changing AI model must invalidate previously recorded last_tested_at"
    );

    // Re-populate status, then verify rotating api_key also invalidates BOTH fields to null.
    let ok_test_2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/test")
                .header("x-admin-token", "ai-bind-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "query": "kurti" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_test_2.status(), StatusCode::OK);
    let change_key = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-bind-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "api_key": "test-gemini-key-v2", "enabled": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(change_key.status(), StatusCode::OK);
    let cleared_key_json = body_json(change_key).await;
    assert!(cleared_key_json["last_status"].is_null());
    assert!(cleared_key_json["last_tested_at"].is_null());

    // Part 2: In-flight superseded AI test when key rotates mid-request returns 409 and never
    // overwrites status on the replacement selection.
    gate_next_request.store(true, std::sync::atomic::Ordering::SeqCst);
    let app_t = app.clone();
    let test_task = tokio::spawn(async move {
        app_t
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/ai/test")
                    .header("x-admin-token", "ai-bind-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "query": "kurti" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    });
    gemini_entered.notified().await;

    let rotate_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-bind-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "api_key": "test-gemini-key-v3", "enabled": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rotate_ai.status(), StatusCode::OK);

    gemini_release.notify_one();
    let test_resp = test_task.await.expect("join ai test");
    assert_eq!(test_resp.status(), StatusCode::CONFLICT);
    let test_json = body_json(test_resp).await;
    assert_eq!(test_json["superseded"], true);

    let ai_view = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/settings/ai")
                .header("x-admin-token", "ai-bind-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ai_json = body_json(ai_view).await;
    assert!(
        ai_json["last_status"].is_null(),
        "superseded AI test must not populate last_status on replacement key/model"
    );

    // Part 3: Restarting with a replacement environment-supplied GEMINI_API_KEY or GEMINI_MODEL
    // must discard previously persisted AI test status instead of restoring stale status!
    let restart_store = StateStore::open(":memory:").expect("restart sqlite");
    let env_cfg_v1 = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("GEMINI_API_KEY", "test-env-key-1"),
        ("GEMINI_MODEL", "gemini-2.5-flash"),
    ]);
    let settings_v1 =
        RuntimeSettings::load(&env_cfg_v1, &restart_store, TransportKind::DryRun).expect("v1");
    assert!(
        settings_v1
            .record_ai_status_if_matching(
                &restart_store,
                &SecretString::new("test-env-key-1"),
                "gemini-2.5-flash",
                "Connected (gemini-2.5-flash, 1 verified SKU)".to_owned(),
            )
            .await
            .expect("record status")
    );

    // Same env key + model -> restored cleanly across restart!
    let reloaded_same =
        RuntimeSettings::load(&env_cfg_v1, &restart_store, TransportKind::DryRun).expect("same");
    assert!(reloaded_same.ai_snapshot().last_status.is_some());
    assert!(reloaded_same.ai_snapshot().last_tested_at.is_some());

    // Replacement env GEMINI_API_KEY -> stale status discarded!
    let env_cfg_key_changed = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("GEMINI_API_KEY", "test-env-key-2"),
        ("GEMINI_MODEL", "gemini-2.5-flash"),
    ]);
    let reloaded_key_changed =
        RuntimeSettings::load(&env_cfg_key_changed, &restart_store, TransportKind::DryRun)
            .expect("key changed");
    assert!(
        reloaded_key_changed.ai_snapshot().last_status.is_none(),
        "restarting with replacement env GEMINI_API_KEY must discard previous AI status"
    );
    assert!(reloaded_key_changed.ai_snapshot().last_tested_at.is_none());

    // Replacement env GEMINI_MODEL -> stale status discarded!
    let env_cfg_model_changed = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", ":memory:"),
        ("GEMINI_API_KEY", "test-env-key-1"),
        ("GEMINI_MODEL", "gemini-2.5-flash-lite"),
    ]);
    let reloaded_model_changed = RuntimeSettings::load(
        &env_cfg_model_changed,
        &restart_store,
        TransportKind::DryRun,
    )
    .expect("model changed");
    assert!(
        reloaded_model_changed.ai_snapshot().last_status.is_none(),
        "restarting with replacement env GEMINI_MODEL must discard previous AI status"
    );
    assert!(
        reloaded_model_changed
            .ai_snapshot()
            .last_tested_at
            .is_none()
    );
}

#[derive(Clone)]
struct JsonResponse(Value);

impl axum::response::IntoResponse for JsonResponse {
    fn into_response(self) -> axum::response::Response {
        axum::Json(self.0).into_response()
    }
}
