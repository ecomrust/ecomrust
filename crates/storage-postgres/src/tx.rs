//! Explicit commit/rollback wrapper around a SQLx Postgres transaction.

use sqlx::Postgres;
use sqlx::Transaction;
use storage_contract::{AuditEvent, PersistError, StorageTx};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error_map::map_sqlx;

/// Open Postgres transaction implementing [`StorageTx`].
///
/// Success requires [`StorageTx::commit`]. Dropping without commit leaves the
/// underlying SQLx transaction to roll back; Drop is never treated as success.
pub struct PgTx {
    inner: Option<Transaction<'static, Postgres>>,
}

impl PgTx {
    /// Wraps a SQLx transaction begun from the pool.
    pub(crate) fn new(tx: Transaction<'static, Postgres>) -> Self {
        Self { inner: Some(tx) }
    }

    pub(crate) fn tx_mut(&mut self) -> Result<&mut Transaction<'static, Postgres>, PersistError> {
        self.inner.as_mut().ok_or(PersistError::TransactionClosed)
    }
}

impl StorageTx for PgTx {
    async fn commit(mut self) -> Result<(), PersistError> {
        let tx = self.inner.take().ok_or(PersistError::TransactionClosed)?;
        tx.commit().await.map_err(map_sqlx)
    }

    async fn rollback(mut self) -> Result<(), PersistError> {
        let tx = self.inner.take().ok_or(PersistError::TransactionClosed)?;
        tx.rollback().await.map_err(map_sqlx)
    }

    async fn get_metadata(&mut self, key: &str) -> Result<Option<Vec<u8>>, PersistError> {
        let tx = self.tx_mut()?;
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as("SELECT value FROM kernel_metadata WHERE key = $1")
                .bind(key)
                .fetch_optional(&mut **tx)
                .await
                .map_err(map_sqlx)?;
        Ok(row.map(|(v,)| v))
    }

    async fn put_metadata(&mut self, key: &str, value: &[u8]) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        let id = Uuid::now_v7();
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "INSERT INTO kernel_metadata (id, key, value, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (key) DO UPDATE
             SET value = EXCLUDED.value,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(id)
        .bind(key)
        .bind(value)
        .bind(now)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    async fn insert_audit(&mut self, event: &AuditEvent<'_>) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        let id = Uuid::now_v7();
        let now = OffsetDateTime::now_utc();
        let subject = event.subject.unwrap_or("");
        let payload = event.payload.unwrap_or(&[]);
        sqlx::query(
            "INSERT INTO audit_events (id, actor, action, subject, payload, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id)
        .bind(event.actor)
        .bind(event.action)
        .bind(subject)
        .bind(payload)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }
}
