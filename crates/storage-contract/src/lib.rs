//! Storage port traits and shared persistence IDs for ecomrust.
//!
//! Implementations live in adapter crates such as `storage-postgres`.
//! Domain code depends on these ports, never on a concrete database driver.

#![forbid(unsafe_code)]

use tracing as _;
