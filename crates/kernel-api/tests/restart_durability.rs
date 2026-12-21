//! D-07 restart durability + D-06 persist fail-closed.
//!
//! Write via the kernel persist path, drop in-process RAM, then re-read Postgres.
//! A RAM snapshot is not durability proof. Does not stop `ecomrust-postgres`.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use kernel::persist_metadata;
use storage_contract::{PersistError, StoragePort, StorageTx};
use storage_postgres::PgStore;
use storage_postgres::sqlx;
use storage_postgres::sqlx::Connection;
use storage_postgres::sqlx::postgres::PgConnection;

/// Persist kernel metadata through the production use case, then drop the store.
async fn persist_kernel_metadata(url: &str, schema: &str, key: &str) -> Result<(), String> {
    let store = PgStore::connect_with_schema(url, schema)
        .await
        .map_err(|e| format!("connect_with_schema: {e}"))?;
    store
        .migrate()
        .await
        .map_err(|e| format!("migrate: {e}"))?;
    persist_metadata(&store, key, b"durable-value", "wave0-test")
        .await
        .map_err(|e| format!("persist_metadata: {e}"))?;
    // Drop the in-process store / pool — durability must come from Postgres alone.
    drop(store);
    Ok(())
}

/// Drop in-process store / pool state (RAM). Production will provide a real handle.
struct InProcessRam {
    keys: Vec<String>,
}

impl InProcessRam {
    fn new() -> Self {
        Self { keys: Vec::new() }
    }

    fn remember(&mut self, key: String) {
        self.keys.push(key);
    }

    fn drop_ram(self) {
        // Explicitly drop RAM snapshot — durability must come from Postgres alone.
        drop(self);
    }
}

async fn read_kernel_metadata_from_postgres(
    url: &str,
    schema: &str,
    key: &str,
) -> Result<bool, String> {
    // Fresh connection after RAM drop — no shared pool from the write path.
    let store = PgStore::connect_with_schema(url, schema)
        .await
        .map_err(|e| format!("reconnect: {e}"))?;
    let mut tx = store.begin().await.map_err(|e| format!("begin: {e}"))?;
    let found = tx
        .get_metadata(key)
        .await
        .map_err(|e| format!("get_metadata: {e}"))?
        .is_some();
    tx.rollback()
        .await
        .map_err(|e| format!("rollback: {e}"))?;
    drop(store);
    Ok(found)
}

/// Storage-port fake used only when a real adapter failure cannot be forced for
/// the D-06 mapping assertion (YOLO default 4). put_metadata always fails.
struct FailPutStore;

struct FailPutTx;

impl StoragePort for FailPutStore {
    type Tx = FailPutTx;

    async fn begin(&self) -> Result<Self::Tx, PersistError> {
        Ok(FailPutTx)
    }
}

impl StorageTx for FailPutTx {
    async fn commit(self) -> Result<(), PersistError> {
        Ok(())
    }

    async fn rollback(self) -> Result<(), PersistError> {
        Ok(())
    }

    async fn get_metadata(&mut self, _key: &str) -> Result<Option<Vec<u8>>, PersistError> {
        Ok(None)
    }

    async fn put_metadata(&mut self, _key: &str, _value: &[u8]) -> Result<(), PersistError> {
        Err(PersistError::other(std::io::Error::other(
            "injected put_metadata failure",
        )))
    }

    async fn insert_audit(
        &mut self,
        _event: &storage_contract::AuditEvent<'_>,
    ) -> Result<(), PersistError> {
        Ok(())
    }
}

#[tokio::test]
async fn committed_writes_survive_after_dropping_in_process_ram() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let key = fake_id();

    let mut ram = InProcessRam::new();
    persist_kernel_metadata(schema.url(), schema.name(), &key)
        .await
        .expect("kernel persist must commit to Postgres");
    ram.remember(key.clone());

    // Drop RAM — durability proof must come from Postgres, not this snapshot.
    ram.drop_ram();

    let found = read_kernel_metadata_from_postgres(&url, schema.name(), &key)
        .await
        .expect("re-read from Postgres after RAM drop");
    assert!(
        found,
        "committed kernel metadata must be readable from Postgres after dropping in-process RAM (D-07)"
    );
}

#[tokio::test]
async fn failed_persist_returns_err_on_kernel_use_case() {
    // Limitation: forcing a mid-transaction adapter failure against live
    // ecomrust-postgres without stopping the container is not practical for
    // put_metadata alone; a StoragePort fake injects PersistError (YOLO default 4).
    let store = FailPutStore;
    let result = persist_metadata(&store, "fail-key", b"x", "wave0").await;
    assert!(
        result.is_err(),
        "D-06: PersistError from put_metadata must fail the kernel use case; got {result:?}"
    );
}

#[tokio::test]
async fn audit_row_survives_with_metadata_after_ram_drop() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let key = fake_id();

    persist_kernel_metadata(schema.url(), schema.name(), &key)
        .await
        .expect("persist");

    let mut conn = PgConnection::connect(&url)
        .await
        .expect("fresh connection");
    // SAFETY: schema name is p1_ + alphanumeric from SchemaGuard.
    let set_path = format!("SET search_path TO \"{}\", public", schema.name());
    sqlx::raw_sql(sqlx::AssertSqlSafe(set_path))
        .execute(&mut conn)
        .await
        .expect("search_path");
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM audit_events WHERE action = 'metadata.put' AND subject = $1",
    )
    .bind(&key)
    .fetch_one(&mut conn)
    .await
    .expect("audit count");
    assert!(
        count >= 1,
        "audit row for metadata.put must survive after RAM drop"
    );
}
