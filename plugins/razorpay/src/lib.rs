//! Thin Razorpay test-mode payment plugin for ecomrust.
//!
//! Validates non-secret operator configuration (`mode: "test"`). Outbound HTTP calls
//! and HMAC signature verification are performed by the kernel host using secrets
//! from `RAZORPAY_*` environment variables so secrets never enter Wasm memory.

use serde::{Deserialize, Serialize};

/// Non-secret operator configuration for the Razorpay payment plugin.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RazorpayPluginConfig {
    /// Execution mode; only `"test"` is permitted in this release.
    #[serde(default = "default_mode")]
    pub mode: String,
}

fn default_mode() -> String {
    "test".to_owned()
}

/// Validates the non-secret plugin configuration.
///
/// # Errors
///
/// Returns an error message when `mode` is not `"test"` or unknown fields are supplied.
pub fn validate_config(raw: &serde_json::Value) -> Result<RazorpayPluginConfig, String> {
    let cfg: RazorpayPluginConfig =
        serde_json::from_value(raw.clone()).map_err(|e| format!("invalid razorpay config: {e}"))?;
    if cfg.mode != "test" {
        return Err("only mode=\"test\" is permitted in this release".to_owned());
    }
    Ok(cfg)
}

/// ABI v1 no-op entrypoint for plugin-host validation.
#[unsafe(no_mangle)]
pub extern "C" fn ecomrust_razorpay_payment() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_default_and_test_mode() {
        let empty = serde_json::json!({});
        assert_eq!(validate_config(&empty).unwrap().mode, "test");

        let explicit = serde_json::json!({ "mode": "test" });
        assert_eq!(validate_config(&explicit).unwrap().mode, "test");
    }

    #[test]
    fn rejects_live_mode_and_unknown_fields() {
        let live = serde_json::json!({ "mode": "live" });
        assert!(validate_config(&live).is_err());

        let unknown = serde_json::json!({ "mode": "test", "key_secret": "nope" });
        assert!(validate_config(&unknown).is_err());
    }
}
