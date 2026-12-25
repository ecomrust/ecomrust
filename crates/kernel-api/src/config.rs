//! Process configuration loaded from the environment.
//!
//! `DATABASE_URL` is required. Missing or empty values fail closed. The URL is
//! held in [`Redacted`] so accidental Display/Debug cannot leak it (D-08, D-11).

use std::fmt;

use observability::Redacted;
use secrecy::{ExposeSecret, SecretString};

/// Default Razorpay REST API base URL.
pub const DEFAULT_RAZORPAY_API_BASE_URL: &str = "https://api.razorpay.com";

/// Fail-closed Razorpay test-mode configuration.
///
/// Secrets are stored in [`SecretString`] and never appear in [`Debug`] output.
#[derive(Clone)]
pub struct RazorpayConfig {
    key_id: String,
    key_secret: SecretString,
    webhook_secret: SecretString,
    api_base_url: String,
}

impl fmt::Debug for RazorpayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RazorpayConfig")
            .field("key_id", &self.key_id)
            .field("key_secret", &"[REDACTED]")
            .field("webhook_secret", &"[REDACTED]")
            .field("api_base_url", &self.api_base_url)
            .finish()
    }
}

impl RazorpayConfig {
    /// Validates and constructs a test-mode Razorpay config from raw env values.
    ///
    /// Returns `Ok(None)` when all four values are absent or empty. Fails closed
    /// when partially configured, when `key_id` does not start with `rzp_test_`,
    /// or when `api_base_url` is invalid or carries embedded credentials.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] variant describing the configuration violation.
    pub fn from_values(
        key_id: Option<String>,
        key_secret: Option<String>,
        webhook_secret: Option<String>,
        api_base_url: Option<String>,
    ) -> Result<Option<Self>, ConfigError> {
        let trim_opt =
            |opt: Option<String>| opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let key_id = trim_opt(key_id);
        let key_secret = trim_opt(key_secret);
        let webhook_secret = trim_opt(webhook_secret);
        let api_base_url = trim_opt(api_base_url);

        if key_id.is_none()
            && key_secret.is_none()
            && webhook_secret.is_none()
            && api_base_url.is_none()
        {
            return Ok(None);
        }

        let key_id = key_id.ok_or(ConfigError::IncompleteRazorpayConfig)?;
        let key_secret = key_secret.ok_or(ConfigError::IncompleteRazorpayConfig)?;
        let webhook_secret = webhook_secret.ok_or(ConfigError::IncompleteRazorpayConfig)?;

        if !key_id.starts_with("rzp_test_") {
            return Err(ConfigError::InvalidRazorpayKeyMode);
        }

        let base = api_base_url.unwrap_or_else(|| DEFAULT_RAZORPAY_API_BASE_URL.to_owned());
        let parsed = reqwest::Url::parse(&base).map_err(|_| ConfigError::InvalidRazorpayBaseUrl)?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(ConfigError::InvalidRazorpayBaseUrl);
        }

        Ok(Some(Self {
            key_id,
            key_secret: SecretString::from(key_secret),
            webhook_secret: SecretString::from(webhook_secret),
            api_base_url: base.trim_end_matches('/').to_owned(),
        }))
    }

    /// Razorpay test-mode key ID (`rzp_test_*`).
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Exposes the Razorpay API key secret for intentional HTTP Basic Auth or HMAC only.
    #[must_use]
    pub fn key_secret(&self) -> &str {
        self.key_secret.expose_secret()
    }

    /// Exposes the Razorpay webhook secret for intentional HMAC verification only.
    #[must_use]
    pub fn webhook_secret(&self) -> &str {
        self.webhook_secret.expose_secret()
    }

    /// Validated Razorpay API base URL without trailing slash.
    #[must_use]
    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }
}

/// Fail-closed configuration for the kernel-api process.
#[derive(Clone, Debug)]
pub struct Config {
    database_url: Redacted,
    session_cookie_secure: bool,
    bootstrap_token: Option<String>,
    media_dir: Option<std::path::PathBuf>,
    razorpay: Option<RazorpayConfig>,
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
        let razorpay = RazorpayConfig::from_values(
            std::env::var("RAZORPAY_KEY_ID").ok(),
            std::env::var("RAZORPAY_KEY_SECRET").ok(),
            std::env::var("RAZORPAY_WEBHOOK_SECRET").ok(),
            std::env::var("RAZORPAY_API_BASE_URL").ok(),
        )?;
        Ok(Self {
            database_url: Redacted::new(raw),
            session_cookie_secure: tls_from_env(),
            bootstrap_token: bootstrap_token_from_env(),
            media_dir: media_dir_from_env(),
            razorpay,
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
            razorpay: None,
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

    /// Optional Razorpay test-mode configuration.
    #[must_use]
    pub fn razorpay(&self) -> Option<&RazorpayConfig> {
        self.razorpay.as_ref()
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
    /// Some `RAZORPAY_*` env vars were set while required ones were missing or empty.
    IncompleteRazorpayConfig,
    /// `RAZORPAY_KEY_ID` did not start with `rzp_test_` (live keys are refused).
    InvalidRazorpayKeyMode,
    /// `RAZORPAY_API_BASE_URL` was not a valid `http`/`https` origin without credentials.
    InvalidRazorpayBaseUrl,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDatabaseUrl => f.write_str("DATABASE_URL is unset"),
            Self::EmptyDatabaseUrl => f.write_str("DATABASE_URL is empty"),
            Self::IncompleteRazorpayConfig => f.write_str(
                "RAZORPAY_KEY_ID, RAZORPAY_KEY_SECRET, and RAZORPAY_WEBHOOK_SECRET must all be set together",
            ),
            Self::InvalidRazorpayKeyMode => {
                f.write_str("RAZORPAY_KEY_ID must start with rzp_test_ (live keys are refused)")
            }
            Self::InvalidRazorpayBaseUrl => {
                f.write_str("RAZORPAY_API_BASE_URL must be a valid http/https URL without credentials")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn razorpay_config_is_optional_when_all_unset() {
        let cfg = RazorpayConfig::from_values(None, None, None, None).unwrap();
        assert!(cfg.is_none());
    }

    #[test]
    fn razorpay_config_rejects_live_key_and_partial_config() {
        let err = RazorpayConfig::from_values(
            Some("rzp_live_abc123".to_owned()),
            Some("secret".to_owned()),
            Some("whsec".to_owned()),
            None,
        )
        .unwrap_err();
        assert_eq!(err, ConfigError::InvalidRazorpayKeyMode);

        let partial = RazorpayConfig::from_values(
            Some("rzp_test_abc123".to_owned()),
            None,
            Some("whsec".to_owned()),
            None,
        )
        .unwrap_err();
        assert_eq!(partial, ConfigError::IncompleteRazorpayConfig);
    }

    #[test]
    fn razorpay_config_accepts_test_key_and_redacts_secrets_in_debug() {
        let cfg = RazorpayConfig::from_values(
            Some("rzp_test_fakekey123".to_owned()),
            Some("super_secret_key_value".to_owned()),
            Some("super_secret_webhook_value".to_owned()),
            Some("http://127.0.0.1:9999/".to_owned()),
        )
        .unwrap()
        .expect("config must be Some");
        assert_eq!(cfg.key_id(), "rzp_test_fakekey123");
        assert_eq!(cfg.api_base_url(), "http://127.0.0.1:9999");

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super_secret_key_value"));
        assert!(!dbg.contains("super_secret_webhook_value"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
