//! Scope checks: no grants, vendor boundary, headquarters, warehouse, and a revoked role.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use storage_postgres::sqlx;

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

async fn deny_count(store: &storage_postgres::PgStore) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'rbac.deny'")
        .fetch_one(store.pool())
        .await
        .unwrap_or_else(|e| panic!("rbac.deny count: {e}"))
}

#[tokio::test]
async fn missing_cookie_is_unauthorized_on_a_privileged_route() {
    let (store, _schema) = migrated_store().await;
    let denied = oneshot(&store, "GET", "/v1/vendors", None, None).await;
    assert_eq!(
        denied.status, 401,
        "a privileged list without a cookie is unauthorized"
    );
    let health = oneshot(&store, "GET", "/health", None, None).await;
    assert_eq!(health.status, 200, "GET /health stays public");
    assert_eq!(
        deny_count(&store).await,
        0,
        "a missing session is 401 and must not write an rbac.deny row"
    );
}

#[tokio::test]
async fn user_with_zero_roles_is_forbidden() {
    let (store, _schema) = migrated_store().await;
    let hq_cookie = headquarters(&store, &["vendor_employee.create"]).await;
    let staff = email();
    let created = oneshot(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(&hq_cookie),
        Some(
            &json!({
                "email": staff,
                "password": PASSWORD,
                "permissions": [],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201, "employee with an empty grant list");
    let staff_cookie = login(&store, &staff).await;
    let denied = oneshot(&store, "GET", "/v1/vendors", Some(&staff_cookie), None).await;
    assert_eq!(denied.status, 403, "zero roles");
}

#[tokio::test]
async fn vendor_member_reads_own_vendor_and_denies_the_other() {
    let (store, _schema) = migrated_store().await;
    let hq_cookie = headquarters(&store, &["vendor.create", "vendor_employee.create"]).await;

    let vendor_a = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&hq_cookie),
        Some(&json!({"name": "Vendor A"}).to_string()),
    )
    .await;
    assert_eq!(vendor_a.status, 201, "create vendor A");
    let vendor_b = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&hq_cookie),
        Some(&json!({"name": "Vendor B"}).to_string()),
    )
    .await;
    assert_eq!(vendor_b.status, 201, "create vendor B");
    let id_a = json_id(&vendor_a.body);
    let id_b = json_id(&vendor_b.body);

    let staff = email();
    let hired = oneshot(
        &store,
        "POST",
        &format!("/v1/vendors/{id_a}/employees"),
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
    assert_eq!(hired.status, 201, "vendor A employee");

    let cookie = login(&store, &staff).await;
    let own = oneshot(
        &store,
        "GET",
        &format!("/v1/vendors/{id_a}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(own.status, 200, "vendor A reads its own id");

    let before = deny_count(&store).await;
    let other = oneshot(
        &store,
        "GET",
        &format!("/v1/vendors/{id_b}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        other.status, 403,
        "cross-vendor read is forbidden, not hidden"
    );
    assert_ne!(other.status, 404, "cross-vendor read must not be 404");
    let after = deny_count(&store).await;
    assert!(
        after > before,
        "cross-vendor denial must append an rbac.deny audit row"
    );
}

#[tokio::test]
async fn headquarters_with_vendor_read_sees_both_vendors() {
    let (store, _schema) = migrated_store().await;
    let hq = email();
    let hired = oneshot_bootstrap(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": hq,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": ["vendor.read", "vendor.create"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(hired.status, 201, "headquarters reader");
    let cookie = login(&store, &hq).await;

    let vendor_a = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&cookie),
        Some(&json!({"name": "Vendor A"}).to_string()),
    )
    .await;
    let vendor_b = oneshot(
        &store,
        "POST",
        "/v1/vendors",
        Some(&cookie),
        Some(&json!({"name": "Vendor B"}).to_string()),
    )
    .await;
    assert_eq!(vendor_a.status, 201);
    assert_eq!(vendor_b.status, 201);
    let id_a = json_id(&vendor_a.body);
    let id_b = json_id(&vendor_b.body);

    let read_a = oneshot(
        &store,
        "GET",
        &format!("/v1/vendors/{id_a}"),
        Some(&cookie),
        None,
    )
    .await;
    let read_b = oneshot(
        &store,
        "GET",
        &format!("/v1/vendors/{id_b}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(read_a.status, 200, "headquarters reads vendor A");
    assert_eq!(read_b.status, 200, "headquarters reads vendor B");
}

#[tokio::test]
async fn warehouse_staff_acts_only_on_the_granted_warehouse() {
    let (store, _schema) = migrated_store().await;
    let hq_cookie = headquarters(&store, &["warehouse.act", "vendor_employee.create"]).await;
    let first = oneshot(
        &store,
        "POST",
        "/v1/warehouses",
        Some(&hq_cookie),
        Some(&json!({"name": "Warehouse One"}).to_string()),
    )
    .await;
    let second = oneshot(
        &store,
        "POST",
        "/v1/warehouses",
        Some(&hq_cookie),
        Some(&json!({"name": "Warehouse Two"}).to_string()),
    )
    .await;
    assert_eq!(first.status, 201, "warehouse one");
    assert_eq!(second.status, 201, "warehouse two");
    let granted = json_id(&first.body);
    let other = json_id(&second.body);

    let staff = email();
    let hired = oneshot(
        &store,
        "POST",
        &format!("/v1/warehouses/{granted}/employees"),
        Some(&hq_cookie),
        Some(
            &json!({
                "email": staff,
                "password": PASSWORD,
                "permissions": ["warehouse.act"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(hired.status, 201, "warehouse staff");
    let cookie = login(&store, &staff).await;

    let allowed = oneshot(
        &store,
        "POST",
        &format!("/v1/warehouses/{granted}/act"),
        Some(&cookie),
        Some(&json!({"action": "count"}).to_string()),
    )
    .await;
    assert_eq!(allowed.status, 200, "granted warehouse act");
    let denied = oneshot(
        &store,
        "POST",
        &format!("/v1/warehouses/{other}/act"),
        Some(&cookie),
        Some(&json!({"action": "count"}).to_string()),
    )
    .await;
    assert_eq!(denied.status, 403, "another warehouse");
}

#[tokio::test]
async fn role_removed_after_login_is_forbidden_on_the_next_call() {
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
    assert_eq!(hired.status, 201);
    let user_id = json_id(&hired.body);
    let cookie = login(&store, &staff).await;

    let cleared = oneshot(
        &store,
        "DELETE",
        &format!("/v1/users/{user_id}/roles"),
        Some(&hq_cookie),
        None,
    )
    .await;
    assert_eq!(cleared.status, 204, "clear grants after login");

    let next = oneshot(
        &store,
        "GET",
        &format!("/v1/vendors/{vendor_id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(next.status, 403, "the next call after the role is removed");
}

#[tokio::test]
async fn unknown_permission_key_does_not_grant_access() {
    let (store, _schema) = migrated_store().await;
    let hq_cookie = headquarters(&store, &["vendor_employee.create"]).await;
    let staff = email();
    let hired = oneshot(
        &store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(&hq_cookie),
        Some(
            &json!({
                "email": staff,
                "password": PASSWORD,
                "permissions": ["not.a.catalog.key"],
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(hired.status, 201, "employee stored with an unknown key");
    let cookie = login(&store, &staff).await;
    let denied = oneshot(&store, "GET", "/v1/vendors", Some(&cookie), None).await;
    assert_eq!(denied.status, 403, "an unknown key grants nothing");
}

fn json_id(body: &[u8]) -> String {
    let value: Value = serde_json::from_slice(body).unwrap_or_else(|e| panic!("json id: {e}"));
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("response id missing: {value}"))
        .to_string()
}
