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
            seen_task.lock().expect("lock").push(path);
            let body = if status == 200 {
                r#"{"payment_ref":"sandbox-auth-1"}"#
            } else {
                r#"{"error":"declined"}"#
            };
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
