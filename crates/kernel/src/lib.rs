//! Domain kernel: tenancy, identity, orders, and plugin contracts.
//!
//! Mutating Phase 1 writes go through [`metadata::persist_metadata`]: begin,
//! write, same-transaction audit, commit. Failed persist never reports success.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod audit;
pub mod error;
pub mod identity;
pub mod metadata;
pub mod rbac;

pub use error::KernelError;
pub use identity::{IssuedSession, SessionSubject, load_session, login, logout};
pub use metadata::{persist_metadata, record_boot_audit};
pub use rbac::{
    Access, Permission, ResourceRef, ScopeBinding, StaffPlacement, authorize, authorize_and_audit,
    bind_scope, bootstrap_headquarters, clear_staff_roles, grant_role, grants_from_stored_keys,
    hire_staff, list_vendor_ids, load_staff_scope, open_vendor, open_vendor_group, open_warehouse,
    union_grants, vendor_record_exists, warehouse_record_exists,
};
pub use storage_contract::ActorScope;

#[cfg(test)]
mod tests {
    use super::*;
    use storage_contract::{AuditEvent, PersistError, StoragePort, StorageTx};

    /// Transaction handle that is never constructed when begin fails.
    struct NeverTx;

    impl StorageTx for NeverTx {
        async fn commit(self) -> Result<(), PersistError> {
            unreachable!("NeverTx must not be constructed")
        }

        async fn rollback(self) -> Result<(), PersistError> {
            unreachable!("NeverTx must not be constructed")
        }

        async fn get_metadata(&mut self, _key: &str) -> Result<Option<Vec<u8>>, PersistError> {
            unreachable!("NeverTx must not be constructed")
        }

        async fn put_metadata(&mut self, _key: &str, _value: &[u8]) -> Result<(), PersistError> {
            unreachable!("NeverTx must not be constructed")
        }

        async fn insert_audit(&mut self, _event: &AuditEvent<'_>) -> Result<(), PersistError> {
            unreachable!("NeverTx must not be constructed")
        }
    }

    /// Port that fails on begin — injects PersistError into the use case.
    struct FailingBeginPort;

    impl StoragePort for FailingBeginPort {
        type Tx = NeverTx;

        async fn begin(&self) -> Result<Self::Tx, PersistError> {
            Err(PersistError::other(std::io::Error::other(
                "injected begin failure",
            )))
        }
    }

    /// Open tx whose put_metadata fails.
    struct FailingPutTx;

    impl StorageTx for FailingPutTx {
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
                "injected put failure",
            )))
        }

        async fn insert_audit(&mut self, _event: &AuditEvent<'_>) -> Result<(), PersistError> {
            Ok(())
        }
    }

    struct FailingPutPort;

    impl StoragePort for FailingPutPort {
        type Tx = FailingPutTx;

        async fn begin(&self) -> Result<Self::Tx, PersistError> {
            Ok(FailingPutTx)
        }
    }

    /// Open tx whose audit insert fails after a successful put.
    struct FailingAuditTx {
        put_ok: bool,
    }

    impl StorageTx for FailingAuditTx {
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
            self.put_ok = true;
            Ok(())
        }

        async fn insert_audit(&mut self, _event: &AuditEvent<'_>) -> Result<(), PersistError> {
            Err(PersistError::other(std::io::Error::other(
                "injected audit failure",
            )))
        }
    }

    struct FailingAuditPort;

    impl StoragePort for FailingAuditPort {
        type Tx = FailingAuditTx;

        async fn begin(&self) -> Result<Self::Tx, PersistError> {
            Ok(FailingAuditTx { put_ok: false })
        }
    }

    #[tokio::test]
    async fn persist_returns_err_when_begin_fails() {
        let result = persist_metadata(&FailingBeginPort, "k", b"v", "test").await;
        assert!(
            result.is_err(),
            "D-06: PersistError from begin must fail the use case"
        );
        assert!(matches!(result, Err(KernelError::Persist { .. })));
    }

    #[tokio::test]
    async fn persist_returns_err_when_put_fails() {
        let result = persist_metadata(&FailingPutPort, "k", b"v", "test").await;
        assert!(
            result.is_err(),
            "D-06: PersistError from put_metadata must fail the use case"
        );
        assert!(matches!(result, Err(KernelError::Persist { .. })));
    }

    #[tokio::test]
    async fn persist_returns_err_when_audit_insert_fails() {
        let result = persist_metadata(&FailingAuditPort, "k", b"v", "test").await;
        assert!(
            result.is_err(),
            "AUD-03 / D-06: audit insert failure must fail the persist"
        );
        assert!(matches!(result, Err(KernelError::Persist { .. })));
    }

    #[test]
    fn refuse_audit_rewrite_fails_closed() {
        assert!(audit::refuse_audit_rewrite().is_err());
    }
}
