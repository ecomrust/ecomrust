//! Promotion create and apply routes.
//!
//! Create requires `catalog.write` on the request vendor. Apply loads the order
//! and requires `order.write` on the stored vendor.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{Permission, ResourceRef};
use serde::{Deserialize, Serialize};
use storage_contract::{
    AuditEvent, DraftOrderUpdate, OrderOutboxPort, PersistError, PromotionRow,
    PromotionShippingPort, StoragePort, StorageTx,
};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::{authenticate_session, authorize_user, map_write_error};
use crate::orders::{OrderResponse, adjusted_totals, error_response};

/// Request body for `POST /v1/promotions`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePromotionRequest {
    /// Vendor that owns the promotion.
    pub vendor_id: Uuid,
    /// Voucher code. Trimmed and uppercased before storage.
    pub code: String,
    /// `fixed` or `percent_bps`.
    pub kind: String,
    /// Fixed minor units, or percent in basis points.
    pub value: i64,
    /// Whether the promotion may be applied. Defaults to true.
    pub active: Option<bool>,
}

/// Promotion JSON response.
#[derive(Debug, Serialize)]
pub struct PromotionResponse {
    /// Promotion UUID.
    pub id: Uuid,
    /// Owning vendor UUID.
    pub vendor_id: Uuid,
    /// Normalized voucher code.
    pub code: String,
    /// Discount kind.
    pub kind: String,
    /// Fixed minor units, or percent in basis points.
    pub value: i64,
    /// Whether the promotion may be applied.
    pub active: bool,
}

impl From<PromotionRow> for PromotionResponse {
    fn from(row: PromotionRow) -> Self {
        Self {
            id: row.id,
            vendor_id: row.vendor_id,
            code: row.code,
            kind: row.kind,
            value: row.value,
            active: row.active,
        }
    }
}

/// Request body for `POST /v1/orders/{id}/promotion`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyPromotionRequest {
    /// Voucher code. Trimmed and uppercased before lookup.
    pub code: String,
}

fn normalize_code(raw: &str) -> String {
    raw.trim().to_uppercase()
}

fn unprocessable(message: &str) -> Response {
    error_response(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// `POST /v1/promotions` — creates a vendor-scoped promotion.
pub async fn create_promotion_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreatePromotionRequest>,
) -> Response {
    let code = normalize_code(&body.code);
    let kind = body.kind.trim().to_owned();
    if code.is_empty() || body.value <= 0 || (kind != "fixed" && kind != "percent_bps") {
        return error_response(StatusCode::BAD_REQUEST, "invalid promotion");
    }

    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_user(
        &state,
        actor_id,
        Permission::CatalogWrite,
        ResourceRef::Vendor(body.vendor_id),
    )
    .await
    {
        return resp;
    }

    let row = PromotionRow {
        id: Uuid::now_v7(),
        vendor_id: body.vendor_id,
        code,
        kind,
        value: body.value,
        active: body.active.unwrap_or(true),
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let created = match tx.create_promotion(&row).await {
        Ok(created) => created,
        Err(err) => {
            let _ = tx.rollback().await;
            return map_write_error("create_promotion", &err);
        }
    };

    let actor_str = actor_id.to_string();
    let subject_str = created.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "promotion.created",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return map_write_error("create_promotion_audit", &err);
    }
    if let Err(err) = tx.commit().await {
        return map_write_error("create_promotion_commit", &err);
    }
    (StatusCode::CREATED, Json(PromotionResponse::from(created))).into_response()
}

/// `POST /v1/orders/{id}/promotion` — applies one active promotion to a draft or pending order.
pub async fn apply_promotion_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ApplyPromotionRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => return internal(err),
    };
    let row = match tx.get_order(id).await {
        Ok(Some(order)) => order,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };
    if let Err(resp) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(row.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return resp;
    }
    if row.state != "draft" && row.state != "pending" {
        let _ = tx.rollback().await;
        return error_response(StatusCode::CONFLICT, "order cannot accept a promotion");
    }

    let code = normalize_code(&body.code);
    let promotion = match tx.find_promotion_by_vendor_code(row.vendor_id, &code).await {
        Ok(Some(found)) if found.active => found,
        Ok(_) => {
            let _ = tx.rollback().await;
            return unprocessable("promotion code is not available");
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };

    let (discount_minor, tax_minor, tax_lines, total_minor) = adjusted_totals(
        row.subtotal_minor,
        i64::from(row.tax_bps),
        Some(&promotion),
        row.shipping_minor,
    );
    let update = DraftOrderUpdate {
        id: row.id,
        expected_state: &row.state,
        next_state: &row.state,
        currency: &row.currency,
        subtotal_minor: row.subtotal_minor,
        tax_minor,
        tax_lines,
        total_minor,
        warehouse_id: row.warehouse_id,
        product_id: row.product_id,
        quantity: row.quantity,
        reservation_id: row.reservation_id,
        place_idempotency_key: None,
        promotion_id: Some(promotion.id),
        discount_minor,
        shipping_minor: row.shipping_minor,
        shipping_quote_id: row.shipping_quote_id,
    };
    let updated = match tx.update_draft_order(&update).await {
        Ok(Some(updated)) => updated,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "order cannot accept a promotion");
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };

    let actor_str = actor_id.to_string();
    let subject_str = updated.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "promotion.applied",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return internal(err);
    }
    if let Err(err) = tx.commit().await {
        return internal(err);
    }
    (StatusCode::OK, Json(OrderResponse::from(updated))).into_response()
}

fn internal(err: PersistError) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
}
