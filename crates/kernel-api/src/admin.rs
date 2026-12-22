//! Staff routes for vendors, warehouses, and role removal.
//!
//! Each handler loads the session, then asks the kernel to authorize the
//! catalog key and the resource id before any read or write. A missing
//! session is 401 and writes no `rbac.deny` row. A refused grant is 403
//! after that audit commits.

use std::collections::BTreeSet;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{
    KernelError, Permission, ResourceRef, StaffPlacement, authorize_and_audit, clear_staff_roles,
    hire_staff, load_session, open_vendor, open_vendor_group, open_warehouse,
};
use serde::{Deserialize, Serialize};
use storage_postgres::sqlx::{self, PgPool};
use tracing::{instrument, warn};
use uuid::Uuid;

use crate::health::AppState;
use crate::session::token_from_headers;

#[derive(Debug, Deserialize)]
pub(crate) struct NameBody {
    name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HireBody {
    email: String,
    password: String,
    permissions: Vec<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ActBody {
    action: String,
}

#[derive(Debug, Serialize)]
struct IdBody {
    id: String,
}

#[derive(Debug, Serialize)]
struct IdList {
    ids: Vec<String>,
}

struct ScopeSets {
    hq: bool,
    vendors: BTreeSet<Uuid>,
    warehouses: BTreeSet<Uuid>,
}

/// `POST /v1/vendors` — headquarters opens a vendor.
#[instrument(skip(state, headers, body))]
pub(crate) async fn create_vendor(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NameBody>,
) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::VendorCreate,
        ResourceRef::Headquarters,
    )
    .await
    {
        return response;
    }
    match open_vendor(state.store(), &body.name).await {
        Ok(id) => created(id),
        Err(_) => failure("vendor create failed"),
    }
}

/// `GET /v1/vendors` — headquarters sees every vendor; staff see their own.
#[instrument(skip(state, headers))]
pub(crate) async fn list_vendors(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if scope.hq {
        if let Err(response) = allow(
            &state,
            user_id,
            &scope,
            Permission::VendorRead,
            ResourceRef::Catalog,
        )
        .await
        {
            return response;
        }
        return vendor_list(&state, None).await;
    }
    if scope.vendors.is_empty() {
        if let Err(response) = allow(
            &state,
            user_id,
            &scope,
            Permission::VendorRead,
            ResourceRef::Vendor(Uuid::nil()),
        )
        .await
        {
            return response;
        }
    } else {
        for id in &scope.vendors {
            if let Err(response) = allow(
                &state,
                user_id,
                &scope,
                Permission::VendorRead,
                ResourceRef::Vendor(*id),
            )
            .await
            {
                return response;
            }
        }
    }
    let ids: Vec<Uuid> = scope.vendors.iter().copied().collect();
    vendor_list(&state, Some(&ids)).await
}

/// `GET /v1/vendors/{id}` — the id is authorized before the row is read.
#[instrument(skip(state, headers))]
pub(crate) async fn get_vendor(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::VendorRead,
        ResourceRef::Vendor(id),
    )
    .await
    {
        return response;
    }
    match exists(
        state.store().pool(),
        "SELECT EXISTS(SELECT 1 FROM vendors WHERE id = $1)",
        id,
    )
    .await
    {
        Ok(true) => ok_id(id),
        Ok(false) => empty(StatusCode::NOT_FOUND),
        Err(()) => failure("vendor lookup failed"),
    }
}

/// `POST /v1/vendors/{id}/groups` — headquarters opens a group under the vendor.
#[instrument(skip(state, headers, body))]
pub(crate) async fn create_vendor_group(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<NameBody>,
) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::VendorGroupCreate,
        ResourceRef::Headquarters,
    )
    .await
    {
        return response;
    }
    if let Err(response) = require_vendor(&state, id).await {
        return response;
    }
    match open_vendor_group(state.store(), id, &body.name).await {
        Ok(group_id) => created(group_id),
        Err(_) => failure("vendor group create failed"),
    }
}

/// `POST /v1/vendors/{id}/employees` — headquarters hires vendor staff.
///
/// The id `placeholder` with no cookie and `scope` `hq` opens the first
/// headquarters account when none exists yet.
#[instrument(skip(state, headers, body))]
pub(crate) async fn create_vendor_employee(
    State(state): State<AppState>,
    Path(vendor_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<HireBody>,
) -> Response {
    if vendor_id == "placeholder" && token_from_headers(&headers).is_none() {
        return open_first_headquarters(&state, &body).await;
    }
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::VendorEmployeeCreate,
        ResourceRef::Headquarters,
    )
    .await
    {
        return response;
    }
    if vendor_id == "placeholder" {
        return hire(&state, &body, StaffPlacement::Unscoped).await;
    }
    let Ok(id) = Uuid::parse_str(&vendor_id) else {
        return empty(StatusCode::BAD_REQUEST);
    };
    if let Err(response) = require_vendor(&state, id).await {
        return response;
    }
    hire(&state, &body, StaffPlacement::Vendor(id)).await
}

/// `POST /v1/warehouses` — headquarters opens a warehouse.
#[instrument(skip(state, headers, body))]
pub(crate) async fn create_warehouse(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NameBody>,
) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::WarehouseAct,
        ResourceRef::Headquarters,
    )
    .await
    {
        return response;
    }
    match open_warehouse(state.store(), &body.name).await {
        Ok(id) => created(id),
        Err(_) => failure("warehouse create failed"),
    }
}

/// `GET /v1/warehouses/{id}` — the id is authorized before the row is read.
#[instrument(skip(state, headers))]
pub(crate) async fn get_warehouse(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::WarehouseRead,
        ResourceRef::Warehouse(id),
    )
    .await
    {
        return response;
    }
    match exists(
        state.store().pool(),
        "SELECT EXISTS(SELECT 1 FROM warehouses WHERE id = $1)",
        id,
    )
    .await
    {
        Ok(true) => ok_id(id),
        Ok(false) => empty(StatusCode::NOT_FOUND),
        Err(()) => failure("warehouse lookup failed"),
    }
}

/// `POST /v1/warehouses/{id}/act` — allowed act returns 200 and changes nothing.
#[instrument(skip(state, headers, body))]
pub(crate) async fn act_warehouse(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<ActBody>,
) -> Response {
    let _action = body.action;
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::WarehouseAct,
        ResourceRef::Warehouse(id),
    )
    .await
    {
        return response;
    }
    empty(StatusCode::OK)
}

/// `POST /v1/warehouses/{id}/employees` — headquarters hires warehouse staff.
#[instrument(skip(state, headers, body))]
pub(crate) async fn create_warehouse_employee(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<HireBody>,
) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::VendorEmployeeCreate,
        ResourceRef::Headquarters,
    )
    .await
    {
        return response;
    }
    if let Err(response) = require_warehouse(&state, id).await {
        return response;
    }
    hire(&state, &body, StaffPlacement::Warehouse(id)).await
}

/// `DELETE /v1/users/{id}/roles` — headquarters clears grants without revoking the session.
#[instrument(skip(state, headers))]
pub(crate) async fn clear_roles(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let (user_id, scope) = match caller(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = allow(
        &state,
        user_id,
        &scope,
        Permission::VendorEmployeeCreate,
        ResourceRef::Headquarters,
    )
    .await
    {
        return response;
    }
    match clear_staff_roles(state.store(), id).await {
        Ok(()) => empty(StatusCode::NO_CONTENT),
        Err(_) => failure("role clear failed"),
    }
}

async fn open_first_headquarters(state: &AppState, body: &HireBody) -> Response {
    if body.scope.as_deref() != Some("hq") {
        return empty(StatusCode::UNAUTHORIZED);
    }
    let count = match sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM user_hq_scope")
        .fetch_one(state.store().pool())
        .await
    {
        Ok(count) => count,
        Err(_) => return failure("headquarters count failed"),
    };
    if count != 0 {
        return empty(StatusCode::UNAUTHORIZED);
    }
    hire(state, body, StaffPlacement::Headquarters).await
}

async fn hire(state: &AppState, body: &HireBody, placement: StaffPlacement) -> Response {
    match hire_staff(
        state.store(),
        &body.email,
        &body.password,
        placement,
        &body.permissions,
    )
    .await
    {
        Ok(id) => created(id),
        Err(_) => failure("staff hire failed"),
    }
}

async fn caller(state: &AppState, headers: &HeaderMap) -> Result<(Uuid, ScopeSets), Response> {
    let Some(token) = token_from_headers(headers) else {
        return Err(empty(StatusCode::UNAUTHORIZED));
    };
    let subject = match load_session(state.store(), &token).await {
        Ok(subject) => subject,
        Err(err) if err.is_not_found() => return Err(empty(StatusCode::UNAUTHORIZED)),
        Err(_) => return Err(failure("session load failed")),
    };
    let scope = match load_scope(state.store().pool(), subject.user_id).await {
        Ok(scope) => scope,
        Err(()) => return Err(failure("scope load failed")),
    };
    Ok((subject.user_id, scope))
}

async fn allow(
    state: &AppState,
    user_id: Uuid,
    scope: &ScopeSets,
    permission: Permission,
    resource: ResourceRef,
) -> Result<(), Response> {
    match authorize_and_audit(
        state.store(),
        Some(user_id),
        permission,
        resource,
        scope.hq,
        &scope.vendors,
        &scope.warehouses,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(KernelError::Denied) => Err(empty(StatusCode::FORBIDDEN)),
        Err(_) => Err(failure("authorization failed")),
    }
}

async fn load_scope(pool: &PgPool, user_id: Uuid) -> Result<ScopeSets, ()> {
    let hq = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM user_hq_scope WHERE user_id = $1)",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .map_err(|_| ())?;
    let vendors =
        sqlx::query_scalar::<_, Uuid>("SELECT vendor_id FROM user_vendor_scope WHERE user_id = $1")
            .bind(user_id)
            .fetch_all(pool)
            .await
            .map_err(|_| ())?;
    let warehouses = sqlx::query_scalar::<_, Uuid>(
        "SELECT warehouse_id FROM user_warehouse_scope WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|_| ())?;
    Ok(ScopeSets {
        hq,
        vendors: vendors.into_iter().collect(),
        warehouses: warehouses.into_iter().collect(),
    })
}

async fn vendor_list(state: &AppState, only: Option<&[Uuid]>) -> Response {
    let rows = match only {
        None => {
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM vendors ORDER BY id")
                .fetch_all(state.store().pool())
                .await
        }
        Some(ids) => {
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM vendors WHERE id = ANY($1) ORDER BY id")
                .bind(ids)
                .fetch_all(state.store().pool())
                .await
        }
    };
    match rows {
        Ok(ids) => (
            StatusCode::OK,
            Json(IdList {
                ids: ids.into_iter().map(|id| id.to_string()).collect(),
            }),
        )
            .into_response(),
        Err(_) => failure("vendor list failed"),
    }
}

async fn require_vendor(state: &AppState, id: Uuid) -> Result<(), Response> {
    match exists(
        state.store().pool(),
        "SELECT EXISTS(SELECT 1 FROM vendors WHERE id = $1)",
        id,
    )
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(empty(StatusCode::NOT_FOUND)),
        Err(()) => Err(failure("vendor lookup failed")),
    }
}

async fn require_warehouse(state: &AppState, id: Uuid) -> Result<(), Response> {
    match exists(
        state.store().pool(),
        "SELECT EXISTS(SELECT 1 FROM warehouses WHERE id = $1)",
        id,
    )
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(empty(StatusCode::NOT_FOUND)),
        Err(()) => Err(failure("warehouse lookup failed")),
    }
}

async fn exists(pool: &PgPool, sql: &'static str, id: Uuid) -> Result<bool, ()> {
    sqlx::query_scalar::<_, bool>(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(|_| ())
}

fn created(id: Uuid) -> Response {
    (StatusCode::CREATED, Json(IdBody { id: id.to_string() })).into_response()
}

fn ok_id(id: Uuid) -> Response {
    (StatusCode::OK, Json(IdBody { id: id.to_string() })).into_response()
}

fn failure(message: &'static str) -> Response {
    warn!("{message}");
    empty(StatusCode::INTERNAL_SERVER_ERROR)
}

fn empty(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}
