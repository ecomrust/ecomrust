//! Kernel-facing errors. Persist failures never become success.

use storage_contract::PersistError;

/// Error returned from kernel use cases.
///
/// Display text must not include secrets, cookies, Authorization headers, or
/// connection strings.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KernelError {
    /// A storage-port write, audit insert, or commit failed.
    #[error("persist failed")]
    Persist {
        /// Underlying [`PersistError`] from the storage port.
        #[from]
        #[source]
        source: PersistError,
    },

    /// The closed catalog or the caller's current scope refused the action.
    #[error("access denied")]
    Denied,
}
