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
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{
    KernelError, Permission, ResourceRef, StaffPlacement, authorize_and_audit,
    bootstrap_headquarters, clear_staff_roles, hire_staff, list_vendor_ids, load_session,
    load_staff_scope, open_vendor, open_vendor_group, open_warehouse, vendor_record_exists,
    warehouse_record_exists,
};
use serde::{Deserialize, Serialize};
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
    match vendor_record_exists(state.store(), id).await {
        Ok(true) => ok_id(id),
        Ok(false) => empty(StatusCode::NOT_FOUND),
        Err(_) => failure("vendor lookup failed"),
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
/// The id `placeholder` with no cookie, `scope` `hq`, and a matching
/// `X-Ecom-Bootstrap` header opens the first headquarters account when none
/// exists yet. A missing or wrong token is 401. After a headquarters binding
/// exists, that path stays 401.
#[instrument(skip(state, headers, body))]
pub(crate) async fn create_vendor_employee(
    State(state): State<AppState>,
    Path(vendor_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<HireBody>,
) -> Response {
    if vendor_id == "placeholder" && token_from_headers(&headers).is_none() {
        return open_first_headquarters(&state, &headers, &body).await;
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
    match warehouse_record_exists(state.store(), id).await {
        Ok(true) => ok_id(id),
        Ok(false) => empty(StatusCode::NOT_FOUND),
        Err(_) => failure("warehouse lookup failed"),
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

/// Operator token required to open the first headquarters account.
const BOOTSTRAP_HEADER: HeaderName = HeaderName::from_static("x-ecom-bootstrap");

async fn open_first_headquarters(
    state: &AppState,
    headers: &HeaderMap,
    body: &HireBody,
) -> Response {
    if !bootstrap_authorized(state, headers) || body.scope.as_deref() != Some("hq") {
        return empty(StatusCode::UNAUTHORIZED);
    }
    match bootstrap_headquarters(
        state.store(),
        &body.email,
        &body.password,
        &body.permissions,
    )
    .await
    {
        Ok(id) => created(id),
        Err(KernelError::BootstrapClosed) => empty(StatusCode::UNAUTHORIZED),
        Err(_) => failure("staff hire failed"),
    }
}

/// Reports whether the request carries the configured operator bootstrap token.
///
/// A missing AppState token fails closed. The token is not logged.
fn bootstrap_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.bootstrap_token() else {
        return false;
    };
    let Some(presented) = headers
        .get(&BOOTSTRAP_HEADER)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    tokens_match(presented.as_bytes(), expected.as_bytes())
}

/// Compares bootstrap tokens without an early exit on the first differing byte.
fn tokens_match(presented: &[u8], expected: &[u8]) -> bool {
    let mut diff = presented.len() ^ expected.len();
    let scan = expected.len().max(1);
    for index in 0..scan {
        let left = presented.get(index).copied().unwrap_or(0);
        let right = expected.get(index).copied().unwrap_or(0);
        diff |= usize::from(left ^ right);
    }
    diff == 0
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
    let scope = match load_staff_scope(state.store(), subject.user_id).await {
        Ok(loaded) => ScopeSets {
            hq: loaded.headquarters,
            vendors: loaded.vendor_ids.into_iter().collect(),
            warehouses: loaded.warehouse_ids.into_iter().collect(),
        },
        Err(_) => return Err(failure("scope load failed")),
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

async fn vendor_list(state: &AppState, only: Option<&[Uuid]>) -> Response {
    match list_vendor_ids(state.store(), only).await {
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
    match vendor_record_exists(state.store(), id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(empty(StatusCode::NOT_FOUND)),
        Err(_) => Err(failure("vendor lookup failed")),
    }
}

async fn require_warehouse(state: &AppState, id: Uuid) -> Result<(), Response> {
    match warehouse_record_exists(state.store(), id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(empty(StatusCode::NOT_FOUND)),
        Err(_) => Err(failure("warehouse lookup failed")),
    }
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
