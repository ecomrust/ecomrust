//! Shared Wave 0 test helpers for kernel-api integration tests.
//!
//! Loads `DATABASE_URL` from the environment only. Missing URL is **not run**
//! (never a silent pass). Isolates each test with a `p1_` schema prefix on the
//! existing `ecomrust` database. Never invents a default password or URL.
//! Does not start a second Postgres container or invent a second database.
//!
//! SQLx is imported through `storage_postgres::sqlx` — this crate must not list
//! `sqlx` in its own Cargo.toml.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use storage_postgres::sqlx;
use storage_postgres::sqlx::Connection;
use storage_postgres::sqlx::postgres::PgConnection;

/// Sentinel when `DATABASE_URL` is unset — tests must fail closed as not run.
#[derive(Debug, Clone)]
pub struct NotRun {
    reason: &'static str,
}

impl std::fmt::Display for NotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not run: {}", self.reason)
    }
}

impl std::error::Error for NotRun {}

static FAKE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Read `DATABASE_URL` from the process environment.
///
/// Returns [`NotRun`] when unset or empty. Never invents a default URL or password.
pub fn database_url() -> Result<String, NotRun> {
    match std::env::var("DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Ok(url),
        Ok(_) => Err(NotRun {
            reason: "DATABASE_URL is empty — not run",
        }),
        Err(_) => Err(NotRun {
            reason: "DATABASE_URL is unset — not run",
        }),
    }
}

/// Require `DATABASE_URL` or abort the test as not run (non-zero).
pub fn require_database_url() -> String {
    match database_url() {
        Ok(url) => url,
        Err(err) => {
            eprintln!("{err}");
            panic!("{err}");
        }
    }
}

/// Obviously fake unique id for schema / row keys (never production-shaped).
pub fn fake_id() -> String {
    let n = FAKE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("fake_{n}_{nanos}")
}

/// Validate and build a `p1_` schema name from a fake id (alphanumeric + underscore only).
pub fn schema_name_for(fake: &str) -> String {
    let safe: String = fake
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("p1_{safe}")
}

/// RAII schema isolation on the existing `ecomrust` database.
///
/// Creates `CREATE SCHEMA` on construct and `DROP SCHEMA … CASCADE` on drop.
pub struct SchemaGuard {
    schema: String,
    url: String,
}

impl SchemaGuard {
    /// Create an isolated schema for one test. Panics if `DATABASE_URL` is missing.
    pub async fn create() -> Self {
        let url = require_database_url();
        let schema = schema_name_for(&fake_id());
        let mut conn = PgConnection::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("not run: cannot connect for schema setup: {e}"));
        let sql = format!("CREATE SCHEMA \"{schema}\"");
        // SAFETY: schema is built only from ascii alphanumeric + underscore via schema_name_for.
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("CREATE SCHEMA {schema} failed: {e}"));
        Self { schema, url }
    }

    pub fn name(&self) -> &str {
        &self.schema
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for SchemaGuard {
    fn drop(&mut self) {
        // Dedicated OS thread: Drop may run inside `#[tokio::test]`; nesting
        // `Runtime::block_on` would panic and abort during test cleanup.
        let url = self.url.clone();
        let schema = self.schema.clone();
        let join = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                eprintln!("SchemaGuard: failed to build runtime to drop schema {schema}");
                return;
            };
            rt.block_on(async move {
                match PgConnection::connect(&url).await {
                    Ok(mut conn) => {
                        let sql = format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE");
                        if let Err(e) = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                            .execute(&mut conn)
                            .await
                        {
                            eprintln!("SchemaGuard: DROP SCHEMA {schema} failed: {e}");
                        }
                    }
                    Err(e) => eprintln!("SchemaGuard: reconnect for DROP SCHEMA failed: {e}"),
                }
            });
        });
        if let Err(e) = join.join() {
            eprintln!("SchemaGuard: drop thread panicked for schema cleanup: {e:?}");
        }
    }
}

use axum::body::Body;
use axum::http::Request;
use http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE, X_CONTENT_TYPE_OPTIONS};
use kernel_api::{AppState, router};
use storage_postgres::PgStore;
use tower::ServiceExt;

/// One HTTP exchange against a fresh router built from `store`.
pub struct Call {
    /// Response status.
    pub status: u16,
    /// Raw body bytes.
    pub body: Vec<u8>,
    /// First `Set-Cookie` header, when the response sent one.
    pub set_cookie: Option<String>,
    /// Response `Content-Type`, when the response sent one.
    pub content_type: Option<String>,
    /// Response `X-Content-Type-Options`, when the response sent one.
    pub content_type_options: Option<String>,
}

fn response_header(headers: &http::HeaderMap, name: http::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Operator token used by headquarters bootstrap tests.
pub const BOOTSTRAP_TOKEN: &str = "test-bootstrap-token";

/// Sends one request. Rebuilds the router so each call owns its service.
pub async fn oneshot(
    store: &PgStore,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    json_body: Option<&str>,
) -> Call {
    oneshot_with_headers(store, method, uri, cookie, None, json_body, None, false).await
}

/// Sends one request with an optional `x-ecom-guest-email` header and optional cookie.
pub async fn oneshot_with_guest_email(
    store: &PgStore,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    guest_email: Option<&str>,
    json_body: Option<&str>,
) -> Call {
    oneshot_with_headers(
        store,
        method,
        uri,
        cookie,
        guest_email,
        json_body,
        None,
        false,
    )
    .await
}

/// Sends one request against an AppState that has the operator bootstrap token.
///
/// No `X-Ecom-Bootstrap` header is set. Use this to assert a missing header fails.
pub async fn oneshot_bootstrap_ready(
    store: &PgStore,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    json_body: Option<&str>,
) -> Call {
    oneshot_with_headers(store, method, uri, cookie, None, json_body, None, true).await
}

/// Sends one bootstrap request with `X-Ecom-Bootstrap` set to [`BOOTSTRAP_TOKEN`].
pub async fn oneshot_bootstrap(
    store: &PgStore,
    method: &str,
    uri: &str,
    json_body: Option<&str>,
) -> Call {
    oneshot_bootstrap_with(store, method, uri, json_body, BOOTSTRAP_TOKEN).await
}

/// Sends one bootstrap request with an explicit `X-Ecom-Bootstrap` value.
pub async fn oneshot_bootstrap_with(
    store: &PgStore,
    method: &str,
    uri: &str,
    json_body: Option<&str>,
    token: &str,
) -> Call {
    oneshot_with_headers(store, method, uri, None, None, json_body, Some(token), true).await
}

#[allow(clippy::too_many_arguments)]
async fn oneshot_with_headers(
    store: &PgStore,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    guest_email: Option<&str>,
    json_body: Option<&str>,
    bootstrap: Option<&str>,
    install_expected: bool,
) -> Call {
    let state = if install_expected {
        AppState::new(store.clone()).with_bootstrap_token(Some(BOOTSTRAP_TOKEN.to_owned()))
    } else {
        AppState::new(store.clone())
    };
    let app = router(state);
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(raw) = cookie {
        builder = builder.header(COOKIE, raw);
    }
    if let Some(email) = guest_email {
        builder = builder.header("x-ecom-guest-email", email);
    }
    if let Some(token) = bootstrap {
        builder = builder.header("x-ecom-bootstrap", token);
    }
    if json_body.is_some() {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }
    let body = match json_body {
        Some(raw) => Body::from(raw.to_string()),
        None => Body::empty(),
    };
    let request = builder
        .body(body)
        .unwrap_or_else(|e| panic!("request {method} {uri}: {e}"));
    let response = app
        .oneshot(request)
        .await
        .unwrap_or_else(|e| panic!("oneshot {method} {uri}: {e}"));
    let status = response.status().as_u16();
    let set_cookie = response
        .headers()
        .get(SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_type = response_header(response.headers(), CONTENT_TYPE);
    let content_type_options = response_header(response.headers(), X_CONTENT_TYPE_OPTIONS);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap_or_else(|e| panic!("body {method} {uri}: {e}"));
    Call {
        status,
        body: bytes.to_vec(),
        set_cookie,
        content_type,
        content_type_options,
    }
}

/// Reads the session cookie and checks plain-HTTP attributes.
///
/// `HttpOnly` and `SameSite=Lax` are required. `Secure` is not, because these
/// tests speak plain HTTP.
pub fn session_cookie(set_cookie: &str) -> String {
    let lower = set_cookie.to_ascii_lowercase();
    assert!(
        lower.contains("httponly"),
        "session cookie must be HttpOnly: {set_cookie}"
    );
    assert!(
        lower.contains("samesite=lax"),
        "session cookie must be SameSite=Lax: {set_cookie}"
    );
    assert!(
        !lower.split(';').any(|part| part.trim() == "secure"),
        "plain HTTP must not mark the session cookie Secure: {set_cookie}"
    );
    let pair = set_cookie.split(';').next().expect("cookie pair");
    let (name, token) = pair.split_once('=').expect("cookie name=value");
    assert_eq!(name.trim(), "ecomrust_session");
    let token = token.trim();
    assert!(!token.is_empty(), "session cookie must carry a token");
    format!("ecomrust_session={token}")
}

/// Opens an isolated schema, migrates it, and returns the store plus the guard.
pub async fn migrated_store() -> (PgStore, SchemaGuard) {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let store = PgStore::connect_with_schema(&url, schema.name())
        .await
        .unwrap_or_else(|e| panic!("connect: {e}"));
    store
        .migrate()
        .await
        .unwrap_or_else(|e| panic!("migrate: {e}"));
    (store, schema)
}

/// Sends one request with a raw body and an optional media directory on the app state.
///
/// `content_type` sets the `Content-Type` header when present. The media directory
/// is only set when `media_dir` is `Some`, so callers can assert fail-closed behavior.
pub async fn oneshot_raw(
    store: &PgStore,
    media_dir: Option<&std::path::Path>,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Call {
    let state =
        AppState::new(store.clone()).with_media_dir(media_dir.map(std::path::Path::to_path_buf));
    let app = router(state);
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(raw) = cookie {
        builder = builder.header(COOKIE, raw);
    }
    if let Some(ct) = content_type {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    let request = builder
        .body(Body::from(body))
        .unwrap_or_else(|e| panic!("request {method} {uri}: {e}"));
    let response = app
        .oneshot(request)
        .await
        .unwrap_or_else(|e| panic!("oneshot {method} {uri}: {e}"));
    let status = response.status().as_u16();
    let set_cookie = response
        .headers()
        .get(SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_type = response_header(response.headers(), CONTENT_TYPE);
    let content_type_options = response_header(response.headers(), X_CONTENT_TYPE_OPTIONS);
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_else(|e| panic!("body {method} {uri}: {e}"));
    Call {
        status,
        body: bytes.to_vec(),
        set_cookie,
        content_type,
        content_type_options,
    }
}
