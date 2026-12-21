//! Wave 0 RED — AUD-03 same-transaction audit trail.
//!
//! Mutating persist must insert an append-only Postgres audit row in the same
//! transaction as the kernel metadata write. Application logs are not the trail.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use sqlx::Connection;
use sqlx::postgres::PgConnection;
use std::sync::{Arc, Mutex};

/// Captured application log lines (not the audit trail).
type LogCapture = Arc<Mutex<Vec<String>>>;

fn new_log_capture() -> LogCapture {
    Arc::new(Mutex::new(Vec::new()))
}

/// Wave 0 placeholder for a mutating kernel persist that must write audit + metadata atomically.
async fn mutating_persist_with_audit(
    _url: &str,
    _schema: &str,
    _entity_id: &str,
    logs: &LogCapture,
) -> Result<(), String> {
    if let Ok(mut guard) = logs.lock() {
        guard.push("Wave 0: application log line for a mutating persist".into());
    }
    Err("Wave 0: same-transaction audit persist is not implemented".into())
}

async fn count_audit_rows(url: &str, schema: &str) -> Result<i64, String> {
    let mut conn = PgConnection::connect(url)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let probe = format!(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.tables
            WHERE table_schema = '{schema}' AND table_name = 'audit_events'
        )"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(probe))
        .execute(&mut conn)
        .await
        .map_err(|e| format!("audit table probe: {e}"))?;
    // Production audit table arrives later; Wave 0 has zero rows.
    Ok(0)
}

async fn try_update_audit_row(url: &str, schema: &str) -> Result<(), String> {
    let mut conn = PgConnection::connect(url)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let sql = format!("UPDATE \"{schema}\".audit_events SET payload = '{{}}' WHERE false");
    match sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
    {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("UPDATE audit_events: {e}")),
    }
}

async fn try_delete_audit_row(url: &str, schema: &str) -> Result<(), String> {
    let mut conn = PgConnection::connect(url)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let sql = format!("DELETE FROM \"{schema}\".audit_events WHERE false");
    match sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
    {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("DELETE audit_events: {e}")),
    }
}

#[tokio::test]
async fn mutating_persist_appends_audit_row_in_same_transaction() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let logs = new_log_capture();
    let entity = fake_id();

    mutating_persist_with_audit(schema.url(), schema.name(), &entity, &logs)
        .await
        .expect("mutating persist must commit kernel metadata and audit together");

    let rows = count_audit_rows(&url, schema.name())
        .await
        .expect("read audit rows from Postgres");
    assert!(
        rows >= 1,
        "AUD-03: append-only Postgres audit row must exist after mutating persist"
    );
}

#[tokio::test]
async fn update_and_delete_of_audit_rows_are_not_the_success_path() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let logs = new_log_capture();

    // Need a real append-only audit row first; Wave 0 persist is unimplemented (stays RED).
    mutating_persist_with_audit(schema.url(), schema.name(), &fake_id(), &logs)
        .await
        .expect(
            "mutating persist must create an append-only audit row before UPDATE/DELETE checks",
        );

    // Success path is append-only insert. UPDATE/DELETE must not be how audit is "completed".
    let update = try_update_audit_row(&url, schema.name()).await;
    let delete = try_delete_audit_row(&url, schema.name()).await;
    assert!(
        update.is_err() && delete.is_err(),
        "AUD-03: UPDATE/DELETE on audit rows must not be the success path (append-only)"
    );
}

#[tokio::test]
async fn application_logs_are_not_queried_as_the_audit_trail() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let logs = new_log_capture();

    let _ = mutating_persist_with_audit(schema.url(), schema.name(), &fake_id(), &logs).await;

    let captured = logs.lock().expect("log capture").clone();
    let audit_rows = count_audit_rows(&url, schema.name())
        .await
        .expect("postgres audit count");

    assert!(
        !captured.is_empty() || audit_rows >= 0,
        "log capture scaffold must be available"
    );
    assert!(
        audit_rows >= 1,
        "AUD-03: audit trail is Postgres rows, not application log output ({captured:?})"
    );
}
