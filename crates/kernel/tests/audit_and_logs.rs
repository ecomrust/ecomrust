//! AUD-03 / D-10 / D-11: same-transaction append-only audit vs application logs.
//!
//! Mutating persist writes an audit row in Postgres in the same transaction.
//! Application logs are a side channel and are never treated as the audit trail.
//! Missing `DATABASE_URL` is not-run (panic via SchemaGuard).

mod common;

use std::error::Error;
use std::sync::{Arc, Mutex};

use common::{SchemaGuard, fake_id};
use kernel::persist_metadata;
use storage_postgres::PgStore;
use storage_postgres::sqlx;

/// Captures structured log lines for "logs are not the audit trail" checks.
///
/// Does not replace Postgres audit rows. Secrets must never appear here.
#[derive(Clone, Default)]
struct LogCapture {
    lines: Arc<Mutex<Vec<String>>>,
}

impl LogCapture {
    fn push(&self, line: impl Into<String>) {
        match self.lines.lock() {
            Ok(mut g) => g.push(line.into()),
            Err(poisoned) => {
                // INTENTIONAL: recover from poison so a prior panic in another
                // test thread does not hide further audit assertions.
                poisoned.into_inner().push(line.into());
            }
        }
    }

    fn snapshot(&self) -> Vec<String> {
        match self.lines.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

/// Mutating kernel persist: begin → metadata → audit → commit via StoragePort.
async fn mutating_persist_with_audit(
    url: &str,
    schema: &str,
    entity: &str,
    logs: &LogCapture,
) -> Result<(), Box<dyn Error>> {
    logs.push(format!("persist_start entity={entity}"));
    let store = PgStore::connect_with_schema(url, schema).await?;
    store.migrate().await?;
    persist_metadata(&store, entity, entity.as_bytes(), "test-actor").await?;
    logs.push(format!("persist_ok entity={entity}"));
    Ok(())
}

/// Count rows in the append-only audit table for this schema's search_path.
async fn count_audit_rows(url: &str, schema: &str) -> Result<u64, Box<dyn Error>> {
    let store = PgStore::connect_with_schema(url, schema).await?;
    store.migrate().await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM audit_events")
        .fetch_one(store.pool())
        .await?;
    Ok(count as u64)
}

/// Assert captured log lines do not contain secret material (D-11).
fn assert_logs_have_no_secrets(logs: &LogCapture) {
    let snap = logs.snapshot();
    for line in &snap {
        let lower = line.to_lowercase();
        assert!(
            !lower.contains("password"),
            "D-11: log line must not contain password: {line}"
        );
        assert!(
            !lower.contains("authorization"),
            "D-11: log line must not contain Authorization: {line}"
        );
        assert!(
            !lower.contains("database_url"),
            "D-11: log line must not contain DATABASE_URL: {line}"
        );
        assert!(
            !lower.contains("cookie"),
            "D-11: log line must not contain cookie: {line}"
        );
    }
}

#[tokio::test]
async fn mutating_persist_appends_audit_row_in_same_transaction() {
    let schema = SchemaGuard::create().await;
    let logs = LogCapture::default();
    let before = count_audit_rows(schema.url(), schema.name())
        .await
        .expect("count before");
    let entity = fake_id();
    mutating_persist_with_audit(schema.url(), schema.name(), &entity, &logs)
        .await
        .expect("mutating persist must succeed");
    let after = count_audit_rows(schema.url(), schema.name())
        .await
        .expect("count after");
    assert!(
        after > before,
        "AUD-03: audit row must appear in Postgres after mutating persist (before={before}, after={after})"
    );
    assert_logs_have_no_secrets(&logs);
}

#[tokio::test]
async fn audit_row_survives_without_treating_logs_as_trail() {
    let schema = SchemaGuard::create().await;
    let logs = LogCapture::default();
    mutating_persist_with_audit(schema.url(), schema.name(), &fake_id(), &logs)
        .await
        .expect("persist");
    let audit_count = count_audit_rows(schema.url(), schema.name())
        .await
        .expect("count");
    assert!(
        audit_count > 0,
        "AUD-03: Postgres audit rows are the trail; logs alone are not enough"
    );
    // Logs may exist as a side channel but must not be the sole record.
    let _ = logs.snapshot();
    assert_logs_have_no_secrets(&logs);
}

#[tokio::test]
async fn logs_are_not_the_audit_trail() {
    let schema = SchemaGuard::create().await;
    let logs = LogCapture::default();
    let _ = mutating_persist_with_audit(schema.url(), schema.name(), &fake_id(), &logs).await;
    let from_db = count_audit_rows(schema.url(), schema.name())
        .await
        .expect("audit count");
    assert!(
        from_db > 0,
        "D-10: audit evidence must come from Postgres, not LogCapture"
    );
    assert_logs_have_no_secrets(&logs);
}
