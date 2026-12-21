//! Kernel metadata persist use case.
//!
//! Every mutating write: begin → put metadata → insert audit → commit.
//! Any persist or audit failure fails the use case. Process RAM is never a
//! success path after a write error.

use storage_contract::{AuditEvent, StoragePort, StorageTx};
use tracing::info;

use crate::audit::append_audit;
use crate::error::KernelError;

/// Persist a kernel metadata key/value with a same-transaction audit row.
///
/// Returns [`Err`] when begin, put, audit insert, or commit fails. Success
/// means Postgres accepted the commit of both rows together.
pub async fn persist_metadata<S: StoragePort>(
    store: &S,
    key: &str,
    value: &[u8],
    actor: &str,
) -> Result<(), KernelError> {
    info!(key, actor, "persisting kernel metadata");

    let mut tx = store.begin().await?;
    tx.put_metadata(key, value).await?;

    let event = AuditEvent {
        actor,
        action: "metadata.put",
        subject: Some(key),
        // No secrets, cookies, Authorization, or connection strings.
        payload: None,
    };
    append_audit(&mut tx, &event).await?;
    tx.commit().await?;

    info!(key, "kernel metadata persisted with audit");
    Ok(())
}

/// Record a kernel boot audit row through the transactional storage port.
pub async fn record_boot_audit<S: StoragePort>(store: &S) -> Result<(), KernelError> {
    info!("recording kernel boot audit");

    let mut tx = store.begin().await?;
    let event = AuditEvent {
        actor: "system",
        action: "kernel.boot",
        subject: None,
        payload: None,
    };
    append_audit(&mut tx, &event).await?;
    tx.commit().await?;

    info!("kernel boot audit committed");
    Ok(())
}
