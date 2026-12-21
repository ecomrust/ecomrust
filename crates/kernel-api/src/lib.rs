//! HTTP API composition root for the ecomrust kernel.
//!
//! Owns Axum routing, Tokio runtime wiring, and tracing-subscriber
//! installation. Domain logic remains in `kernel`.

#![forbid(unsafe_code)]

use anyhow as _;
use axum as _;
use http as _;
use hyper as _;
use kernel as _;
use observability as _;
use serde as _;
use serde_json as _;
use storage_postgres as _;
use tower as _;
use tower_http as _;
use tracing as _;
use tracing_subscriber as _;
