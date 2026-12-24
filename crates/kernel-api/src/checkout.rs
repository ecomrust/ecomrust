//! Unauthenticated storefront guest checkout.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use storage_contract::{
    AuditEvent, CatalogInventoryPort, OrderLineRow, OrderOutboxPort, OrderRow, OutboxEventRow,
    PersistError, ReserveOutcome, StockReservationRow, StoragePort, StorageTx,
};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::catalog::ORDER_RESERVATION_TTL_SECONDS;
use crate::health::AppState;
use crate::orders::{
    DEFAULT_TAX_BPS, compute_manual_tax_lines, error_response, validate_non_empty,
};

/// Public guest checkout request body.
///
/// Intentionally does not implement `Debug` so the shopper email is never
/// formatted into traces or logs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckoutRequest {
    email: String,
    idempotency_key: String,
    lines: Vec<CheckoutLine>,
}

/// One requested cart line in a guest checkout.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckoutLine {
    product_id: Uuid,
    quantity: i64,
    variant_id: Option<Uuid>,
}

/// Shopper-facing order line JSON. Omits warehouse, reservation, and fulfillment fields.
#[derive(Serialize)]
pub(crate) struct ShopperOrderLineView {
    product_id: Uuid,
    variant_id: Option<Uuid>,
    quantity: i64,
    unit_price_minor: i64,
    line_subtotal_minor: i64,
}

impl From<OrderLineRow> for ShopperOrderLineView {
    fn from(line: OrderLineRow) -> Self {
        Self {
            product_id: line.product_id,
            variant_id: line.variant_id,
            quantity: line.quantity,
            unit_price_minor: line.unit_price_minor,
            line_subtotal_minor: line.line_subtotal_minor,
        }
    }
}

/// Shopper-facing placed order JSON. Omits staff-only fields.
#[derive(Serialize)]
pub(crate) struct ShopperOrderView {
    id: Uuid,
    state: String,
    email: String,
    vendor_id: Uuid,
    currency: String,
    subtotal_minor: i64,
    tax_minor: i64,
    tax_bps: i32,
    total_minor: i64,
    lines: Vec<ShopperOrderLineView>,
}

impl ShopperOrderView {
    pub(crate) fn from_stored(order: OrderRow, lines: Vec<OrderLineRow>) -> Self {
        Self {
            id: order.id,
            state: order.state,
            email: order.guest_email.unwrap_or_default(),
            vendor_id: order.vendor_id,
            currency: order.currency,
            subtotal_minor: order.subtotal_minor,
            tax_minor: order.tax_minor,
            tax_bps: order.tax_bps,
            total_minor: order.total_minor,
            lines: lines.into_iter().map(ShopperOrderLineView::from).collect(),
        }
    }
}

/// Trims and ASCII-lowercases a guest email, rejecting empty or missing local/domain parts.
pub(crate) fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let (local, domain) = lowered.split_once('@')?;
    if local.is_empty() || domain.is_empty() {
        return None;
    }
    Some(lowered)
}

fn storage_failure(context: &'static str, err: &PersistError) -> Response {
    tracing::error!(error = %err, context, "guest checkout storage error");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// `POST /v1/store/checkout` — unauthenticated guest checkout placing one pending order.
pub(crate) async fn place_guest_checkout_route(
    State(state): State<AppState>,
    Json(req): Json<CheckoutRequest>,
) -> Response {
    let Some(email) = normalize_email(&req.email) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid email");
    };
    let idem_key = match validate_non_empty(&req.idempotency_key, "idempotency_key") {
        Ok(k) => k.to_owned(),
        Err(resp) => return resp,
    };
    if req.lines.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "lines must not be empty");
    }
    for line in &req.lines {
        if line.quantity <= 0 {
            return error_response(StatusCode::BAD_REQUEST, "quantity must be > 0");
        }
    }
    if req.lines.len() != 1 {
        return error_response(StatusCode::BAD_REQUEST, "cart must contain one line");
    }

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let req_line = &req.lines[0];
    let product = match tx.find_product(req_line.product_id).await {
        Ok(Some(p)) if p.active => p,
        Ok(_) => {
            let _ = tx.rollback().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("find_product", &err);
        }
    };

    let unit_price_minor = if let Some(variant_id) = req_line.variant_id {
        let variants = match tx.list_product_variants(product.id).await {
            Ok(rows) => rows,
            Err(err) => {
                let _ = tx.rollback().await;
                return storage_failure("list_product_variants", &err);
            }
        };
        let Some(variant) = variants
            .into_iter()
            .find(|v| v.id == variant_id && v.active)
        else {
            let _ = tx.rollback().await;
            return StatusCode::NOT_FOUND.into_response();
        };
        variant.price_minor.unwrap_or(product.price_minor)
    } else {
        product.price_minor
    };

    let warehouses = match tx.list_warehouses().await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("list_warehouses", &err);
        }
    };

    let line_id = Uuid::now_v7();
    let expires_at = OffsetDateTime::now_utc() + Duration::seconds(ORDER_RESERVATION_TTL_SECONDS);
    let mut chosen: Option<(Uuid, Uuid)> = None;
    for wh in warehouses
        .into_iter()
        .filter(|w| w.vendor_id == product.vendor_id)
    {
        let level = match tx.get_inventory_level(wh.id, product.id).await {
            Ok(row) => row,
            Err(err) => {
                let _ = tx.rollback().await;
                return storage_failure("get_inventory_level", &err);
            }
        };
        let available = level
            .map(|row| row.on_hand.saturating_sub(row.reserved))
            .unwrap_or(0);
        if available < req_line.quantity {
            continue;
        }
        let reservation = StockReservationRow {
            id: Uuid::now_v7(),
            warehouse_id: wh.id,
            product_id: product.id,
            quantity: req_line.quantity,
            idempotency_key: format!("guest-checkout:{line_id}"),
            status: "active".to_owned(),
            expires_at,
        };
        match tx.reserve_stock(&reservation).await {
            Ok(ReserveOutcome::Reserved(reserved)) => {
                chosen = Some((wh.id, reserved.id));
                break;
            }
            Ok(ReserveOutcome::InsufficientStock) => continue,
            Err(err) => {
                let _ = tx.rollback().await;
                return storage_failure("reserve_stock", &err);
            }
        }
    }

    let Some((warehouse_id, reservation_id)) = chosen else {
        let _ = tx.rollback().await;
        return error_response(StatusCode::CONFLICT, "insufficient available stock");
    };

    let line_subtotal_minor = unit_price_minor.saturating_mul(req_line.quantity);
    let subtotal_minor = line_subtotal_minor;
    let (tax_minor, tax_lines) = compute_manual_tax_lines(subtotal_minor, DEFAULT_TAX_BPS);
    let total_minor = subtotal_minor.saturating_add(tax_minor);
    let stored_tax_bps = i32::try_from(DEFAULT_TAX_BPS).unwrap_or(1000);

    let order_id = Uuid::now_v7();
    let order_row = OrderRow {
        id: order_id,
        vendor_id: product.vendor_id,
        warehouse_id: Some(warehouse_id),
        product_id: Some(product.id),
        quantity: Some(req_line.quantity),
        currency: product.currency,
        subtotal_minor,
        tax_minor,
        tax_lines,
        total_minor,
        reservation_id: Some(reservation_id),
        state: "pending".to_owned(),
        tax_bps: stored_tax_bps,
        place_idempotency_key: None,
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: idem_key,
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
        refunded_minor: 0,
        guest_email: Some(email),
    };

    let created = match tx.create_order(&order_row).await {
        Ok(existing) if existing.id != order_row.id => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "idempotency key is already in use");
        }
        Ok(order) => order,
        Err(PersistError::Conflict { .. }) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "idempotency key is already in use");
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("create_order", &err);
        }
    };

    let order_line = OrderLineRow {
        id: line_id,
        order_id: created.id,
        product_id: product.id,
        variant_id: req_line.variant_id,
        warehouse_id,
        quantity: req_line.quantity,
        unit_price_minor,
        line_subtotal_minor,
        reservation_id: Some(reservation_id),
        fulfillment_state: "open".to_owned(),
        fulfillment_ref: None,
        fulfilled_at: None,
    };
    if let Err(err) = tx.insert_order_line(&order_line).await {
        let _ = tx.rollback().await;
        return storage_failure("insert_order_line", &err);
    }

    let event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.placed".to_owned(),
        payload: json!({
            "order_id": created.id,
            "vendor_id": created.vendor_id,
            "total_minor": created.total_minor,
            "tax_minor": created.tax_minor,
            "currency": created.currency,
            "line_count": 1,
        }),
        published: false,
    };
    if let Err(err) = tx.append_outbox_event(&event).await {
        let _ = tx.rollback().await;
        return storage_failure("append_outbox_event", &err);
    }

    let subject = created.id.to_string();
    let audit = AuditEvent {
        actor: "guest",
        action: "order.guest_checkout",
        subject: Some(&subject),
        payload: None,
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return storage_failure("insert_audit", &err);
    }

    let stored_lines = match tx.list_order_lines(created.id).await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("list_order_lines", &err);
        }
    };

    if let Err(err) = tx.commit().await {
        return storage_failure("commit", &err);
    }

    (
        StatusCode::CREATED,
        Json(ShopperOrderView::from_stored(created, stored_lines)),
    )
        .into_response()
}
