//! Observability helpers shared across ecomrust crates.
//!
//! Libraries emit through the `tracing` facade. The binary composition root
//! installs the subscriber; this crate must not call `tracing_subscriber`
//! initialization APIs (D-09).
//!
//! Application logs are structured diagnostics, not the append-only audit
//! trail (AUD-03). OpenTelemetry and Sentry stay off in Phase 1 (D-12).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod redact;

pub use redact::{
    emit_info, is_sensitive_field_name, Redacted, SENSITIVE_FIELD_NAMES,
};
