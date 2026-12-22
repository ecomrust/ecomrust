//! Outbox dispatch, log notifications, and signed webhook delivery.

mod common;

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use hmac::{Hmac, KeyInit, Mac};
use kernel_api::dispatch_outbox;
use plugin_host::{ABI_VERSION, sha256_hex};
use serde_json::{Value, json};
use sha2::Sha256;
use storage_contract::{OrderOutboxPort, StoragePort, StorageTx};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug)]
struct Captured {
    timestamp: String,
    signature: String,
    body: String,
}

const PASSWORD: &str = "correct-horse-battery-staple";

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = format!("hq-note-{}@example.test", Uuid::now_v7().simple());
    let opened = oneshot_bootstrap(
        store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": permissions,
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

async fn stocked_cookie(store: &storage_postgres::PgStore) -> (String, Uuid, Uuid, Uuid) {
    let cookie = headquarters(
        store,
        &[
            "catalog.read",
            "catalog.write",
            "inventory.manage",
            "order.read",
            "order.write",
            "audit.read",
            "vendor.create",
            "vendor_employee.create",
            "plugin.read",
            "plugin.manage",
        ],
    )
    .await;
    let vendor_id = Uuid::now_v7();
    let product: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/products",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "sku": format!("SKU-NOTE-{}", Uuid::now_v7().simple()),
                    "title": "Notify Tee",
                    "currency": "USD",
                    "price_minor": 1000
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("product json");
    let product_id = Uuid::parse_str(product["id"].as_str().expect("product id")).expect("uuid");
    let warehouse: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/catalog/warehouses",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "code": format!("WH-{}", Uuid::now_v7().simple()),
                    "name": "Notify Warehouse"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("warehouse json");
    let warehouse_id =
        Uuid::parse_str(warehouse["id"].as_str().expect("warehouse id")).expect("uuid");
    let inventory = oneshot(
        store,
        "PUT",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(&cookie),
        Some(&json!({ "on_hand": 4 }).to_string()),
    )
    .await;
    assert_eq!(inventory.status, 200);
    (cookie, vendor_id, warehouse_id, product_id)
}

async fn create_order(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    warehouse_id: Uuid,
    product_id: Uuid,
) -> Uuid {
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
                "idempotency_key": format!("note-{}", Uuid::now_v7().simple())
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201);
    let order: Value = serde_json::from_slice(&created.body).expect("order json");
    Uuid::parse_str(order["id"].as_str().expect("order id")).expect("uuid")
}

async fn outbox_rows(store: &storage_postgres::PgStore) -> Vec<storage_contract::OutboxEventRow> {
    let mut tx = store.begin().await.expect("begin");
    let rows = tx.list_outbox_events().await.expect("outbox");
    tx.commit().await.expect("commit");
    rows
}

#[tokio::test]
async fn dispatch_publishes_created_order_and_records_the_log_notifier() {
    let (store, _schema) = migrated_store().await;
    let (cookie, vendor_id, warehouse_id, product_id) = stocked_cookie(&store).await;
    let order_id = create_order(&store, &cookie, vendor_id, warehouse_id, product_id).await;

    let before = outbox_rows(&store).await;
    let created = before
        .iter()
        .find(|row| row.topic == "order.created")
        .expect("order.created");
    assert!(!created.published);
    assert_eq!(created.payload["order_id"], order_id.to_string());

    let report = dispatch_outbox(&store).await.expect("dispatch");
    assert!(report.notified >= 1);
    assert_eq!(report.notifier, "log");

    let after = outbox_rows(&store).await;
    let published = after
        .iter()
        .find(|row| row.id == created.id)
        .expect("published row");
    assert!(published.published);

    let second = dispatch_outbox(&store).await.expect("second dispatch");
    assert_eq!(second.notified, 0);
}

async fn start_fake(status: u16) -> (String, Arc<Mutex<Vec<Captured>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake");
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
            let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
            let mut timestamp = String::new();
            let mut signature = String::new();
            for line in head.lines() {
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("x-ecom-timestamp:") {
                    timestamp = value.trim().to_owned();
                }
                if let Some(value) = lower.strip_prefix("x-ecom-signature:") {
                    signature = value.trim().to_owned();
                }
            }
            seen_task.lock().expect("lock").push(Captured {
                timestamp,
                signature,
                body: body.to_owned(),
            });
            let response =
                format!("HTTP/1.1 {status} OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{addr}/hook"), seen)
}

fn signature_matches(secret: &str, captured: &Captured) -> bool {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(captured.timestamp.as_bytes());
    mac.update(b".");
    mac.update(captured.body.as_bytes());
    let expected = format!("sha256={}", hex_lower(&mac.finalize().into_bytes()));
    captured.signature == expected
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[tokio::test]
async fn headquarters_webhook_receives_a_signed_lifecycle_event() {
    let (store, _schema) = migrated_store().await;
    let (cookie, vendor_id, warehouse_id, product_id) = stocked_cookie(&store).await;
    let (url, seen) = start_fake(200).await;

    let created = oneshot(
        &store,
        "POST",
        "/v1/webhooks",
        Some(&cookie),
        Some(&json!({ "url": url }).to_string()),
    )
    .await;
    assert_eq!(created.status, 201);
    let endpoint: Value = serde_json::from_slice(&created.body).expect("endpoint");
    let secret = endpoint["secret"].as_str().expect("secret once").to_owned();
    assert!(!secret.is_empty());

    let listed = oneshot(&store, "GET", "/v1/webhooks", Some(&cookie), None).await;
    assert_eq!(listed.status, 200);
    let list: Value = serde_json::from_slice(&listed.body).expect("list");
    let endpoints = list["endpoints"].as_array().expect("endpoints");
    assert_eq!(endpoints.len(), 1);
    assert!(endpoints[0].get("secret").is_none());

    let vendor = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&cookie),
        Some(&json!({ "name": "Webhook Vendor" }).to_string()),
    )
    .await;
    assert_eq!(vendor.status, 201);
    let vendor_body: Value = serde_json::from_slice(&vendor.body).expect("vendor");
    let other_vendor = vendor_body["id"].as_str().expect("vendor id");
    let staff_email = format!("vendor-note-{}@example.test", Uuid::now_v7().simple());
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/vendors/{other_vendor}/employees"),
            Some(&cookie),
            Some(
                &json!({
                    "email": staff_email,
                    "password": PASSWORD,
                    "scope": "vendor",
                    "permissions": ["order.read", "order.write"],
                })
                .to_string(),
            ),
        )
        .await
        .status,
        201
    );
    let login = oneshot(
        &store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": staff_email, "password": PASSWORD}).to_string()),
    )
    .await;
    let vendor_cookie = session_cookie(login.set_cookie.as_deref().expect("cookie"));
    let denied = oneshot(
        &store,
        "POST",
        "/v1/webhooks",
        Some(&vendor_cookie),
        Some(&json!({ "url": url }).to_string()),
    )
    .await;
    assert_eq!(denied.status, 403);

    let order_id = create_order(&store, &cookie, vendor_id, warehouse_id, product_id).await;
    dispatch_outbox(&store).await.expect("dispatch");

    let captured = seen.lock().expect("lock").clone();
    assert_eq!(captured.len(), 1);
    assert!(signature_matches(&secret, &captured[0]));
    let body: Value = serde_json::from_str(&captured[0].body).expect("body");
    assert_eq!(body["topic"], "order.created");
    assert_eq!(body["payload"]["order_id"], order_id.to_string());

    let mut tx = store.begin().await.expect("begin");
    let deliveries = tx.list_webhook_deliveries().await.expect("deliveries");
    tx.commit().await.expect("commit");
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].attempt, 1);
    assert_eq!(deliveries[0].status, "delivered");

    dispatch_outbox(&store).await.expect("second");
    assert_eq!(seen.lock().expect("lock").len(), 1);
}

async fn start_fake_status(status: Arc<Mutex<u16>>) -> (String, Arc<Mutex<Vec<Captured>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake");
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
            let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
            let mut timestamp = String::new();
            let mut signature = String::new();
            for line in head.lines() {
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("x-ecom-timestamp:") {
                    timestamp = value.trim().to_owned();
                }
                if let Some(value) = lower.strip_prefix("x-ecom-signature:") {
                    signature = value.trim().to_owned();
                }
            }
            seen_task.lock().expect("lock").push(Captured {
                timestamp,
                signature,
                body: body.to_owned(),
            });
            let code = *status.lock().expect("status");
            let response =
                format!("HTTP/1.1 {code} ERR\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{addr}/hook"), seen)
}

async fn deliveries(
    store: &storage_postgres::PgStore,
) -> Vec<storage_contract::WebhookDeliveryRow> {
    let mut tx = store.begin().await.expect("begin");
    let rows = tx.list_webhook_deliveries().await.expect("deliveries");
    tx.commit().await.expect("commit");
    rows
}

async fn make_due(store: &storage_postgres::PgStore, delivery_id: Uuid) {
    let mut tx = store.begin().await.expect("begin");
    tx.mark_webhook_delivery_due(delivery_id)
        .await
        .expect("due");
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn failed_webhook_retries_after_next_retry_and_leaves_the_order_created() {
    let (store, _schema) = migrated_store().await;
    let (cookie, vendor_id, warehouse_id, product_id) = stocked_cookie(&store).await;
    let status = Arc::new(Mutex::new(500));
    let (url, seen) = start_fake_status(Arc::clone(&status)).await;
    let created = oneshot(
        &store,
        "POST",
        "/v1/webhooks",
        Some(&cookie),
        Some(&json!({ "url": url }).to_string()),
    )
    .await;
    assert_eq!(created.status, 201);

    let order_id = create_order(&store, &cookie, vendor_id, warehouse_id, product_id).await;
    let order = oneshot(
        &store,
        "GET",
        &format!("/v1/orders/{order_id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(order.status, 200);

    dispatch_outbox(&store).await.expect("dispatch");
    let first = deliveries(&store).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].attempt, 1);
    assert_eq!(first[0].status, "pending");
    assert_eq!(first[0].last_http_status, Some(500));
    assert!(first[0].next_retry_at.is_some());
    assert_eq!(seen.lock().expect("lock").len(), 1);

    let later = create_order(&store, &cookie, vendor_id, warehouse_id, product_id).await;
    dispatch_outbox(&store).await.expect("later event");
    let rows = outbox_rows(&store).await;
    let later_event = rows
        .iter()
        .find(|row| row.topic == "order.created" && row.payload["order_id"] == later.to_string())
        .expect("later created");
    assert!(later_event.published);

    *status.lock().expect("status") = 200;
    make_due(&store, first[0].id).await;
    dispatch_outbox(&store).await.expect("retry");
    let second = deliveries(&store).await;
    assert_eq!(second[0].attempt, 2);
    assert_eq!(second[0].status, "delivered");
    assert!(seen.lock().expect("lock").len() >= 2);
}

#[tokio::test]
async fn sixth_failed_webhook_attempt_stops_retrying() {
    let (store, _schema) = migrated_store().await;
    let (cookie, vendor_id, warehouse_id, product_id) = stocked_cookie(&store).await;
    let status = Arc::new(Mutex::new(500));
    let (url, seen) = start_fake_status(Arc::clone(&status)).await;
    assert_eq!(
        oneshot(
            &store,
            "POST",
            "/v1/webhooks",
            Some(&cookie),
            Some(&json!({ "url": url }).to_string()),
        )
        .await
        .status,
        201
    );
    create_order(&store, &cookie, vendor_id, warehouse_id, product_id).await;
    dispatch_outbox(&store).await.expect("first");
    for _ in 0..5 {
        let row = deliveries(&store).await.remove(0);
        make_due(&store, row.id).await;
        dispatch_outbox(&store).await.expect("retry");
    }
    let failed = deliveries(&store).await;
    assert_eq!(failed[0].attempt, 6);
    assert_eq!(failed[0].status, "failed");
    let posts = seen.lock().expect("lock").len();
    make_due(&store, failed[0].id).await;
    dispatch_outbox(&store).await.expect("after terminal");
    assert_eq!(seen.lock().expect("lock").len(), posts);
    assert_eq!(deliveries(&store).await[0].status, "failed");
}

#[tokio::test]
async fn installed_notification_plugin_runs_and_ambient_network_stays_denied() {
    let (store, _schema) = migrated_store().await;
    let (cookie, vendor_id, warehouse_id, product_id) = stocked_cookie(&store).await;
    let wasm = wat::parse_str(
        r#"(module
            (func (export "notify") (result i32)
                i32.const 1)
        )"#,
    )
    .expect("wat");
    let manifest = json!({
        "id": "ecomrust.notification.logfake",
        "name": "Fake Notifier",
        "version": "0.1.0",
        "kind": "notification",
        "abi_version": ABI_VERSION,
        "checksum_sha256": sha256_hex(&wasm),
        "requested_capabilities": [],
        "entrypoint": "notify"
    });
    let installed = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(
            &json!({
                "manifest": manifest,
                "artifact_base64": BASE64_STANDARD.encode(&wasm),
                "consent_granted": []
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(installed.status, 201);

    let ambient = wat::parse_str(
        r#"(module
            (import "ecomrust" "ambient_network" (func $net (result i32)))
            (func (export "notify") (result i32)
                call $net)
        )"#,
    )
    .expect("ambient wat");
    let denied = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(
            &json!({
                "manifest": {
                    "id": "ecomrust.notification.ambient",
                    "name": "Ambient Notifier",
                    "version": "0.1.0",
                    "kind": "notification",
                    "abi_version": ABI_VERSION,
                    "checksum_sha256": sha256_hex(&ambient),
                    "requested_capabilities": ["ambient_network"],
                    "entrypoint": "notify"
                },
                "artifact_base64": BASE64_STANDARD.encode(&ambient),
                "consent_granted": []
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(denied.status, 403);

    create_order(&store, &cookie, vendor_id, warehouse_id, product_id).await;
    let report = dispatch_outbox(&store).await.expect("dispatch");
    assert_eq!(report.notifier, "plugin");
}
