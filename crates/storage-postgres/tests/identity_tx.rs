//! A user, a session, and an audit row share one transaction.
//!
//! Dropping that transaction without commit leaves no session and no new audit row.
//! A committed session stores a 32-byte digest, not the raw token.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use sha2::{Digest, Sha256};
use storage_contract::{AuditEvent, IdentityPort, StoragePort, StorageTx, UserStatus};
use storage_postgres::PgStore;
use time::OffsetDateTime;
use uuid::Uuid;

fn staff_email() -> String {
    format!("{}@example.test", fake_id())
}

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

async fn open_session(
    tx: &mut <PgStore as StoragePort>::Tx,
    email: &str,
    raw_token: &[u8],
) -> Uuid {
    let user_id = Uuid::now_v7();
    IdentityPort::insert_user(tx, user_id, email, "phc-placeholder", UserStatus::Active)
        .await
        .unwrap_or_else(|e| panic!("insert user: {e}"));
    IdentityPort::insert_session(
        tx,
        Uuid::now_v7(),
        raw_token,
        user_id,
        OffsetDateTime::now_utc() + time::Duration::hours(1),
    )
    .await
    .unwrap_or_else(|e| panic!("insert session: {e}"));
    let subject = user_id.to_string();
    StorageTx::insert_audit(
        tx,
        &AuditEvent {
            actor: "staff",
            action: "identity.session_open",
            subject: Some(&subject),
            payload: None,
        },
    )
    .await
    .unwrap_or_else(|e| panic!("insert audit: {e}"));
    user_id
}

#[tokio::test]
async fn rolled_back_identity_write_leaves_no_session_and_no_new_audit() {
    let (_schema, store) = migrated_store().await;
    let audits_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
        .fetch_one(store.pool())
        .await
        .unwrap_or_else(|e| panic!("audit count before write: {e}"));

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    let email = staff_email();
    let raw_token = b"opaque-session-token";
    let _user_id = open_session(&mut tx, &email, raw_token).await;
    drop(tx);

    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(store.pool())
        .await
        .unwrap_or_else(|e| panic!("session count: {e}"));
    assert_eq!(sessions, 0, "rollback must leave no session row");
    let audits_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
        .fetch_one(store.pool())
        .await
        .unwrap_or_else(|e| panic!("audit count after rollback: {e}"));
    assert_eq!(
        audits_after, audits_before,
        "rollback must leave no new audit row"
    );
}

#[tokio::test]
async fn committed_session_stores_digest_not_raw_token() {
    let (_schema, store) = migrated_store().await;
    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    let email = staff_email();
    let raw_token = b"opaque-session-token";
    let _user_id = open_session(&mut tx, &email, raw_token).await;
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));

    let stored: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM sessions")
        .fetch_one(store.pool())
        .await
        .unwrap_or_else(|e| panic!("load session digest: {e}"));
    assert_eq!(stored.len(), 32, "session row must store a 32-byte digest");
    assert!(
        stored.as_slice() != raw_token.as_slice(),
        "session row must not store the raw token"
    );
    let expected = Sha256::digest(raw_token);
    assert!(
        stored.as_slice() == expected.as_slice(),
        "session row must store the sha-256 digest"
    );
}
