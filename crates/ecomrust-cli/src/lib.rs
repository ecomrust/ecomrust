//! Authenticated CLI for the ecomrust commerce kernel.
//!
//! Provides session-authenticated HTTP operations (`login`, `logout`, `products`,
//! `orders`, `plugin <list|seams|inspect|add|swap|remove>`) plus local operator
//! commands (`migrate`, `seed`, `serve`) for self-hosted deployments.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use storage_contract::{
    CatalogInventoryPort, IdentityPort, ProductRow, ProductVariantRow, StoragePort, StorageTx,
    UserStatus, WarehouseRow,
};
use storage_postgres::PgStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

/// Top-level CLI arguments for `ecomrust`.
#[derive(Debug, Parser)]
#[command(
    name = "ecomrust",
    version,
    about = "Authenticated CLI for the ecomrust commerce kernel"
)]
pub struct Cli {
    /// Kernel API host:port (default 127.0.0.1:8080).
    #[arg(long, env = "ECOMRUST_API_ADDR", default_value = "127.0.0.1:8080")]
    pub addr: String,

    /// Optional session cookie header value (`ecomrust_session=...`).
    ///
    /// Overrides any cookie stored in `--session-file`.
    #[arg(long, env = "ECOMRUST_SESSION_COOKIE")]
    pub cookie: Option<String>,

    /// Path to the local session cookie file (defaults to `$HOME/.ecomrust/session`).
    #[arg(long, env = "ECOMRUST_SESSION_FILE")]
    pub session_file: Option<PathBuf>,

    /// Command to execute.
    #[command(subcommand)]
    pub command: Command,
}

/// Supported CLI subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Query `GET /health`.
    Health,
    /// Fetch the OpenAPI 3.1.0 specification from `GET /v1/openapi.json`.
    Openapi,
    /// Authenticate with email + password (`POST /v1/session`) and save the session cookie locally.
    Login {
        /// Staff email address.
        #[arg(long)]
        email: String,
        /// Staff password.
        #[arg(long)]
        password: String,
    },
    /// Revoke the active session (`DELETE /v1/session`) and delete the local session file.
    Logout,
    /// List catalog products (`GET /v1/products`).
    Products,
    /// List orders (`GET /v1/orders`).
    Orders,
    /// List installed plugins (`GET /v1/plugins`).
    Plugins,
    /// Manage plugins and built-in seams (`list`, `seams`, `inspect`, `add`, `swap`, `remove`).
    Plugin {
        /// Plugin management action.
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Run pending Postgres schema migrations locally without HTTP authentication.
    Migrate {
        /// Postgres connection URL.
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
    },
    /// Idempotently seed fake INR clothing catalog, warehouse, stock, and demo staff accounts.
    Seed {
        /// Postgres connection URL.
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
    },
    /// Start the `kernel-api` HTTP server.
    Serve {
        /// Postgres connection URL.
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
        /// Socket address to bind (`host:port`).
        #[arg(long, env = "KERNEL_API_BIND", default_value = "127.0.0.1:8080")]
        bind: String,
    },
    /// Run background maintenance worker (reservation expiry sweep loop).
    Worker {
        /// Postgres connection URL.
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
        /// Sweep interval in seconds (default 30).
        #[arg(long, default_value_t = 30)]
        interval_secs: u64,
    },
}

/// Plugin lifecycle subcommands.
#[derive(Debug, Subcommand)]
pub enum PluginAction {
    /// List installed Wasm plugins (`GET /v1/plugins`).
    List,
    /// List built-in default seams alongside installed plugins (`GET /v1/plugins/seams`).
    Seams,
    /// Inspect a plugin manifest and Wasm binary without installing (`POST /v1/plugins/inspect`).
    Inspect {
        /// Path to the JSON plugin manifest file.
        #[arg(long)]
        manifest: PathBuf,
        /// Path to the `.wasm` binary file.
        #[arg(long)]
        wasm: PathBuf,
    },
    /// Install a Wasm plugin with explicit capability consent (`POST /v1/plugins/install`).
    Add {
        /// Path to the JSON plugin manifest file.
        #[arg(long)]
        manifest: PathBuf,
        /// Path to the `.wasm` binary file.
        #[arg(long)]
        wasm: PathBuf,
        /// Capabilities explicitly consented by the operator (repeatable).
        #[arg(long = "consent")]
        consent: Vec<String>,
    },
    /// Atomically replace an existing plugin or built-in seam (`POST /v1/plugins/swap`).
    Swap {
        /// Identifier of the plugin or built-in seam to replace.
        #[arg(long)]
        replace: String,
        /// Path to the replacement JSON plugin manifest file.
        #[arg(long)]
        manifest: PathBuf,
        /// Path to the replacement `.wasm` binary file.
        #[arg(long)]
        wasm: PathBuf,
        /// Capabilities explicitly consented by the operator (repeatable).
        #[arg(long = "consent")]
        consent: Vec<String>,
    },
    /// Remove an installed Wasm plugin (`DELETE /v1/plugins/{id}`).
    Remove {
        /// Installed plugin identifier.
        id: String,
    },
    /// Read or replace an installed plugin's configuration (`/v1/plugins/{id}/config`).
    Config {
        /// Config operation to run.
        #[command(subcommand)]
        action: PluginConfigAction,
    },
}

/// Plugin configuration subcommands.
#[derive(Debug, Subcommand)]
pub enum PluginConfigAction {
    /// Read the stored configuration (`GET /v1/plugins/{id}/config`).
    Get {
        /// Installed plugin identifier.
        id: String,
    },
    /// Validate and store a configuration document (`PUT /v1/plugins/{id}/config`).
    Set {
        /// Installed plugin identifier.
        id: String,
        /// Path to a JSON file holding the configuration document.
        #[arg(long)]
        file: PathBuf,
    },
}

/// Raw HTTP/1.1 response from the kernel API.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// HTTP status code (e.g. 200, 201, 401).
    pub status: u16,
    /// Response headers (lowercased names).
    pub headers: Vec<(String, String)>,
    /// Response body string.
    pub body: String,
}

impl HttpResponse {
    /// Extracts the `ecomrust_session=...` cookie pair from `Set-Cookie`, if present.
    #[must_use]
    pub fn session_cookie(&self) -> Option<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .find_map(|(_, v)| {
                let first = v.split(';').next()?.trim();
                if first.starts_with("ecomrust_session=") {
                    Some(first.to_owned())
                } else {
                    None
                }
            })
    }
}

/// Executes a single HTTP/1.1 request over TCP against `addr` (`host:port`).
///
/// # Errors
///
/// Returns an error if connecting, writing, reading, or parsing the HTTP response fails.
pub async fn send_http(
    addr: &str,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    json_body: Option<&str>,
) -> Result<HttpResponse> {
    let mut stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("failed to connect to kernel API at {addr}"))?;

    let body_bytes = json_body.unwrap_or("").as_bytes();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if let Some(c) = cookie {
        req.push_str(&format!("Cookie: {c}\r\n"));
    }
    if json_body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).await?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).await?;
    }
    stream.flush().await?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        bail!("malformed HTTP response from {addr}");
    };
    let mut lines = head.lines();
    let status_line = lines.next().context("missing HTTP status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .context("missing HTTP status code")?
        .parse()
        .context("invalid HTTP status code")?;

    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), val.trim().to_owned()));
        }
    }

    Ok(HttpResponse {
        status,
        headers,
        body: body.to_owned(),
    })
}

/// Resolves the session file path from `--session-file` or `$HOME/.ecomrust/session`.
fn resolve_session_file(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".ecomrust").join("session");
    }
    PathBuf::from(".ecomrust-session")
}

/// Persists the session cookie to `path` with `0600` permissions on Unix.
async fn write_session_cookie(path: &Path, cookie: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(path, cookie.as_bytes()).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    }
    Ok(())
}

/// Reads the effective session cookie from `--cookie` or the local session file.
async fn load_cookie(cli: &Cli) -> Option<String> {
    if let Some(c) = cli.cookie.as_deref()
        && !c.trim().is_empty()
    {
        return Some(c.trim().to_owned());
    }
    let path = resolve_session_file(cli.session_file.as_deref());
    let contents = tokio::fs::read_to_string(path).await.ok()?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Reads a JSON manifest file and base64-encodes a Wasm file for plugin endpoints.
async fn read_plugin_files(manifest_path: &Path, wasm_path: &Path) -> Result<(Value, String)> {
    let manifest_text = tokio::fs::read_to_string(manifest_path)
        .await
        .with_context(|| format!("failed to read manifest {}", manifest_path.display()))?;
    let manifest: Value = serde_json::from_str(&manifest_text)
        .with_context(|| format!("invalid JSON in manifest {}", manifest_path.display()))?;
    let wasm_bytes = tokio::fs::read(wasm_path)
        .await
        .with_context(|| format!("failed to read wasm binary {}", wasm_path.display()))?;
    let wasm_b64 = base64::engine::general_purpose::STANDARD.encode(&wasm_bytes);
    Ok((manifest, wasm_b64))
}

/// Runs Postgres migrations locally.
async fn run_migrate(database_url: &str) -> Result<String> {
    let store = PgStore::connect(database_url)
        .await
        .context("failed to connect to Postgres for migration")?;
    store
        .migrate()
        .await
        .context("failed to apply Postgres migrations")?;
    Ok(json!({ "status": "migrated" }).to_string())
}

/// Idempotently seeds obviously fake INR clothing catalog, warehouse, stock, and demo accounts.
async fn run_seed(database_url: &str) -> Result<String> {
    let store = PgStore::connect(database_url)
        .await
        .context("failed to connect to Postgres for seed")?;
    store
        .migrate()
        .await
        .context("failed to apply migrations before seed")?;

    // Fixed deterministic UUIDs so repeated `ecomrust seed` runs are idempotent.
    let brand_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);
    let vendor_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0002);
    let warehouse_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0003);
    let product_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0004);
    let variant_s_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0005);
    let variant_m_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0006);
    let hq_user_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0010);
    let vendor_user_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0011);
    let wh_user_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0012);
    let hq_role_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0020);
    let vendor_role_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0021);
    let wh_role_id = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0022);

    // Check if already seeded (idempotent). Also ensure demo roles have all
    // required permission keys (self-healing across upgrades).
    let mut tx = store.begin().await?;
    if tx.find_product(product_id).await?.is_some() {
        let existing_hq = tx.list_permission_keys(hq_user_id).await?;
        for perm in [
            kernel::Permission::VendorRead,
            kernel::Permission::VendorCreate,
            kernel::Permission::VendorGroupCreate,
            kernel::Permission::VendorEmployeeCreate,
            kernel::Permission::WarehouseRead,
            kernel::Permission::WarehouseAct,
            kernel::Permission::CatalogRead,
            kernel::Permission::CatalogWrite,
            kernel::Permission::InventoryManage,
            kernel::Permission::OrderRead,
            kernel::Permission::OrderWrite,
            kernel::Permission::AuditRead,
            kernel::Permission::PluginRead,
            kernel::Permission::PluginManage,
        ] {
            if !existing_hq.iter().any(|k| k == perm.as_str()) {
                tx.insert_role_permission(hq_role_id, perm.as_str()).await?;
            }
        }
        tx.commit().await?;
        return Ok(json!({
            "status": "already_seeded",
            "currency": "INR",
            "product_sku": "FAKE-TEE-INR-001",
            "accounts": [
                "hq-demo@example.invalid",
                "vendor-demo@example.invalid",
                "warehouse-demo@example.invalid"
            ]
        })
        .to_string());
    }

    let phc = auth_email::hash_password("demo-local-only-not-for-prod")
        .map_err(|err| anyhow::anyhow!("failed to hash fake demo password: {err:?}"))?;

    tx.insert_brand(brand_id, "Fake Loom Apparel").await?;
    tx.insert_vendor(vendor_id, brand_id, "Fake Loom Mumbai")
        .await?;
    tx.insert_warehouse(warehouse_id, vendor_id, "Mumbai Fake Hub")
        .await?;

    tx.create_warehouse(&WarehouseRow {
        id: warehouse_id,
        vendor_id,
        code: "FAKE-BOM-01".to_owned(),
        name: "Mumbai Fake Hub".to_owned(),
        state_code: Some("27".to_owned()),
    })
    .await?;

    tx.create_product(&ProductRow {
        id: product_id,
        vendor_id,
        sku: "FAKE-TEE-INR-001".to_owned(),
        title: "Fake Heavyweight Cotton Tee".to_owned(),
        currency: "INR".to_owned(),
        price_minor: 149_900,
        active: true,
        tax_code: Some("6109".to_owned()),
    })
    .await?;

    tx.create_product_variants(&[
        ProductVariantRow {
            id: variant_s_id,
            product_id,
            sku: "FAKE-TEE-INR-001-S-INDIGO".to_owned(),
            size: "S".to_owned(),
            color: "Indigo".to_owned(),
            price_minor: None,
            active: true,
        },
        ProductVariantRow {
            id: variant_m_id,
            product_id,
            sku: "FAKE-TEE-INR-001-M-CHALK".to_owned(),
            size: "M".to_owned(),
            color: "Chalk".to_owned(),
            price_minor: Some(159_900),
            active: true,
        },
    ])
    .await?;

    tx.set_inventory_on_hand(warehouse_id, product_id, 25)
        .await?;

    // Fake HQ, Vendor, and Warehouse accounts.
    tx.insert_user(
        hq_user_id,
        "hq-demo@example.invalid",
        &phc,
        UserStatus::Active,
    )
    .await?;
    tx.bind_hq(hq_user_id).await?;
    tx.insert_role(hq_role_id, "demo_hq_admin").await?;
    for perm in [
        kernel::Permission::VendorRead,
        kernel::Permission::VendorCreate,
        kernel::Permission::VendorGroupCreate,
        kernel::Permission::VendorEmployeeCreate,
        kernel::Permission::WarehouseRead,
        kernel::Permission::WarehouseAct,
        kernel::Permission::CatalogRead,
        kernel::Permission::CatalogWrite,
        kernel::Permission::InventoryManage,
        kernel::Permission::OrderRead,
        kernel::Permission::OrderWrite,
        kernel::Permission::AuditRead,
        kernel::Permission::PluginRead,
        kernel::Permission::PluginManage,
    ] {
        tx.insert_role_permission(hq_role_id, perm.as_str()).await?;
    }
    tx.assign_user_role(hq_user_id, hq_role_id).await?;

    tx.insert_employee_user(
        vendor_user_id,
        "vendor-demo@example.invalid",
        &phc,
        vendor_id,
    )
    .await?;
    tx.insert_role(vendor_role_id, "demo_vendor_ops").await?;
    for perm in [
        kernel::Permission::CatalogRead,
        kernel::Permission::CatalogWrite,
        kernel::Permission::OrderRead,
        kernel::Permission::OrderWrite,
    ] {
        tx.insert_role_permission(vendor_role_id, perm.as_str())
            .await?;
    }
    tx.assign_user_role(vendor_user_id, vendor_role_id).await?;

    tx.insert_user(
        wh_user_id,
        "warehouse-demo@example.invalid",
        &phc,
        UserStatus::Active,
    )
    .await?;
    tx.bind_warehouse(wh_user_id, warehouse_id).await?;
    tx.insert_role(wh_role_id, "demo_warehouse_ops").await?;
    for perm in [
        kernel::Permission::WarehouseRead,
        kernel::Permission::WarehouseAct,
        kernel::Permission::InventoryManage,
        kernel::Permission::OrderRead,
    ] {
        tx.insert_role_permission(wh_role_id, perm.as_str()).await?;
    }
    tx.assign_user_role(wh_user_id, wh_role_id).await?;

    tx.commit().await?;

    Ok(json!({
        "status": "seeded",
        "currency": "INR",
        "product_sku": "FAKE-TEE-INR-001",
        "variants": ["FAKE-TEE-INR-001-S-INDIGO", "FAKE-TEE-INR-001-M-CHALK"],
        "warehouse_code": "FAKE-BOM-01",
        "on_hand": 25,
        "accounts": [
            "hq-demo@example.invalid",
            "vendor-demo@example.invalid",
            "warehouse-demo@example.invalid"
        ]
    })
    .to_string())
}

/// Runs the parsed CLI command and returns formatted output.
///
/// # Errors
///
/// Returns an error if the request fails, local command fails, or the kernel
/// returns a non-2xx status.
pub async fn run(cli: Cli) -> Result<String> {
    let session_path = resolve_session_file(cli.session_file.as_deref());

    match &cli.command {
        Command::Migrate { database_url } => return run_migrate(database_url).await,
        Command::Seed { database_url } => return run_seed(database_url).await,
        Command::Serve { database_url, bind } => {
            let store = PgStore::connect(database_url)
                .await
                .context("failed to connect to Postgres")?;
            let state = kernel_api::AppState::new(store);
            let app = kernel_api::router(state);
            let addr: SocketAddr = bind
                .parse()
                .with_context(|| format!("invalid bind address {bind}"))?;
            let listener = TcpListener::bind(addr)
                .await
                .with_context(|| format!("failed to bind {addr}"))?;
            axum::serve(listener, app)
                .await
                .context("kernel-api server exited with error")?;
            return Ok(String::new());
        }
        Command::Worker {
            database_url,
            interval_secs,
        } => {
            let store = PgStore::connect(database_url)
                .await
                .context("failed to connect to Postgres for worker")?;
            let interval = std::time::Duration::from_secs((*interval_secs).max(1));
            loop {
                let _ =
                    kernel_api::sweep_expired_reservations(&store, time::OffsetDateTime::now_utc())
                        .await;
                tokio::time::sleep(interval).await;
            }
        }
        _ => {}
    }

    let cookie = load_cookie(&cli).await;

    let resp = match &cli.command {
        Command::Health => send_http(&cli.addr, "GET", "/health", None, None).await?,
        Command::Openapi => send_http(&cli.addr, "GET", "/v1/openapi.json", None, None).await?,
        Command::Login { email, password } => {
            let payload = json!({ "email": email, "password": password }).to_string();
            let resp = send_http(&cli.addr, "POST", "/v1/session", None, Some(&payload)).await?;
            if !(200..300).contains(&resp.status) {
                bail!("kernel API returned HTTP {}: {}", resp.status, resp.body);
            }
            if let Some(c) = resp.session_cookie() {
                write_session_cookie(&session_path, &c).await?;
                return Ok(format!("{}\n# cookie: {c}", resp.body));
            }
            return Ok(resp.body);
        }
        Command::Logout => {
            let resp =
                send_http(&cli.addr, "DELETE", "/v1/session", cookie.as_deref(), None).await?;
            // Always clean up local session file even if the session was already expired.
            if tokio::fs::metadata(&session_path).await.is_ok() {
                tokio::fs::remove_file(&session_path).await?;
            }
            if !(200..300).contains(&resp.status) {
                bail!("kernel API returned HTTP {}: {}", resp.status, resp.body);
            }
            return Ok(json!({ "status": "logged_out" }).to_string());
        }
        Command::Products => {
            send_http(&cli.addr, "GET", "/v1/products", cookie.as_deref(), None).await?
        }
        Command::Orders => {
            send_http(&cli.addr, "GET", "/v1/orders", cookie.as_deref(), None).await?
        }
        Command::Plugins => {
            send_http(&cli.addr, "GET", "/v1/plugins", cookie.as_deref(), None).await?
        }
        Command::Plugin { action } => match action {
            PluginAction::List => {
                send_http(&cli.addr, "GET", "/v1/plugins", cookie.as_deref(), None).await?
            }
            PluginAction::Seams => {
                send_http(
                    &cli.addr,
                    "GET",
                    "/v1/plugins/seams",
                    cookie.as_deref(),
                    None,
                )
                .await?
            }
            PluginAction::Inspect { manifest, wasm } => {
                let (manifest_val, wasm_b64) = read_plugin_files(manifest, wasm).await?;
                let payload = json!({
                    "manifest": manifest_val,
                    "artifact_base64": wasm_b64,
                })
                .to_string();
                send_http(
                    &cli.addr,
                    "POST",
                    "/v1/plugins/inspect",
                    cookie.as_deref(),
                    Some(&payload),
                )
                .await?
            }
            PluginAction::Add {
                manifest,
                wasm,
                consent,
            } => {
                let (manifest_val, wasm_b64) = read_plugin_files(manifest, wasm).await?;
                // Always send the consent list so an empty list means "no consent".
                let consent_granted = Some(consent);
                let payload = json!({
                    "manifest": manifest_val,
                    "artifact_base64": wasm_b64,
                    "consent_granted": consent_granted,
                })
                .to_string();
                send_http(
                    &cli.addr,
                    "POST",
                    "/v1/plugins/install",
                    cookie.as_deref(),
                    Some(&payload),
                )
                .await?
            }
            PluginAction::Swap {
                replace,
                manifest,
                wasm,
                consent,
            } => {
                let (manifest_val, wasm_b64) = read_plugin_files(manifest, wasm).await?;
                // Always send the consent list so an empty list means "no consent".
                let consent_granted = Some(consent);
                let payload = json!({
                    "replace_id": replace,
                    "manifest": manifest_val,
                    "artifact_base64": wasm_b64,
                    "consent_granted": consent_granted,
                })
                .to_string();
                send_http(
                    &cli.addr,
                    "POST",
                    "/v1/plugins/swap",
                    cookie.as_deref(),
                    Some(&payload),
                )
                .await?
            }
            PluginAction::Remove { id } => {
                let path = format!("/v1/plugins/{id}");
                send_http(&cli.addr, "DELETE", &path, cookie.as_deref(), None).await?
            }
            PluginAction::Config { action } => match action {
                PluginConfigAction::Get { id } => {
                    let path = format!("/v1/plugins/{id}/config");
                    send_http(&cli.addr, "GET", &path, cookie.as_deref(), None).await?
                }
                PluginConfigAction::Set { id, file } => {
                    let text = tokio::fs::read_to_string(file)
                        .await
                        .with_context(|| format!("failed to read config {}", file.display()))?;
                    let config: Value = serde_json::from_str(&text)
                        .with_context(|| format!("config {} is not JSON", file.display()))?;
                    let payload = json!({ "config": config }).to_string();
                    let path = format!("/v1/plugins/{id}/config");
                    send_http(&cli.addr, "PUT", &path, cookie.as_deref(), Some(&payload)).await?
                }
            },
        },
        Command::Migrate { .. }
        | Command::Seed { .. }
        | Command::Serve { .. }
        | Command::Worker { .. } => unreachable!(),
    };

    if !(200..300).contains(&resp.status) {
        bail!("kernel API returned HTTP {}: {}", resp.status, resp.body);
    }

    Ok(resp.body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_login_logout_plugin_and_local_commands() {
        let cli = Cli::try_parse_from([
            "ecomrust",
            "--addr",
            "127.0.0.1:9000",
            "login",
            "--email",
            "hq@example.test",
            "--password",
            "secret-pass",
        ])
        .expect("parse login");
        assert_eq!(cli.addr, "127.0.0.1:9000");
        assert!(matches!(cli.command, Command::Login { .. }));

        let logout = Cli::try_parse_from(["ecomrust", "logout"]).expect("parse logout");
        assert!(matches!(logout.command, Command::Logout));

        let swap = Cli::try_parse_from([
            "ecomrust",
            "plugin",
            "swap",
            "--replace",
            "builtin.payment.manual",
            "--manifest",
            "manifest.json",
            "--wasm",
            "plugin.wasm",
            "--consent",
            "kv.read",
        ])
        .expect("parse plugin swap");
        assert!(matches!(
            swap.command,
            Command::Plugin {
                action: PluginAction::Swap { .. }
            }
        ));

        let config_set = Cli::try_parse_from([
            "ecomrust",
            "plugin",
            "config",
            "set",
            "ecomrust.tax.india-gst",
            "--file",
            "config.json",
        ])
        .expect("parse plugin config set");
        assert!(matches!(
            config_set.command,
            Command::Plugin {
                action: PluginAction::Config {
                    action: PluginConfigAction::Set { .. }
                }
            }
        ));

        let seed = Cli::try_parse_from([
            "ecomrust",
            "seed",
            "--database-url",
            "postgres://u:p@localhost/db",
        ])
        .expect("parse seed");
        assert!(matches!(seed.command, Command::Seed { .. }));
    }

    #[test]
    fn http_response_extracts_session_cookie() {
        let resp = HttpResponse {
            status: 200,
            headers: vec![(
                "set-cookie".to_owned(),
                "ecomrust_session=tok123; HttpOnly; Path=/; SameSite=Lax".to_owned(),
            )],
            body: "{}".to_owned(),
        };
        assert_eq!(
            resp.session_cookie().as_deref(),
            Some("ecomrust_session=tok123")
        );
    }
}
