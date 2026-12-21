//! Same-transaction append-only audit helpers.
//!
//! Application logs are not the audit trail. Audit rows live in Postgres and
//! are written through [`StorageTx::insert_audit`] in the same transaction as
//! the mutation they describe.

use storage_contract::{AuditEvent, PersistError, StorageTx};
use tracing::info;

/// Append an audit event on an open transaction.
///
/// On failure the caller must not treat the surrounding mutation as committed.
pub async fn append_audit<T: StorageTx>(
    tx: &mut T,
    event: &AuditEvent<'_>,
) -> Result<(), PersistError> {
    info!(
        actor = event.actor,
        action = event.action,
        subject = event.subject.unwrap_or(""),
        "appending audit event"
    );
    tx.insert_audit(event).await
}

/// Explicit refusal of UPDATE/DELETE-style audit rewrites.
///
/// Audit is append-only. Callers that need a "rewrite" path must fail closed.
pub fn refuse_audit_rewrite() -> Result<(), PersistError> {
    Err(PersistError::other(std::io::Error::other(
        "audit is append-only; UPDATE and DELETE are not supported",
    )))
}
