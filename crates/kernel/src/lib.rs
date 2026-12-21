//! Domain kernel for ecomrust: tenancy, identity, orders, and plugin contracts.
//!
//! This crate holds domain types and application ports. Persistence adapters
//! live in `storage-postgres`; HTTP composition lives in `kernel-api`.

#![forbid(unsafe_code)]

// Workspace graph: storage ports and domain deps stay linked until types land.
use serde as _;
use storage_contract as _;
use thiserror as _;
use time as _;
use tracing as _;
use uuid as _;
