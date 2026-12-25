//! Real-Postgres tests for `PaymentPort` (provider order binding, inbound webhook
//! deduplication, and staged refund intents from migration `0020`).

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use storage_contract::{
    CatalogInventoryPort, IdentityPort, NewInboundWebhookEvent, NewPaymentRefundIntent,
    OrderLineRow, OrderOutboxPort, OrderRow, PaymentPort, PersistError, ProductRow, StoragePort,
    StorageTx, WarehouseRow,
};
use storage_postgres::PgStore;
use uuid::Uuid;

async fn migrated_store() -> (SchemaGuard, PgStore) {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let store = PgStore::connect_with_schema(&url, schema.name())
        .await
        .unwrap_or_else(|e| panic!("connect: {e}"));
    store
        .migrate()
        .await
        .unwrap_or_else(|e| panic!("migrate: {e}"));
    (schema, store)
}

async fn seed_order_with_line(store: &PgStore) -> (Uuid, Uuid) {
    let brand_id = Uuid::now_v7();
    let vendor_id = Uuid::now_v7();
    let warehouse_id = Uuid::now_v7();
    let product_id = Uuid::now_v7();
    let order_id = Uuid::now_v7();
    let line_id = Uuid::now_v7();

    let mut tx = store.begin().await.unwrap();
    tx.insert_brand(brand_id, "Razorpay Test Brand")
        .await
        .unwrap();
    tx.insert_vendor(vendor_id, brand_id, "Razorpay Test Vendor")
        .await
        .unwrap();
    tx.insert_warehouse(warehouse_id, vendor_id, "Mumbai WH")
        .await
        .unwrap();
    tx.create_warehouse(&WarehouseRow {
        id: warehouse_id,
        vendor_id,
        name: "Mumbai WH".to_owned(),
        code: format!("MUM-{}", fake_id()),
        state_code: Some("27".to_owned()),
    })
    .await
    .unwrap();
    tx.create_product(&ProductRow {
        id: product_id,
        vendor_id,
        sku: format!("SKU-{}", fake_id()),
        title: "Test Tee".to_owned(),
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
        tax_lines: serde_json::json!([]),
        total_minor: 50000,
        reservation_id: None,
        state: "pending".to_owned(),
        tax_bps: 0,
        place_idempotency_key: None,
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: format!("rzp-storage-{}", fake_id()),
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
        refunded_minor: 0,
        guest_email: Some("buyer@example.test".to_owned()),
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
    (order_id, line_id)
}

#[tokio::test]
async fn provider_order_binding_and_webhook_dedupe() {
    let (_schema, store) = migrated_store().await;
    let (order_id, _line_id) = seed_order_with_line(&store).await;

    let mut tx = store.begin().await.unwrap();
    assert!(
        tx.set_order_provider_order(order_id, "razorpay", "order_test_001")
            .await
            .unwrap()
    );
    // Second binding on the same order returns false without overwriting.
    assert!(
        !tx.set_order_provider_order(order_id, "razorpay", "order_test_002")
            .await
            .unwrap()
    );
    let found = tx
        .find_order_by_provider_order_id("razorpay", "order_test_001")
        .await
        .unwrap()
        .expect("order must be found by provider_order_id");
    assert_eq!(found.id, order_id);
    assert_eq!(found.payment_provider.as_deref(), Some("razorpay"));
    assert_eq!(found.provider_order_id.as_deref(), Some("order_test_001"));

    // Inbound webhook deduplication.
    let ev = NewInboundWebhookEvent {
        id: Uuid::now_v7(),
        provider: "razorpay",
        event_id: "evt_test_123",
        event_type: "payment.captured",
        payload_sha256: "deadbeef",
    };
    assert!(tx.record_inbound_webhook_event(&ev).await.unwrap());
    let dup = NewInboundWebhookEvent {
        id: Uuid::now_v7(),
        ..ev
    };
    assert!(!tx.record_inbound_webhook_event(&dup).await.unwrap());
    tx.update_inbound_webhook_status(
        "razorpay",
        "evt_test_123",
        "processed",
        Some(order_id),
        Some("pay_test_999"),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn refund_intents_enforce_one_active_per_line_and_sum_pending() {
    let (_schema, store) = migrated_store().await;
    let (order_id, line_id) = seed_order_with_line(&store).await;

    let mut tx = store.begin().await.unwrap();
    let intent_id = Uuid::now_v7();
    let first = tx
        .insert_refund_intent(&NewPaymentRefundIntent {
            id: intent_id,
            order_id,
            line_id,
            provider: "razorpay",
            idempotency_key: "ret-key-1",
            amount_minor: 50000,
        })
        .await
        .unwrap();
    assert_eq!(first.status, "pending");
    assert_eq!(
        tx.sum_pending_refund_intents(order_id).await.unwrap(),
        50000
    );
    tx.commit().await.unwrap();

    // A second active intent on the same line must fail with Conflict.
    let mut tx2 = store.begin().await.unwrap();
    let err = tx2
        .insert_refund_intent(&NewPaymentRefundIntent {
            id: Uuid::now_v7(),
            order_id,
            line_id,
            provider: "razorpay",
            idempotency_key: "ret-key-2",
            amount_minor: 50000,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, PersistError::Conflict { .. }));
    tx2.rollback().await.unwrap();

    // Marking the first intent failed releases the pending sum and allows a retry.
    let mut tx3 = store.begin().await.unwrap();
    tx3.complete_refund_intent(intent_id, "failed", None)
        .await
        .unwrap();
    assert_eq!(tx3.sum_pending_refund_intents(order_id).await.unwrap(), 0);
    let retry = tx3
        .insert_refund_intent(&NewPaymentRefundIntent {
            id: Uuid::now_v7(),
            order_id,
            line_id,
            provider: "razorpay",
            idempotency_key: "ret-key-3",
            amount_minor: 50000,
        })
        .await
        .unwrap();
    tx3.complete_refund_intent(retry.id, "succeeded", Some("rfnd_test_001"))
        .await
        .unwrap();
    assert_eq!(tx3.sum_pending_refund_intents(order_id).await.unwrap(), 0);
    tx3.commit().await.unwrap();
}
