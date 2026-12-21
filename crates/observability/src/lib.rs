//! Observability helpers shared across ecomrust crates.
//!
//! Libraries emit through the `tracing` facade. The binary composition root
//! installs the subscriber; this crate must not call `tracing_subscriber`
//! initialization APIs.

#![forbid(unsafe_code)]

use tracing as _;
