//! Real-Postgres + local fake Razorpay HTTP server integration tests for
//! Razorpay order creation and checkout signature confirmation.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::migrated_store;
use hmac::{Hmac, KeyInit, Mac};
use http::Request;
use kernel_api::{AppState, RazorpayConfig, router};
use serde_json::{Value, json};
use sha2::Sha256;
use storage_contract::{
    CatalogInventoryPort, IdentityPort, InstalledPluginRow, OrderLineRow, OrderOutboxPort,
    OrderRow, PluginPort, ProductRow, StoragePort, StorageTx, WarehouseRow,
};
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

const TEST_KEY_ID: &str = "rzp_test_fakekey001";
const TEST_KEY_SECRET: &str = "fake_key_secret_for_ci_only";
const TEST_WEBHOOK_SECRET: &str = "fake_webhook_secret_for_ci_only";

#[derive(Clone)]
struct FakeRazorpayState {
    order_create_calls: Arc<AtomicUsize>,
    refund_calls: Arc<AtomicUsize>,
    fail_refund: Arc<AtomicBool>,
    last_refund_amount: Arc<std::sync::Mutex<Option<i64>>>,
    override_payment_amount: Arc<std::sync::Mutex<Option<i64>>>,
}

async fn spawn_fake_razorpay() -> (String, FakeRazorpayState) {
    let state = FakeRazorpayState {
        order_create_calls: Arc::new(AtomicUsize::new(0)),
        refund_calls: Arc::new(AtomicUsize::new(0)),
        fail_refund: Arc::new(AtomicBool::new(false)),
        last_refund_amount: Arc::new(std::sync::Mutex::new(None)),
        override_payment_amount: Arc::new(std::sync::Mutex::new(None)),
    };
    let app = Router::new()
        .route(
            "/v1/orders",
            post(
                |State(st): State<FakeRazorpayState>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    if !headers.contains_key("authorization") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "no auth"})));
                    }
                    let n = st.order_create_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let amount = body["amount"].as_i64().unwrap_or(0);
                    let currency = body["currency"].as_str().unwrap_or("INR");
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": format!("order_fake_{n:04}"),
                            "entity": "order",
                            "amount": amount,
                            "currency": currency,
                            "status": "created"
                        })),
                    )
                },
            ),
        )
        .route(
            "/v1/payments/{id}",
            get(
                |State(st): State<FakeRazorpayState>,
                 Path(pay_id): Path<String>,
                 headers: HeaderMap| async move {
                    if !headers.contains_key("authorization") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "no auth"})));
                    }
                    let amount = st.override_payment_amount.lock().unwrap().unwrap_or(50000);
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": pay_id,
                            "entity": "payment",
                            "order_id": "order_fake_0001",
                            "amount": amount,
                            "currency": "INR",
                            "status": "captured"
                        })),
                    )
                },
            ),
        )
        .route(
            "/v1/payments/{id}/refund",
            post(
                |State(st): State<FakeRazorpayState>,
                 Path(_pay_id): Path<String>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    if !headers.contains_key("authorization") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "no auth"})));
                    }
                    let Some(amount) = body["amount"].as_i64() else {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": "explicit amount required"})),
                        );
                    };
                    *st.last_refund_amount.lock().unwrap() = Some(amount);
                    let n = st.refund_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if st.fail_refund.load(Ordering::SeqCst) {
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({"error": "simulated gateway failure"})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": format!("rfnd_fake_{n:04}"),
                            "entity": "refund",
                            "amount": amount,
                            "status": "processed"
                        })),
                    )
                },
            ),
        )
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state)
}

fn sign_checkout(order_id: &str, payment_id: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(TEST_KEY_SECRET.as_bytes()).unwrap();
    mac.update(order_id.as_bytes());
    mac.update(b"|");
    mac.update(payment_id.as_bytes());
    let bytes = mac.finalize().into_bytes();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn seed_guest_inr_order(store: &storage_postgres::PgStore) -> Uuid {
    let brand_id = Uuid::now_v7();
    let vendor_id = Uuid::now_v7();
    let warehouse_id = Uuid::now_v7();
    let product_id = Uuid::now_v7();
    let order_id = Uuid::now_v7();
    let line_id = Uuid::now_v7();

    let mut tx = store.begin().await.unwrap();
    tx.insert_brand(brand_id, "Rzp Brand").await.unwrap();
    tx.insert_vendor(vendor_id, brand_id, "Rzp Vendor")
        .await
        .unwrap();
    tx.insert_warehouse(warehouse_id, vendor_id, "Mumbai WH")
        .await
        .unwrap();
    tx.create_warehouse(&WarehouseRow {
        id: warehouse_id,
        vendor_id,
        name: "Mumbai WH".to_owned(),
        code: format!("MUM-{}", Uuid::now_v7().simple()),
        state_code: Some("27".to_owned()),
    })
    .await
    .unwrap();
    tx.create_product(&ProductRow {
        id: product_id,
        vendor_id,
        sku: format!("SKU-{}", Uuid::now_v7().simple()),
        title: "Cotton Kurta".to_owned(),
        currency: "INR".to_owned(),
        price_minor: 50000,
        active: true,
        tax_code: Some("6109".to_owned()),
    })
    .await
    .unwrap();
    tx.create_order(&OrderRow {
        id: order_id,
        vendor_id,
        warehouse_id: Some(warehouse_id),
        product_id: Some(product_id),
        quantity: Some(1),
        currency: "INR".to_owned(),
        subtotal_minor: 50000,
        tax_minor: 0,
        tax_lines: json!([]),
        total_minor: 50000,
        reservation_id: None,
        state: "pending".to_owned(),
        tax_bps: 0,
        place_idempotency_key: None,
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: format!("rzp-e2e-{}", Uuid::now_v7().simple()),
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
        refunded_minor: 0,
        guest_email: Some("shopper@example.test".to_owned()),
        ship_to_state_code: Some("27".to_owned()),
        tax_provider: None,
        payment_provider: None,
        provider_order_id: None,
    })
    .await
    .unwrap();
    tx.insert_order_line(&OrderLineRow {
        id: line_id,
        order_id,
        product_id,
        variant_id: None,
        warehouse_id,
        quantity: 1,
        unit_price_minor: 50000,
        line_subtotal_minor: 50000,
        reservation_id: None,
        fulfillment_state: "open".to_owned(),
        fulfillment_ref: None,
        fulfilled_at: None,
        discount_minor: 0,
        tax_minor: 0,
        cgst_minor: 0,
        sgst_minor: 0,
        utgst_minor: 0,
        igst_minor: 0,
        hsn_code: None,
        tax_rate_bps: 0,
        tax_provider: None,
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    order_id
}

async fn install_razorpay_plugin(store: &storage_postgres::PgStore) {
    let mut tx = store.begin().await.unwrap();
    let admin_id = Uuid::now_v7();
    tx.insert_user(
        admin_id,
        "admin-rzp@example.test",
        "not-a-real-hash",
        storage_contract::UserStatus::Active,
    )
    .await
    .unwrap();
    tx.insert_installed_plugin(&InstalledPluginRow {
        id: "razorpay".to_owned(),
        name: "Razorpay Test Mode".to_owned(),
        version: "0.1.0".to_owned(),
        kind: "payment".to_owned(),
        abi_version: "ecomrust.plugin.abi/v1".to_owned(),
        checksum_sha256: "0".repeat(64),
        entrypoint: "ecomrust_razorpay_payment".to_owned(),
        granted_capabilities: vec!["http_outbound".to_owned()],
        consented_by: admin_id,
        artifact_bytes: vec![],
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn post_guest(
    app: &Router,
    uri: &str,
    email: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let raw = body.map(|v| v.to_string()).unwrap_or_default();
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-ecom-guest-email", email)
        .body(axum::body::Body::from(raw))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    (status, json)
}

#[tokio::test]
async fn razorpay_order_create_and_confirm_end_to_end() {
    let (store, _schema) = migrated_store().await;
    let order_id = seed_guest_inr_order(&store).await;
    let (base_url, fake_state) = spawn_fake_razorpay().await;

    let rzp_cfg = RazorpayConfig::from_values(
        Some(TEST_KEY_ID.to_owned()),
        Some(TEST_KEY_SECRET.to_owned()),
        Some(TEST_WEBHOOK_SECRET.to_owned()),
        Some(base_url),
    )
    .unwrap()
    .unwrap();

    let app = router(AppState::new(store.clone()).with_razorpay(Some(rzp_cfg)));
    let create_uri = format!("/v1/store/orders/{order_id}/payment/razorpay");
    let confirm_uri = format!("/v1/store/orders/{order_id}/payment/razorpay/confirm");

    // 1. Before installing the razorpay plugin, payment-methods reports disabled and create fails closed with 503.
    let pm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/store/payment-methods")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pm_resp.status(), StatusCode::OK);
    let pm_bytes = axum::body::to_bytes(pm_resp.into_body(), 1024 * 64)
        .await
        .unwrap();
    let pm_json: Value = serde_json::from_slice(&pm_bytes).unwrap();
    assert_eq!(
        pm_json,
        json!({ "razorpay": { "enabled": false, "mode": null } })
    );

    let (st, _) = post_guest(&app, &create_uri, "shopper@example.test", None).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

    // 2. Install razorpay plugin with http_outbound consent.
    install_razorpay_plugin(&store).await;

    // 2b. payment-methods now reports Razorpay test mode active without leaking any keys/secrets.
    let pm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/store/payment-methods")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pm_resp.status(), StatusCode::OK);
    let pm_bytes = axum::body::to_bytes(pm_resp.into_body(), 1024 * 64)
        .await
        .unwrap();
    let pm_raw = String::from_utf8(pm_bytes.to_vec()).unwrap();
    assert!(!pm_raw.contains(TEST_KEY_ID));
    assert!(!pm_raw.contains(TEST_KEY_SECRET));
    assert!(!pm_raw.contains(TEST_WEBHOOK_SECRET));
    let pm_json: Value = serde_json::from_str(&pm_raw).unwrap();
    assert_eq!(
        pm_json,
        json!({ "razorpay": { "enabled": true, "mode": "test" } })
    );

    // 3. Create Razorpay order -> 200 OK, exact paise amount, calls fake once.
    let (st, body) = post_guest(&app, &create_uri, "shopper@example.test", None).await;
    assert_eq!(st, StatusCode::OK, "body={body}");
    assert_eq!(body["razorpay_order_id"], "order_fake_0001");
    assert_eq!(body["amount_minor"], 50000);
    assert_eq!(body["currency"], "INR");
    assert_eq!(body["key_id"], TEST_KEY_ID);
    assert_eq!(fake_state.order_create_calls.load(Ordering::SeqCst), 1);

    // 4. Repeat create is idempotent and makes NO second HTTP call.
    let (st, body2) = post_guest(&app, &create_uri, "shopper@example.test", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body2["razorpay_order_id"], "order_fake_0001");
    assert_eq!(fake_state.order_create_calls.load(Ordering::SeqCst), 1);

    // 5. Bad checkout signature is rejected with 401.
    let (st, _) = post_guest(
        &app,
        &confirm_uri,
        "shopper@example.test",
        Some(json!({
            "razorpay_order_id": "order_fake_0001",
            "razorpay_payment_id": "pay_fake_0001",
            "razorpay_signature": "0".repeat(64),
        })),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 6. Amount mismatch returned by Razorpay is rejected with 422 and order stays pending.
    *fake_state.override_payment_amount.lock().unwrap() = Some(49900);
    let sig = sign_checkout("order_fake_0001", "pay_fake_0001");
    let (st, _) = post_guest(
        &app,
        &confirm_uri,
        "shopper@example.test",
        Some(json!({
            "razorpay_order_id": "order_fake_0001",
            "razorpay_payment_id": "pay_fake_0001",
            "razorpay_signature": sig,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // 7. Restore matching amount -> confirm marks order paid once; repeat is idempotent 200 OK.
    *fake_state.override_payment_amount.lock().unwrap() = None;
    let (st, body) = post_guest(
        &app,
        &confirm_uri,
        "shopper@example.test",
        Some(json!({
            "razorpay_order_id": "order_fake_0001",
            "razorpay_payment_id": "pay_fake_0001",
            "razorpay_signature": sig,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body={body}");
    assert_eq!(body["state"], "paid");
    assert_eq!(body["payment_ref"], "pay_fake_0001");

    let (st, body_repeat) = post_guest(
        &app,
        &confirm_uri,
        "shopper@example.test",
        Some(json!({
            "razorpay_order_id": "order_fake_0001",
            "razorpay_payment_id": "pay_fake_0001",
            "razorpay_signature": sig,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body_repeat["state"], "paid");
    assert_eq!(body_repeat["payment_ref"], "pay_fake_0001");

    // 8. ShopperOrderView exposes payment_provider & provider_order_id.
    let shopper_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/store/orders/{order_id}"))
                .header("x-ecom-guest-email", "shopper@example.test")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(shopper_resp.status(), StatusCode::OK);
    let shopper_bytes = axum::body::to_bytes(shopper_resp.into_body(), 1024 * 64)
        .await
        .unwrap();
    let shopper_json: Value = serde_json::from_slice(&shopper_bytes).unwrap();
    assert_eq!(shopper_json["payment_provider"], "razorpay");
    assert_eq!(shopper_json["provider_order_id"], "order_fake_0001");
}

fn sign_webhook(raw_body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(TEST_WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(raw_body);
    let bytes = mac.finalize().into_bytes();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn post_webhook(
    app: &Router,
    raw_body: &str,
    signature: Option<&str>,
    event_id: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/webhooks/razorpay")
        .header("content-type", "application/json");
    if let Some(sig) = signature {
        builder = builder.header("x-razorpay-signature", sig);
    }
    if let Some(eid) = event_id {
        builder = builder.header("x-razorpay-event-id", eid);
    }
    let req = builder
        .body(axum::body::Body::from(raw_body.to_owned()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    (status, json)
}

#[tokio::test]
async fn razorpay_webhook_verifies_raw_body_and_deduplicates() {
    let (store, _schema) = migrated_store().await;
    let order_id = seed_guest_inr_order(&store).await;
    install_razorpay_plugin(&store).await;
    let (base_url, _fake_state) = spawn_fake_razorpay().await;

    let rzp_cfg = RazorpayConfig::from_values(
        Some(TEST_KEY_ID.to_owned()),
        Some(TEST_KEY_SECRET.to_owned()),
        Some(TEST_WEBHOOK_SECRET.to_owned()),
        Some(base_url),
    )
    .unwrap()
    .unwrap();
    let app = router(AppState::new(store.clone()).with_razorpay(Some(rzp_cfg)));

    // Create Razorpay order so provider_order_id = "order_fake_0001" is bound.
    let create_uri = format!("/v1/store/orders/{order_id}/payment/razorpay");
    let (st, _) = post_guest(&app, &create_uri, "shopper@example.test", None).await;
    assert_eq!(st, StatusCode::OK);

    let captured_body = json!({
        "event": "payment.captured",
        "payload": {
            "payment": {
                "entity": {
                    "id": "pay_wh_0001",
                    "order_id": "order_fake_0001",
                    "amount": 50000,
                    "currency": "INR",
                    "status": "captured"
                }
            }
        }
    })
    .to_string();
    let valid_sig = sign_webhook(captured_body.as_bytes());

    // 1. Missing or invalid signature -> 401.
    let (st, _) = post_webhook(&app, &captured_body, None, Some("evt_1")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = post_webhook(&app, &captured_body, Some(&"0".repeat(64)), Some("evt_1")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. Whitespace-mutated raw body fails signature check -> 401.
    let mutated_body = format!("{captured_body} ");
    let (st, _) = post_webhook(&app, &mutated_body, Some(&valid_sig), Some("evt_1")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. Valid payment.captured webhook marks order paid.
    let (st, body) = post_webhook(&app, &captured_body, Some(&valid_sig), Some("evt_1")).await;
    assert_eq!(st, StatusCode::OK, "body={body}");
    assert_eq!(body["status"], "processed");

    // Verify order is now paid in Postgres.
    let mut tx = store.begin().await.unwrap();
    let order = tx.get_order(order_id).await.unwrap().unwrap();
    assert_eq!(order.state, "paid");
    assert_eq!(order.payment_ref.as_deref(), Some("pay_wh_0001"));
    tx.commit().await.unwrap();

    // 4. Duplicate event ID returns 200 duplicate.
    let (st, body_dup) = post_webhook(&app, &captured_body, Some(&valid_sig), Some("evt_1")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body_dup["status"], "duplicate");

    // 5. Out-of-order payment.authorized after payment.captured returns 200 and keeps paid.
    let auth_body = json!({
        "event": "payment.authorized",
        "payload": {
            "payment": {
                "entity": {
                    "id": "pay_wh_0001",
                    "order_id": "order_fake_0001",
                    "amount": 50000,
                    "currency": "INR",
                    "status": "authorized"
                }
            }
        }
    })
    .to_string();
    let auth_sig = sign_webhook(auth_body.as_bytes());
    let (st, _) = post_webhook(&app, &auth_body, Some(&auth_sig), Some("evt_2")).await;
    assert_eq!(st, StatusCode::OK);

    let mut tx2 = store.begin().await.unwrap();
    let order2 = tx2.get_order(order_id).await.unwrap().unwrap();
    assert_eq!(order2.state, "paid");
    tx2.commit().await.unwrap();
}

#[tokio::test]
async fn razorpay_capped_refund_and_failure_releases_cap() {
    use common::{oneshot_bootstrap, session_cookie};
    use storage_contract::PaymentPort;

    let (store, _schema) = migrated_store().await;
    let order_id = seed_guest_inr_order(&store).await;
    install_razorpay_plugin(&store).await;
    let (base_url, fake_state) = spawn_fake_razorpay().await;

    // Seed inventory level for restock verification and look up line_id + warehouse/product.
    let (line_id, warehouse_id, product_id) = {
        let mut tx = store.begin().await.unwrap();
        let lines = tx.list_order_lines(order_id).await.unwrap();
        let line = &lines[0];
        tx.set_inventory_on_hand(line.warehouse_id, line.product_id, 5)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (line.id, line.warehouse_id, line.product_id)
    };

    // Bootstrap HQ staff user with order.write permission.
    let hq_email = format!("hq-rzp-{}@example.test", Uuid::now_v7().simple());
    let password = "correct-horse-battery-staple";
    let opened = oneshot_bootstrap(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": hq_email,
                "password": password,
                "scope": "hq",
                "permissions": ["order.read", "order.write"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(opened.status, StatusCode::CREATED);

    let rzp_cfg = RazorpayConfig::from_values(
        Some(TEST_KEY_ID.to_owned()),
        Some(TEST_KEY_SECRET.to_owned()),
        Some(TEST_WEBHOOK_SECRET.to_owned()),
        Some(base_url),
    )
    .unwrap()
    .unwrap();
    let app = router(AppState::new(store.clone()).with_razorpay(Some(rzp_cfg)));

    // Sign in HQ user to get session cookie.
    let login_req = Request::builder()
        .method("POST")
        .uri("/v1/session")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            json!({ "email": hq_email, "password": password }).to_string(),
        ))
        .unwrap();
    let login_resp = app.clone().oneshot(login_req).await.unwrap();
    assert_eq!(login_resp.status(), StatusCode::NO_CONTENT);
    let cookie = session_cookie(
        login_resp
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap(),
    );

    // Create Razorpay order & confirm payment so order is `paid` with payment_provider = "razorpay".
    let create_uri = format!("/v1/store/orders/{order_id}/payment/razorpay");
    let confirm_uri = format!("/v1/store/orders/{order_id}/payment/razorpay/confirm");
    let (st, _) = post_guest(&app, &create_uri, "shopper@example.test", None).await;
    assert_eq!(st, StatusCode::OK);
    let sig = sign_checkout("order_fake_0001", "pay_fake_0001");
    let (st, _) = post_guest(
        &app,
        &confirm_uri,
        "shopper@example.test",
        Some(json!({
            "razorpay_order_id": "order_fake_0001",
            "razorpay_payment_id": "pay_fake_0001",
            "razorpay_signature": sig,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Simulate Razorpay refund failure -> returns 502, leaves stock=5, refunded_minor=0, pending=0.
    fake_state.fail_refund.store(true, Ordering::SeqCst);
    let return_uri = format!("/v1/orders/{order_id}/returns");
    let fail_req = Request::builder()
        .method("POST")
        .uri(&return_uri)
        .header("content-type", "application/json")
        .header("cookie", &cookie)
        .body(axum::body::Body::from(
            json!({
                "line_id": line_id,
                "idempotency_key": "ret-fail-1",
                "return_ref": "RMA-FAIL-1",
                "refund_minor": 50000,
            })
            .to_string(),
        ))
        .unwrap();
    let fail_resp = app.clone().oneshot(fail_req).await.unwrap();
    assert_eq!(fail_resp.status(), StatusCode::BAD_GATEWAY);

    {
        let mut tx = store.begin().await.unwrap();
        let ord = tx.get_order(order_id).await.unwrap().unwrap();
        assert_eq!(ord.refunded_minor, 0);
        assert_eq!(tx.sum_pending_refund_intents(order_id).await.unwrap(), 0);
        let inv = tx
            .get_inventory_level(warehouse_id, product_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inv.on_hand, 5);
        tx.commit().await.unwrap();
    }

    // 2. Retry refund with fake succeeding -> 201, explicit amount 50000 sent, restocked to 6, refund_ref stored.
    fake_state.fail_refund.store(false, Ordering::SeqCst);
    let ok_req = Request::builder()
        .method("POST")
        .uri(&return_uri)
        .header("content-type", "application/json")
        .header("cookie", &cookie)
        .body(axum::body::Body::from(
            json!({
                "line_id": line_id,
                "idempotency_key": "ret-ok-2",
                "return_ref": "RMA-OK-2",
                "refund_minor": 50000,
            })
            .to_string(),
        ))
        .unwrap();
    let ok_resp = app.clone().oneshot(ok_req).await.unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(*fake_state.last_refund_amount.lock().unwrap(), Some(50000));
    let ok_bytes = axum::body::to_bytes(ok_resp.into_body(), 1024 * 64)
        .await
        .unwrap();
    let ok_json: Value = serde_json::from_slice(&ok_bytes).unwrap();
    assert_eq!(ok_json["payment_provider"], "razorpay");
    assert_eq!(ok_json["provider_order_id"], "order_fake_0001");
    assert_eq!(ok_json["returns"][0]["refund_ref"], "rfnd_fake_0002");

    // 3. Staff GET /v1/orders/{id} also exposes payment_provider, provider_order_id, and returns[].refund_ref.
    let staff_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/orders/{order_id}"))
                .header("cookie", &cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(staff_get.status(), StatusCode::OK);
    let staff_bytes = axum::body::to_bytes(staff_get.into_body(), 1024 * 64)
        .await
        .unwrap();
    let staff_json: Value = serde_json::from_slice(&staff_bytes).unwrap();
    assert_eq!(staff_json["payment_provider"], "razorpay");
    assert_eq!(staff_json["provider_order_id"], "order_fake_0001");
    assert_eq!(staff_json["returns"][0]["refund_ref"], "rfnd_fake_0002");

    {
        let mut tx = store.begin().await.unwrap();
        let ord = tx.get_order(order_id).await.unwrap().unwrap();
        assert_eq!(ord.refunded_minor, 50000);
        let ret = tx
            .find_order_return_by_line(line_id)
            .await
            .unwrap()
            .expect("return row must exist");
        assert_eq!(ret.refund_ref.as_deref(), Some("rfnd_fake_0002"));
        let inv = tx
            .get_inventory_level(warehouse_id, product_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inv.on_hand, 6);
        tx.commit().await.unwrap();
    }
}
