//! Staff session over HTTP: login, whoami, logout, and a missing cookie.

mod common;

use std::sync::LazyLock;

use auth_email::hash_password;
use common::{Call, migrated_store, oneshot, session_cookie};
use serde_json::{Value, json};
use storage_contract::{IdentityPort, StoragePort, StorageTx, UserStatus};
use storage_postgres::PgStore;
use uuid::Uuid;

const PASSWORD: &str = "correct horse battery staple";

static STAFF_PHC: LazyLock<String> =
    LazyLock::new(|| hash_password(PASSWORD).expect("staff test password must hash"));

fn email() -> String {
    format!("{}@example.test", common::fake_id())
}

async fn seed_staff(store: &PgStore, address: &str) {
    let mut tx = StoragePort::begin(store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    IdentityPort::insert_user(
        &mut tx,
        Uuid::now_v7(),
        address,
        &STAFF_PHC,
        UserStatus::Active,
    )
    .await
    .unwrap_or_else(|e| panic!("insert user: {e}"));
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit user: {e}"));
}

fn json_body(call: &Call) -> Value {
    serde_json::from_slice(&call.body).unwrap_or_else(|e| {
        panic!(
            "json status {}: {e}; raw={}",
            call.status,
            String::from_utf8_lossy(&call.body)
        )
    })
}

#[tokio::test]
async fn login_sets_httponly_lax_cookie_and_does_not_echo_the_token() {
    let (store, _schema) = migrated_store().await;
    let address = email();
    seed_staff(&store, &address).await;
    let response = oneshot(
        &store,
        "POST",
        "/v1/session",
        None,
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
            })
            .to_string(),
        ),
    )
    .await;

    assert_eq!(
        response.status, 204,
        "login must succeed with an empty body"
    );
    assert!(
        response.body.is_empty(),
        "login body must not echo the session token: {}",
        String::from_utf8_lossy(&response.body)
    );
    let header = response
        .set_cookie
        .as_deref()
        .expect("Set-Cookie ecomrust_session");
    let cookie = session_cookie(header);
    let token = cookie.split_once('=').map(|(_, token)| token).unwrap_or("");
    let raw = String::from_utf8_lossy(&response.body);
    assert!(
        !raw.contains(&cookie),
        "login body must not contain the cookie"
    );
    assert!(
        !raw.contains(token),
        "login body must not contain the raw token"
    );
}

#[tokio::test]
async fn whoami_returns_user_id_and_email_only() {
    let (store, _schema) = migrated_store().await;
    let address = email();
    seed_staff(&store, &address).await;
    let login = oneshot(
        &store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204, "login");
    let cookie = session_cookie(login.set_cookie.as_deref().expect("cookie"));

    let who = oneshot(&store, "GET", "/v1/session", Some(&cookie), None).await;
    assert_eq!(who.status, 200, "whoami");
    let body = json_body(&who);
    let obj = body.as_object().expect("whoami object");
    let mut keys: Vec<_> = obj.keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["email".to_string(), "user_id".to_string()],
        "whoami must not carry a permission snapshot: {body}"
    );
    assert_eq!(body["email"], address);
    assert!(body["user_id"].is_string());
    let raw = body.to_string();
    assert!(!raw.contains(PASSWORD), "whoami must not echo the password");
    let token = cookie.split_once('=').map(|(_, t)| t).unwrap_or("");
    assert!(!raw.contains(token), "whoami must not echo the token");
}

#[tokio::test]
async fn logout_invalidates_the_cookie() {
    let (store, _schema) = migrated_store().await;
    let address = email();
    seed_staff(&store, &address).await;
    let login = oneshot(
        &store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204, "login");
    let cookie = session_cookie(login.set_cookie.as_deref().expect("cookie"));

    let gone = oneshot(&store, "DELETE", "/v1/session", Some(&cookie), None).await;
    assert_eq!(gone.status, 204, "logout");

    let replay = oneshot(&store, "GET", "/v1/session", Some(&cookie), None).await;
    assert_eq!(replay.status, 401, "replay of a logged-out cookie");
}

#[tokio::test]
async fn missing_cookie_is_unauthorized_and_health_stays_public() {
    let (store, _schema) = migrated_store().await;
    let probe = oneshot(&store, "GET", "/v1/session", None, None).await;
    assert_eq!(probe.status, 401, "a session probe without a cookie");

    let health = oneshot(&store, "GET", "/health", None, None).await;
    assert_eq!(health.status, 200, "GET /health stays public");
}
