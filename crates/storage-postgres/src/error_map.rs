//! Map SQLx errors onto [`PersistError`] without leaking connection strings.

use sqlx::error::ErrorKind;
use storage_contract::PersistError;

/// Converts a SQLx error into a typed [`PersistError`].
///
/// Display text never includes the connection URL or credentials. Underlying
/// driver messages may still name tables/constraints; callers must not log raw
/// `source` chains into user-facing responses without redaction.
pub fn map_sqlx(err: sqlx::Error) -> PersistError {
    match &err {
        sqlx::Error::Database(db) => match db.kind() {
            ErrorKind::UniqueViolation
            | ErrorKind::ForeignKeyViolation
            | ErrorKind::NotNullViolation
            | ErrorKind::CheckViolation
            | ErrorKind::ExclusionViolation => PersistError::conflict(err),
            _ => PersistError::other(err),
        },
        sqlx::Error::Encode(_) | sqlx::Error::Decode(_) | sqlx::Error::ColumnDecode { .. } => {
            PersistError::serialization(err)
        }
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_)
        | sqlx::Error::Configuration(_)
        | sqlx::Error::BeginFailed => PersistError::connection(err),
        _ => PersistError::other(err),
    }
}
