//! Outbox dispatch, log notifications, and signed webhook delivery.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use kernel_api::dispatch_outbox;
use serde_json::{Value, json};
use storage_contract::{OrderOutboxPort, StoragePort, StorageTx};
use uuid::Uuid;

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
