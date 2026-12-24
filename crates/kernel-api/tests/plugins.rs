//! Integration tests for plugin inspection, Wasm artifact verification, capability consent,
//! HQ RBAC enforcement, audit emission, and durable installation.

mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use plugin_host::{ABI_VERSION, sha256_hex};
use serde_json::{Value, json};
use storage_contract::{OrderOutboxPort, PluginPort, StoragePort, StorageTx};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

fn valid_wasm_bytes() -> Vec<u8> {
    wat::parse_str(
        r#"(module
            (func (export "init") (result i32)
                i32.const 0)
        )"#,
    )
    .expect("valid wat")
}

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

async fn vendor_staff(store: &storage_postgres::PgStore, hq_cookie: &str) -> String {
    let slug = format!("v-plug-{}", Uuid::now_v7().simple());
    let created = oneshot(
        store,
        "POST",
        "/v1/vendors",
        Some(hq_cookie),
        Some(&json!({"slug": slug, "name": "Vendor Plug"}).to_string()),
    )
    .await;
    assert_eq!(created.status, 201, "create vendor");
    let vendor_id = serde_json::from_slice::<Value>(&created.body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let address = format!("vendor-plug-{}@example.test", Uuid::now_v7().simple());
    let opened = oneshot(
        store,
        "POST",
        &format!("/v1/vendors/{vendor_id}/employees"),
        Some(hq_cookie),
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "vendor",
                "permissions": ["plugin.read", "plugin.manage"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(opened.status, 201, "vendor employee");

    let login = oneshot(
        store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204, "vendor login");
    session_cookie(login.set_cookie.as_deref().expect("cookie"))
}

#[tokio::test]
async fn inspect_and_install_enforce_abi_checksum_wasm_consent_conflict_and_audit() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["plugin.read", "plugin.manage"]).await;

    let wasm = valid_wasm_bytes();
    let artifact_b64 = BASE64_STANDARD.encode(&wasm);
    let checksum = sha256_hex(&wasm);
    let manifest = json!({
        "id": "ecomrust.fulfillment.manual",
        "name": "Manual Fulfillment",
        "version": "0.1.0",
        "kind": "fulfillment",
        "abi_version": ABI_VERSION,
        "checksum_sha256": checksum,
        "requested_capabilities": ["read_order", "raw_sql", "ambient_network", "read_order"],
        "entrypoint": "init"
    });

    // 1. Inspect succeeds and reports ABI, checksum, and deduplicated capabilities (PLUG-02)
    let inspected = oneshot(
        &store,
        "POST",
        "/v1/plugins/inspect",
        Some(&cookie),
        Some(&json!({ "manifest": manifest, "artifact_base64": artifact_b64 }).to_string()),
    )
    .await;
    assert_eq!(inspected.status, 200);
    let body: Value = serde_json::from_slice(&inspected.body).expect("json");
    assert_eq!(body["checksum_verified"], true);
    assert_eq!(body["checksum_sha256"], checksum);
    assert_eq!(body["abi_version"], ABI_VERSION);
    assert_eq!(
        body["requested_capabilities"].as_array().unwrap().len(),
        3,
        "requested capabilities should be deduplicated"
    );

    // 1b. Inspect fails closed with 400 on ABI mismatch, checksum mismatch, non-Wasm, or bad base64
    let mut bad_abi = manifest.clone();
    bad_abi["abi_version"] = json!("ecomrust.plugin.abi/v99");
    let res_abi = oneshot(
        &store,
        "POST",
        "/v1/plugins/inspect",
        Some(&cookie),
        Some(&json!({ "manifest": bad_abi, "artifact_base64": artifact_b64 }).to_string()),
    )
    .await;
    assert_eq!(res_abi.status, 400);

    let res_tampered = oneshot(
        &store,
        "POST",
        "/v1/plugins/inspect",
        Some(&cookie),
        Some(
            &json!({
                "manifest": manifest,
                "artifact_base64": BASE64_STANDARD.encode(b"tampered")
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res_tampered.status, 400);

    let non_wasm = b"not-a-wasm-binary";
    let mut non_wasm_manifest = manifest.clone();
    non_wasm_manifest["checksum_sha256"] = json!(sha256_hex(non_wasm));
    let res_non_wasm = oneshot(
        &store,
        "POST",
        "/v1/plugins/inspect",
        Some(&cookie),
        Some(
            &json!({
                "manifest": non_wasm_manifest,
                "artifact_base64": BASE64_STANDARD.encode(non_wasm)
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res_non_wasm.status, 400);

    let res_bad_b64 = oneshot(
        &store,
        "POST",
        "/v1/plugins/inspect",
        Some(&cookie),
        Some(&json!({ "manifest": manifest, "artifact_base64": "!!!not-base64!!!" }).to_string()),
    )
    .await;
    assert_eq!(res_bad_b64.status, 400);

    // 2. Install without consent is refused with 403 and leaves table empty (PLUG-03)
    let no_consent = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(&json!({ "manifest": manifest, "artifact_base64": artifact_b64 }).to_string()),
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
                "artifact_base64": artifact_b64,
                "consent_granted": ["read_order"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(partial_consent.status, 403);

    let listed_before = oneshot(&store, "GET", "/v1/plugins", Some(&cookie), None).await;
    assert_eq!(listed_before.status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&listed_before.body)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0,
        "refused installs must not persist"
    );

    // 4. Install with explicit consent for all requested capabilities persists durably
    let full_consent = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(
            &json!({
                "manifest": manifest,
                "artifact_base64": artifact_b64,
                "consent_granted": ["read_order", "raw_sql", "ambient_network"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(full_consent.status, 201);

    // 4b. Duplicate install of the same plugin id returns 409 Conflict
    let dup = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(
            &json!({
                "manifest": manifest,
                "artifact_base64": artifact_b64,
                "consent_granted": ["read_order", "raw_sql", "ambient_network"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(dup.status, 409);

    // 5. GET /v1/plugins returns the durably installed plugin
    let listed = oneshot(&store, "GET", "/v1/plugins", Some(&cookie), None).await;
    assert_eq!(listed.status, 200);
    let rows: Value = serde_json::from_slice(&listed.body).expect("json");
    assert_eq!(rows.as_array().expect("array").len(), 1);
    assert_eq!(rows[0]["id"], "ecomrust.fulfillment.manual");
    assert_eq!(rows[0]["granted_capabilities"].as_array().unwrap().len(), 3);

    // 6. Verify PluginPort find/delete and audit rows (plugin.install + plugin.install_denied)
    let mut tx = store.begin().await.expect("begin");
    let found = tx
        .find_installed_plugin("ecomrust.fulfillment.manual")
        .await
        .expect("find")
        .expect("plugin row");
    assert_eq!(found.artifact_bytes, wasm);
    assert_eq!(found.checksum_sha256, checksum);

    let audits = tx.list_audit_records(50).await.expect("audits");
    assert!(
        audits
            .iter()
            .any(|a| a.action == "plugin.install"
                && a.subject == "plugin:ecomrust.fulfillment.manual"),
        "plugin.install audit row must be recorded"
    );

    assert!(
        audits.iter().any(|a| {
            a.action == "plugin.install_denied" && a.subject == "plugin:ecomrust.fulfillment.manual"
        }),
        "refused installs must be audited"
    );

    assert!(
        tx.delete_installed_plugin("ecomrust.fulfillment.manual")
            .await
            .expect("delete")
    );
    assert!(
        tx.find_installed_plugin("ecomrust.fulfillment.manual")
            .await
            .expect("find after delete")
            .is_none()
    );
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn plugin_routes_enforce_401_and_hq_403_rbac_matrix_with_audit() {
    let (store, _schema) = migrated_store().await;
    let hq_admin = headquarters(
        &store,
        &["vendor.create", "vendor_employee.create", "plugin.read"],
    )
    .await;
    let vendor_cookie = vendor_staff(&store, &hq_admin).await;

    let wasm = valid_wasm_bytes();
    let artifact_b64 = BASE64_STANDARD.encode(&wasm);
    let manifest = json!({
        "id": "ecomrust.payment.manual",
        "name": "Manual Payment",
        "version": "0.1.0",
        "kind": "payment",
        "abi_version": ABI_VERSION,
        "checksum_sha256": sha256_hex(&wasm),
        "requested_capabilities": [],
        "entrypoint": "init"
    });
    let inspect_payload =
        json!({ "manifest": manifest, "artifact_base64": artifact_b64 }).to_string();
    let install_payload = json!({
        "manifest": manifest,
        "artifact_base64": artifact_b64,
        "consent_granted": []
    })
    .to_string();

    // Missing cookie -> 401 across all plugin routes
    assert_eq!(
        oneshot(&store, "GET", "/v1/plugins", None, None)
            .await
            .status,
        401
    );
    assert_eq!(
        oneshot(
            &store,
            "POST",
            "/v1/plugins/inspect",
            None,
            Some(&inspect_payload)
        )
        .await
        .status,
        401
    );
    assert_eq!(
        oneshot(
            &store,
            "POST",
            "/v1/plugins/install",
            None,
            Some(&install_payload)
        )
        .await
        .status,
        401
    );

    // Invalid cookie -> 401
    assert_eq!(
        oneshot(
            &store,
            "GET",
            "/v1/plugins",
            Some("ecomrust_session=bogus"),
            None
        )
        .await
        .status,
        401
    );

    // Vendor-scoped user -> 403 across all HQ plugin routes
    assert_eq!(
        oneshot(&store, "GET", "/v1/plugins", Some(&vendor_cookie), None)
            .await
            .status,
        403
    );
    assert_eq!(
        oneshot(
            &store,
            "POST",
            "/v1/plugins/inspect",
            Some(&vendor_cookie),
            Some(&inspect_payload)
        )
        .await
        .status,
        403
    );
    assert_eq!(
        oneshot(
            &store,
            "POST",
            "/v1/plugins/install",
            Some(&vendor_cookie),
            Some(&install_payload)
        )
        .await
        .status,
        403
    );

    // HQ user with only plugin.read -> 403 on install
    assert_eq!(
        oneshot(
            &store,
            "POST",
            "/v1/plugins/install",
            Some(&hq_admin),
            Some(&install_payload)
        )
        .await
        .status,
        403
    );

    // Verify rbac.deny audit entries were recorded
    let mut tx = store.begin().await.expect("begin");
    let audits = tx.list_audit_records(50).await.expect("audits");
    tx.commit().await.expect("commit");
    let deny_count = audits.iter().filter(|a| a.action == "rbac.deny").count();
    assert!(
        deny_count >= 4,
        "expected rbac.deny audit entries for denied plugin calls"
    );
}
