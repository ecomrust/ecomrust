//! Transactional storage port for kernel persistence.
//!
//! Adapters (Postgres first) implement [`StoragePort`]. Domain code depends on
//! this trait only — never on a concrete database driver. Futures returned by
//! these methods are `Send` so callers can spawn them on a multi-threaded
//! Tokio runtime.

use std::future::Future;

use crate::error::PersistError;

/// Append-only audit event written in the same transaction as a mutation.
///
/// Payload bytes must not contain secrets, cookies, Authorization headers, or
/// connection strings. Application logs are not a substitute for this row.
#[derive(Debug, Clone, Copy)]
pub struct AuditEvent<'a> {
    /// Actor who triggered the mutation (`"system"` at kernel boot).
    pub actor: &'a str,
    /// Action name, for example `kernel.boot` or `metadata.put`.
    pub action: &'a str,
    /// Optional subject key or id.
    pub subject: Option<&'a str>,
    /// Optional opaque payload (no secrets).
    pub payload: Option<&'a [u8]>,
}

/// Open transactional unit of work.
///
/// All metadata and audit writes go through this handle so they commit or roll
/// back together. Dropping without [`StorageTx::commit`] must not be treated as
/// success by adapters (explicit rollback or Drop-rollback is fine; success
/// requires commit).
pub trait StorageTx: Send {
    /// Commit all writes in this transaction.
    fn commit(self) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Roll back and discard uncommitted writes.
    fn rollback(self) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Read kernel metadata by key.
    fn get_metadata(
        &mut self,
        key: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, PersistError>> + Send;

    /// Upsert kernel metadata for `key`.
    fn put_metadata(
        &mut self,
        key: &str,
        value: &[u8],
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Append an audit row in this transaction.
    fn insert_audit(
        &mut self,
        event: &AuditEvent<'_>,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;
}

/// Storage port: begin a transaction, then use [`StorageTx`].
///
/// Prefer static dispatch (`impl StoragePort` / generics). Native async methods
/// are not dyn-compatible; Phase 1 does not box this trait.
pub trait StoragePort: Send + Sync {
    /// Transaction handle for this adapter.
    type Tx: StorageTx;

    /// Begin a new transaction.
    fn begin(&self) -> impl Future<Output = Result<Self::Tx, PersistError>> + Send;
}
