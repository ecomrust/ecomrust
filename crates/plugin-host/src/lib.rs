//! Versioned plugin ABI, manifest inspection, capability consent, and default-deny sandbox.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// Current supported plugin ABI version.
pub const ABI_VERSION: &str = "ecomrust.plugin.abi/v1";

/// Seam kind a plugin implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// Payment provider seam.
    Payment,
    /// Fulfillment provider seam.
    Fulfillment,
    /// Tax calculation provider seam.
    Tax,
    /// Authentication identity-proof seam.
    Auth,
}

impl PluginKind {
    /// Returns the canonical wire string for the plugin kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Payment => "payment",
            Self::Fulfillment => "fulfillment",
            Self::Tax => "tax",
            Self::Auth => "auth",
        }
    }

    /// Parses a canonical wire string into a [`PluginKind`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "payment" => Some(Self::Payment),
            "fulfillment" => Some(Self::Fulfillment),
            "tax" => Some(Self::Tax),
            "auth" => Some(Self::Auth),
            _ => None,
        }
    }
}

/// Closed capability catalog that plugins may request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Raw SQL access to the backing store (default-denied).
    RawSql,
    /// Ambient network access (default-denied).
    AmbientNetwork,
    /// Scoped outbound HTTP through host allowlist.
    HttpOutbound,
    /// Read catalog products and variants.
    ReadCatalog,
    /// Read order data.
    ReadOrder,
    /// Emit structured audit metadata.
    EmitAudit,
    /// Read host clock.
    Clock,
}

impl Capability {
    /// Returns the canonical wire name for the capability.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RawSql => "raw_sql",
            Self::AmbientNetwork => "ambient_network",
            Self::HttpOutbound => "http_outbound",
            Self::ReadCatalog => "read_catalog",
            Self::ReadOrder => "read_order",
            Self::EmitAudit => "emit_audit",
            Self::Clock => "clock",
        }
    }

    /// Returns true if this capability is privileged and requires explicit operator grant.
    #[must_use]
    pub const fn is_high_risk(self) -> bool {
        matches!(self, Self::RawSql | Self::AmbientNetwork)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Plugin manifest parsed at inspection and install time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    /// Unique plugin identifier (e.g. `ecomrust.payment.manual`).
    pub id: String,
    /// Human-readable plugin name.
    pub name: String,
    /// Semantic version string.
    pub version: String,
    /// Seam kind implemented by this plugin.
    pub kind: PluginKind,
    /// Target ABI version string; must equal [`ABI_VERSION`].
    pub abi_version: String,
    /// Expected lowercase hex SHA-256 digest of the plugin artifact bytes.
    pub checksum_sha256: String,
    /// Capabilities requested by the plugin.
    pub requested_capabilities: Vec<Capability>,
    /// Entrypoint symbol or module path.
    pub entrypoint: String,
}

/// Result of inspecting a plugin manifest and artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInspection {
    /// Plugin identifier.
    pub id: String,
    /// Plugin display name.
    pub name: String,
    /// Plugin version.
    pub version: String,
    /// Seam kind.
    pub kind: PluginKind,
    /// Verified ABI version.
    pub abi_version: String,
    /// Verified SHA-256 hex digest.
    pub checksum_sha256: String,
    /// Capabilities requested by the plugin.
    pub requested_capabilities: Vec<Capability>,
    /// Whether the artifact checksum matched the manifest.
    pub checksum_verified: bool,
}

/// Explicit operator consent for a plugin installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentGrant {
    /// Staff user ID who granted consent.
    pub consented_by: Uuid,
    /// Capabilities explicitly granted by the operator.
    pub granted: BTreeSet<Capability>,
}

/// Errors produced during plugin inspection, installation, or sandbox enforcement.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PluginError {
    /// Manifest JSON is malformed or contains unknown fields/capabilities.
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),
    /// Manifest field failed validation.
    #[error("invalid plugin field: {0}")]
    InvalidField(&'static str),
    /// Plugin ABI version does not match [`ABI_VERSION`].
    #[error("unsupported plugin abi version '{found}', expected '{expected}'")]
    AbiMismatch {
        /// ABI version declared in the manifest.
        found: String,
        /// ABI version supported by the kernel.
        expected: &'static str,
    },
    /// Artifact SHA-256 digest did not match the manifest checksum.
    #[error("plugin checksum mismatch: expected '{expected}', computed '{computed}'")]
    ChecksumMismatch {
        /// Checksum declared in the manifest.
        expected: String,
        /// Checksum computed from artifact bytes.
        computed: String,
    },
    /// Install was attempted without explicit operator consent.
    #[error("capability consent is required before installing plugin '{0}'")]
    ConsentRequired(String),
    /// A requested or invoked capability was not granted.
    #[error("capability '{0}' is denied by default without an explicit grant")]
    CapabilityDenied(Capability),
}

/// Computes the lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Parses and validates a plugin manifest JSON string and verifies the artifact checksum.
///
/// # Errors
///
/// Returns [`PluginError::InvalidManifest`], [`PluginError::InvalidField`],
/// [`PluginError::AbiMismatch`], or [`PluginError::ChecksumMismatch`].
pub fn inspect_plugin(
    manifest_json: &str,
    artifact_bytes: &[u8],
) -> Result<PluginInspection, PluginError> {
    let manifest: PluginManifest = serde_json::from_str(manifest_json)
        .map_err(|err| PluginError::InvalidManifest(err.to_string()))?;
    inspect_manifest(&manifest, artifact_bytes)
}

/// Validates a parsed [`PluginManifest`] against the host ABI and artifact bytes.
///
/// # Errors
///
/// Returns [`PluginError::InvalidField`], [`PluginError::AbiMismatch`], or
/// [`PluginError::ChecksumMismatch`].
pub fn inspect_manifest(
    manifest: &PluginManifest,
    artifact_bytes: &[u8],
) -> Result<PluginInspection, PluginError> {
    if manifest.id.trim().is_empty() {
        return Err(PluginError::InvalidField("id"));
    }
    if manifest.name.trim().is_empty() {
        return Err(PluginError::InvalidField("name"));
    }
    if manifest.version.trim().is_empty() {
        return Err(PluginError::InvalidField("version"));
    }
    if manifest.entrypoint.trim().is_empty() {
        return Err(PluginError::InvalidField("entrypoint"));
    }
    if manifest.abi_version != ABI_VERSION {
        return Err(PluginError::AbiMismatch {
            found: manifest.abi_version.clone(),
            expected: ABI_VERSION,
        });
    }
    let computed = sha256_hex(artifact_bytes);
    if manifest.checksum_sha256 != computed {
        return Err(PluginError::ChecksumMismatch {
            expected: manifest.checksum_sha256.clone(),
            computed,
        });
    }
    Ok(PluginInspection {
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        kind: manifest.kind,
        abi_version: manifest.abi_version.clone(),
        checksum_sha256: computed,
        requested_capabilities: manifest.requested_capabilities.clone(),
        checksum_verified: true,
    })
}

/// Runtime default-deny sandbox context bound to a plugin's granted capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxContext {
    plugin_id: String,
    granted: BTreeSet<Capability>,
}

impl SandboxContext {
    /// Creates a sandbox context with only the explicitly granted capabilities.
    #[must_use]
    pub fn new(plugin_id: impl Into<String>, granted: BTreeSet<Capability>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            granted,
        }
    }

    /// Returns the plugin identifier.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Checks whether `capability` is granted, failing closed if absent.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::CapabilityDenied`] if `capability` is not in the grant set.
    pub fn require(&self, capability: Capability) -> Result<(), PluginError> {
        if self.granted.contains(&capability) {
            Ok(())
        } else {
            Err(PluginError::CapabilityDenied(capability))
        }
    }

    /// Guard for raw SQL execution; denied by default unless [`Capability::RawSql`] is granted.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::CapabilityDenied`] for [`Capability::RawSql`].
    pub fn guard_raw_sql(&self) -> Result<(), PluginError> {
        self.require(Capability::RawSql)
    }

    /// Guard for ambient network access; denied by default unless [`Capability::AmbientNetwork`] is granted.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::CapabilityDenied`] for [`Capability::AmbientNetwork`].
    pub fn guard_ambient_network(&self) -> Result<(), PluginError> {
        self.require(Capability::AmbientNetwork)
    }
}

/// Verifies inspection, explicit consent, and capability grants before creating a [`SandboxContext`].
///
/// # Errors
///
/// Returns [`PluginError::ConsentRequired`] if `consent` is `None`,
/// [`PluginError::CapabilityDenied`] if any requested capability is not granted,
/// or any inspection error from [`inspect_manifest`].
pub fn authorize_install(
    manifest: &PluginManifest,
    artifact_bytes: &[u8],
    consent: Option<&ConsentGrant>,
) -> Result<(PluginInspection, SandboxContext), PluginError> {
    let inspection = inspect_manifest(manifest, artifact_bytes)?;
    let Some(grant) = consent else {
        return Err(PluginError::ConsentRequired(manifest.id.clone()));
    };
    for &cap in &manifest.requested_capabilities {
        if !grant.granted.contains(&cap) {
            return Err(PluginError::CapabilityDenied(cap));
        }
    }
    let granted: BTreeSet<Capability> = manifest.requested_capabilities.iter().copied().collect();
    let sandbox = SandboxContext::new(manifest.id.clone(), granted);
    Ok((inspection, sandbox))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest(bytes: &[u8], caps: Vec<Capability>) -> PluginManifest {
        PluginManifest {
            id: "ecomrust.payment.manual".to_string(),
            name: "Manual Payment".to_string(),
            version: "0.1.0".to_string(),
            kind: PluginKind::Payment,
            abi_version: ABI_VERSION.to_string(),
            checksum_sha256: sha256_hex(bytes),
            requested_capabilities: caps,
            entrypoint: "manual_payment::init".to_string(),
        }
    }

    #[test]
    fn inspect_verifies_abi_and_checksum() {
        let bytes = b"wasm-component-bytes";
        let manifest = sample_manifest(bytes, vec![Capability::ReadOrder]);
        let json = serde_json::to_string(&manifest).unwrap();

        let inspection = inspect_plugin(&json, bytes).unwrap();
        assert_eq!(inspection.id, "ecomrust.payment.manual");
        assert_eq!(inspection.abi_version, ABI_VERSION);
        assert!(inspection.checksum_verified);
        assert_eq!(inspection.requested_capabilities, vec![Capability::ReadOrder]);
    }

    #[test]
    fn inspect_rejects_abi_mismatch_and_bad_checksum() {
        let bytes = b"wasm-component-bytes";
        let mut manifest = sample_manifest(bytes, vec![]);
        manifest.abi_version = "ecomrust.plugin.abi/v99".to_string();
        assert!(matches!(
            inspect_manifest(&manifest, bytes),
            Err(PluginError::AbiMismatch { .. })
        ));

        let manifest = sample_manifest(bytes, vec![]);
        assert!(matches!(
            inspect_manifest(&manifest, b"tampered"),
            Err(PluginError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn install_requires_consent_and_refuses_ungranted_sql_or_network() {
        let bytes = b"wasm-component-bytes";
        let manifest = sample_manifest(
            bytes,
            vec![Capability::RawSql, Capability::AmbientNetwork],
        );

        assert_eq!(
            authorize_install(&manifest, bytes, None),
            Err(PluginError::ConsentRequired(manifest.id.clone()))
        );

        let partial = ConsentGrant {
            consented_by: Uuid::now_v7(),
            granted: BTreeSet::from([Capability::ReadOrder]),
        };
        assert_eq!(
            authorize_install(&manifest, bytes, Some(&partial)),
            Err(PluginError::CapabilityDenied(Capability::RawSql))
        );

        let sql_only = ConsentGrant {
            consented_by: Uuid::now_v7(),
            granted: BTreeSet::from([Capability::RawSql]),
        };
        assert_eq!(
            authorize_install(&manifest, bytes, Some(&sql_only)),
            Err(PluginError::CapabilityDenied(Capability::AmbientNetwork))
        );
    }

    #[test]
    fn sandbox_denies_raw_sql_and_ambient_network_by_default() {
        let bytes = b"wasm-component-bytes";
        let manifest = sample_manifest(bytes, vec![Capability::ReadOrder]);
        let consent = ConsentGrant {
            consented_by: Uuid::now_v7(),
            granted: BTreeSet::from([Capability::ReadOrder]),
        };

        let (_, sandbox) = authorize_install(&manifest, bytes, Some(&consent)).unwrap();
        assert_eq!(sandbox.require(Capability::ReadOrder), Ok(()));
        assert_eq!(
            sandbox.guard_raw_sql(),
            Err(PluginError::CapabilityDenied(Capability::RawSql))
        );
        assert_eq!(
            sandbox.guard_ambient_network(),
            Err(PluginError::CapabilityDenied(Capability::AmbientNetwork))
        );
    }
}
