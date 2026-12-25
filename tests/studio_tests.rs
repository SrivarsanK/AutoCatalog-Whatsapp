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
    key_header: Arc<tokio::sync::Mutex<String>>,
    query_string: Arc<tokio::sync::Mutex<String>>,
}

#[tokio::test]
async fn whatsapp_settings_mask_secrets_hot_switch_live_mode_and_test_send() {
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

    let cfg = config_with(&[
        ("SIMULATOR_ONLY", "true"),
        ("DB_PATH", &db_path),
        ("META_API_BASE", &meta_base),
        ("ADMIN_DASHBOARD_TOKEN", "super-admin-token-99"),
    ]);
    let state = build_app_state(cfg).expect("app state");
    let dispatcher = state.dispatcher.clone();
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
    {
        let delivered = sent_messages.lock().await;
        assert_eq!(delivered.len(), 1);
        assert!(
            delivered[0]["text"]["body"]
                .as_str()
                .unwrap()
                .contains("Kanchipuram Cotton Saree")
        );
    }

    // 8. POST /api/whatsapp/test-send verifies Meta Graph API v22.0 and sends live test message!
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
    assert_eq!(ts_json["message_sent"], true);
    assert_eq!(ts_json["message_id"], "wamid.test.live.1");
    assert_eq!(
        ts_json["phone_profile"]["verified_name"],
        "Kanchipuram Craft House"
    );

    // 9. Hot-switch back to Simulator Mode -> POST /webhook returns 503 immediately!
    let sim_switch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/whatsapp")
                .header("x-admin-token", "super-admin-token-99")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"live_mode":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_switch.status(), StatusCode::OK);

    let hook_payload_2 = r#"{"entry":[]}"#;
    let sig2 = sign_webhook_body(raw_app_secret, hook_payload_2.as_bytes());
    let rejected_after_switch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-hub-signature-256", &sig2)
                .body(Body::from(hook_payload_2))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        rejected_after_switch.status(),
        StatusCode::SERVICE_UNAVAILABLE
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
    let secure_cfg = config_with(&[("SIMULATOR_ONLY", "true"), ("DB_PATH", ":memory:")]);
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
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "sheet_csv_url": format!("{sheet_base}/html-login") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html_sync.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 5. Sync real published CSV -> replaces catalog & persists URL.
    let sheet_sync = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/sync-sheet")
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

    // 7. Bulk CSV import (upsert mode) adds new SKU while keeping synced Sheet items.
    let import_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/catalog/import-csv")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "mode": "upsert",
                        "csv": "sku,name,category,description,keywords,price,currency,stock\nIMP-1,Nilgiri Green Tea,Groceries,Whole leaf green tea,tea green nilgiri,310,INR,20"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(import_resp.status(), StatusCode::OK);
    let imp_json = body_json(import_resp).await;
    assert_eq!(imp_json["total_items"], 3);
}

#[tokio::test]
async fn gemini_ai_grounded_rag_post_check_and_deterministic_fallback() {
    let mock_state = MockGeminiState::default();
    let mode_flag = Arc::clone(&mock_state.mode);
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

    // 3. Natural Hinglish query -> Gemini 2.5 Flash grounded reply + real catalog cards!
    let sim_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/simulate")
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
    assert_eq!(test_json["grounded_verified"], true);
    assert_eq!(test_json["price_check_rewritten"], true);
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
    assert_eq!(na_json["replies"].as_array().unwrap().len(), 2);
    assert_eq!(na_json["replies"][0]["reply"]["kind"], "text");
    assert_eq!(na_json["replies"][1]["reply"]["kind"], "product_list");

    // 7. Clearing SQLite Gemini key reverts cleanly to GEMINI_API_KEY env fallback.
    let clear_ai = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/settings/ai")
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

#[derive(Clone)]
struct JsonResponse(Value);

impl axum::response::IntoResponse for JsonResponse {
    fn into_response(self) -> axum::response::Response {
        axum::Json(self.0).into_response()
    }
}
