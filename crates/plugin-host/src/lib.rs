//! Versioned plugin ABI, manifest inspection, capability consent, and default-deny Wasm sandbox.

#![forbid(unsafe_code)]

mod wasm;

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

pub use wasm::{
    DEFAULT_FUEL_BUDGET, DEFAULT_MAX_MEMORY_BYTES, DEFAULT_MAX_TABLE_ELEMENTS, ExecutionLimits,
    MAX_JSON_INPUT_BYTES, MAX_JSON_OUTPUT_BYTES, V2_ALLOC_EXPORT, V2_MEMORY_EXPORT,
    V2_VALIDATE_CONFIG_EXPORT,
};

/// Current supported plugin ABI version (zero-argument entrypoint, capability-gated imports).
pub const ABI_VERSION: &str = "ecomrust.plugin.abi/v1";

/// JSON-in, JSON-out plugin ABI version. v2 plugins import nothing and request no capabilities.
pub const ABI_VERSION_V2: &str = "ecomrust.plugin.abi/v2";

/// Maximum length for plugin identifiers and entrypoint names.
const MAX_IDENT_LEN: usize = 64;

/// Maximum length for human-readable plugin names.
const MAX_NAME_LEN: usize = 128;

/// Maximum length for plugin version strings.
const MAX_VERSION_LEN: usize = 32;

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
    /// Notification delivery seam.
    Notification,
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
            Self::Notification => "notification",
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
            "notification" => Some(Self::Notification),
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

    /// Parses a canonical capability wire name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "raw_sql" => Some(Self::RawSql),
            "ambient_network" => Some(Self::AmbientNetwork),
            "http_outbound" => Some(Self::HttpOutbound),
            "read_catalog" => Some(Self::ReadCatalog),
            "read_order" => Some(Self::ReadOrder),
            "emit_audit" => Some(Self::EmitAudit),
            "clock" => Some(Self::Clock),
            _ => None,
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
    /// Exported Wasm entrypoint function name (e.g. `init`).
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
    /// Canonical deduplicated capabilities requested by the plugin.
    pub requested_capabilities: Vec<Capability>,
    /// Whether the artifact checksum matched the manifest.
    pub checksum_verified: bool,
}

/// Explicit operator consent for a plugin installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentGrant {
    /// Staff user ID who granted consent.
    pub consented_by: Uuid,
    /// Capabilities explicitly granted by the operator.
    pub granted: BTreeSet<Capability>,
}

/// Errors produced during plugin inspection, installation, or sandbox enforcement.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginError {
    /// Manifest JSON is malformed or contains unknown fields/capabilities.
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),
    /// Manifest field failed validation.
    #[error("invalid plugin field: {0}")]
    InvalidField(&'static str),
    /// Plugin artifact is not a valid WebAssembly module or fails ABI checks.
    #[error("invalid plugin artifact: {0}")]
    InvalidArtifact(String),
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
    /// Sandboxed Wasm module exhausted its fuel budget.
    #[error("plugin execution exceeded fuel budget")]
    FuelExhausted,
    /// Sandboxed Wasm module exceeded its linear memory or table limits.
    #[error("plugin execution exceeded memory limits: {0}")]
    MemoryLimitExceeded(String),
    /// Sandboxed Wasm module exceeded its epoch timeout.
    #[error("plugin execution timed out")]
    TimeoutExceeded,
    /// Other runtime execution error inside the Wasm sandbox.
    #[error("plugin execution failed: {0}")]
    ExecutionFailed(String),
    /// Consent named a capability the plugin does not request.
    #[error("consent names capability '{0}' that the plugin does not request")]
    UnrequestedConsent(Capability),
    /// JSON input exceeds the host limit for v2 plugins.
    #[error("plugin input exceeds the size limit")]
    InputTooLarge,
    /// JSON output exceeds the host limit for v2 plugins.
    #[error("plugin output exceeds the size limit")]
    OutputTooLarge,
    /// v2 plugin returned a malformed or out-of-bounds output envelope.
    #[error("plugin returned invalid output: {0}")]
    InvalidPluginOutput(String),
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

/// Constant-time equality check over equal-length byte slices.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_IDENT_LEN
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        })
}

fn is_valid_entrypoint(ep: &str) -> bool {
    !ep.is_empty()
        && ep.len() <= MAX_IDENT_LEN
        && ep
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_valid_checksum_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parses and validates a plugin manifest JSON string and verifies the Wasm artifact + checksum.
///
/// # Errors
///
/// Returns [`PluginError::InvalidManifest`], [`PluginError::InvalidField`],
/// [`PluginError::InvalidArtifact`], [`PluginError::AbiMismatch`], or
/// [`PluginError::ChecksumMismatch`].
pub fn inspect_plugin(
    manifest_json: &str,
    artifact_bytes: &[u8],
) -> Result<PluginInspection, PluginError> {
    let manifest: PluginManifest = serde_json::from_str(manifest_json)
        .map_err(|err| PluginError::InvalidManifest(err.to_string()))?;
    inspect_manifest(&manifest, artifact_bytes)
}

/// Validates a parsed [`PluginManifest`] against the host ABI, Wasm binary format, and SHA-256 digest.
///
/// # Errors
///
/// Returns [`PluginError::InvalidField`], [`PluginError::InvalidArtifact`],
/// [`PluginError::AbiMismatch`], or [`PluginError::ChecksumMismatch`].
pub fn inspect_manifest(
    manifest: &PluginManifest,
    artifact_bytes: &[u8],
) -> Result<PluginInspection, PluginError> {
    if !is_valid_plugin_id(&manifest.id) {
        return Err(PluginError::InvalidField("id"));
    }
    let name = manifest.name.trim();
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(PluginError::InvalidField("name"));
    }
    let version = manifest.version.trim();
    if version.is_empty() || version.len() > MAX_VERSION_LEN {
        return Err(PluginError::InvalidField("version"));
    }
    if !is_valid_entrypoint(&manifest.entrypoint) {
        return Err(PluginError::InvalidField("entrypoint"));
    }
    if !is_valid_checksum_hex(&manifest.checksum_sha256) {
        return Err(PluginError::InvalidField("checksum_sha256"));
    }
    if manifest.abi_version != ABI_VERSION && manifest.abi_version != ABI_VERSION_V2 {
        return Err(PluginError::AbiMismatch {
            found: manifest.abi_version.clone(),
            expected: ABI_VERSION_V2,
        });
    }

    let computed = sha256_hex(artifact_bytes);
    if !ct_eq(manifest.checksum_sha256.as_bytes(), computed.as_bytes()) {
        return Err(PluginError::ChecksumMismatch {
            expected: manifest.checksum_sha256.clone(),
            computed,
        });
    }

    wasm::validate_wasm_binary(artifact_bytes)?;
    if manifest.abi_version == ABI_VERSION_V2 {
        if !manifest.requested_capabilities.is_empty() {
            return Err(PluginError::InvalidField("requested_capabilities"));
        }
        wasm::validate_module_v2(artifact_bytes, &manifest.entrypoint)?;
    }

    let dedup_caps: Vec<Capability> = manifest
        .requested_capabilities
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    Ok(PluginInspection {
        id: manifest.id.clone(),
        name: name.to_string(),
        version: version.to_string(),
        kind: manifest.kind,
        abi_version: manifest.abi_version.clone(),
        checksum_sha256: computed,
        requested_capabilities: dedup_caps,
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

    /// Returns the canonical deduplicated set of granted capabilities.
    #[must_use]
    pub fn granted_capabilities(&self) -> &BTreeSet<Capability> {
        &self.granted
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

    /// Compiles and validates that `wasm_bytes` exports `entrypoint` and only imports
    /// host functions explicitly granted in this sandbox.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::CapabilityDenied`] if the module imports an ungranted capability,
    /// or [`PluginError::InvalidArtifact`] if the module is malformed or missing `entrypoint`.
    pub fn validate_module(&self, wasm_bytes: &[u8], entrypoint: &str) -> Result<(), PluginError> {
        wasm::validate_module_for_sandbox(wasm_bytes, entrypoint, &self.granted)
    }

    /// Instantiates and executes `entrypoint` inside a fuel- and memory-bounded Wasmtime store.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::CapabilityDenied`], [`PluginError::InvalidArtifact`],
    /// [`PluginError::FuelExhausted`], [`PluginError::MemoryLimitExceeded`],
    /// [`PluginError::TimeoutExceeded`], or [`PluginError::ExecutionFailed`].
    pub fn execute_entrypoint(
        &self,
        wasm_bytes: &[u8],
        entrypoint: &str,
        limits: ExecutionLimits,
    ) -> Result<i32, PluginError> {
        wasm::execute_module_entrypoint(wasm_bytes, entrypoint, &self.granted, limits)
    }
}

/// Verifies inspection, explicit consent, capability grants, and Wasm module linkability
/// before returning a [`SandboxContext`].
///
/// # Errors
///
/// Returns [`PluginError::ConsentRequired`] if `consent` is `None`,
/// [`PluginError::CapabilityDenied`] if any requested or imported capability is not granted,
/// or any inspection/artifact error from [`inspect_manifest`] / [`SandboxContext::validate_module`].
pub fn authorize_install(
    manifest: &PluginManifest,
    artifact_bytes: &[u8],
    consent: Option<&ConsentGrant>,
) -> Result<(PluginInspection, SandboxContext), PluginError> {
    let inspection = inspect_manifest(manifest, artifact_bytes)?;
    let requested: BTreeSet<Capability> =
        inspection.requested_capabilities.iter().copied().collect();

    // A plugin that requests nothing installs with zero consent, with or without a grant.
    // Any requested capability needs a grant that matches the request exactly.
    if !requested.is_empty() {
        let Some(grant) = consent else {
            return Err(PluginError::ConsentRequired(manifest.id.clone()));
        };
        for &cap in &requested {
            if !grant.granted.contains(&cap) {
                return Err(PluginError::CapabilityDenied(cap));
            }
        }
    }
    if let Some(grant) = consent {
        for &cap in &grant.granted {
            if !requested.contains(&cap) {
                return Err(PluginError::UnrequestedConsent(cap));
            }
        }
    }

    let sandbox = SandboxContext::new(manifest.id.clone(), requested);
    if manifest.abi_version == ABI_VERSION {
        sandbox.validate_module(artifact_bytes, &manifest.entrypoint)?;
    }
    Ok((inspection, sandbox))
}

/// Calls a v2 plugin export with a JSON document and returns the raw JSON output bytes.
///
/// `export` is the compute entrypoint (for example the manifest entrypoint) or
/// [`V2_VALIDATE_CONFIG_EXPORT`]. The plugin is instantiated with no host imports, so it
/// cannot read the database, the network, or the clock.
///
/// # Errors
///
/// Returns [`PluginError::InputTooLarge`], [`PluginError::OutputTooLarge`],
/// [`PluginError::InvalidPluginOutput`], [`PluginError::InvalidArtifact`],
/// [`PluginError::FuelExhausted`], [`PluginError::MemoryLimitExceeded`],
/// [`PluginError::TimeoutExceeded`], or [`PluginError::ExecutionFailed`].
pub fn call_json_v2(wasm_bytes: &[u8], export: &str, input: &[u8]) -> Result<Vec<u8>, PluginError> {
    wasm::call_json_export_v2(wasm_bytes, export, input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_wasm() -> Vec<u8> {
        wat::parse_str(
            r#"(module
                (func (export "init") (result i32)
                    i32.const 42)
            )"#,
        )
        .expect("valid wat")
    }

    fn sample_manifest(bytes: &[u8], caps: Vec<Capability>) -> PluginManifest {
        PluginManifest {
            id: "ecomrust.payment.manual".to_string(),
            name: "Manual Payment".to_string(),
            version: "0.1.0".to_string(),
            kind: PluginKind::Payment,
            abi_version: ABI_VERSION.to_string(),
            checksum_sha256: sha256_hex(bytes),
            requested_capabilities: caps,
            entrypoint: "init".to_string(),
        }
    }

    #[test]
    fn inspect_verifies_abi_checksum_and_wasm_binary() {
        let bytes = minimal_wasm();
        let manifest = sample_manifest(&bytes, vec![Capability::ReadOrder, Capability::ReadOrder]);
        let json = serde_json::to_string(&manifest).unwrap();

        let inspection = inspect_plugin(&json, &bytes).unwrap();
        assert_eq!(inspection.id, "ecomrust.payment.manual");
        assert_eq!(inspection.abi_version, ABI_VERSION);
        assert!(inspection.checksum_verified);
        assert_eq!(
            inspection.requested_capabilities,
            vec![Capability::ReadOrder]
        );
    }

    #[test]
    fn inspect_rejects_abi_mismatch_bad_checksum_and_non_wasm() {
        let bytes = minimal_wasm();
        let mut manifest = sample_manifest(&bytes, vec![]);
        manifest.abi_version = "ecomrust.plugin.abi/v99".to_string();
        assert!(matches!(
            inspect_manifest(&manifest, &bytes),
            Err(PluginError::AbiMismatch { .. })
        ));

        let manifest = sample_manifest(&bytes, vec![]);
        assert!(matches!(
            inspect_manifest(&manifest, b"tampered"),
            Err(PluginError::ChecksumMismatch { .. })
        ));

        let non_wasm = b"not-a-wasm-module";
        let manifest = sample_manifest(non_wasm, vec![]);
        assert!(matches!(
            inspect_manifest(&manifest, non_wasm),
            Err(PluginError::InvalidArtifact(_))
        ));
    }

    #[test]
    fn inspect_rejects_unknown_fields_unknown_capabilities_and_bad_ids() {
        let bytes = minimal_wasm();
        let checksum = sha256_hex(&bytes);
        let unknown_field = format!(
            r#"{{"id":"a","name":"A","version":"0.1.0","kind":"tax","abi_version":"{ABI_VERSION}","checksum_sha256":"{checksum}","requested_capabilities":[],"entrypoint":"init","extra":1}}"#
        );
        assert!(matches!(
            inspect_plugin(&unknown_field, &bytes),
            Err(PluginError::InvalidManifest(_))
        ));

        let unknown_cap = format!(
            r#"{{"id":"a","name":"A","version":"0.1.0","kind":"tax","abi_version":"{ABI_VERSION}","checksum_sha256":"{checksum}","requested_capabilities":["root_shell"],"entrypoint":"init"}}"#
        );
        assert!(matches!(
            inspect_plugin(&unknown_cap, &bytes),
            Err(PluginError::InvalidManifest(_))
        ));

        let mut bad_id = sample_manifest(&bytes, vec![]);
        bad_id.id = "../escape".to_string();
        assert_eq!(
            inspect_manifest(&bad_id, &bytes),
            Err(PluginError::InvalidField("id"))
        );

        let mut bad_ep = sample_manifest(&bytes, vec![]);
        bad_ep.entrypoint = "bad::entry".to_string();
        assert_eq!(
            inspect_manifest(&bad_ep, &bytes),
            Err(PluginError::InvalidField("entrypoint"))
        );
    }

    #[test]
    fn install_requires_consent_and_refuses_ungranted_sql_or_network() {
        let bytes = minimal_wasm();
        let manifest =
            sample_manifest(&bytes, vec![Capability::RawSql, Capability::AmbientNetwork]);

        assert_eq!(
            authorize_install(&manifest, &bytes, None),
            Err(PluginError::ConsentRequired(manifest.id.clone()))
        );

        let partial = ConsentGrant {
            consented_by: Uuid::now_v7(),
            granted: BTreeSet::from([Capability::ReadOrder]),
        };
        assert_eq!(
            authorize_install(&manifest, &bytes, Some(&partial)),
            Err(PluginError::CapabilityDenied(Capability::RawSql))
        );

        let sql_only = ConsentGrant {
            consented_by: Uuid::now_v7(),
            granted: BTreeSet::from([Capability::RawSql]),
        };
        assert_eq!(
            authorize_install(&manifest, &bytes, Some(&sql_only)),
            Err(PluginError::CapabilityDenied(Capability::AmbientNetwork))
        );
    }

    #[test]
    fn sandbox_executes_valid_wasm_and_enforces_default_deny_imports() {
        let bytes = minimal_wasm();
        let manifest = sample_manifest(&bytes, vec![Capability::ReadOrder]);
        let consent = ConsentGrant {
            consented_by: Uuid::now_v7(),
            granted: BTreeSet::from([Capability::ReadOrder]),
        };

        let (_, sandbox) = authorize_install(&manifest, &bytes, Some(&consent)).unwrap();
        assert_eq!(sandbox.require(Capability::ReadOrder), Ok(()));
        assert_eq!(
            sandbox.guard_raw_sql(),
            Err(PluginError::CapabilityDenied(Capability::RawSql))
        );
        assert_eq!(
            sandbox.guard_ambient_network(),
            Err(PluginError::CapabilityDenied(Capability::AmbientNetwork))
        );
        let rc = sandbox
            .execute_entrypoint(&bytes, "init", ExecutionLimits::default())
            .unwrap();
        assert_eq!(rc, 42);

        // Wasm module importing raw_sql is rejected without RawSql grant.
        let sql_wasm = wat::parse_str(
            r#"(module
                (import "ecomrust" "raw_sql_ping" (func $ping (result i32)))
                (func (export "init") (result i32)
                    call $ping)
            )"#,
        )
        .unwrap();
        assert_eq!(
            sandbox.validate_module(&sql_wasm, "init"),
            Err(PluginError::CapabilityDenied(Capability::RawSql))
        );
    }

    #[test]
    fn sandbox_enforces_fuel_and_memory_limits() {
        let sandbox = SandboxContext::new("ecomrust.test.limits", BTreeSet::new());

        let infinite_loop = wat::parse_str(
            r#"(module
                (func (export "init") (result i32)
                    (loop $l (br $l))
                    i32.const 0)
            )"#,
        )
        .unwrap();
        let err = sandbox
            .execute_entrypoint(
                &infinite_loop,
                "init",
                ExecutionLimits {
                    fuel: 1_000,
                    ..ExecutionLimits::default()
                },
            )
            .unwrap_err();
        assert_eq!(err, PluginError::FuelExhausted);

        let memory_hog = wat::parse_str(
            r#"(module
                (memory 512)
                (func (export "init") (result i32)
                    i32.const 0)
            )"#,
        )
        .unwrap();
        let err = sandbox
            .execute_entrypoint(
                &memory_hog,
                "init",
                ExecutionLimits {
                    max_memory_bytes: 64 * 1024,
                    ..ExecutionLimits::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, PluginError::MemoryLimitExceeded(_)));
    }
}
