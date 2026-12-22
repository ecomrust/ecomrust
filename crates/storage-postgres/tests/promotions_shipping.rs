//! Promotion rows and additive order money defaults against real Postgres.
//!
//! Every row uses obviously fake identifiers.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use storage_contract::{
    OrderOutboxPort, OrderRow, PromotionRow, PromotionShippingPort, StoragePort, StorageTx,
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

fn draft_order(vendor_id: Uuid) -> OrderRow {
    OrderRow {
        id: Uuid::now_v7(),
        vendor_id,
        warehouse_id: None,
        product_id: None,
        quantity: None,
        currency: "USD".to_owned(),
        subtotal_minor: 0,
        tax_minor: 0,
        tax_lines: serde_json::json!([]),
        total_minor: 0,
        reservation_id: None,
        state: "draft".to_owned(),
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: format!("draft-{}", fake_id()),
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        tax_bps: 1000,
        place_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
    }
}

#[tokio::test]
async fn promotion_round_trips_and_new_order_stores_money_defaults() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let promotion = PromotionRow {
        id: Uuid::now_v7(),
        vendor_id,
        code: "SAVE500".to_owned(),
        kind: "fixed".to_owned(),
        value: 500,
        active: true,
    };

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    PromotionShippingPort::create_promotion(&mut tx, &promotion)
        .await
        .unwrap_or_else(|e| panic!("create promotion: {e}"));
    let found = PromotionShippingPort::find_promotion_by_vendor_code(&mut tx, vendor_id, "SAVE500")
        .await
        .unwrap_or_else(|e| panic!("find promotion: {e}"))
        .unwrap_or_else(|| panic!("promotion must be readable"));
    assert_eq!(found.kind, "fixed");
    assert_eq!(found.value, 500);
    assert!(found.active);

    let order = draft_order(vendor_id);
    let created = OrderOutboxPort::create_order(&mut tx, &order)
        .await
        .unwrap_or_else(|e| panic!("create draft: {e}"));
    assert_eq!(created.discount_minor, 0);
    assert_eq!(created.shipping_minor, 0);
    assert_eq!(created.promotion_id, None);
    assert_eq!(created.shipping_quote_id, None);
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin read: {e}"));
    let loaded = OrderOutboxPort::get_order(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("get draft: {e}"))
        .unwrap_or_else(|| panic!("draft order must be readable"));
    assert_eq!(loaded.discount_minor, 0);
    assert_eq!(loaded.shipping_minor, 0);
    assert_eq!(loaded.promotion_id, None);
    StorageTx::rollback(tx)
        .await
        .unwrap_or_else(|e| panic!("rollback read: {e}"));
}
