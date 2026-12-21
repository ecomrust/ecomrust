//! Postgres adapter implementing `storage-contract` ports with SQLx.
//!
//! This is the only workspace crate that depends on SQLx. Connection
//! configuration and migrations are owned here.

#![forbid(unsafe_code)]

use secrecy as _;
use sqlx as _;
use storage_contract as _;
use tracing as _;
use zeroize as _;
