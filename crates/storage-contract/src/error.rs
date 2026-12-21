//! Persist failures returned across the storage port.
//!
//! Display text must never include credentials, connection strings, or secrets.

use std::error::Error as StdError;

/// Typed persistence error for every storage adapter.
///
/// Callers must treat any variant as a failed write. Success is never inferred
/// from process RAM after one of these errors.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PersistError {
    /// Database connection or pool failure.
    #[error("connection failed")]
    Connection {
        /// Underlying driver or network error.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },

    /// Failed to encode or decode a persisted value.
    #[error("serialization failed")]
    Serialization {
        /// Underlying encode/decode error.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },

    /// Unique or check constraint conflict.
    #[error("constraint conflict")]
    Conflict {
        /// Underlying database error.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },

    /// Requested row or key was absent.
    #[error("not found")]
    NotFound,

    /// Commit, rollback, or write after the transaction was already closed.
    #[error("transaction closed")]
    TransactionClosed,

    /// Catch-all for adapter-specific persist failures.
    #[error("persist failed")]
    Other {
        /// Underlying error.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
}

impl PersistError {
    /// Wraps an underlying connection failure.
    pub fn connection(source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Connection {
            source: Box::new(source),
        }
    }

    /// Wraps an underlying serialization failure.
    pub fn serialization(source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Serialization {
            source: Box::new(source),
        }
    }

    /// Wraps an underlying constraint conflict.
    pub fn conflict(source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Conflict {
            source: Box::new(source),
        }
    }

    /// Wraps an adapter-specific persist failure.
    pub fn other(source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Other {
            source: Box::new(source),
        }
    }
}
