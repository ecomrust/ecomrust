//! Integration tests for plugin inspection, capability consent, and durable installation.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use plugin_host::{ABI_VERSION, sha256_hex};
use serde_json::{Value, json};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = format!("hq-plugins-{}@example.test", Uuid::now_v7().simple());
    let opened = oneshot_bootstrap(
        store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": permissions,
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

#[tokio::test]
async fn inspect_and_install_enforce_abi_checksum_consent_and_default_deny() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["plugin.read", "plugin.manage"]).await;

    let artifact = "ecomrust-manual-tax-v1";
    let checksum = sha256_hex(artifact.as_bytes());
    let manifest = json!({
        "id": "ecomrust.tax.manual",
        "name": "Manual Tax",
        "version": "0.1.0",
        "kind": "tax",
        "abi_version": ABI_VERSION,
        "checksum_sha256": checksum,
        "requested_capabilities": ["read_order", "raw_sql", "ambient_network"],
        "entrypoint": "manual_tax::init"
    });

    // 1. Inspect succeeds and reports ABI, checksum, and requested capabilities (PLUG-02)
    let inspected = oneshot(
        &store,
        "POST",
        "/v1/plugins/inspect",
        Some(&cookie),
        Some(&json!({ "manifest": manifest, "artifact_utf8": artifact }).to_string()),
    )
    .await;
    assert_eq!(inspected.status, 200);
    let body: Value = serde_json::from_slice(&inspected.body).expect("json");
    assert_eq!(body["checksum_verified"], true);
    assert_eq!(body["abi_version"], ABI_VERSION);

    // 2. Install without consent is refused with 403 (PLUG-03)
    let no_consent = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(&json!({ "manifest": manifest, "artifact_utf8": artifact }).to_string()),
    )
    .await;
    assert_eq!(no_consent.status, 403);

    // 3. Install without raw_sql / ambient_network grant is refused with 403 (PLUG-03)
    let partial_consent = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(
            &json!({
                "manifest": manifest,
                "artifact_utf8": artifact,
                "consent_granted": ["read_order"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(partial_consent.status, 403);

    // 4. Install with explicit consent for all requested capabilities persists durably
    let full_consent = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(
            &json!({
                "manifest": manifest,
                "artifact_utf8": artifact,
                "consent_granted": ["read_order", "raw_sql", "ambient_network"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(full_consent.status, 201);

    // 5. GET /v1/plugins returns the durably installed plugin
    let listed = oneshot(&store, "GET", "/v1/plugins", Some(&cookie), None).await;
    assert_eq!(listed.status, 200);
    let rows: Value = serde_json::from_slice(&listed.body).expect("json");
    assert_eq!(rows.as_array().expect("array").len(), 1);
    assert_eq!(rows[0]["id"], "ecomrust.tax.manual");
}
