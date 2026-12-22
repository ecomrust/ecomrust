//! Process configuration loaded from the environment.
//!
//! `DATABASE_URL` is required. Missing or empty values fail closed. The URL is
//! held in [`Redacted`] so accidental Display/Debug cannot leak it (D-08, D-11).

use std::fmt;

use observability::Redacted;

/// Fail-closed configuration for the kernel-api process.
#[derive(Clone, Debug)]
pub struct Config {
    database_url: Redacted,
    session_cookie_secure: bool,
    bootstrap_token: Option<String>,
    media_dir: Option<std::path::PathBuf>,
}

impl Config {
    /// Loads config from the process environment.
    ///
    /// # Errors
    ///
    /// Returns an error when `DATABASE_URL` is unset or empty. Never invents a
    /// default connection string or password. `ECOM_BOOTSTRAP_TOKEN` is optional;
    /// a missing or empty value keeps first-headquarters bootstrap closed.
    pub fn from_env() -> Result<Self, ConfigError> {
        let raw = std::env::var("DATABASE_URL").map_err(|_| ConfigError::MissingDatabaseUrl)?;
        if raw.trim().is_empty() {
            return Err(ConfigError::EmptyDatabaseUrl);
        }
        Ok(Self {
            database_url: Redacted::new(raw),
            session_cookie_secure: tls_from_env(),
            bootstrap_token: bootstrap_token_from_env(),
            media_dir: media_dir_from_env(),
        })
    }

    /// Builds config from an explicit URL (integration tests).
    ///
    /// # Errors
    ///
    /// Returns an error when `url` is empty after trim.
    pub fn from_url(url: impl Into<String>) -> Result<Self, ConfigError> {
        let raw = url.into();
        if raw.trim().is_empty() {
            return Err(ConfigError::EmptyDatabaseUrl);
        }
        Ok(Self {
            database_url: Redacted::new(raw),
            session_cookie_secure: false,
            bootstrap_token: None,
            media_dir: None,
        })
    }

    /// Exposes the database URL for intentional store construction only.
    #[must_use]
    pub fn database_url(&self) -> &str {
        self.database_url.expose()
    }

    /// Whether the session cookie should carry `Secure`.
    ///
    /// True only when the process says it is served over TLS. Plain HTTP,
    /// including the integration tests, keeps this false.
    #[must_use]
    pub fn session_cookie_secure(&self) -> bool {
        self.session_cookie_secure
    }

    /// Operator token for the first headquarters hire, when configured.
    #[must_use]
    pub fn bootstrap_token(&self) -> Option<&str> {
        self.bootstrap_token.as_deref()
    }

    /// Product media directory from `ECOMRUST_MEDIA_DIR`, when configured.
    #[must_use]
    pub fn media_dir(&self) -> Option<&std::path::Path> {
        self.media_dir.as_deref()
    }
}

/// Product media directory from `ECOMRUST_MEDIA_DIR`. Unset or empty means disabled.
fn media_dir_from_env() -> Option<std::path::PathBuf> {
    std::env::var_os("ECOMRUST_MEDIA_DIR")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

fn bootstrap_token_from_env() -> Option<String> {
    match std::env::var("ECOM_BOOTSTRAP_TOKEN") {
        Ok(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

fn tls_from_env() -> bool {
    match std::env::var("ECOM_TLS") {
        Ok(value) => {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true")
        }
        Err(_) => false,
    }
}

/// Configuration load failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// `DATABASE_URL` was not set in the environment.
    MissingDatabaseUrl,
    /// `DATABASE_URL` was set but empty.
    EmptyDatabaseUrl,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDatabaseUrl => f.write_str("DATABASE_URL is unset"),
            Self::EmptyDatabaseUrl => f.write_str("DATABASE_URL is empty"),
        }
    }
}

impl std::error::Error for ConfigError {}
