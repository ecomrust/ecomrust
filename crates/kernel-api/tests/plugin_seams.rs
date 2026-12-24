//! Real-Postgres tests for the tax seam rules, zero-capability ABI v2 installs, and plugin config.

mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use plugin_host::{ABI_VERSION, ABI_VERSION_V2, sha256_hex};
use serde_json::{Value, json};
use storage_contract::{OrderOutboxPort, StoragePort, StorageTx};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

/// v1 module with a zero-argument entrypoint.
fn v1_wasm() -> Vec<u8> {
    wat::parse_str(r#"(module (func (export "init") (result i32) i32.const 0))"#).expect("wat")
}

/// v2 module whose config validator returns `body` and whose compute export returns nothing.
fn v2_wasm(validator_body: &str) -> Vec<u8> {
    let escaped = validator_body.replace('\\', "\\\\").replace('"', "\\\"");
    let len = validator_body.len();
    let wat = format!(
        r#"(module
          (memory (export "memory") 1)
          (global $heap (mut i32) (i32.const 4096))
          (data (i32.const 0) "{escaped}")
          (func (export "alloc") (param $len i32) (result i32)
            (local $p i32)
            (local.set $p (global.get $heap))
            (global.set $heap (i32.add (global.get $heap) (local.get $len)))
            (local.get $p))
          (func (export "ecomrust_calculate_tax") (param i32) (param i32) (result i64) (i64.const 0))
          (func (export "compute") (param i32) (param i32) (result i64) (i64.const 0))
          (func (export "ecomrust_validate_config") (param i32) (param i32) (result i64)
            (i64.or (i64.shl (i64.const 0) (i64.const 32)) (i64.const {len})))
        )"#
    );
    wat::parse_str(&wat).expect("v2 wat")
}

fn accepting_v2() -> Vec<u8> {
    v2_wasm(r#"{"ok":true}"#)
}

fn rejecting_v2() -> Vec<u8> {
    v2_wasm(r#"{"ok":false,"error":"hsn rate out of range"}"#)
}

fn manifest(
    id: &str,
    kind: &str,
    abi: &str,
    entrypoint: &str,
    wasm: &[u8],
    caps: Vec<&str>,
) -> Value {
    json!({
        "id": id,
        "name": id,
        "version": "0.1.0",
        "kind": kind,
        "abi_version": abi,
        "checksum_sha256": sha256_hex(wasm),
        "requested_capabilities": caps,
        "entrypoint": entrypoint,
    })
}

async fn headquarters(store: &storage_postgres::PgStore) -> String {
    let address = format!("hq-seams-{}@example.test", Uuid::now_v7().simple());
    let opened = oneshot_bootstrap(
        store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": ["plugin.read", "plugin.manage"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(opened.status, 201, "headquarters account");
    let login = oneshot(
        store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204, "login");
    session_cookie(login.set_cookie.as_deref().expect("cookie"))
}

async fn install(
    store: &storage_postgres::PgStore,
    cookie: &str,
    manifest: &Value,
    wasm: &[u8],
    consent: Option<Value>,
) -> common::Call {
    let mut payload = json!({
        "manifest": manifest,
        "artifact_base64": BASE64_STANDARD.encode(wasm),
    });
    if let Some(consent) = consent {
        payload["consent_granted"] = consent;
    }
    oneshot(
        store,
        "POST",
        "/v1/plugins/install",
        Some(cookie),
        Some(&payload.to_string()),
    )
    .await
}

#[tokio::test]
async fn tax_seam_accepts_one_zero_capability_v2_plugin_and_refuses_the_rest() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let wasm = accepting_v2();

    // Zero-capability v2 tax plugin installs with no consent field at all (GST-10 install path).
    let tax_a = manifest(
        "ecomrust.tax.a",
        "tax",
        ABI_VERSION_V2,
        "ecomrust_calculate_tax",
        &wasm,
        vec![],
    );
    let first = install(&store, &cookie, &tax_a, &wasm, None).await;
    assert_eq!(first.status, 201, "zero-capability tax install");

    // Second tax plugin is refused with 409 (PLUG-03).
    let tax_b = manifest(
        "ecomrust.tax.b",
        "tax",
        ABI_VERSION_V2,
        "ecomrust_calculate_tax",
        &wasm,
        vec![],
    );
    let second = install(&store, &cookie, &tax_b, &wasm, None).await;
    assert_eq!(second.status, 409, "second tax plugin");

    // A tax plugin on ABI v1 is refused with 422 (tax plugins compute through the v2 JSON ABI).
    let v1 = v1_wasm();
    let legacy_tax = manifest(
        "ecomrust.tax.legacy",
        "tax",
        ABI_VERSION,
        "init",
        &v1,
        vec![],
    );
    let v1_tax = install(&store, &cookie, &legacy_tax, &v1, Some(json!([]))).await;
    assert_eq!(v1_tax.status, 422, "v1 tax plugin");

    // Consent naming a capability the plugin never requested is refused with 403.
    let payment = manifest(
        "ecomrust.payment.x",
        "payment",
        ABI_VERSION,
        "init",
        &v1,
        vec![],
    );
    let extra_consent = install(&store, &cookie, &payment, &v1, Some(json!(["raw_sql"]))).await;
    assert_eq!(extra_consent.status, 403, "unrequested consent");

    let listed = oneshot(&store, "GET", "/v1/plugins", Some(&cookie), None).await;
    let rows: Value = serde_json::from_slice(&listed.body).expect("json");
    let ids: Vec<&str> = rows
        .as_array()
        .expect("array")
        .iter()
        .map(|row| row["id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        vec!["ecomrust.tax.a"],
        "only the first tax plugin persists"
    );
}

#[tokio::test]
async fn plugin_config_is_validated_by_the_plugin_before_it_is_stored() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;

    let accepting = accepting_v2();
    let ok_manifest = manifest(
        "ecomrust.tax.cfg",
        "tax",
        ABI_VERSION_V2,
        "ecomrust_calculate_tax",
        &accepting,
        vec![],
    );
    assert_eq!(
        install(&store, &cookie, &ok_manifest, &accepting, None)
            .await
            .status,
        201
    );

    // Default config is an empty object.
    let initial = oneshot(
        &store,
        "GET",
        "/v1/plugins/ecomrust.tax.cfg/config",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(initial.status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&initial.body).unwrap()["config"],
        json!({})
    );

    let config =
        json!({"hsn_rates": {"6109": 500}, "union_territories_without_legislature": ["04"]});
    let put = oneshot(
        &store,
        "PUT",
        "/v1/plugins/ecomrust.tax.cfg/config",
        Some(&cookie),
        Some(&json!({ "config": config }).to_string()),
    )
    .await;
    assert_eq!(put.status, 200, "accepted config");

    let read_back = oneshot(
        &store,
        "GET",
        "/v1/plugins/ecomrust.tax.cfg/config",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&read_back.body).unwrap()["config"],
        config
    );

    // A second plugin whose validator rejects every config: the store must stay unchanged.
    let rejecting = rejecting_v2();
    let strict = manifest(
        "ecomrust.payment.strict",
        "payment",
        ABI_VERSION_V2,
        "ecomrust_calculate_tax",
        &rejecting,
        vec![],
    );
    assert_eq!(
        install(&store, &cookie, &strict, &rejecting, None)
            .await
            .status,
        201
    );
    let refused = oneshot(
        &store,
        "PUT",
        "/v1/plugins/ecomrust.payment.strict/config",
        Some(&cookie),
        Some(&json!({ "config": {"hsn_rates": {"6109": 99999}} }).to_string()),
    )
    .await;
    assert_eq!(refused.status, 422, "rejected config");
    let refused_body: Value = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(refused_body["error"], "hsn rate out of range");
    let still_default = oneshot(
        &store,
        "GET",
        "/v1/plugins/ecomrust.payment.strict/config",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&still_default.body).unwrap()["config"],
        json!({})
    );

    // ABI v1 plugins do not accept configuration.
    let v1 = v1_wasm();
    let legacy = manifest(
        "ecomrust.payment.legacy",
        "payment",
        ABI_VERSION,
        "init",
        &v1,
        vec![],
    );
    assert_eq!(
        install(&store, &cookie, &legacy, &v1, Some(json!([])))
            .await
            .status,
        201
    );
    let v1_put = oneshot(
        &store,
        "PUT",
        "/v1/plugins/ecomrust.payment.legacy/config",
        Some(&cookie),
        Some(&json!({ "config": {} }).to_string()),
    )
    .await;
    assert_eq!(v1_put.status, 422, "v1 plugin config");

    // Unknown plugin is 404 on both verbs.
    assert_eq!(
        oneshot(
            &store,
            "GET",
            "/v1/plugins/ecomrust.missing/config",
            Some(&cookie),
            None
        )
        .await
        .status,
        404
    );
    assert_eq!(
        oneshot(
            &store,
            "PUT",
            "/v1/plugins/ecomrust.missing/config",
            Some(&cookie),
            Some(&json!({ "config": {} }).to_string()),
        )
        .await
        .status,
        404
    );

    // Accepted config writes an audit row.
    let mut tx = store.begin().await.expect("begin");
    let audits = tx.list_audit_records(100).await.expect("audits");
    tx.commit().await.expect("commit");
    assert!(
        audits
            .iter()
            .any(|a| a.action == "plugin.config_update" && a.subject == "plugin:ecomrust.tax.cfg"),
        "accepted config must be audited"
    );
}

#[tokio::test]
async fn tax_swap_replaces_the_single_tax_plugin() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let wasm = accepting_v2();

    let original = manifest(
        "ecomrust.tax.old",
        "tax",
        ABI_VERSION_V2,
        "ecomrust_calculate_tax",
        &wasm,
        vec![],
    );
    assert_eq!(
        install(&store, &cookie, &original, &wasm, None)
            .await
            .status,
        201
    );

    let replacement = manifest(
        "ecomrust.tax.new",
        "tax",
        ABI_VERSION_V2,
        "ecomrust_calculate_tax",
        &wasm,
        vec![],
    );
    let swapped = oneshot(
        &store,
        "POST",
        "/v1/plugins/swap",
        Some(&cookie),
        Some(
            &json!({
                "replace_id": "ecomrust.tax.old",
                "manifest": replacement,
                "artifact_base64": BASE64_STANDARD.encode(&wasm),
                "consent_granted": []
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(swapped.status, 200, "swap tax plugin");

    let listed = oneshot(&store, "GET", "/v1/plugins", Some(&cookie), None).await;
    let rows: Value = serde_json::from_slice(&listed.body).expect("json");
    let ids: Vec<&str> = rows
        .as_array()
        .expect("array")
        .iter()
        .map(|row| row["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["ecomrust.tax.new"]);
}
