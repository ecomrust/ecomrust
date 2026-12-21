//! Secret redaction for tracing and Display/Debug output.
//!
//! Per D-11, logs and health responses must never contain secrets, cookies,
//! Authorization headers, connection strings, session tokens, or passwords.
//! Wrap held secrets in [`Redacted`] so accidental `Debug`/`Display` emits
//! `[redacted]` instead of the raw value.

use std::fmt;

/// Opaque wrapper that never prints its contents via `Debug` or `Display`.
///
/// Use for DATABASE_URL, passwords, Authorization values, cookies, and session
/// tokens. Call [`Redacted::expose`] only at intentional trust boundaries
/// (for example, constructing a database connection).
#[derive(Clone)]
pub struct Redacted(String);

impl Redacted {
    /// Wraps `value` so formatting cannot leak it.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the inner secret for intentional use outside logging.
    ///
    /// Prefer passing `&Redacted` into APIs that accept it rather than calling
    /// this at every call site.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl fmt::Display for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl From<String> for Redacted {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for Redacted {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// Header and field names that must never appear as raw tracing field values.
pub const SENSITIVE_FIELD_NAMES: &[&str] = &[
    "authorization",
    "cookie",
    "set-cookie",
    "password",
    "database_url",
    "session",
    "session_token",
    "token",
];

/// Returns true when `name` is a sensitive header or field that must be skipped
/// or wrapped in [`Redacted`] before emission.
#[must_use]
pub fn is_sensitive_field_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_FIELD_NAMES
        .iter()
        .any(|needle| lower == *needle || lower.contains(needle))
}

/// Emits an info-level event with a stable message and no secret interpolation.
///
/// Callers pass only non-secret structured fields. Put secrets in [`Redacted`]
/// and skip them with `tracing::instrument(skip(...))`, or omit them entirely.
///
/// Application logs are not the audit trail (D-09 / AUD-03).
pub fn emit_info(target: &str, message: &str) {
    tracing::info!(target = %target, "{message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_of_redacted_prints_placeholder_not_secret() {
        let secret = Redacted::new("postgres://user:s3cret@localhost/ecomrust");
        let rendered = format!("{secret:?}");
        assert_eq!(rendered, "[redacted]");
        assert!(!rendered.contains("s3cret"));
        assert!(!rendered.contains("postgres"));
    }

    #[test]
    fn display_of_redacted_prints_placeholder_not_secret() {
        let secret = Redacted::new("Bearer eyJhbGciOiJIUzI1NiJ9");
        let rendered = format!("{secret}");
        assert_eq!(rendered, "[redacted]");
        assert!(!rendered.contains("Bearer"));
        assert!(!rendered.contains("eyJ"));
    }

    #[test]
    fn expose_returns_inner_for_intentional_use() {
        let secret = Redacted::new("session-token-value");
        assert_eq!(secret.expose(), "session-token-value");
    }

    #[test]
    fn sensitive_field_names_match_authorization_cookie_and_url() {
        assert!(is_sensitive_field_name("Authorization"));
        assert!(is_sensitive_field_name("Cookie"));
        assert!(is_sensitive_field_name("DATABASE_URL"));
        assert!(is_sensitive_field_name("password"));
        assert!(is_sensitive_field_name("session_token"));
        assert!(!is_sensitive_field_name("user_id"));
        assert!(!is_sensitive_field_name("status"));
    }
}
