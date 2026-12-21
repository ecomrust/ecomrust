//! Wave 0 RED — D-07 restart durability.
//!
//! Write via the kernel persist path, drop in-process RAM, then re-read Postgres.
//! A RAM snapshot is not durability proof. Does not stop `ecomrust-postgres`.

mod common;

use common::{fake_id, require_database_url, SchemaGuard};
use sqlx::postgres::PgConnection;
use sqlx::Connection;

/// Placeholder kernel persist until production wiring exists.
async fn persist_kernel_metadata(
    _url: &str,
    _schema: &str,
    _key: &str,
) -> Result<(), String> {
    Err("Wave 0: kernel persist path is not implemented".into())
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
    let mut conn = PgConnection::connect(url)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let sql = format!(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.tables
            WHERE table_schema = '{schema}' AND table_name = 'kernel_metadata'
        )"
    );
    // Probe only — production tables arrive in later plans.
    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
        .map_err(|e| format!("metadata probe: {e}"))?;
    let _ = key;
    // Wave 0: no committed kernel_metadata row exists yet from a real persist path.
    Ok(false)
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
