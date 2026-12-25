use std::collections::{BTreeMap, BTreeSet};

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
    AuditEvent, CatalogInventoryPort, InventoryLevelRow, PersistError, ProductRow,
    ProductVariantRow, ReserveOutcome, StockReservationRow, StoragePort, StorageTx, WarehouseRow,
};
use time::{Duration as TimeDuration, OffsetDateTime};
use uuid::Uuid;

/// Lifetime of a stock reservation when the caller does not pick one.
pub const DEFAULT_RESERVATION_TTL_SECONDS: i64 = 900;
/// Longest lifetime a caller may request for a stock reservation.
pub const MAX_RESERVATION_TTL_SECONDS: i64 = 86_400;
/// Lifetime of the stock reservation that backs an order until it is paid.
pub(crate) const ORDER_RESERVATION_TTL_SECONDS: i64 = 86_400;

use crate::AppState;
use crate::session::token_from_headers;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateProductVariantRequest {
    sku: String,
    size: String,
    color: String,
    #[serde(default)]
    price_minor: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateProductRequest {
    vendor_id: Uuid,
    sku: String,
    title: String,
    currency: String,
    price_minor: i64,
    #[serde(default)]
    variants: Vec<CreateProductVariantRequest>,
    #[serde(default)]
    tax_code: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ProductVariantView {
    id: Uuid,
    product_id: Uuid,
    sku: String,
    size: String,
    color: String,
    price_minor: Option<i64>,
    active: bool,
}

impl From<ProductVariantRow> for ProductVariantView {
    fn from(r: ProductVariantRow) -> Self {
        Self {
            id: r.id,
            product_id: r.product_id,
            sku: r.sku,
            size: r.size,
            color: r.color,
            price_minor: r.price_minor,
            active: r.active,
        }
    }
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
    tax_code: Option<String>,
    variants: Vec<ProductVariantView>,
}

impl ProductView {
    fn from_parts(r: ProductRow, variants: Vec<ProductVariantRow>) -> Self {
        Self {
            id: r.id,
            vendor_id: r.vendor_id,
            sku: r.sku,
            title: r.title,
            currency: r.currency,
            price_minor: r.price_minor,
            active: r.active,
            tax_code: r.tax_code,
            variants: variants.into_iter().map(ProductVariantView::from).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateWarehouseRequest {
    vendor_id: Uuid,
    code: String,
    name: String,
    #[serde(default)]
    state_code: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WarehouseView {
    id: Uuid,
    vendor_id: Uuid,
    code: String,
    name: String,
    state_code: Option<String>,
}

impl From<WarehouseRow> for WarehouseView {
    fn from(r: WarehouseRow) -> Self {
        Self {
            id: r.id,
            vendor_id: r.vendor_id,
            code: r.code,
            name: r.name,
            state_code: r.state_code,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub(crate) struct ReserveStockRequest {
    warehouse_id: Uuid,
    product_id: Uuid,
    quantity: i64,
    idempotency_key: String,
    #[serde(default)]
    ttl_seconds: Option<i64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ReservationView {
    id: Uuid,
    warehouse_id: Uuid,
    product_id: Uuid,
    quantity: i64,
    status: String,
    idempotency_key: String,
    expires_at_unix: i64,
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
            expires_at_unix: r.expires_at.unix_timestamp(),
        }
    }
}

fn is_valid_iso_currency(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == 3 && trimmed.bytes().all(|b| b.is_ascii_alphabetic())
}

pub(crate) fn map_write_error(context: &'static str, err: &PersistError) -> Response {
    match err {
        PersistError::Conflict { .. } => StatusCode::CONFLICT.into_response(),
        _ => {
            tracing::error!(error = %err, context, "catalog persistence error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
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
        || !is_valid_iso_currency(&body.currency)
        || body.price_minor < 0
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid product payload" })),
        )
            .into_response();
    }

    let mut seen_skus = BTreeSet::new();
    let mut seen_attrs = BTreeSet::new();
    for v in &body.variants {
        let v_sku = v.sku.trim();
        let v_size = v.size.trim();
        let v_color = v.color.trim();
        if v_sku.is_empty()
            || v_size.is_empty()
            || v_color.is_empty()
            || v.price_minor.is_some_and(|p| p < 0)
            || !seen_skus.insert(v_sku.to_string())
            || !seen_attrs.insert((v_size.to_lowercase(), v_color.to_lowercase()))
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid or duplicate product variant payload" })),
            )
                .into_response();
        }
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

    let product_id = Uuid::now_v7();
    let row = ProductRow {
        id: product_id,
        vendor_id: body.vendor_id,
        sku: body.sku.trim().to_string(),
        title: body.title.trim().to_string(),
        currency: body.currency.trim().to_uppercase(),
        price_minor: body.price_minor,
        active: true,
        tax_code: body
            .tax_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };

    let variant_rows: Vec<ProductVariantRow> = body
        .variants
        .into_iter()
        .map(|v| ProductVariantRow {
            id: Uuid::now_v7(),
            product_id,
            sku: v.sku.trim().to_string(),
            size: v.size.trim().to_string(),
            color: v.color.trim().to_string(),
            price_minor: v.price_minor,
            active: true,
        })
        .collect();

    let payload = match serde_json::to_vec(&json!({
        "sku": row.sku,
        "vendor_id": row.vendor_id,
        "variant_count": variant_rows.len(),
    })) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::error!(error = %err, "failed to serialize product audit payload");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if let Err(err) = tx.create_product(&row).await {
        let _ = tx.rollback().await;
        return map_write_error("create_product", &err);
    }
    if !variant_rows.is_empty()
        && let Err(err) = tx.create_product_variants(&variant_rows).await
    {
        let _ = tx.rollback().await;
        return map_write_error("create_product_variants", &err);
    }

    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("product:{}", row.id);
    let audit = AuditEvent {
        actor: &actor_str,
        action: "product.create",
        subject: Some(&subject_str),
        payload: Some(&payload),
    };
    if tx.insert_audit(&audit).await.is_err() || tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (
        StatusCode::CREATED,
        Json(ProductView::from_parts(row, variant_rows)),
    )
        .into_response()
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
    let products = match tx.list_products().await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to list products");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let all_variants = match tx.list_all_product_variants().await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to list product variants");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    let mut by_product: BTreeMap<Uuid, Vec<ProductVariantRow>> = BTreeMap::new();
    for v in all_variants {
        by_product.entry(v.product_id).or_default().push(v);
    }
    let views: Vec<ProductView> = products
        .into_iter()
        .map(|p| {
            let vars = by_product.remove(&p.id).unwrap_or_default();
            ProductView::from_parts(p, vars)
        })
        .collect();
    (StatusCode::OK, Json(views)).into_response()
}

pub(crate) async fn get_product_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(product_id): Path<Uuid>,
) -> Response {
    let user_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let product = match tx.find_product(product_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load product");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let variants = match tx.list_product_variants(product_id).await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load product variants");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    if let Err(resp) = authorize_user(
        &state,
        user_id,
        Permission::CatalogRead,
        ResourceRef::Vendor(product.vendor_id),
    )
    .await
    {
        return resp;
    }

    (
        StatusCode::OK,
        Json(ProductView::from_parts(product, variants)),
    )
        .into_response()
}

pub(crate) async fn list_product_variants_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(product_id): Path<Uuid>,
) -> Response {
    let user_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let product = match tx.find_product(product_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load product for variants");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let variants = match tx.list_product_variants(product_id).await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to list product variants");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    if let Err(resp) = authorize_user(
        &state,
        user_id,
        Permission::CatalogRead,
        ResourceRef::Vendor(product.vendor_id),
    )
    .await
    {
        return resp;
    }

    let views: Vec<ProductVariantView> =
        variants.into_iter().map(ProductVariantView::from).collect();
    (StatusCode::OK, Json(views)).into_response()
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
        state_code: body
            .state_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    let payload = match serde_json::to_vec(&json!({ "code": row.code })) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::error!(error = %err, "failed to serialize warehouse audit payload");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if let Err(err) = tx.create_warehouse(&row).await {
        let _ = tx.rollback().await;
        return map_write_error("create_warehouse", &err);
    }
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("warehouse:{}", row.id);
    let audit = AuditEvent {
        actor: &actor_str,
        action: "warehouse.create",
        subject: Some(&subject_str),
        payload: Some(&payload),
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
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to list warehouses");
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
        Err(err) => {
            let _ = tx.rollback().await;
            return map_write_error("set_inventory_on_hand", &err);
        }
    };
    let payload = match serde_json::to_vec(&json!({ "on_hand": level.on_hand })) {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to serialize inventory audit payload");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("inventory:{warehouse_id}:{product_id}");
    let audit = AuditEvent {
        actor: &actor_str,
        action: "inventory.set",
        subject: Some(&subject_str),
        payload: Some(&payload),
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
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to read inventory level");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn reserve_stock_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ReserveStockRequest>,
) -> Response {
    let ttl_seconds = body.ttl_seconds.unwrap_or(DEFAULT_RESERVATION_TTL_SECONDS);
    if body.quantity <= 0
        || body.idempotency_key.trim().is_empty()
        || !(1..=MAX_RESERVATION_TTL_SECONDS).contains(&ttl_seconds)
    {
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
        expires_at: OffsetDateTime::now_utc() + TimeDuration::seconds(ttl_seconds),
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.reserve_stock(&req_row).await {
        Ok(ReserveOutcome::Reserved(row)) => {
            let payload = match serde_json::to_vec(&json!({
                "warehouse_id": row.warehouse_id,
                "product_id": row.product_id,
                "quantity": row.quantity,
            })) {
                Ok(bytes) => bytes,
                Err(err) => {
                    let _ = tx.rollback().await;
                    tracing::error!(error = %err, "failed to serialize reservation audit payload");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };
            let actor_str = format!("staff:{actor_id}");
            let subject_str = format!("reservation:{}", row.id);
            let audit = AuditEvent {
                actor: &actor_str,
                action: "inventory.reserve",
                subject: Some(&subject_str),
                payload: Some(&payload),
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
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to reserve stock");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn release_reservation_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(reservation_id): Path<Uuid>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut lookup_tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let existing = match lookup_tx.find_reservation(reservation_id).await {
        Ok(Some(row)) => {
            let _ = lookup_tx.commit().await;
            row
        }
        Ok(None) => {
            let _ = lookup_tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = lookup_tx.rollback().await;
            tracing::error!(error = %err, "failed to look up reservation for release");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if let Err(resp) = authorize_user(
        &state,
        actor_id,
        Permission::InventoryManage,
        ResourceRef::Warehouse(existing.warehouse_id),
    )
    .await
    {
        return resp;
    }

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
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to release reservation");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn commit_reservation_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(reservation_id): Path<Uuid>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut lookup_tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let existing = match lookup_tx.find_reservation(reservation_id).await {
        Ok(Some(row)) => {
            let _ = lookup_tx.commit().await;
            row
        }
        Ok(None) => {
            let _ = lookup_tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = lookup_tx.rollback().await;
            tracing::error!(error = %err, "failed to look up reservation for commit");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if let Err(resp) = authorize_user(
        &state,
        actor_id,
        Permission::InventoryManage,
        ResourceRef::Warehouse(existing.warehouse_id),
    )
    .await
    {
        return resp;
    }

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
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to commit reservation");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn authenticate_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Uuid, Response> {
    let raw_token =
        token_from_headers(headers).ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
    let user = load_session(state.store(), &raw_token)
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED.into_response())?;
    Ok(user.user_id)
}

pub(crate) async fn authorize_user(
    state: &AppState,
    user_id: Uuid,
    permission: Permission,
    resource: ResourceRef,
) -> Result<(), Response> {
    let scope = load_staff_scope(state.store(), user_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    let vendors: BTreeSet<Uuid> = scope.vendor_ids.into_iter().collect();
    let warehouses: BTreeSet<Uuid> = scope.warehouse_ids.into_iter().collect();

    match authorize_and_audit(
        state.store(),
        Some(user_id),
        permission,
        resource,
        scope.headquarters,
        &vendors,
        &warehouses,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(KernelError::Denied) => Err(StatusCode::FORBIDDEN.into_response()),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

/// Requires the `order.write` grant. Catalog scope does not add a vendor or warehouse check.
pub(crate) async fn require_order_write(state: &AppState, user_id: Uuid) -> Result<(), Response> {
    authorize_user(state, user_id, Permission::OrderWrite, ResourceRef::Catalog).await
}

/// Allows headquarters or the order's vendor to fulfill any line.
///
/// Any other caller must hold a warehouse binding for every requested line.
/// A line outside that binding records `rbac.deny` and returns 403.
pub(crate) async fn authorize_fulfillment_warehouses(
    state: &AppState,
    user_id: Uuid,
    vendor_id: Uuid,
    warehouse_ids: &[Uuid],
) -> Result<(), Response> {
    let scope = load_staff_scope(state.store(), user_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    if scope.headquarters || scope.vendor_ids.contains(&vendor_id) {
        return Ok(());
    }
    for warehouse_id in warehouse_ids {
        authorize_user(
            state,
            user_id,
            Permission::OrderWrite,
            ResourceRef::Warehouse(*warehouse_id),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn require_permission(
    state: &AppState,
    headers: &HeaderMap,
    permission: Permission,
    resource: ResourceRef,
) -> Result<Uuid, Response> {
    let user_id = authenticate_session(state, headers).await?;
    authorize_user(state, user_id, permission, resource).await?;
    Ok(user_id)
}

/// Releases every active reservation whose deadline has passed, in one transaction.
///
/// Each released reservation writes an `inventory.reservation_expired` audit row
/// with the system actor. Returns how many reservations were expired.
///
/// # Errors
///
/// Returns [`PersistError`] when the transaction cannot be started, written, or committed.
pub async fn sweep_expired_reservations<S>(
    store: &S,
    now: OffsetDateTime,
) -> Result<usize, PersistError>
where
    S: StoragePort,
    S::Tx: CatalogInventoryPort,
{
    let mut tx = store.begin().await?;
    let expired = match tx.expire_stale_reservations(now).await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            return Err(err);
        }
    };
    for row in &expired {
        let subject = format!("reservation:{}", row.id);
        let payload = serde_json::to_vec(&json!({
            "warehouse_id": row.warehouse_id,
            "product_id": row.product_id,
            "quantity": row.quantity,
        }))
        .map_err(PersistError::serialization)?;
        let audit = AuditEvent {
            actor: "system:reservation-sweeper",
            action: "inventory.reservation_expired",
            subject: Some(&subject),
            payload: Some(&payload),
        };
        if let Err(err) = tx.insert_audit(&audit).await {
            let _ = tx.rollback().await;
            return Err(err);
        }
    }
    tx.commit().await?;
    Ok(expired.len())
}

/// Runs [`sweep_expired_reservations`] on a fixed interval until the process exits.
pub(crate) async fn run_reservation_sweeper(store: storage_postgres::PgStore) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        ticker.tick().await;
        match sweep_expired_reservations(&store, OffsetDateTime::now_utc()).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(expired = n, "expired stale stock reservations"),
            Err(err) => tracing::warn!(error = %err, "reservation expiry sweep failed"),
        }
    }
}
