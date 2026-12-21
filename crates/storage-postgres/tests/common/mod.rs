//! Crate-local Wave 0 helpers (cannot import kernel-api test common).
//! Same DATABASE_URL / not-run / `p1_` schema rules as kernel-api.

#![allow(dead_code)]

use sqlx::Connection;
use sqlx::postgres::PgConnection;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct NotRun {
    reason: &'static str,
}

impl std::fmt::Display for NotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not run: {}", self.reason)
    }
}

impl std::error::Error for NotRun {}

static FAKE_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn database_url() -> Result<String, NotRun> {
    match std::env::var("DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Ok(url),
        Ok(_) => Err(NotRun {
            reason: "DATABASE_URL is empty — not run",
        }),
        Err(_) => Err(NotRun {
            reason: "DATABASE_URL is unset — not run",
        }),
    }
}

pub fn require_database_url() -> String {
    match database_url() {
        Ok(url) => url,
        Err(err) => {
            eprintln!("{err}");
            panic!("{err}");
        }
    }
}

pub fn fake_id() -> String {
    let n = FAKE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("fake_{n}_{nanos}")
}

pub fn schema_name_for(fake: &str) -> String {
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

pub struct SchemaGuard {
    schema: String,
    url: String,
}

impl SchemaGuard {
    pub async fn create() -> Self {
        let url = require_database_url();
        let schema = schema_name_for(&fake_id());
        let mut conn = PgConnection::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("not run: cannot connect for schema setup: {e}"));
        let sql = format!("CREATE SCHEMA \"{schema}\"");
        // SAFETY: schema is built only from ascii alphanumeric + underscore via schema_name_for.
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("CREATE SCHEMA {schema} failed: {e}"));
        Self { schema, url }
    }

    pub fn name(&self) -> &str {
        &self.schema
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for SchemaGuard {
    fn drop(&mut self) {
        // Dedicated OS thread: Drop may run inside `#[tokio::test]`; nesting
        // `Runtime::block_on` would panic and abort during test cleanup.
        let url = self.url.clone();
        let schema = self.schema.clone();
        let join = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                eprintln!("SchemaGuard: failed to build runtime to drop schema {schema}");
                return;
            };
            rt.block_on(async move {
                match PgConnection::connect(&url).await {
                    Ok(mut conn) => {
                        let sql = format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE");
                        if let Err(e) = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                            .execute(&mut conn)
                            .await
                        {
                            eprintln!("SchemaGuard: DROP SCHEMA {schema} failed: {e}");
                        }
                    }
                    Err(e) => eprintln!("SchemaGuard: reconnect for DROP SCHEMA failed: {e}"),
                }
            });
        });
        if let Err(e) = join.join() {
            eprintln!("SchemaGuard: drop thread panicked for schema cleanup: {e:?}");
        }
    }
}
