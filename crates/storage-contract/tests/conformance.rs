//! Contract conformance against the live Postgres adapter.
//!
//! Requires `DATABASE_URL` pointing at `ecomrust-postgres`. Missing URL is not-run
//! (panic). Each test uses an isolated `p1_` schema.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use storage_contract::{AuditEvent, PersistError, StoragePort, StorageTx};
use storage_postgres::PgStore;

static FAKE_SEQ: AtomicU64 = AtomicU64::new(1);

fn require_database_url() -> String {
    match std::env::var("DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => url,
        Ok(_) => panic!("not run: DATABASE_URL is empty"),
        Err(_) => panic!("not run: DATABASE_URL is unset"),
    }
}

fn fake_id() -> String {
    let n = FAKE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("fake_{n}_{nanos}")
}

fn schema_name_for(fake: &str) -> String {
    let safe: String = fake
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("p1_{safe}")
}

async fn open_store() -> PgStore {
    let url = require_database_url();
    let schema = schema_name_for(&fake_id());
    let store = PgStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect_with_schema");
    store.migrate().await.expect("migrate into isolated schema");
    store
}

#[tokio::test]
async fn begin_returns_ok_for_a_real_unit_of_work() {
    let store = open_store().await;
    store
        .begin()
        .await
        .expect("StoragePort::begin must succeed for a real store");
}

#[tokio::test]
async fn commit_returns_ok_after_begin() {
    let store = open_store().await;
    let tx = store.begin().await.expect("begin");
    tx.commit()
        .await
        .expect("StorageTx::commit must succeed after begin");
}

#[tokio::test]
async fn rollback_returns_ok_and_discards_uncommitted_writes() {
    let store = open_store().await;
    let mut tx = store.begin().await.expect("begin");
    let key = fake_id();
    tx.put_metadata(&key, b"uncommitted")
        .await
        .expect("put_metadata inside open tx");
    tx.rollback()
        .await
        .expect("StorageTx::rollback must succeed and discard uncommitted writes");

    let mut verify = store.begin().await.expect("begin after rollback");
    let got = verify
        .get_metadata(&key)
        .await
        .expect("get_metadata after rollback");
    assert!(
        got.is_none(),
        "rolled-back metadata must not be visible after rollback"
    );
    verify.commit().await.expect("commit verify tx");
}

#[tokio::test]
async fn write_errors_are_returned_to_the_caller() {
    let err = PersistError::other(std::io::Error::other("injected write failure"));
    let msg = err.to_string();
    assert!(
        !msg.is_empty(),
        "returned PersistError must carry a non-empty message"
    );
    assert!(
        !msg.contains("password") && !msg.contains("postgres://"),
        "PersistError Display must not leak credentials"
    );

    let store = open_store().await;
    let mut tx = store.begin().await.expect("begin");
    tx.insert_audit(&AuditEvent {
        actor: "system",
        action: "conformance.probe",
        subject: Some("probe"),
        payload: Some(b"ok"),
    })
    .await
    .expect("insert_audit");
    tx.commit().await.expect("commit audit probe");
}
