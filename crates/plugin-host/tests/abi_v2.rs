//! Sandbox tests for the JSON-in, JSON-out ABI v2: zero imports, zero capabilities, and bounded
//! input, output, and execution.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use plugin_host::{
    ABI_VERSION_V2, Capability, ConsentGrant, PluginError, PluginKind, PluginManifest,
    V2_VALIDATE_CONFIG_EXPORT, authorize_install, call_json_v2, inspect_manifest, sha256_hex,
};
use uuid::Uuid;

/// Echo module: returns its input unchanged, validates config as always-ok,
/// and bounds its output to what the test requests via the first 4 input bytes.
const ECHO_WAT: &str = r#"(module
  (memory (export "memory") 1)
  (global $heap (mut i32) (i32.const 1024))
  (data (i32.const 0) "{\"ok\":true}")
  (func (export "alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $len)))
    (local.get $p))
  (func (export "echo") (param $ptr i32) (param $len i32) (result i64)
    (i64.or
      (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
      (i64.extend_i32_u (local.get $len))))
  (func (export "ecomrust_validate_config") (param $ptr i32) (param $len i32) (result i64)
    (i64.or (i64.shl (i64.const 0) (i64.const 32)) (i64.const 11)))
)"#;

/// Oversized output: the compute export claims a 1 MiB result.
const OVERSIZED_WAT: &str = r#"(module
  (memory (export "memory") 17)
  (func (export "alloc") (param i32) (result i32) (i32.const 64))
  (func (export "echo") (param i32) (param i32) (result i64)
    (i64.or (i64.const 0) (i64.const 1048576)))
  (func (export "ecomrust_validate_config") (param i32) (param i32) (result i64)
    (i64.const 0))
)"#;

/// Out-of-bounds output: pointer past the end of memory.
const OOB_WAT: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 64))
  (func (export "echo") (param i32) (param i32) (result i64)
    (i64.or (i64.shl (i64.const 4000000) (i64.const 32)) (i64.const 16)))
  (func (export "ecomrust_validate_config") (param i32) (param i32) (result i64)
    (i64.const 0))
)"#;

/// Infinite loop in the compute export: must stop on the fuel budget, never hang.
const LOOP_WAT: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 64))
  (func (export "echo") (param i32) (param i32) (result i64)
    (loop $spin (br $spin))
    (i64.const 0))
  (func (export "ecomrust_validate_config") (param i32) (param i32) (result i64)
    (i64.const 0))
)"#;

/// Imports a host function: must be refused for v2.
const IMPORTING_WAT: &str = r#"(module
  (import "ecomrust" "clock_now" (func $clock (result i64)))
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "echo") (param i32) (param i32) (result i64) (i64.const 0))
  (func (export "ecomrust_validate_config") (param i32) (param i32) (result i64) (i64.const 0))
)"#;

fn manifest_for(wasm: &[u8], caps: Vec<Capability>) -> PluginManifest {
    PluginManifest {
        id: "ecomrust.tax.test".to_string(),
        name: "Test Tax".to_string(),
        version: "0.1.0".to_string(),
        kind: PluginKind::Tax,
        abi_version: ABI_VERSION_V2.to_string(),
        checksum_sha256: sha256_hex(wasm),
        requested_capabilities: caps,
        entrypoint: "echo".to_string(),
    }
}

#[test]
fn v2_echo_round_trips_json_through_linear_memory() {
    let wasm = wat::parse_str(ECHO_WAT).expect("wat");
    let input = br#"{"hello":"world"}"#;
    let out = call_json_v2(&wasm, "echo", input).expect("echo");
    assert_eq!(out, input);

    let cfg = call_json_v2(&wasm, V2_VALIDATE_CONFIG_EXPORT, b"{}").expect("validate");
    assert_eq!(cfg, br#"{"ok":true}"#);
}

#[test]
fn v2_zero_capability_plugin_installs_with_empty_or_absent_consent() {
    let wasm = wat::parse_str(ECHO_WAT).expect("wat");
    let manifest = manifest_for(&wasm, vec![]);

    let (inspection, sandbox) = authorize_install(&manifest, &wasm, None).expect("no consent");
    assert!(inspection.requested_capabilities.is_empty());
    assert!(sandbox.granted_capabilities().is_empty());

    let empty = ConsentGrant {
        consented_by: Uuid::now_v7(),
        granted: BTreeSet::new(),
    };
    authorize_install(&manifest, &wasm, Some(&empty)).expect("empty consent");
}

#[test]
fn v2_refuses_capability_requests_and_host_imports() {
    let wasm = wat::parse_str(ECHO_WAT).expect("wat");
    let requesting = manifest_for(&wasm, vec![Capability::ReadOrder]);
    assert_eq!(
        inspect_manifest(&requesting, &wasm),
        Err(PluginError::InvalidField("requested_capabilities"))
    );

    let importing_bytes = wat::parse_str(IMPORTING_WAT).expect("wat");
    let importing = manifest_for(&importing_bytes, vec![]);
    let err = inspect_manifest(&importing, &importing_bytes).expect_err("import refused");
    assert!(matches!(err, PluginError::InvalidArtifact(_)), "{err:?}");
}

#[test]
fn consent_naming_an_unrequested_capability_is_refused() {
    let wasm = wat::parse_str(ECHO_WAT).expect("wat");
    let manifest = manifest_for(&wasm, vec![]);
    let extra = ConsentGrant {
        consented_by: Uuid::now_v7(),
        granted: BTreeSet::from([Capability::RawSql]),
    };
    assert_eq!(
        authorize_install(&manifest, &wasm, Some(&extra)).err(),
        Some(PluginError::UnrequestedConsent(Capability::RawSql))
    );
}

#[test]
fn v2_output_size_and_bounds_are_enforced() {
    let oversized = wat::parse_str(OVERSIZED_WAT).expect("wat");
    assert_eq!(
        call_json_v2(&oversized, "echo", b"{}"),
        Err(PluginError::OutputTooLarge)
    );

    let oob = wat::parse_str(OOB_WAT).expect("wat");
    assert!(matches!(
        call_json_v2(&oob, "echo", b"{}"),
        Err(PluginError::InvalidPluginOutput(_))
    ));
}

#[test]
fn v2_input_size_limit_is_enforced_before_execution() {
    let wasm = wat::parse_str(ECHO_WAT).expect("wat");
    let too_big = vec![b' '; plugin_host::MAX_JSON_INPUT_BYTES + 1];
    assert_eq!(
        call_json_v2(&wasm, "echo", &too_big),
        Err(PluginError::InputTooLarge)
    );
}

#[test]
fn v2_infinite_loop_is_stopped_by_the_sandbox_quickly() {
    let wasm = wat::parse_str(LOOP_WAT).expect("wat");
    let started = Instant::now();
    let result = call_json_v2(&wasm, "echo", b"{}");
    assert_eq!(result, Err(PluginError::FuelExhausted));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "bounded execution must return promptly"
    );
}
