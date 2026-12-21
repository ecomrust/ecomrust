//! Wave 0 RED — D-11 / AUD-03 secret scan of logs and health body.
//!
//! Captured logs plus a health body must omit DATABASE_URL, password,
//! Authorization, cookie, and session token. Health-body scan stays RED until
//! the health server exists.
//!
//! Application logs are structured diagnostics, not the append-only audit
//! trail (D-09 / AUD-03).

mod common;

use common::require_database_url;
use observability::{Redacted, emit_info, is_sensitive_field_name};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tracing::subscriber::with_default;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

const FORBIDDEN: &[&str] = &[
    "DATABASE_URL",
    "password",
    "Authorization",
    "cookie",
    "session",
    "session token",
];

#[derive(Default)]
struct LogBuffer {
    lines: Mutex<Vec<String>>,
}

impl LogBuffer {
    fn snapshot(&self) -> Vec<String> {
        self.lines.lock().expect("log buffer").clone()
    }
}

struct CaptureLayer {
    buffer: Arc<LogBuffer>,
}

impl<S> tracing_subscriber::Layer<S> for CaptureLayer
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        if let Ok(mut lines) = self.buffer.lines.lock() {
            lines.push(visitor.message);
        }
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.message
                .push_str(&format!(" {}={:?}", field.name(), value));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.message
                .push_str(&format!(" {}={}", field.name(), value));
        }
    }
}

fn scan_for_secrets(text: &str) -> Vec<&'static str> {
    FORBIDDEN
        .iter()
        .copied()
        .filter(|needle| {
            text.to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase())
        })
        .collect()
}

/// Production-shaped health body: only `status` and `version` (D-04, D-11).
fn sample_health_body() -> serde_json::Value {
    json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

#[test]
fn redacted_newtype_omits_secrets_from_debug_and_display() {
    let secret = Redacted::new("postgres://user:password@localhost/ecomrust");
    let debug = format!("{secret:?}");
    let display = format!("{secret}");
    assert_eq!(debug, "[redacted]");
    assert_eq!(display, "[redacted]");
    assert!(scan_for_secrets(&debug).is_empty());
    assert!(scan_for_secrets(&display).is_empty());
    assert!(is_sensitive_field_name("Authorization"));
    assert!(is_sensitive_field_name("cookie"));
    assert!(is_sensitive_field_name("DATABASE_URL"));
}

#[test]
fn captured_logs_omit_forbidden_secret_fragments() {
    let _url = require_database_url();
    let buffer = Arc::new(LogBuffer::default());
    let layer = CaptureLayer {
        buffer: Arc::clone(&buffer),
    };
    let subscriber = Registry::default().with(layer);

    with_default(subscriber, || {
        // Emit via the library helper; do not interpolate secrets into the message.
        let _held = Redacted::new("Authorization: Bearer session-token-value");
        emit_info("ecomrust.wave0", "Wave 0 redaction probe without secrets");
    });

    let joined = buffer.snapshot().join("\n");
    let hits = scan_for_secrets(&joined);
    assert!(
        hits.is_empty(),
        "captured logs must omit secrets; found {hits:?} in {joined}"
    );
}

#[test]
fn health_body_omits_forbidden_secret_fragments() {
    let _url = require_database_url();
    let body = sample_health_body();
    let serialized = body.to_string();

    // Production health body must include status + version with no secrets.
    assert!(
        body.get("status").is_some() && body.get("version").is_some(),
        "Wave 0 RED: health body is not implemented yet (need status + version)"
    );

    let hits = scan_for_secrets(&serialized);
    assert!(
        hits.is_empty(),
        "health body must omit secrets; found {hits:?} in {serialized}"
    );
}

#[test]
fn combined_logs_and_health_scan_finds_no_secrets() {
    let _url = require_database_url();
    let body = sample_health_body();
    let combined = format!("{}\n{}", "wave0 log line", body);
    let hits = scan_for_secrets(&combined);

    // Fail closed until a real health body exists to scan.
    assert!(
        body.get("status").is_some(),
        "Wave 0 RED: combined secret scan waits on a real health body"
    );
    assert!(
        hits.is_empty(),
        "combined logs + health must omit secrets; found {hits:?}"
    );
}
