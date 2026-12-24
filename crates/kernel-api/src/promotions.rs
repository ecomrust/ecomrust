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
    PromotionShippingPort, ShippingQuoteRow, ShippingRateRow, StoragePort, StorageTx,
};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::{authenticate_session, authorize_user, map_write_error};
use crate::orders::{OrderResponse, error_response, promotion_discount_minor};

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

    let mut lines = match tx.list_order_lines(row.id).await {
        Ok(lines) => lines,
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };
    let discount_minor = promotion_discount_minor(row.subtotal_minor, Some(&promotion));
    let tax_plugin = match crate::tax::find_installed_tax_plugin(&mut tx).await {
        Ok(p) => p,
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };
    let tax_input_lines = match crate::tax::load_order_tax_input_lines(&mut tx, &lines).await {
        Ok(l) => l,
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };
    let tax_outcome = match crate::tax::compute_tax(
        row.subtotal_minor,
        i64::from(row.tax_bps),
        discount_minor,
        row.shipping_minor,
        row.ship_to_state_code.as_deref(),
        &tax_input_lines,
        tax_plugin.as_ref(),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            let _ = tx.rollback().await;
            return err.into_response();
        }
    };
    if !lines.is_empty() {
        crate::tax::apply_line_snapshots(&mut lines, &tax_outcome.line_snapshots);
        if let Err(err) = tx.replace_order_lines(row.id, &lines).await {
            let _ = tx.rollback().await;
            return internal(err);
        }
    }
    let update = DraftOrderUpdate {
        id: row.id,
        expected_state: &row.state,
        next_state: &row.state,
        currency: &row.currency,
        subtotal_minor: row.subtotal_minor,
        tax_minor: tax_outcome.tax_minor,
        tax_lines: tax_outcome.tax_lines,
        total_minor: tax_outcome.total_minor,
        warehouse_id: row.warehouse_id,
        product_id: row.product_id,
        quantity: row.quantity,
        reservation_id: row.reservation_id,
        place_idempotency_key: None,
        promotion_id: Some(promotion.id),
        discount_minor,
        shipping_minor: row.shipping_minor,
        shipping_quote_id: row.shipping_quote_id,
        tax_provider: tax_outcome.tax_provider.as_deref(),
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

/// Request body for `POST /v1/shipping-rates`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateShippingRateRequest {
    /// Vendor that owns the rate.
    pub vendor_id: Uuid,
    /// Shipping method code. Trimmed and uppercased before storage.
    pub method_code: String,
    /// Shipping amount in minor units. Zero is allowed.
    pub amount_minor: i64,
    /// ISO 4217 currency. Trimmed and uppercased before storage.
    pub currency: String,
    /// Whether the rate may be quoted. Defaults to true.
    pub active: Option<bool>,
}

/// Shipping rate JSON response.
#[derive(Debug, Serialize)]
pub struct ShippingRateResponse {
    /// Rate UUID.
    pub id: Uuid,
    /// Owning vendor UUID.
    pub vendor_id: Uuid,
    /// Normalized method code.
    pub method_code: String,
    /// Amount in minor units.
    pub amount_minor: i64,
    /// ISO 4217 currency.
    pub currency: String,
    /// Whether the rate may be quoted.
    pub active: bool,
}

impl From<ShippingRateRow> for ShippingRateResponse {
    fn from(row: ShippingRateRow) -> Self {
        Self {
            id: row.id,
            vendor_id: row.vendor_id,
            method_code: row.method_code,
            amount_minor: row.amount_minor,
            currency: row.currency,
            active: row.active,
        }
    }
}

/// Request body for `POST /v1/orders/{id}/shipping-quote`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShippingQuoteRequest {
    /// Method code to quote. The amount comes from the stored rate.
    pub method_code: String,
}

fn normalize_method(raw: &str) -> String {
    raw.trim().to_uppercase()
}

fn valid_currency(raw: &str) -> bool {
    raw.len() == 3 && raw.bytes().all(|b| b.is_ascii_alphabetic())
}

/// `POST /v1/shipping-rates` — creates a kernel-held vendor shipping rate.
pub async fn create_shipping_rate_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateShippingRateRequest>,
) -> Response {
    let method_code = normalize_method(&body.method_code);
    let currency = body.currency.trim().to_uppercase();
    if method_code.is_empty() || body.amount_minor < 0 || !valid_currency(&currency) {
        return error_response(StatusCode::BAD_REQUEST, "invalid shipping rate");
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

    let row = ShippingRateRow {
        id: Uuid::now_v7(),
        vendor_id: body.vendor_id,
        method_code,
        amount_minor: body.amount_minor,
        currency,
        active: body.active.unwrap_or(true),
    };
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let created = match tx.create_shipping_rate(&row).await {
        Ok(created) => created,
        Err(err) => {
            let _ = tx.rollback().await;
            return map_write_error("create_shipping_rate", &err);
        }
    };
    let actor_str = actor_id.to_string();
    let subject_str = created.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "shipping_rate.created",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return map_write_error("create_shipping_rate_audit", &err);
    }
    if let Err(err) = tx.commit().await {
        return map_write_error("create_shipping_rate_commit", &err);
    }
    (
        StatusCode::CREATED,
        Json(ShippingRateResponse::from(created)),
    )
        .into_response()
}

/// `POST /v1/orders/{id}/shipping-quote` — quotes an active kernel-held rate onto a draft or pending order.
pub async fn quote_shipping_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ShippingQuoteRequest>,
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
        return error_response(StatusCode::CONFLICT, "order cannot accept a shipping quote");
    }

    let lines = match tx.list_order_lines(row.id).await {
        Ok(lines) => lines,
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };
    if row.currency.trim().is_empty() || lines.is_empty() {
        let _ = tx.rollback().await;
        return unprocessable("order has no quotable lines");
    }

    let method_code = normalize_method(&body.method_code);
    let rate = match tx
        .find_active_shipping_rate(row.vendor_id, &method_code)
        .await
    {
        Ok(Some(rate)) if rate.currency == row.currency => rate,
        Ok(_) => {
            let _ = tx.rollback().await;
            return unprocessable("shipping method is not available");
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };

    let promotion = match row.promotion_id {
        Some(promotion_id) => match tx.find_promotion(promotion_id).await {
            Ok(found) => found,
            Err(err) => {
                let _ = tx.rollback().await;
                return internal(err);
            }
        },
        None => None,
    };
    let mut lines = lines;
    let discount_minor = promotion_discount_minor(row.subtotal_minor, promotion.as_ref());
    let tax_plugin = match crate::tax::find_installed_tax_plugin(&mut tx).await {
        Ok(p) => p,
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };
    let tax_input_lines = match crate::tax::load_order_tax_input_lines(&mut tx, &lines).await {
        Ok(l) => l,
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };
    let tax_outcome = match crate::tax::compute_tax(
        row.subtotal_minor,
        i64::from(row.tax_bps),
        discount_minor,
        rate.amount_minor,
        row.ship_to_state_code.as_deref(),
        &tax_input_lines,
        tax_plugin.as_ref(),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            let _ = tx.rollback().await;
            return err.into_response();
        }
    };
    if !lines.is_empty() {
        crate::tax::apply_line_snapshots(&mut lines, &tax_outcome.line_snapshots);
        if let Err(err) = tx.replace_order_lines(row.id, &lines).await {
            let _ = tx.rollback().await;
            return internal(err);
        }
    }

    let quote = ShippingQuoteRow {
        id: Uuid::now_v7(),
        order_id: row.id,
        method_code: rate.method_code.clone(),
        amount_minor: rate.amount_minor,
        currency: rate.currency.clone(),
    };
    let stored_quote = match tx.insert_shipping_quote(&quote).await {
        Ok(stored) => stored,
        Err(err) => {
            let _ = tx.rollback().await;
            return internal(err);
        }
    };

    let update = DraftOrderUpdate {
        id: row.id,
        expected_state: &row.state,
        next_state: &row.state,
        currency: &row.currency,
        subtotal_minor: row.subtotal_minor,
        tax_minor: tax_outcome.tax_minor,
        tax_lines: tax_outcome.tax_lines,
        total_minor: tax_outcome.total_minor,
        warehouse_id: row.warehouse_id,
        product_id: row.product_id,
        quantity: row.quantity,
        reservation_id: row.reservation_id,
        place_idempotency_key: None,
        promotion_id: row.promotion_id,
        discount_minor,
        shipping_minor: stored_quote.amount_minor,
        shipping_quote_id: Some(stored_quote.id),
        tax_provider: tax_outcome.tax_provider.as_deref(),
    };
    let updated = match tx.update_draft_order(&update).await {
        Ok(Some(updated)) => updated,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "order cannot accept a shipping quote");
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
        action: "order.shipping_quoted",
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
