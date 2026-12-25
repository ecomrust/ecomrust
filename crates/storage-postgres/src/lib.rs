//! Postgres adapter implementing `storage-contract` ports with SQLx.
//!
//! This is the only workspace crate that depends on SQLx. Connection
//! configuration and migrations are owned here. `DATABASE_URL` is read from the
//! environment and never written into error Display text or structured logs.

#![forbid(unsafe_code)]

mod catalog;
mod error_map;
mod identity;
mod orders;
mod payments;
mod plugins;
mod pool;
mod promotions;
mod tx;

use secrecy::{ExposeSecret, SecretString};
use sqlx::Connection;
use sqlx::postgres::PgPool;
use storage_contract::{PersistError, StoragePort};
use tracing::info;
use zeroize as _;

pub use error_map::map_sqlx;
pub use pool::{connect, connect_with_search_path};
pub use tx::PgTx;

/// Re-export SQLx for sibling-crate integration tests that share this adapter.
///
/// Domain crates must not list `sqlx` in their own Cargo.toml; they depend on
/// this adapter and import queries through this path when needed in tests.
#[doc(hidden)]
pub use sqlx;

use crate::pool::validate_schema_name;

/// Postgres-backed store implementing [`StoragePort`].
#[derive(Clone, Debug)]
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    /// Connects using an explicit Postgres URL.
    pub async fn connect(url: &str) -> Result<Self, PersistError> {
        let pool = pool::connect(url).await?;
        Ok(Self { pool })
    }

    /// Connects using `DATABASE_URL`. Missing or empty URL fails closed.
    pub async fn from_env() -> Result<Self, PersistError> {
        let raw = std::env::var("DATABASE_URL")
            .map_err(|_| PersistError::other(std::io::Error::other("DATABASE_URL is unset")))?;
        let secret = SecretString::from(raw);
        Self::connect(secret.expose_secret()).await
    }

    /// Connects and sets `search_path` to `schema` for every pooled connection.
    ///
    /// Creates the schema if it does not exist. Used by tests for `p1_` isolation.
    pub async fn connect_with_schema(url: &str, schema: &str) -> Result<Self, PersistError> {
        validate_schema_name(schema)?;
        ensure_schema(url, schema).await?;
        let pool = pool::connect_with_search_path(url, schema).await?;
        Ok(Self { pool })
    }

    /// Applies workspace-root migrations (`../../migrations` from this crate).
    ///
    /// Path is explicit per RESEARCH A9 — member-relative `./migrations` would
    /// miss the child-repo root migrations directory.
    pub async fn migrate(&self) -> Result<(), PersistError> {
        sqlx::migrate!("../../migrations")
            .run(&self.pool)
            .await
            .map_err(PersistError::other)?;
        info!("storage-postgres migrations applied");
        Ok(())
    }

    /// Shared pool handle for health checks (`SELECT 1`) in later plans.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Wraps an existing pool (tests: lazy connect to an unused port).
    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl StoragePort for PgStore {
    type Tx = PgTx;

    async fn begin(&self) -> Result<Self::Tx, PersistError> {
        let tx = self.pool.begin().await.map_err(map_sqlx)?;
        Ok(PgTx::new(tx))
    }
}

async fn ensure_schema(url: &str, schema: &str) -> Result<(), PersistError> {
    let mut conn = sqlx::postgres::PgConnection::connect(url)
        .await
        .map_err(map_sqlx)?;
    // SAFETY: schema validated to `[a-z0-9_]+` by validate_schema_name.
    let sql = format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\"");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
        .map_err(map_sqlx)?;
    Ok(())
}
