//! Wave 0 RED — API-02 storage-contract begin/commit/rollback and write errors.
//!
//! Unit-level contract expectations. Stays red until ports and adapter exist.
//! Missing production types are exercised via local stand-ins that fail closed.

/// Expected storage unit-of-work port (production trait lands in a later plan).
trait UnitOfWork {
    fn begin(&mut self) -> Result<(), String>;
    fn commit(&mut self) -> Result<(), String>;
    fn rollback(&mut self) -> Result<(), String>;
    fn write(&mut self, key: &str, value: &[u8]) -> Result<(), String>;
}

/// Wave 0 stand-in: every operation fails because the real port is unimplemented.
struct UnimplementedStore;

impl UnitOfWork for UnimplementedStore {
    fn begin(&mut self) -> Result<(), String> {
        Err("Wave 0: UnitOfWork::begin is not implemented".into())
    }

    fn commit(&mut self) -> Result<(), String> {
        Err("Wave 0: UnitOfWork::commit is not implemented".into())
    }

    fn rollback(&mut self) -> Result<(), String> {
        Err("Wave 0: UnitOfWork::rollback is not implemented".into())
    }

    fn write(&mut self, _key: &str, _value: &[u8]) -> Result<(), String> {
        Err("Wave 0: UnitOfWork::write is not implemented".into())
    }
}

#[test]
fn begin_returns_ok_for_a_real_unit_of_work() {
    let mut store = UnimplementedStore;
    store
        .begin()
        .expect("UnitOfWork::begin must succeed for a real store");
}

#[test]
fn commit_returns_ok_after_begin() {
    let mut store = UnimplementedStore;
    store.begin().expect("begin");
    store
        .commit()
        .expect("UnitOfWork::commit must succeed after begin");
}

#[test]
fn rollback_returns_ok_and_discards_uncommitted_writes() {
    let mut store = UnimplementedStore;
    store.begin().expect("begin");
    let _ = store.write("fake_key", b"fake_value");
    store
        .rollback()
        .expect("UnitOfWork::rollback must succeed and discard uncommitted writes");
}

#[test]
fn write_errors_are_returned_to_the_caller() {
    let mut store = UnimplementedStore;
    store.begin().expect("begin");
    let err = store
        .write("fake_key", b"")
        .expect_err("write failures must be returned, not swallowed");
    assert!(
        !err.is_empty(),
        "returned write error must carry a non-empty message"
    );
}
