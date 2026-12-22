//! Storage port traits and shared persistence errors for ecomrust.
//!
//! Implementations live in adapter crates such as `storage-postgres`.
//! Domain code depends on these ports, never on a concrete database driver.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod port;

pub use error::PersistError;
pub use port::{
    ActorScope, AuditEvent, CatalogInventoryPort, IdentityPort, InstalledPluginRow,
    InventoryLevelRow, PluginPort, ProductRow, ReserveOutcome, StaffUser, StockReservationRow,
    StoragePort, StorageTx, UserStatus, WarehouseRow,
};

use tracing as _;
