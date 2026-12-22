use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{
    KernelError, Permission, ResourceRef, authorize_and_audit, load_session, load_staff_scope,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use storage_contract::{
    AuditEvent, CatalogInventoryPort, InventoryLevelRow, ProductRow, ReserveOutcome,
    StockReservationRow, StoragePort, StorageTx, WarehouseRow,
};
use uuid::Uuid;

use crate::AppState;
use crate::session::token_from_headers;

#[derive(Debug, Deserialize)]
pub(crate) struct CreateProductRequest {
    vendor_id: Uuid,
    sku: String,
    title: String,
    currency: String,
    price_minor: i64,
}

#[derive(Debug, Serialize)]
pub(crate) struct ProductView {
    id: Uuid,
    vendor_id: Uuid,
    sku: String,
    title: String,
    currency: String,
    price_minor: i64,
    active: bool,
}

impl From<ProductRow> for ProductView {
    fn from(r: ProductRow) -> Self {
        Self {
            id: r.id,
            vendor_id: r.vendor_id,
            sku: r.sku,
            title: r.title,
            currency: r.currency,
            price_minor: r.price_minor,
            active: r.active,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateWarehouseRequest {
    vendor_id: Uuid,
    code: String,
    name: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct WarehouseView {
    id: Uuid,
    vendor_id: Uuid,
    code: String,
    name: String,
}

impl From<WarehouseRow> for WarehouseView {
    fn from(r: WarehouseRow) -> Self {
        Self {
            id: r.id,
            vendor_id: r.vendor_id,
            code: r.code,
            name: r.name,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct SetInventoryRequest {
    on_hand: i64,
}

#[derive(Debug, Serialize)]
pub(crate) struct InventoryView {
    warehouse_id: Uuid,
    product_id: Uuid,
    on_hand: i64,
    reserved: i64,
    available: i64,
}

impl From<InventoryLevelRow> for InventoryView {
    fn from(r: InventoryLevelRow) -> Self {
        Self {
            warehouse_id: r.warehouse_id,
            product_id: r.product_id,
            on_hand: r.on_hand,
            reserved: r.reserved,
            available: r.on_hand - r.reserved,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReserveStockRequest {
    warehouse_id: Uuid,
    product_id: Uuid,
    quantity: i64,
    idempotency_key: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct ReservationView {
    id: Uuid,
    warehouse_id: Uuid,
    product_id: Uuid,
    quantity: i64,
    status: String,
    idempotency_key: String,
}

impl From<StockReservationRow> for ReservationView {
    fn from(r: StockReservationRow) -> Self {
        Self {
            id: r.id,
            warehouse_id: r.warehouse_id,
            product_id: r.product_id,
            quantity: r.quantity,
            status: r.status,
            idempotency_key: r.idempotency_key,
        }
    }
}

pub(crate) async fn create_product_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateProductRequest>,
) -> Response {
    if body.sku.trim().is_empty()
        || body.title.trim().is_empty()
        || body.currency.trim().len() != 3
        || body.price_minor < 0
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid product payload" })),
        )
            .into_response();
    }
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::CatalogWrite,
        ResourceRef::Vendor(body.vendor_id),
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let row = ProductRow {
        id: Uuid::now_v7(),
        vendor_id: body.vendor_id,
        sku: body.sku.trim().to_string(),
        title: body.title.trim().to_string(),
        currency: body.currency.trim().to_uppercase(),
        price_minor: body.price_minor,
        active: true,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if tx.create_product(&row).await.is_err() {
        let _ = tx.rollback().await;
        return StatusCode::CONFLICT.into_response();
    }
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("product:{}", row.id);
    let payload = serde_json::to_vec(&json!({ "sku": row.sku, "vendor_id": row.vendor_id })).ok();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "product.create",
        subject: Some(&subject_str),
        payload: payload.as_deref(),
    };
    if tx.insert_audit(&audit).await.is_err() || tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (StatusCode::CREATED, Json(ProductView::from(row))).into_response()
}

pub(crate) async fn list_products_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_permission(
        &state,
        &headers,
        Permission::CatalogRead,
        ResourceRef::Headquarters,
    )
    .await
    {
        return resp;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.list_products().await {
        Ok(rows) => {
            let _ = tx.commit().await;
            let views: Vec<ProductView> = rows.into_iter().map(ProductView::from).collect();
            (StatusCode::OK, Json(views)).into_response()
        }
        Err(_) => {
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn create_warehouse_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateWarehouseRequest>,
) -> Response {
    if body.code.trim().is_empty() || body.name.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid warehouse payload" })),
        )
            .into_response();
    }
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::CatalogWrite,
        ResourceRef::Vendor(body.vendor_id),
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let row = WarehouseRow {
        id: Uuid::now_v7(),
        vendor_id: body.vendor_id,
        code: body.code.trim().to_string(),
        name: body.name.trim().to_string(),
    };
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if tx.create_warehouse(&row).await.is_err() {
        let _ = tx.rollback().await;
        return StatusCode::CONFLICT.into_response();
    }
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("warehouse:{}", row.id);
    let payload = serde_json::to_vec(&json!({ "code": row.code })).ok();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "warehouse.create",
        subject: Some(&subject_str),
        payload: payload.as_deref(),
    };
    if tx.insert_audit(&audit).await.is_err() || tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (StatusCode::CREATED, Json(WarehouseView::from(row))).into_response()
}

pub(crate) async fn list_warehouses_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_permission(
        &state,
        &headers,
        Permission::CatalogRead,
        ResourceRef::Headquarters,
    )
    .await
    {
        return resp;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.list_warehouses().await {
        Ok(rows) => {
            let _ = tx.commit().await;
            let views: Vec<WarehouseView> = rows.into_iter().map(WarehouseView::from).collect();
            (StatusCode::OK, Json(views)).into_response()
        }
        Err(_) => {
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn set_inventory_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((warehouse_id, product_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<SetInventoryRequest>,
) -> Response {
    if body.on_hand < 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "on_hand must be non-negative" })),
        )
            .into_response();
    }
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::InventoryManage,
        ResourceRef::Warehouse(warehouse_id),
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let level = match tx
        .set_inventory_on_hand(warehouse_id, product_id, body.on_hand)
        .await
    {
        Ok(row) => row,
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("inventory:{warehouse_id}:{product_id}");
    let payload = serde_json::to_vec(&json!({ "on_hand": level.on_hand })).ok();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "inventory.set",
        subject: Some(&subject_str),
        payload: payload.as_deref(),
    };
    if tx.insert_audit(&audit).await.is_err() || tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (StatusCode::OK, Json(InventoryView::from(level))).into_response()
}

pub(crate) async fn get_inventory_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((warehouse_id, product_id)): Path<(Uuid, Uuid)>,
) -> Response {
    if let Err(resp) = require_permission(
        &state,
        &headers,
        Permission::CatalogRead,
        ResourceRef::Warehouse(warehouse_id),
    )
    .await
    {
        return resp;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.get_inventory_level(warehouse_id, product_id).await {
        Ok(Some(row)) => {
            let _ = tx.commit().await;
            (StatusCode::OK, Json(InventoryView::from(row))).into_response()
        }
        Ok(None) => {
            let _ = tx.commit().await;
            StatusCode::NOT_FOUND.into_response()
        }
        Err(_) => {
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn reserve_stock_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ReserveStockRequest>,
) -> Response {
    if body.quantity <= 0 || body.idempotency_key.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid reservation request" })),
        )
            .into_response();
    }
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::InventoryManage,
        ResourceRef::Warehouse(body.warehouse_id),
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let req_row = StockReservationRow {
        id: Uuid::now_v7(),
        warehouse_id: body.warehouse_id,
        product_id: body.product_id,
        quantity: body.quantity,
        status: "active".to_string(),
        idempotency_key: body.idempotency_key.trim().to_string(),
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.reserve_stock(&req_row).await {
        Ok(ReserveOutcome::Reserved(row)) => {
            let actor_str = format!("staff:{actor_id}");
            let subject_str = format!("reservation:{}", row.id);
            let payload = serde_json::to_vec(&json!({
                "warehouse_id": row.warehouse_id,
                "product_id": row.product_id,
                "quantity": row.quantity,
            }))
            .ok();
            let audit = AuditEvent {
                actor: &actor_str,
                action: "inventory.reserve",
                subject: Some(&subject_str),
                payload: payload.as_deref(),
            };
            if tx.insert_audit(&audit).await.is_err() || tx.commit().await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            (StatusCode::CREATED, Json(ReservationView::from(row))).into_response()
        }
        Ok(ReserveOutcome::InsufficientStock) => {
            let _ = tx.rollback().await;
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": "insufficient available stock" })),
            )
                .into_response()
        }
        Err(_) => {
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn release_reservation_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(reservation_id): Path<Uuid>,
) -> Response {
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::InventoryManage,
        ResourceRef::Headquarters,
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.release_reservation(reservation_id).await {
        Ok(Some(row)) => {
            let actor_str = format!("staff:{actor_id}");
            let subject_str = format!("reservation:{}", row.id);
            let audit = AuditEvent {
                actor: &actor_str,
                action: "inventory.release",
                subject: Some(&subject_str),
                payload: None,
            };
            if tx.insert_audit(&audit).await.is_err() || tx.commit().await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            (StatusCode::OK, Json(ReservationView::from(row))).into_response()
        }
        Ok(None) => {
            let _ = tx.rollback().await;
            StatusCode::NOT_FOUND.into_response()
        }
        Err(_) => {
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn commit_reservation_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(reservation_id): Path<Uuid>,
) -> Response {
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::InventoryManage,
        ResourceRef::Headquarters,
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.commit_reservation(reservation_id).await {
        Ok(Some(row)) => {
            let actor_str = format!("staff:{actor_id}");
            let subject_str = format!("reservation:{}", row.id);
            let audit = AuditEvent {
                actor: &actor_str,
                action: "inventory.commit",
                subject: Some(&subject_str),
                payload: None,
            };
            if tx.insert_audit(&audit).await.is_err() || tx.commit().await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            (StatusCode::OK, Json(ReservationView::from(row))).into_response()
        }
        Ok(None) => {
            let _ = tx.rollback().await;
            StatusCode::NOT_FOUND.into_response()
        }
        Err(_) => {
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn require_permission(
    state: &AppState,
    headers: &HeaderMap,
    permission: Permission,
    resource: ResourceRef,
) -> Result<Uuid, Response> {
    let raw_token =
        token_from_headers(headers).ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
    let user = load_session(state.store(), &raw_token)
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED.into_response())?;
    let scope = load_staff_scope(state.store(), user.user_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    let vendors: BTreeSet<Uuid> = scope.vendor_ids.into_iter().collect();
    let warehouses: BTreeSet<Uuid> = scope.warehouse_ids.into_iter().collect();

    match authorize_and_audit(
        state.store(),
        Some(user.user_id),
        permission,
        resource,
        scope.headquarters,
        &vendors,
        &warehouses,
    )
    .await
    {
        Ok(()) => Ok(user.user_id),
        Err(KernelError::Denied) => Err(StatusCode::FORBIDDEN.into_response()),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}
