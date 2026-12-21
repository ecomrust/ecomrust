//! A user, a session, and an audit row share one transaction.
//!
//! Dropping that transaction without commit leaves no session and no new audit row.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use storage_postgres::PgStore;

#[tokio::test]
async fn rolled_back_identity_write_leaves_no_session_and_no_new_audit() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let store = PgStore::connect_with_schema(&url, schema.name())
        .await
        .unwrap_or_else(|e| panic!("connect: {e}"));
    store
        .migrate()
        .await
        .unwrap_or_else(|e| panic!("migrate: {e}"));

    let audits_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
        .fetch_one(store.pool())
        .await
        .unwrap_or_else(|e| panic!("audit count before write: {e}"));

    let mut tx = store
        .pool()
        .begin()
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    let user_id = uuid::Uuid::now_v7();
    let session_id = uuid::Uuid::now_v7();
    let audit_id = uuid::Uuid::now_v7();
    let email = format!("{}@example.test", fake_id());
    let expires_at = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
    let token_hash = [0u8; 32];

    let write = async {
        sqlx::query(
            "INSERT INTO users (id, email, password_phc, status) VALUES ($1, $2, $3, 'active')",
        )
        .bind(user_id)
        .bind(&email)
        .bind("phc-placeholder")
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO sessions (id, token_hash, user_id, expires_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(session_id)
        .bind(token_hash.as_slice())
        .bind(user_id)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_events (id, actor, action, subject, payload) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(audit_id)
        .bind(&email)
        .bind("identity.session_open")
        .bind(user_id.to_string())
        .bind(token_hash.as_slice())
        .execute(&mut *tx)
        .await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;

    assert!(
        write.is_ok(),
        "user, session, and audit insert in one transaction: {write:?}"
    );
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
