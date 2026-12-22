//! Sandbox payment plugin authorize path against a local fake processor.

mod common;

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use plugin_host::{ABI_VERSION, sha256_hex};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

async fn headquarters(store: &storage_postgres::PgStore) -> String {
    let address = format!("hq-pay-{}@example.test", Uuid::now_v7().simple());
    let opened = oneshot_bootstrap(
        store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": [
                    "catalog.read",
                    "catalog.write",
                    "inventory.manage",
                    "order.read",
                    "order.write",
                    "plugin.read",
                    "plugin.manage"
                ],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(opened.status, 201);
    let login = oneshot(
        store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204);
    session_cookie(login.set_cookie.as_deref().expect("cookie"))
}

async fn pending_order(store: &storage_postgres::PgStore, cookie: &str) -> Uuid {
    let vendor_id = Uuid::now_v7();
    let product: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/products",
            Some(cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "sku": format!("SKU-PAY-{}", Uuid::now_v7().simple()),
                    "title": "Pay Tee",
                    "currency": "USD",
                    "price_minor": 1000
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("product");
    let product_id = product["id"].as_str().expect("product id");
    let warehouse: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/catalog/warehouses",
            Some(cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "code": format!("WH-{}", Uuid::now_v7().simple()),
                    "name": "Pay Warehouse"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("warehouse");
    let warehouse_id = warehouse["id"].as_str().expect("warehouse id");
    assert_eq!(
        oneshot(
            store,
            "PUT",
            &format!("/v1/inventory/{warehouse_id}/{product_id}"),
            Some(cookie),
            Some(&json!({ "on_hand": 3 }).to_string()),
        )
        .await
        .status,
        200
    );
    let created = oneshot(
        store,
        "POST",
        "/v1/orders",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": format!("pay-{}", Uuid::now_v7().simple())
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201);
    let order: Value = serde_json::from_slice(&created.body).expect("order");
    Uuid::parse_str(order["id"].as_str().expect("order id")).expect("uuid")
}

async fn start_processor(status: u16) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_task = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0_u8; 16 * 1024];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = raw
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("")
                .to_owned();
            let body = if status == 200 {
                match path.as_str() {
                    "/capture" => r#"{"payment_ref":"sandbox-cap-1"}"#,
                    "/refund" => r#"{"payment_ref":"sandbox-ref-1"}"#,
                    _ => r#"{"payment_ref":"sandbox-auth-1"}"#,
                }
            } else {
                r#"{"error":"declined"}"#
            };
            seen_task.lock().expect("lock").push(path);
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), seen)
}

fn payment_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
            (func (export "pay") (result i32)
                i32.const 1)
        )"#,
    )
    .expect("wat")
}

async fn install_payment(
    store: &storage_postgres::PgStore,
    cookie: &str,
    wasm: &[u8],
    caps: &[&str],
) -> u16 {
    let manifest = json!({
        "id": format!("ecomrust.payment.sandbox.{}", Uuid::now_v7().simple()),
        "name": "Sandbox Pay",
        "version": "0.1.0",
        "kind": "payment",
        "abi_version": ABI_VERSION,
        "checksum_sha256": sha256_hex(wasm),
        "requested_capabilities": caps,
        "entrypoint": "pay"
    });
    oneshot(
        store,
        "POST",
        "/v1/plugins/install",
        Some(cookie),
        Some(
            &json!({
                "manifest": manifest,
                "artifact_base64": BASE64_STANDARD.encode(wasm),
                "consent_granted": caps
            })
            .to_string(),
        ),
    )
    .await
    .status
}

#[tokio::test]
async fn plugin_authorize_calls_local_fake_and_processor_failure_leaves_order_pending() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let wasm = payment_wasm();
    assert_eq!(
        install_payment(&store, &cookie, &wasm, &["http_outbound"]).await,
        201
    );

    let ambient = wat::parse_str(
        r#"(module
            (import "ecomrust" "ambient_network" (func $net (result i32)))
            (func (export "pay") (result i32)
                call $net)
        )"#,
    )
    .expect("ambient");
    assert_eq!(install_payment(&store, &cookie, &ambient, &[]).await, 403);

    let (origin, seen) = start_processor(200).await;
    assert_eq!(
        oneshot(
            &store,
            "PUT",
            "/v1/payments/sandbox",
            Some(&cookie),
            Some(&json!({ "base_url": origin }).to_string()),
        )
        .await
        .status,
        204
    );

    let order_id = pending_order(&store, &cookie).await;
    let authorized = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/authorize"),
        Some(&cookie),
        Some(&json!({ "payment_ref": "manual-ref", "idempotency_key": "auth-1" }).to_string()),
    )
    .await;
    assert_eq!(authorized.status, 200);
    let body: Value = serde_json::from_slice(&authorized.body).expect("authorized");
    assert_eq!(body["state"], "authorized");
    assert_eq!(body["payment_ref"], "sandbox-auth-1");
    assert_eq!(seen.lock().expect("lock").as_slice(), ["/authorize"]);

    let (fail_origin, _) = start_processor(500).await;
    assert_eq!(
        oneshot(
            &store,
            "PUT",
            "/v1/payments/sandbox",
            Some(&cookie),
            Some(&json!({ "base_url": fail_origin }).to_string()),
        )
        .await
        .status,
        204
    );
    let second = pending_order(&store, &cookie).await;
    let failed = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{second}/authorize"),
        Some(&cookie),
        Some(&json!({ "payment_ref": "manual-ref", "idempotency_key": "auth-2" }).to_string()),
    )
    .await;
    assert_eq!(failed.status, 502);
    let still: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/orders/{second}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("order");
    assert_eq!(still["state"], "pending");
}

async fn order_json(store: &storage_postgres::PgStore, cookie: &str, order_id: Uuid) -> Value {
    serde_json::from_slice(
        &oneshot(
            store,
            "GET",
            &format!("/v1/orders/{order_id}"),
            Some(cookie),
            None,
        )
        .await
        .body,
    )
    .expect("order")
}

async fn configure_processor(store: &storage_postgres::PgStore, cookie: &str, origin: &str) {
    assert_eq!(
        oneshot(
            store,
            "PUT",
            "/v1/payments/sandbox",
            Some(cookie),
            Some(&json!({ "base_url": origin }).to_string()),
        )
        .await
        .status,
        204
    );
}

#[tokio::test]
async fn plugin_capture_and_recorded_refund_call_the_local_fake() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let wasm = payment_wasm();
    assert_eq!(
        install_payment(&store, &cookie, &wasm, &["http_outbound"]).await,
        201
    );
    let (origin, seen) = start_processor(200).await;
    configure_processor(&store, &cookie, &origin).await;

    let order_id = pending_order(&store, &cookie).await;
    let authorized = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/authorize"),
        Some(&cookie),
        Some(&json!({ "payment_ref": "manual-ref", "idempotency_key": "cap-auth" }).to_string()),
    )
    .await;
    assert_eq!(authorized.status, 200);

    let captured = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/capture"),
        Some(&cookie),
        Some(&json!({ "idempotency_key": "cap-1" }).to_string()),
    )
    .await;
    assert_eq!(captured.status, 200);
    let paid: Value = serde_json::from_slice(&captured.body).expect("captured");
    assert_eq!(paid["state"], "paid");
    assert_eq!(paid["payment_ref"], "sandbox-cap-1");

    let loaded = order_json(&store, &cookie, order_id).await;
    let line_id = loaded["lines"][0]["id"].as_str().expect("line");
    let returned = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/returns"),
        Some(&cookie),
        Some(
            &json!({
                "line_id": line_id,
                "idempotency_key": "ret-refund",
                "refund_minor": 100
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(returned.status, 200);
    let refunded: Value = serde_json::from_slice(&returned.body).expect("returned");
    assert_eq!(refunded["refunded_minor"], 100);

    let no_refund_order = pending_order(&store, &cookie).await;
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{no_refund_order}/authorize"),
            Some(&cookie),
            Some(&json!({ "payment_ref": "manual-ref", "idempotency_key": "nr-auth" }).to_string()),
        )
        .await
        .status,
        200
    );
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{no_refund_order}/capture"),
            Some(&cookie),
            Some(&json!({ "idempotency_key": "nr-cap" }).to_string()),
        )
        .await
        .status,
        200
    );
    let no_refund_loaded = order_json(&store, &cookie, no_refund_order).await;
    let no_refund_line = no_refund_loaded["lines"][0]["id"].as_str().expect("line");
    let before = seen.lock().expect("lock").len();
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{no_refund_order}/returns"),
            Some(&cookie),
            Some(
                &json!({
                    "line_id": no_refund_line,
                    "idempotency_key": "ret-none"
                })
                .to_string(),
            ),
        )
        .await
        .status,
        200
    );
    let paths = seen.lock().expect("lock").clone();
    assert!(paths.iter().any(|path| path == "/capture"));
    assert!(paths.iter().any(|path| path == "/refund"));
    assert_eq!(
        paths[before..]
            .iter()
            .filter(|path| path.as_str() == "/refund")
            .count(),
        0
    );
}

#[tokio::test]
async fn plugin_capture_or_refund_failure_leaves_the_order_unchanged() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let wasm = payment_wasm();
    assert_eq!(
        install_payment(&store, &cookie, &wasm, &["http_outbound"]).await,
        201
    );
    let (ok_origin, _) = start_processor(200).await;
    configure_processor(&store, &cookie, &ok_origin).await;
    let order_id = pending_order(&store, &cookie).await;
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{order_id}/authorize"),
            Some(&cookie),
            Some(
                &json!({ "payment_ref": "manual-ref", "idempotency_key": "fail-auth" }).to_string()
            ),
        )
        .await
        .status,
        200
    );

    let (fail_origin, _) = start_processor(500).await;
    configure_processor(&store, &cookie, &fail_origin).await;
    let failed_capture = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/capture"),
        Some(&cookie),
        Some(&json!({ "idempotency_key": "fail-cap" }).to_string()),
    )
    .await;
    assert_eq!(failed_capture.status, 502);
    assert_eq!(
        order_json(&store, &cookie, order_id).await["state"],
        "authorized"
    );

    configure_processor(&store, &cookie, &ok_origin).await;
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{order_id}/capture"),
            Some(&cookie),
            Some(&json!({ "idempotency_key": "ok-cap" }).to_string()),
        )
        .await
        .status,
        200
    );
    let loaded = order_json(&store, &cookie, order_id).await;
    let line_id = loaded["lines"][0]["id"].as_str().expect("line").to_owned();
    configure_processor(&store, &cookie, &fail_origin).await;
    let failed_refund = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/returns"),
        Some(&cookie),
        Some(
            &json!({
                "line_id": line_id,
                "idempotency_key": "fail-ret",
                "refund_minor": 100
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(failed_refund.status, 502);
    let still = order_json(&store, &cookie, order_id).await;
    assert_eq!(still["state"], "paid");
    assert_eq!(still["refunded_minor"], 0);
    assert_eq!(still["returns"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn plugin_pay_without_authorize_calls_capture() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let wasm = payment_wasm();
    assert_eq!(
        install_payment(&store, &cookie, &wasm, &["http_outbound"]).await,
        201
    );
    let (origin, seen) = start_processor(200).await;
    configure_processor(&store, &cookie, &origin).await;
    let order_id = pending_order(&store, &cookie).await;
    let paid = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/pay"),
        Some(&cookie),
        Some(&json!({ "payment_ref": "manual-ref", "idempotency_key": "pay-direct" }).to_string()),
    )
    .await;
    assert_eq!(paid.status, 200);
    let body: Value = serde_json::from_slice(&paid.body).expect("paid");
    assert_eq!(body["state"], "paid");
    assert_eq!(body["payment_ref"], "sandbox-cap-1");
    assert_eq!(seen.lock().expect("lock").as_slice(), ["/capture"]);
}

#[tokio::test]
async fn manual_pay_still_works_when_no_payment_plugin_is_installed() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let order_id = pending_order(&store, &cookie).await;
    let paid = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/pay"),
        Some(&cookie),
        Some(&json!({ "payment_ref": "manual-pay-1", "idempotency_key": "manual-1" }).to_string()),
    )
    .await;
    assert_eq!(paid.status, 200);
    let body: Value = serde_json::from_slice(&paid.body).expect("paid");
    assert_eq!(body["state"], "paid");
    assert_eq!(body["payment_ref"], "manual-pay-1");
}
