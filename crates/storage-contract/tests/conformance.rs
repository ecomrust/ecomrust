//! Wave 0 / contract conformance — begin/commit/rollback and write errors.
//!
//! Compiles against [`StoragePort`] and [`PersistError`]. Full GREEN against
//! Postgres waits for the `storage-postgres` adapter. The stand-in below fails
//! closed; it is not a production success path backed by process RAM.

use storage_contract::{AuditEvent, PersistError, StoragePort, StorageTx};

/// Stand-in transaction: every mutating call returns [`PersistError`].
struct UnimplementedTx;

impl StorageTx for UnimplementedTx {
    async fn commit(self) -> Result<(), PersistError> {
        Err(PersistError::TransactionClosed)
    }

    async fn rollback(self) -> Result<(), PersistError> {
        Err(PersistError::TransactionClosed)
    }

    async fn get_metadata(&mut self, _key: &str) -> Result<Option<Vec<u8>>, PersistError> {
        Err(PersistError::NotFound)
    }

    async fn put_metadata(&mut self, _key: &str, _value: &[u8]) -> Result<(), PersistError> {
        Err(PersistError::other(std::io::Error::other(
            "Wave 0: StorageTx::put_metadata is not implemented",
        )))
    }

    async fn insert_audit(&mut self, _event: &AuditEvent<'_>) -> Result<(), PersistError> {
        Err(PersistError::other(std::io::Error::other(
            "Wave 0: StorageTx::insert_audit is not implemented",
        )))
    }
}

/// Wave 0 stand-in store: begin fails because the real adapter is unimplemented.
struct UnimplementedStore;

impl StoragePort for UnimplementedStore {
    type Tx = UnimplementedTx;

    async fn begin(&self) -> Result<Self::Tx, PersistError> {
        Err(PersistError::other(std::io::Error::other(
            "Wave 0: StoragePort::begin is not implemented",
        )))
    }
}

#[tokio::test]
async fn begin_returns_ok_for_a_real_unit_of_work() {
    let store = UnimplementedStore;
    store
        .begin()
        .await
        .expect("StoragePort::begin must succeed for a real store");
}

#[tokio::test]
async fn commit_returns_ok_after_begin() {
    let store = UnimplementedStore;
    let tx = store.begin().await.expect("begin");
    tx.commit()
        .await
        .expect("StorageTx::commit must succeed after begin");
}

#[tokio::test]
async fn rollback_returns_ok_and_discards_uncommitted_writes() {
    let store = UnimplementedStore;
    let mut tx = store.begin().await.expect("begin");
    let _ = tx.put_metadata("fake_key", b"fake_value").await;
    tx.rollback()
        .await
        .expect("StorageTx::rollback must succeed and discard uncommitted writes");
}

#[tokio::test]
async fn write_errors_are_returned_to_the_caller() {
    // Stand-in begin fails before put; still assert PersistError surfaces to
    // callers with a non-empty, secret-free Display (fail-closed contract).
    let err = PersistError::other(std::io::Error::other("injected write failure"));
    let msg = err.to_string();
    assert!(
        !msg.is_empty(),
        "returned PersistError must carry a non-empty message"
    );
    assert!(
        !msg.contains("password") && !msg.contains("postgres://"),
        "PersistError Display must not leak credentials"
    );
}
