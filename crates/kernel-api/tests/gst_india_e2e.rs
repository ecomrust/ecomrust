//! End-to-end real-Postgres test for the compiled India GST Wasm plugin (`gst-india`).

mod common;

use base64::Engine as _;
use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use storage_contract::{OrderOutboxPort, StoragePort, StorageTx};
use uuid::Uuid;

async fn headquarters(store: &storage_postgres::PgStore) -> String {
    let bootstrap = oneshot_bootstrap(
        store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": "gst-hq@example.test",
                "password": "correct-horse-battery-staple",
                "scope": "hq",
                "permissions": [
                    "plugin.read",
                    "plugin.manage",
                    "catalog.write",
                    "inventory.manage",
                    "vendor.create",
                    "order.write"
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(bootstrap.status, 201);
    let login = oneshot(
        store,
        "POST",
        "/v1/session",
        None,
        Some(
            &json!({
                "email": "gst-hq@example.test",
                "password": "correct-horse-battery-staple"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(login.status, 204);
    session_cookie(login.set_cookie.as_deref().expect("set-cookie"))
}

fn load_gst_wasm() -> Vec<u8> {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let wasm_path = workspace_root.join("target/wasm32-unknown-unknown/release/gst_india.wasm");
    std::fs::read(&wasm_path).unwrap_or_else(|err| {
        panic!(
            "missing compiled gst_india.wasm at {} ({err}); run `cargo build -p gst-india --target wasm32-unknown-unknown --release`",
            wasm_path.display()
        )
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn india_gst_wasm_plugin_installs_configures_and_taxes_guest_checkouts() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store).await;

    let wasm = load_gst_wasm();
    let checksum = sha256_hex(&wasm);
    let artifact_base64 = base64::engine::general_purpose::STANDARD.encode(&wasm);

    // 1. Install zero-capability ABI v2 India GST plugin.
    let install = oneshot(
        &store,
        "POST",
        "/v1/plugins/install",
        Some(&cookie),
        Some(
            &json!({
                "manifest": {
                    "id": "ecomrust.tax.india-gst",
                    "name": "India GST",
                    "version": "0.1.0",
                    "kind": "tax",
                    "abi_version": "ecomrust.plugin.abi/v2",
                    "checksum_sha256": checksum,
                    "entrypoint": "ecomrust_calculate_tax",
                    "requested_capabilities": []
                },
                "artifact_base64": artifact_base64
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        install.status,
        201,
        "install failed: {}",
        String::from_utf8_lossy(&install.body)
    );

    // 2. Reject invalid config (non-numeric HSN) with 422.
    let bad_cfg = oneshot(
        &store,
        "PUT",
        "/v1/plugins/ecomrust.tax.india-gst/config",
        Some(&cookie),
        Some(&json!({ "config": { "hsn_rates": { "BAD": 1200 } } }).to_string()),
    )
    .await;
    assert_eq!(bad_cfg.status, 422);

    // 3. Store valid GST HSN config.
    let good_cfg = oneshot(
        &store,
        "PUT",
        "/v1/plugins/ecomrust.tax.india-gst/config",
        Some(&cookie),
        Some(
            &json!({
                "config": {
                    "hsn_rates": { "6109": 1200 },
                    "union_territories_without_legislature": ["04"]
                }
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(good_cfg.status, 200);

    // 4. Create vendor, Maharashtra warehouse ("27"), product (HSN "6109", ₹10.00 = 1000 paise), and stock.
    let vendor_res = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&cookie),
        Some(&json!({ "name": "Mumbai Apparel" }).to_string()),
    )
    .await;
    assert_eq!(vendor_res.status, 201);
    let vendor_id: Uuid = serde_json::from_slice::<Value>(&vendor_res.body).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let wh_res = oneshot(
        &store,
        "POST",
        "/v1/catalog/warehouses",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "code": "BOM-01",
                "name": "Mumbai Hub",
                "state_code": "27"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(wh_res.status, 201);
    let wh_id: Uuid = serde_json::from_slice::<Value>(&wh_res.body).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let prod_res = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": "TEE-6109",
                "title": "Cotton Tee",
                "currency": "INR",
                "price_minor": 1000,
                "tax_code": "6109"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(prod_res.status, 201);
    let prod_id: Uuid = serde_json::from_slice::<Value>(&prod_res.body).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let inv_res = oneshot(
        &store,
        "PUT",
        &format!("/v1/inventory/{wh_id}/{prod_id}"),
        Some(&cookie),
        Some(&json!({ "on_hand": 10 }).to_string()),
    )
    .await;
    assert_eq!(inv_res.status, 200);

    // 5. Intra-state guest checkout (MH "27" -> MH "27"): 12% = 120 paise (CGST 60 + SGST 60).
    let intra = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "shopper@example.test",
                "idempotency_key": "gst-intra-1",
                "ship_to_state_code": "27",
                "lines": [{ "product_id": prod_id, "quantity": 1 }]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        intra.status,
        201,
        "intra checkout failed: {}",
        String::from_utf8_lossy(&intra.body)
    );
    let intra_json: Value = serde_json::from_slice(&intra.body).unwrap();
    assert_eq!(intra_json["subtotal_minor"], 1000);
    assert_eq!(intra_json["tax_minor"], 120);
    assert_eq!(intra_json["total_minor"], 1120);
    assert_eq!(intra_json["ship_to_state_code"], "27");
    assert_eq!(intra_json["tax_provider"], "ecomrust.tax.india-gst");
    assert_eq!(intra_json["lines"][0]["cgst_minor"], 60);
    assert_eq!(intra_json["lines"][0]["sgst_minor"], 60);
    assert_eq!(intra_json["lines"][0]["hsn_code"], "6109");
    assert_eq!(intra_json["lines"][0]["tax_rate_bps"], 1200);
    let intra_order_id: Uuid = intra_json["id"].as_str().unwrap().parse().unwrap();

    // Verify per-line CGST/SGST snapshot persisted in Postgres.
    let mut tx = store.begin().await.expect("begin");
    let lines = tx.list_order_lines(intra_order_id).await.expect("lines");
    tx.commit().await.expect("commit");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].cgst_minor, 60);
    assert_eq!(lines[0].sgst_minor, 60);
    assert_eq!(lines[0].utgst_minor, 0);
    assert_eq!(lines[0].igst_minor, 0);
    assert_eq!(lines[0].hsn_code.as_deref(), Some("6109"));
    assert_eq!(lines[0].tax_rate_bps, 1200);
    assert_eq!(
        lines[0].tax_provider.as_deref(),
        Some("ecomrust.tax.india-gst")
    );

    // 6. Inter-state guest checkout (MH "27" -> KA "29"): 12% IGST = 120 paise.
    let inter = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "shopper@example.test",
                "idempotency_key": "gst-inter-1",
                "ship_to_state_code": "29",
                "lines": [{ "product_id": prod_id, "quantity": 1 }]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(inter.status, 201);
    let inter_json: Value = serde_json::from_slice(&inter.body).unwrap();
    let inter_order_id: Uuid = inter_json["id"].as_str().unwrap().parse().unwrap();
    let mut tx = store.begin().await.expect("begin");
    let lines = tx.list_order_lines(inter_order_id).await.expect("lines");
    tx.commit().await.expect("commit");
    assert_eq!(lines[0].igst_minor, 120);
    assert_eq!(lines[0].cgst_minor, 0);
    assert_eq!(lines[0].sgst_minor, 0);

    // 7. Fail closed (422) when ship_to_state_code is missing.
    let missing_state = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "shopper@example.test",
                "idempotency_key": "gst-missing-state-1",
                "lines": [{ "product_id": prod_id, "quantity": 1 }]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(missing_state.status, 422);

    // 8. Applying a promotion to a pending GST order recalculates GST on post-discount value
    //    and updates per-line snapshots (never falls back to manual 10% tax).
    let promo = oneshot(
        &store,
        "POST",
        "/v1/promotions",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "code": "SAVE10",
                "kind": "percent_bps",
                "value": 1000
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        promo.status,
        201,
        "promo create failed: {}",
        String::from_utf8_lossy(&promo.body)
    );
    let applied = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{intra_order_id}/promotion"),
        Some(&cookie),
        Some(&json!({ "code": "SAVE10" }).to_string()),
    )
    .await;
    assert_eq!(
        applied.status,
        200,
        "apply promo failed: {}",
        String::from_utf8_lossy(&applied.body)
    );
    let applied_json: Value = serde_json::from_slice(&applied.body).unwrap();
    // 1000 subtotal - 100 discount = 900 taxable; 12% GST = 108 (54 CGST + 54 SGST); total = 1008.
    assert_eq!(applied_json["discount_minor"], 100);
    assert_eq!(applied_json["tax_minor"], 108);
    assert_eq!(applied_json["total_minor"], 1008);
    let mut tx = store.begin().await.expect("begin");
    let updated_lines = tx.list_order_lines(intra_order_id).await.expect("lines");
    tx.commit().await.expect("commit");
    assert_eq!(updated_lines[0].discount_minor, 100);
    assert_eq!(updated_lines[0].tax_minor, 108);
    assert_eq!(updated_lines[0].cgst_minor, 54);
    assert_eq!(updated_lines[0].sgst_minor, 54);
    assert_eq!(
        updated_lines[0].tax_provider.as_deref(),
        Some("ecomrust.tax.india-gst")
    );

    // 9. Draft orders also route through the single tax seam (fail closed without state,
    //    succeed and persist snapshots with ship_to_state_code).
    let draft_no_state = oneshot(
        &store,
        "POST",
        "/v1/order-drafts",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "idempotency_key": "gst-draft-nostate"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(draft_no_state.status, 201);
    let draft_ns_id: Uuid = serde_json::from_slice::<Value>(&draft_no_state.body).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let put_ns = oneshot(
        &store,
        "PUT",
        &format!("/v1/order-drafts/{draft_ns_id}"),
        Some(&cookie),
        Some(
            &json!({
                "lines": [{ "product_id": prod_id, "warehouse_id": wh_id, "quantity": 1 }]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(put_ns.status, 422);

    let draft_ok = oneshot(
        &store,
        "POST",
        "/v1/order-drafts",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "idempotency_key": "gst-draft-ok",
                "ship_to_state_code": "27"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(draft_ok.status, 201);
    let draft_ok_id: Uuid = serde_json::from_slice::<Value>(&draft_ok.body).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let put_ok = oneshot(
        &store,
        "PUT",
        &format!("/v1/order-drafts/{draft_ok_id}"),
        Some(&cookie),
        Some(
            &json!({
                "lines": [{ "product_id": prod_id, "warehouse_id": wh_id, "quantity": 1 }]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(put_ok.status, 200);
    let place_ok = oneshot(
        &store,
        "POST",
        &format!("/v1/order-drafts/{draft_ok_id}/place"),
        Some(&cookie),
        Some(&json!({ "idempotency_key": "gst-draft-place-1" }).to_string()),
    )
    .await;
    assert_eq!(place_ok.status, 200);
    let place_json: Value = serde_json::from_slice(&place_ok.body).unwrap();
    assert_eq!(place_json["tax_minor"], 120);
    assert_eq!(place_json["total_minor"], 1120);
}
