//! Migration and round-trip proof for the additive `orders.guest_email` column.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use storage_contract::{OrderOutboxPort, OrderRow, StoragePort, StorageTx};
use storage_postgres::PgStore;
use storage_postgres::sqlx::{self, Connection, Row, postgres::PgConnection};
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

fn sample_order(vendor_id: Uuid, guest_email: Option<String>) -> OrderRow {
    OrderRow {
        id: Uuid::now_v7(),
        vendor_id,
        warehouse_id: None,
        product_id: None,
        quantity: None,
        currency: "USD".to_owned(),
        subtotal_minor: 2000,
        tax_minor: 200,
        tax_lines: serde_json::json!([]),
        total_minor: 2200,
        reservation_id: None,
        state: "pending".to_owned(),
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: format!("guest-email-test-{}", fake_id()),
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        tax_bps: 1000,
        place_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
        refunded_minor: 0,
        guest_email,
        ship_to_state_code: None,
        tax_provider: None,
        payment_provider: None,
        provider_order_id: None,
    }
}

#[tokio::test]
async fn guest_email_migration_keeps_existing_orders() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let mut conn = PgConnection::connect(&url)
        .await
        .unwrap_or_else(|e| panic!("connect: {e}"));
    let search_path = format!("SET search_path TO \"{}\"", schema.name());
    // SAFETY: SchemaGuard names are ascii alphanumeric plus underscore.
    sqlx::raw_sql(sqlx::AssertSqlSafe(search_path))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("search_path: {e}"));

    let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&migrations)
        .unwrap_or_else(|e| panic!("read migrations: {e}"))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("migration entry: {e}"))
                .path()
        })
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("sql"))
        .collect();
    files.sort();
    let target = files
        .iter()
        .find(|path| {
            path.file_name().and_then(|name| name.to_str()) == Some("0017_guest_checkout.sql")
        })
        .cloned()
        .unwrap_or_else(|| panic!("0017 migration must exist"));

    for path in files.iter().filter(|path| *path < &target) {
        let sql = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("apply {}: {e}", path.display()));
    }

    // Insert an existing order before 0017 exists.
    let existing_id = Uuid::now_v7();
    let legacy_insert = "INSERT INTO orders (id, vendor_id, currency, subtotal_minor, tax_minor, total_minor, state, idempotency_key) \
         VALUES ($1, $2, 'USD', 2000, 200, 2200, 'pending', $3)";
    sqlx::query(legacy_insert)
        .bind(existing_id)
        .bind(Uuid::now_v7())
        .bind(format!("legacy-before-{}", fake_id()))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("insert existing order: {e}"));

    let migration_sql =
        std::fs::read_to_string(&target).unwrap_or_else(|e| panic!("read 0017: {e}"));
    sqlx::raw_sql(sqlx::AssertSqlSafe(migration_sql.clone()))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("apply 0017: {e}"));

    // Existing row reads null guest_email with unchanged totals.
    let old_row = sqlx::query(
        "SELECT subtotal_minor, tax_minor, total_minor, guest_email FROM orders WHERE id = $1",
    )
    .bind(existing_id)
    .fetch_one(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("read existing order: {e}"));
    assert_eq!(old_row.get::<i64, _>("subtotal_minor"), 2000);
    assert_eq!(old_row.get::<i64, _>("tax_minor"), 200);
    assert_eq!(old_row.get::<i64, _>("total_minor"), 2200);
    assert_eq!(old_row.get::<Option<String>, _>("guest_email"), None);

    // Previous-release insert without guest_email still succeeds after 0017.
    let second_id = Uuid::now_v7();
    sqlx::query(legacy_insert)
        .bind(second_id)
        .bind(Uuid::now_v7())
        .bind(format!("legacy-after-{}", fake_id()))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("insert legacy order after 0017: {e}"));
    let second_row = sqlx::query("SELECT guest_email FROM orders WHERE id = $1")
        .bind(second_id)
        .fetch_one(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("read legacy order after 0017: {e}"));
    assert_eq!(second_row.get::<Option<String>, _>("guest_email"), None);

    // Schema metadata confirms nullable with no default.
    let meta = sqlx::query(
        "SELECT is_nullable, column_default FROM information_schema.columns \
         WHERE table_schema = $1 AND table_name = 'orders' AND column_name = 'guest_email'",
    )
    .bind(schema.name())
    .fetch_one(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("read information_schema: {e}"));
    assert_eq!(meta.get::<String, _>("is_nullable"), "YES");
    assert_eq!(meta.get::<Option<String>, _>("column_default"), None);

    // Re-applying 0017 is idempotent.
    sqlx::raw_sql(sqlx::AssertSqlSafe(migration_sql))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("re-apply 0017: {e}"));
}

#[tokio::test]
async fn guest_email_round_trips() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let guest_order = sample_order(vendor_id, Some("shopper@example.test".to_owned()));
    let staff_order = sample_order(vendor_id, None);

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    let created_guest = OrderOutboxPort::create_order(&mut tx, &guest_order)
        .await
        .unwrap_or_else(|e| panic!("create guest order: {e}"));
    let created_staff = OrderOutboxPort::create_order(&mut tx, &staff_order)
        .await
        .unwrap_or_else(|e| panic!("create staff order: {e}"));
    assert_eq!(
        created_guest.guest_email.as_deref(),
        Some("shopper@example.test")
    );
    assert_eq!(created_staff.guest_email, None);
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin read: {e}"));
    let by_id_guest = OrderOutboxPort::get_order(&mut tx, guest_order.id)
        .await
        .unwrap_or_else(|e| panic!("get guest: {e}"))
        .expect("guest order exists");
    let by_key_guest =
        OrderOutboxPort::find_order_by_idempotency_key(&mut tx, &guest_order.idempotency_key)
            .await
            .unwrap_or_else(|e| panic!("find guest by key: {e}"))
            .expect("guest order by key exists");
    let by_id_staff = OrderOutboxPort::get_order(&mut tx, staff_order.id)
        .await
        .unwrap_or_else(|e| panic!("get staff: {e}"))
        .expect("staff order exists");
    let by_key_staff =
        OrderOutboxPort::find_order_by_idempotency_key(&mut tx, &staff_order.idempotency_key)
            .await
            .unwrap_or_else(|e| panic!("find staff by key: {e}"))
            .expect("staff order by key exists");
    StorageTx::rollback(tx)
        .await
        .unwrap_or_else(|e| panic!("rollback: {e}"));

    assert_eq!(
        by_id_guest.guest_email.as_deref(),
        Some("shopper@example.test")
    );
    assert_eq!(
        by_key_guest.guest_email.as_deref(),
        Some("shopper@example.test")
    );
    assert_eq!(by_id_staff.guest_email, None);
    assert_eq!(by_key_staff.guest_email, None);
}
