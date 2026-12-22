//! Headquarters can open a vendor, a group, and an employee. A vendor caller cannot.

mod common;

use common::{
    migrated_store, oneshot, oneshot_bootstrap, oneshot_bootstrap_ready, oneshot_bootstrap_with,
    session_cookie,
};
use serde_json::json;

const PASSWORD: &str = "correct horse battery staple";

fn email() -> String {
    format!("{}@example.test", common::fake_id())
}

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = email();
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
    login(store, &address).await
}

async fn login(store: &storage_postgres::PgStore, address: &str) -> String {
    let response = oneshot(
        store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(response.status, 204, "login {address}");
    session_cookie(response.set_cookie.as_deref().expect("cookie"))
}

#[tokio::test]
async fn headquarters_creates_a_vendor_a_group_and_an_employee() {
    let (store, _schema) = migrated_store().await;
    let hq = email();
    let opened = oneshot_bootstrap(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": hq,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": ["vendor.create", "vendor_group.create", "vendor_employee.create"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(opened.status, 201, "headquarters account");
    let cookie = login(&store, &hq).await;

    let vendor = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&cookie),
        Some(&json!({"name": "North Stall"}).to_string()),
    )
    .await;
    assert_eq!(vendor.status, 201, "create vendor");
    let vendor_id = json_id(&vendor.body);

    let group = oneshot(
        &store,
        "POST",
        &format!("/v1/vendors/{vendor_id}/groups"),
        Some(&cookie),
        Some(&json!({"name": "Floor"}).to_string()),
    )
    .await;
    assert_eq!(group.status, 201, "create group");

    let employee = oneshot(
        &store,
        "POST",
        &format!("/v1/vendors/{vendor_id}/employees"),
        Some(&cookie),
        Some(
            &json!({
                "email": email(),
                "password": PASSWORD,
                "permissions": ["vendor.read"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(employee.status, 201, "create employee");
}

#[tokio::test]
async fn non_headquarters_cannot_create_a_vendor() {
    let (store, _schema) = migrated_store().await;
    let hq_cookie = headquarters(&store, &["vendor.create", "vendor_employee.create"]).await;
    let vendor = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&hq_cookie),
        Some(&json!({"name": "Vendor A"}).to_string()),
    )
    .await;
    assert_eq!(vendor.status, 201);
    let vendor_id = json_id(&vendor.body);
    let staff = email();
    let hired = oneshot(
        &store,
        "POST",
        &format!("/v1/vendors/{vendor_id}/employees"),
        Some(&hq_cookie),
        Some(
            &json!({
                "email": staff,
                "password": PASSWORD,
                "permissions": ["vendor.read"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(hired.status, 201, "vendor reader");
    let cookie = login(&store, &staff).await;

    let denied = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&cookie),
        Some(&json!({"name": "Should Fail"}).to_string()),
    )
    .await;
    assert_eq!(
        denied.status, 403,
        "a non-headquarters caller cannot create a vendor"
    );
}

#[tokio::test]
async fn bootstrap_requires_matching_operator_token_and_closes_after_first_hire() {
    let (store, _schema) = migrated_store().await;
    let body = json!({
        "email": email(),
        "password": PASSWORD,
        "scope": "hq",
        "permissions": ["vendor.create"],
    })
    .to_string();

    let missing = oneshot_bootstrap_ready(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        None,
        Some(&body),
    )
    .await;
    assert_eq!(missing.status, 401, "bootstrap without X-Ecom-Bootstrap");

    let wrong = oneshot_bootstrap_with(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(&body),
        "wrong-bootstrap-token",
    )
    .await;
    assert_eq!(wrong.status, 401, "bootstrap with a wrong token");

    let opened = oneshot_bootstrap(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(&body),
    )
    .await;
    assert_eq!(opened.status, 201, "first headquarters hire");

    let closed = oneshot_bootstrap(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": email(),
                "password": PASSWORD,
                "scope": "hq",
                "permissions": ["vendor.create"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(closed.status, 401, "second headquarters hire stays closed");
}

fn json_id(body: &[u8]) -> String {
    let value: serde_json::Value =
        serde_json::from_slice(body).unwrap_or_else(|e| panic!("json id: {e}"));
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("response id missing: {value}"))
        .to_string()
}
