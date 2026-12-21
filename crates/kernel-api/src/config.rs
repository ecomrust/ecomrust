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
}

impl Config {
    /// Loads config from the process environment.
    ///
    /// # Errors
    ///
    /// Returns an error when `DATABASE_URL` is unset or empty. Never invents a
    /// default connection string or password.
    pub fn from_env() -> Result<Self, ConfigError> {
        let raw = std::env::var("DATABASE_URL").map_err(|_| ConfigError::MissingDatabaseUrl)?;
        if raw.trim().is_empty() {
            return Err(ConfigError::EmptyDatabaseUrl);
        }
        Ok(Self {
            database_url: Redacted::new(raw),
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
        })
    }

    /// Exposes the database URL for intentional store construction only.
    #[must_use]
    pub fn database_url(&self) -> &str {
        self.database_url.expose()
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
