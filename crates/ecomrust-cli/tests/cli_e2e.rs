//! End-to-end integration tests for `ecomrust` CLI against a live `kernel-api`
//! server and real Postgres:
//! - unauthenticated `migrate` and idempotent `seed` (fake INR clothing + demo accounts)
//! - `login` persisting local session file
//! - `plugin seams`, `plugin inspect`, `plugin add`, `plugin swap` (valid + failed rollback), `plugin remove`
//! - `logout` revoking kernel session and deleting local session file.

use clap::Parser;
use ecomrust_cli::{Cli, run};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use storage_postgres::PgStore;
use tokio::net::TcpListener;
use uuid::Uuid;

fn compile_minimal_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
            (func (export "ping") (result i32)
                i32.const 42)
        )"#,
    )
    .expect("compile minimal wat")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[tokio::test]
async fn cli_end_to_end_migrate_seed_login_plugin_lifecycle_and_logout() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");

    // 1. Local unauthenticated `migrate` + idempotent `seed` (SELF-02, SELF-03, CLI-03).
    let migrate_cli = Cli::try_parse_from(["ecomrust", "migrate", "--database-url", &url])
        .expect("parse migrate");
    let migrate_out = run(migrate_cli).await.expect("run migrate");
    let migrate_json: Value = serde_json::from_str(&migrate_out).expect("migrate json");
    assert_eq!(migrate_json["status"], "migrated");

    let seed_cli =
        Cli::try_parse_from(["ecomrust", "seed", "--database-url", &url]).expect("parse seed");
    let seed_out = run(seed_cli).await.expect("run seed");
    let seed_json: Value = serde_json::from_str(&seed_out).expect("seed json");
    assert_eq!(seed_json["currency"], "INR");
    assert_eq!(seed_json["product_sku"], "FAKE-TEE-INR-001");

    // Second `seed` call must be idempotent.
    let seed_again =
        Cli::try_parse_from(["ecomrust", "seed", "--database-url", &url]).expect("parse seed 2");
    let seed_again_out = run(seed_again).await.expect("run seed again");
    let seed_again_json: Value = serde_json::from_str(&seed_again_out).expect("seed 2 json");
    assert_eq!(seed_again_json["status"], "already_seeded");

    // 2. Start live kernel-api on an ephemeral loopback port.
    let store = PgStore::connect(&url).await.expect("connect");
    let app = kernel_api::router(kernel_api::AppState::new(store));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr").to_string();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp_dir = std::env::temp_dir().join(format!("ecomrust-cli-e2e-{}", Uuid::now_v7()));
    tokio::fs::create_dir_all(&tmp_dir)
        .await
        .expect("create tmp dir");
    let session_file = tmp_dir.join("session");
    let session_file_str = session_file.to_string_lossy().into_owned();

    // 3. `health` and `openapi` (unauthenticated).
    let health_out = run(Cli::try_parse_from(["ecomrust", "--addr", &addr, "health"]).unwrap())
        .await
        .expect("health");
    assert!(health_out.contains("ok"));

    let openapi_out = run(Cli::try_parse_from(["ecomrust", "--addr", &addr, "openapi"]).unwrap())
        .await
        .expect("openapi");
    let openapi_json: Value = serde_json::from_str(&openapi_out).expect("openapi json");
    assert_eq!(openapi_json["openapi"], "3.1.0");

    // 4. `login` persists session cookie to --session-file (CLI-01).
    let login_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "login",
        "--email",
        "hq-demo@example.invalid",
        "--password",
        "demo-local-only-not-for-prod",
    ])
    .unwrap())
    .await
    .expect("login");
    assert!(login_out.contains("ecomrust_session="));
    assert!(tokio::fs::metadata(&session_file).await.is_ok());

    // 5. `products` succeeds using saved session file.
    let products_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "products",
    ])
    .unwrap())
    .await
    .expect("products");
    assert!(products_out.contains("FAKE-TEE-INR-001"));

    // 6. `plugin seams` lists built-in defaults.
    let seams_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "seams",
    ])
    .unwrap())
    .await
    .expect("plugin seams");
    let seams_json: Value = serde_json::from_str(&seams_out).expect("seams json");
    assert_eq!(seams_json.as_array().unwrap().len(), 4);

    // Prepare plugin v1 and v2 fixture files.
    let wasm_bytes = compile_minimal_wasm();
    let wasm_sha = sha256_hex(&wasm_bytes);
    let wasm_path = tmp_dir.join("plugin.wasm");
    tokio::fs::write(&wasm_path, &wasm_bytes)
        .await
        .expect("write wasm");
    let wasm_path_str = wasm_path.to_string_lossy().into_owned();

    let plugin_v1_id = format!("com.fake.cli.v1.{}", Uuid::now_v7().simple());
    let plugin_v2_id = format!("com.fake.cli.v2.{}", Uuid::now_v7().simple());
    let m1_path = tmp_dir.join("m1.json");
    let m2_path = tmp_dir.join("m2.json");
    let m1_path_str = m1_path.to_string_lossy().into_owned();
    let m2_path_str = m2_path.to_string_lossy().into_owned();

    tokio::fs::write(
        &m1_path,
        json!({
            "id": plugin_v1_id,
            "name": "Fake CLI Payment Plugin v1",
            "version": "1.0.0",
            "kind": "payment",
            "abi_version": "ecomrust.plugin.abi/v1",
            "checksum_sha256": wasm_sha,
            "requested_capabilities": ["read_order"],
            "entrypoint": "ping"
        })
        .to_string(),
    )
    .await
    .expect("write m1");
    tokio::fs::write(
        &m2_path,
        json!({
            "id": plugin_v2_id,
            "name": "Fake CLI Payment Plugin v2",
            "version": "2.0.0",
            "kind": "payment",
            "abi_version": "ecomrust.plugin.abi/v1",
            "checksum_sha256": wasm_sha,
            "requested_capabilities": ["read_order"],
            "entrypoint": "ping"
        })
        .to_string(),
    )
    .await
    .expect("write m2");

    // 7. `plugin inspect` and `plugin add`.
    let inspect_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "inspect",
        "--manifest",
        &m1_path_str,
        "--wasm",
        &wasm_path_str,
    ])
    .unwrap())
    .await
    .expect("plugin inspect");
    assert!(inspect_out.contains(&plugin_v1_id));

    let add_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "add",
        "--manifest",
        &m1_path_str,
        "--wasm",
        &wasm_path_str,
        "--consent",
        "read_order",
    ])
    .unwrap())
    .await
    .expect("plugin add");
    assert!(add_out.contains(&plugin_v1_id));

    // 8. Failed `plugin swap` (missing consent) must leave v1 active.
    let failed_swap = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "swap",
        "--replace",
        &plugin_v1_id,
        "--manifest",
        &m2_path_str,
        "--wasm",
        &wasm_path_str,
    ])
    .unwrap())
    .await;
    assert!(failed_swap.is_err(), "swap without consent must fail");

    let list_after_failed = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "list",
    ])
    .unwrap())
    .await
    .expect("plugin list after failed swap");
    assert!(
        list_after_failed.contains(&plugin_v1_id),
        "v1 must remain installed when swap fails"
    );
    assert!(
        !list_after_failed.contains(&plugin_v2_id),
        "v2 must not be installed when swap fails"
    );

    // 9. Valid `plugin swap` atomically replaces v1 with v2.
    let swap_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "swap",
        "--replace",
        &plugin_v1_id,
        "--manifest",
        &m2_path_str,
        "--wasm",
        &wasm_path_str,
        "--consent",
        "read_order",
    ])
    .unwrap())
    .await
    .expect("plugin swap");
    assert!(swap_out.contains(&plugin_v2_id));

    let list_after_swap = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "list",
    ])
    .unwrap())
    .await
    .expect("plugin list after swap");
    assert!(!list_after_swap.contains(&plugin_v1_id));
    assert!(list_after_swap.contains(&plugin_v2_id));

    // 10. `plugin remove` deletes v2.
    let remove_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "plugin",
        "remove",
        &plugin_v2_id,
    ])
    .unwrap())
    .await
    .expect("plugin remove");
    assert!(remove_out.contains(&plugin_v2_id));

    // 11. `logout` revokes session on server and deletes local session file.
    let saved_cookie = tokio::fs::read_to_string(&session_file)
        .await
        .expect("read saved cookie");
    let logout_out = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--session-file",
        &session_file_str,
        "logout",
    ])
    .unwrap())
    .await
    .expect("logout");
    assert!(logout_out.contains("logged_out"));
    assert!(
        tokio::fs::metadata(&session_file).await.is_err(),
        "local session file must be removed on logout"
    );

    // Reusing the old cookie directly must be rejected with 401.
    let after_logout = run(Cli::try_parse_from([
        "ecomrust",
        "--addr",
        &addr,
        "--cookie",
        saved_cookie.trim(),
        "plugin",
        "list",
    ])
    .unwrap())
    .await;
    assert!(
        after_logout.is_err(),
        "revoked session cookie must be rejected after logout"
    );

    server.abort();
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
}
