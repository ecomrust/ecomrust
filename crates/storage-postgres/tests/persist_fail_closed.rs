//! API-02 / D-05 / D-06 fail-closed persist against live `ecomrust-postgres`.
//!
//! Injects a real Postgres CHECK reject. No storage-port fake. Missing
//! `DATABASE_URL` is not-run (panic). Retry of the same failed persist still
//! fails. Drop without commit is never treated as success.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use sqlx::Connection;
use sqlx::postgres::PgConnection;
use storage_contract::{PersistError, StoragePort, StorageTx};
use storage_postgres::{map_sqlx, PgStore};

/// Adapter entry: attempt a CHECK-violating insert through the PgStore pool.
///
/// Returns `Ok(())` only when Postgres accepted the write. CHECK reject maps to
/// [`PersistError::Conflict`] via the same `map_sqlx` path production uses.
async fn adapter_persist_write(
    url: &str,
    schema: &str,
    id: &str,
    amount: i32,
) -> Result<(), PersistError> {
    let store = PgStore::connect_with_schema(url, schema).await?;
    store.migrate().await?;
    // search_path is set to `schema`; wave0_persist was created there by setup.
    sqlx::query("INSERT INTO wave0_persist (id, amount) VALUES ($1, $2)")
        .bind(id)
        .bind(amount)
        .execute(store.pool())
        .await
        .map_err(map_sqlx)?;
    Ok(())
}

async fn row_exists(url: &str, schema: &str, id: &str) -> Result<bool, String> {
    let mut conn = PgConnection::connect(url)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    // SAFETY: schema from SchemaGuard; id is fake_* alphanumeric/underscore.
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM \"{schema}\".wave0_persist WHERE id = '{id}')"
    );
    let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(&mut conn)
        .await
        .map_err(|e| format!("probe: {e}"))?;
    Ok(exists)
}

/// Full fail-closed contract: Postgres reject surfaces as PersistError and disk
/// has no row for the rejected id (RAM matches disk).
async fn fail_closed_after_postgres_reject(
    url: &str,
    schema: &str,
    id: &str,
) -> Result<(), String> {
    inject_check_reject(url, schema, id).await?;
    match adapter_persist_write(url, schema, id, 0).await {
        Ok(()) => {
            Err("API-02 violation: adapter reported success after Postgres CHECK reject".into())
        }
        Err(PersistError::Conflict { .. }) => {
            if row_exists(url, schema, id).await? {
                return Err(
                    "API-02 violation: rejected id is visible on disk after fail-closed persist"
                        .into(),
                );
            }
            Ok(())
        }
        Err(e) => Err(format!(
            "expected PersistError::Conflict for CHECK reject, got: {e}"
        )),
    }
}

async fn setup_check_constrained_table(url: &str, schema: &str) -> Result<(), String> {
    let mut conn = PgConnection::connect(url)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let ddl = format!(
        "CREATE TABLE \"{schema}\".wave0_persist (
            id text PRIMARY KEY,
            amount int NOT NULL CHECK (amount > 0)
        )"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
        .execute(&mut conn)
        .await
        .map_err(|e| format!("create table: {e}"))?;
    Ok(())
}

async fn inject_check_reject(url: &str, schema: &str, id: &str) -> Result<(), String> {
    let mut conn = PgConnection::connect(url)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let sql = format!("INSERT INTO \"{schema}\".wave0_persist (id, amount) VALUES ('{id}', 0)");
    match sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
    {
        Ok(_) => Err("CHECK reject was expected but INSERT succeeded".into()),
        Err(_) => Ok(()),
    }
}

#[tokio::test]
async fn injected_postgres_check_reject_fails_the_kernel_write() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    setup_check_constrained_table(schema.url(), schema.name())
        .await
        .expect("setup CHECK table");

    let id = fake_id();
    fail_closed_after_postgres_reject(&url, schema.name(), &id)
        .await
        .expect("failed persist must fail the request (API-02); must not report success from RAM");
}

#[tokio::test]
async fn retrying_the_same_failed_persist_still_fails() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    setup_check_constrained_table(schema.url(), schema.name())
        .await
        .expect("setup CHECK table");

    let id = fake_id();
    fail_closed_after_postgres_reject(&url, schema.name(), &id)
        .await
        .expect("first failed persist must stay fail-closed");
    fail_closed_after_postgres_reject(&url, schema.name(), &id)
        .await
        .expect("retrying the same failed persist must still fail (D-06)");
}

#[tokio::test]
async fn interrupted_persist_does_not_succeed_unless_commit_completed() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let store = PgStore::connect_with_schema(&url, schema.name())
        .await
        .expect("connect_with_schema");
    store.migrate().await.expect("migrate");

    let key = fake_id();
    {
        let mut tx = store.begin().await.expect("begin");
        tx.put_metadata(&key, b"uncommitted")
            .await
            .expect("put_metadata inside open tx");
        // Drop without commit — SQLx rolls back; must not be treated as success.
        drop(tx);
    }

    let mut verify = store.begin().await.expect("begin after drop");
    let got = verify
        .get_metadata(&key)
        .await
        .expect("get_metadata after interrupted persist");
    assert!(
        got.is_none(),
        "interrupted persist must leave no durable row (D-06)"
    );
    verify.rollback().await.expect("rollback verify");

    // Completed commit is the only success path.
    let mut tx = store.begin().await.expect("begin for completed commit");
    tx.put_metadata(&key, b"committed")
        .await
        .expect("put_metadata");
    tx.commit()
        .await
        .expect("completed Postgres commit must succeed");

    let mut after = store.begin().await.expect("begin after commit");
    let durable = after
        .get_metadata(&key)
        .await
        .expect("get after commit")
        .expect("committed metadata must be durable");
    assert_eq!(durable, b"committed");
    after.commit().await.expect("commit verify");
}
