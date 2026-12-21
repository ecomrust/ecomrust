//! Wave 0 RED — API-02 / D-05 / D-06 fail-closed persist.
//!
//! Injects a real Postgres write failure (CHECK reject). No storage-port fake.
//! `ecomrust-postgres` stays running. Stays red until the adapter maps failures.

mod common;

use common::{fake_id, require_database_url, SchemaGuard};
use sqlx::postgres::PgConnection;
use sqlx::Connection;

/// Production adapter entry point (unimplemented in Wave 0).
///
/// Returns `Ok(())` only when a kernel write was durably committed.
async fn adapter_persist_write(
    _url: &str,
    _schema: &str,
    _payload: &str,
) -> Result<(), String> {
    Err("Wave 0: storage-postgres persist adapter is not implemented".into())
}

/// Full fail-closed contract: Postgres reject must surface as a failed request
/// with RAM matching disk. Wave 0 cannot satisfy this until the adapter exists.
async fn fail_closed_after_postgres_reject(
    url: &str,
    schema: &str,
    id: &str,
) -> Result<(), String> {
    inject_check_reject(url, schema, id).await?;
    match adapter_persist_write(url, schema, id).await {
        Ok(()) => Err(
            "API-02 violation: adapter reported success after Postgres CHECK reject".into(),
        ),
        Err(e) if e.contains("not implemented") => {
            Err(format!("Wave 0 RED: fail-closed adapter missing: {e}"))
        }
        Err(_mapped) => {
            // Later plans: also assert RAM matches disk after the mapped failure.
            Err("Wave 0 RED: RAM-vs-disk verification not wired yet".into())
        }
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
    let sql = format!(
        "INSERT INTO \"{schema}\".wave0_persist (id, amount) VALUES ('{id}', 0)"
    );
    match sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&mut conn).await {
        Ok(_) => Err("CHECK reject was expected but INSERT succeeded".into()),
        Err(_) => Ok(()),
    }
}

#[tokio::test]
async fn injected_postgres_check_reject_fails_the_kernel_write() {
    let _url = require_database_url();
    let schema = SchemaGuard::create().await;
    setup_check_constrained_table(schema.url(), schema.name())
        .await
        .expect("setup CHECK table");

    let id = fake_id();
    fail_closed_after_postgres_reject(schema.url(), schema.name(), &id)
        .await
        .expect(
            "failed persist must fail the request (API-02); must not report success from RAM",
        );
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
    let _url = require_database_url();
    let schema = SchemaGuard::create().await;

    // Without a completed Postgres commit, success is forbidden.
    adapter_persist_write(schema.url(), schema.name(), &fake_id())
        .await
        .expect(
            "interrupted or incomplete persist must not return success unless Postgres commit completed",
        );
}
