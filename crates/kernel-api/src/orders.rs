//! Commerce order FSM, manual payment/tax/fulfillment, transactional outbox, and audit read APIs.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{Permission, ResourceRef, load_staff_scope};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use storage_contract::{
    AuditEvent, CatalogInventoryPort, OrderLineRow, OrderOutboxPort, OrderReturnRow, OrderRow,
    OrderTransition, OutboxEventRow, PromotionRow, ReserveOutcome, StockReservationRow,
    StoragePort, StorageTx,
};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::{
    ORDER_RESERVATION_TTL_SECONDS, authenticate_session, authorize_fulfillment_warehouses,
    authorize_user, require_order_write,
};

/// Warehouse staff may fulfill a bound line and still cannot read the vendor order.
/// Their fulfillment response includes only lines in their warehouse binding.
async fn lines_for_fulfillment_response(
    state: &AppState,
    actor_id: Uuid,
    vendor_id: Uuid,
    lines: Vec<OrderLineRow>,
) -> Result<Vec<OrderLineRow>, Response> {
    let scope = load_staff_scope(state.store(), actor_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    if scope.headquarters || scope.vendor_ids.contains(&vendor_id) {
        return Ok(lines);
    }
    Ok(lines
        .into_iter()
        .filter(|line| scope.warehouse_ids.contains(&line.warehouse_id))
        .collect())
}

fn same_line_set(left: &[Uuid], right: &[Uuid]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left = left.to_vec();
    let mut right = right.to_vec();
    left.sort_unstable();
    right.sort_unstable();
    left == right
}

pub(crate) fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Default manual tax rate in basis points (10.00%).
pub(crate) const DEFAULT_TAX_BPS: i64 = 1000;

/// Request payload for `POST /v1/orders`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateOrderRequest {
    pub vendor_id: Uuid,
    pub warehouse_id: Uuid,
    pub product_id: Uuid,
    pub quantity: i64,
    pub idempotency_key: String,
    /// Optional country-neutral tax rate in basis points (defaults to 1000 = 10%).
    pub tax_bps: Option<i64>,
    /// Optional two-digit destination state code for tax plugins.
    #[serde(default)]
    pub ship_to_state_code: Option<String>,
}

/// Request payload for `POST /v1/orders/{id}/authorize`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizeOrderRequest {
    pub payment_ref: String,
    pub idempotency_key: Option<String>,
}

/// Request payload for `POST /v1/orders/{id}/pay` and `POST /v1/orders/{id}/capture`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayOrderRequest {
    pub payment_ref: Option<String>,
    pub idempotency_key: Option<String>,
}

/// Request payload for `POST /v1/orders/{id}/fulfill`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FulfillOrderRequest {
    pub fulfillment_ref: String,
    pub idempotency_key: Option<String>,
}

/// Request payload for `POST /v1/orders/{id}/fulfillments`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FulfillLinesRequest {
    /// Fulfillment reference stored on each named line.
    pub fulfillment_ref: String,
    /// Open line ids to fulfill in this request.
    pub line_ids: Vec<Uuid>,
    /// Required idempotency key for this line fulfillment.
    pub idempotency_key: String,
}

/// Request payload for `POST /v1/orders/{id}/returns`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReturnLineRequest {
    /// Line to return.
    pub line_id: Uuid,
    /// Required idempotency key for this return.
    pub idempotency_key: String,
    /// Optional refund in minor currency units. Omitted means no refund.
    pub refund_minor: Option<i64>,
    /// Optional return reference.
    pub return_ref: Option<String>,
}

/// Query parameters for `GET /v1/audit`.
#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub limit: Option<i64>,
}

/// Order JSON response DTO.
#[derive(Debug, Serialize)]
pub struct OrderResponse {
    pub id: Uuid,
    pub vendor_id: Uuid,
    /// Legacy one-line projection; `null` for multi-line orders and drafts.
    pub warehouse_id: Option<Uuid>,
    /// Legacy one-line projection; `null` for multi-line orders and drafts.
    pub product_id: Option<Uuid>,
    /// Legacy one-line projection; `null` for multi-line orders and drafts.
    pub quantity: Option<i64>,
    pub currency: String,
    pub subtotal_minor: i64,
    pub tax_minor: i64,
    pub tax_lines: Value,
    pub total_minor: i64,
    /// Legacy one-line projection; `null` when no single reservation is held.
    pub reservation_id: Option<Uuid>,
    pub state: String,
    pub payment_ref: Option<String>,
    pub fulfillment_ref: Option<String>,
    pub idempotency_key: String,
    /// Manual tax rate in basis points, fixed when the order is created.
    pub tax_bps: i32,
    /// Order lines. Present on create and get responses; omitted elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<OrderLineResponse>>,
    /// Applied promotion UUID, when present.
    pub promotion_id: Option<Uuid>,
    /// Promotion discount in minor currency units.
    pub discount_minor: i64,
    /// Chosen shipping amount in minor currency units.
    pub shipping_minor: i64,
    /// Chosen shipping quote UUID, when present.
    pub shipping_quote_id: Option<Uuid>,
    /// Sum of recorded refunds in minor currency units.
    pub refunded_minor: i64,
    /// Line returns. Present on get and return responses; omitted elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returns: Option<Vec<OrderReturnResponse>>,
    /// Normalized shopper email for guest-checkout orders; `null` for staff-created orders.
    pub guest_email: Option<String>,
    /// Optional destination two-digit state code used by tax plugins.
    pub ship_to_state_code: Option<String>,
    /// Tax provider identifier (`null` when manual fallback was used).
    pub tax_provider: Option<String>,
    /// Payment provider identifier (`"razorpay"` or `null` for manual).
    pub payment_provider: Option<String>,
    /// Provider-side order identifier (for example Razorpay `order_*`).
    pub provider_order_id: Option<String>,
}

/// Return JSON DTO.
#[derive(Debug, Serialize)]
pub struct OrderReturnResponse {
    /// Return UUID.
    pub id: Uuid,
    /// Returned line UUID.
    pub line_id: Uuid,
    /// Optional return reference.
    pub return_ref: Option<String>,
    /// Optional payment-provider refund reference (for example Razorpay `rfnd_*`).
    pub refund_ref: Option<String>,
    /// Refund recorded with this return, in minor currency units.
    pub refund_minor: i64,
}

impl From<OrderReturnRow> for OrderReturnResponse {
    fn from(row: OrderReturnRow) -> Self {
        Self {
            id: row.id,
            line_id: row.line_id,
            return_ref: row.return_ref,
            refund_ref: row.refund_ref,
            refund_minor: row.refund_minor,
        }
    }
}

impl OrderResponse {
    /// Attaches the order's lines to this response.
    pub(crate) fn with_lines(mut self, lines: Vec<OrderLineRow>) -> Self {
        self.lines = Some(lines.into_iter().map(OrderLineResponse::from).collect());
        self
    }

    /// Attaches the order's returns to this response.
    pub(crate) fn with_returns(mut self, returns: Vec<OrderReturnRow>) -> Self {
        self.returns = Some(returns.into_iter().map(OrderReturnResponse::from).collect());
        self
    }
}

/// Order line JSON DTO.
#[derive(Debug, Serialize)]
pub struct OrderLineResponse {
    pub id: Uuid,
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub warehouse_id: Uuid,
    pub quantity: i64,
    pub unit_price_minor: i64,
    pub line_subtotal_minor: i64,
    pub reservation_id: Option<Uuid>,
    /// Line fulfillment state: `open`, `fulfilled`, or `cancelled`.
    pub fulfillment_state: String,
    /// Fulfillment reference stored when the line is fulfilled.
    pub fulfillment_ref: Option<String>,
    /// Time the line was marked fulfilled, as RFC 3339.
    pub fulfilled_at: Option<String>,
    /// Allocated order discount on this line in minor units.
    pub discount_minor: i64,
    /// Total tax on this line in minor units.
    pub tax_minor: i64,
    /// Central GST component in minor units.
    pub cgst_minor: i64,
    /// State GST component in minor units.
    pub sgst_minor: i64,
    /// Union Territory GST component in minor units.
    pub utgst_minor: i64,
    /// Integrated GST component in minor units.
    pub igst_minor: i64,
    /// HSN/SAC code snapshot used for this line.
    pub hsn_code: Option<String>,
    /// Tax rate in basis points snapshot used for this line.
    pub tax_rate_bps: i32,
    /// Tax provider identifier for this line (`null` for manual fallback).
    pub tax_provider: Option<String>,
}

impl From<OrderLineRow> for OrderLineResponse {
    fn from(r: OrderLineRow) -> Self {
        Self {
            id: r.id,
            product_id: r.product_id,
            variant_id: r.variant_id,
            warehouse_id: r.warehouse_id,
            quantity: r.quantity,
            unit_price_minor: r.unit_price_minor,
            line_subtotal_minor: r.line_subtotal_minor,
            reservation_id: r.reservation_id,
            fulfillment_state: r.fulfillment_state,
            fulfillment_ref: r.fulfillment_ref,
            fulfilled_at: r
                .fulfilled_at
                .map(|at| at.format(&Rfc3339).unwrap_or_default()),
            discount_minor: r.discount_minor,
            tax_minor: r.tax_minor,
            cgst_minor: r.cgst_minor,
            sgst_minor: r.sgst_minor,
            utgst_minor: r.utgst_minor,
            igst_minor: r.igst_minor,
            hsn_code: r.hsn_code,
            tax_rate_bps: r.tax_rate_bps,
            tax_provider: r.tax_provider,
        }
    }
}

impl From<OrderRow> for OrderResponse {
    fn from(r: OrderRow) -> Self {
        Self {
            id: r.id,
            vendor_id: r.vendor_id,
            warehouse_id: r.warehouse_id,
            product_id: r.product_id,
            quantity: r.quantity,
            currency: r.currency,
            subtotal_minor: r.subtotal_minor,
            tax_minor: r.tax_minor,
            tax_lines: r.tax_lines,
            total_minor: r.total_minor,
            reservation_id: r.reservation_id,
            state: r.state,
            payment_ref: r.payment_ref,
            fulfillment_ref: r.fulfillment_ref,
            idempotency_key: r.idempotency_key,
            tax_bps: r.tax_bps,
            lines: None,
            promotion_id: r.promotion_id,
            discount_minor: r.discount_minor,
            shipping_minor: r.shipping_minor,
            shipping_quote_id: r.shipping_quote_id,
            refunded_minor: r.refunded_minor,
            returns: None,
            guest_email: r.guest_email,
            ship_to_state_code: r.ship_to_state_code,
            tax_provider: r.tax_provider,
            payment_provider: r.payment_provider,
            provider_order_id: r.provider_order_id,
        }
    }
}

/// Outbox event JSON DTO.
#[derive(Debug, Serialize)]
pub struct OutboxEventResponse {
    pub id: Uuid,
    pub topic: String,
    pub payload: Value,
}

/// Audit event JSON DTO.
#[derive(Debug, Serialize)]
pub struct AuditRecordResponse {
    pub id: Uuid,
    pub actor: String,
    pub action: String,
    pub subject: String,
}

/// Compute the order-level discount in minor units for an optional promotion.
pub(crate) fn promotion_discount_minor(
    subtotal_minor: i64,
    promotion: Option<&PromotionRow>,
) -> i64 {
    match promotion {
        Some(p) if p.kind == "fixed" => p.value.min(subtotal_minor).max(0),
        Some(p) if p.kind == "percent_bps" => (subtotal_minor.saturating_mul(p.value) / 10_000)
            .min(subtotal_minor)
            .max(0),
        _ => 0,
    }
}

/// Discount, tax, tax lines, and total for one order money snapshot.
///
/// Tax stays on the pre-discount subtotal. The discount never exceeds the
/// subtotal. Total is subtotal plus tax plus shipping minus discount.
#[allow(dead_code)]
pub(crate) fn adjusted_totals(
    subtotal_minor: i64,
    tax_bps: i64,
    promotion: Option<&PromotionRow>,
    shipping_minor: i64,
) -> (i64, i64, Value, i64) {
    let (tax_minor, tax_lines) = compute_manual_tax_lines(subtotal_minor, tax_bps);
    let discount_minor = promotion_discount_minor(subtotal_minor, promotion);
    let total_minor = subtotal_minor
        .saturating_add(tax_minor)
        .saturating_add(shipping_minor)
        .saturating_sub(discount_minor);
    (discount_minor, tax_minor, tax_lines, total_minor)
}

pub(crate) fn compute_manual_tax_lines(subtotal_minor: i64, tax_bps: i64) -> (i64, Value) {
    let tax_minor = subtotal_minor.saturating_mul(tax_bps) / 10_000;
    let lines = if tax_bps > 0 {
        json!([
            {
                "code": "manual_tax",
                "label": "Manual Tax",
                "rate_bps": tax_bps,
                "amount_minor": tax_minor,
            }
        ])
    } else {
        json!([])
    };
    (tax_minor, lines)
}

pub(crate) fn validate_non_empty<'a>(value: &'a str, field: &str) -> Result<&'a str, Response> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            &format!("{field} must not be empty"),
        ));
    }
    Ok(trimmed)
}

fn validate_optional_key(key: Option<&str>) -> Result<Option<&str>, Response> {
    match key {
        Some(raw) => Ok(Some(validate_non_empty(raw, "idempotency_key")?)),
        None => Ok(None),
    }
}

/// `POST /v1/orders` — creates a `pending` order, reserves stock, computes manual tax lines, and writes outbox + audit atomically.
pub async fn create_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateOrderRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(req.vendor_id),
    )
    .await
    {
        return r;
    }
    if req.quantity <= 0 {
        return error_response(StatusCode::BAD_REQUEST, "quantity must be > 0");
    }
    let idem_key = match validate_non_empty(&req.idempotency_key, "idempotency_key") {
        Ok(k) => k,
        Err(r) => return r,
    };
    let tax_bps = req.tax_bps.unwrap_or(DEFAULT_TAX_BPS);
    if !(0..=10_000).contains(&tax_bps) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "tax_bps must be between 0 and 10000",
        );
    }

    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    // Idempotent retry: return existing order without double-reserving or duplicating outbox events.
    if let Ok(Some(existing)) = tx.find_order_by_idempotency_key(idem_key).await {
        if existing.guest_email.is_some() {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "idempotency key is already in use");
        }
        if let Err(r) = authorize_user(
            &state,
            actor_id,
            Permission::OrderWrite,
            ResourceRef::Vendor(existing.vendor_id),
        )
        .await
        {
            let _ = tx.rollback().await;
            return r;
        }
        let existing_lines = match tx.list_order_lines(existing.id).await {
            Ok(lines) => lines,
            Err(e) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
        };
        let _ = tx.commit().await;
        return (
            StatusCode::OK,
            Json(OrderResponse::from(existing).with_lines(existing_lines)),
        )
            .into_response();
    }

    let products = match tx.list_products().await {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let Some(product) = products.into_iter().find(|p| p.id == req.product_id) else {
        let _ = tx.rollback().await;
        return error_response(StatusCode::NOT_FOUND, "product not found");
    };

    let unit_price_minor = product.price_minor;
    let subtotal_minor = unit_price_minor.saturating_mul(req.quantity);
    let ship_to_state_code = req
        .ship_to_state_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let origin_state_code = match tx.list_warehouses().await {
        Ok(warehouses) => warehouses
            .into_iter()
            .find(|w| w.id == req.warehouse_id)
            .and_then(|w| w.state_code),
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let tax_plugin = match crate::tax::find_installed_tax_plugin(&mut tx).await {
        Ok(plugin) => plugin,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let tax_input = [crate::tax::TaxInputLine {
        line_subtotal_minor: subtotal_minor,
        hsn_code: product.tax_code.clone(),
        origin_state_code,
    }];
    let tax_outcome = match crate::tax::compute_tax(
        subtotal_minor,
        tax_bps,
        0,
        0,
        ship_to_state_code.as_deref(),
        &tax_input,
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
    let tax_minor = tax_outcome.tax_minor;
    let tax_lines = tax_outcome.tax_lines;
    let total_minor = tax_outcome.total_minor;

    let reservation_id = Uuid::now_v7();
    let res_row = StockReservationRow {
        id: reservation_id,
        warehouse_id: req.warehouse_id,
        product_id: req.product_id,
        quantity: req.quantity,
        idempotency_key: format!("order-res:{idem_key}"),
        status: "active".to_owned(),
        expires_at: OffsetDateTime::now_utc() + Duration::seconds(ORDER_RESERVATION_TTL_SECONDS),
    };

    let reserved_id = match tx.reserve_stock(&res_row).await {
        Ok(ReserveOutcome::Reserved(r)) => r.id,
        Ok(ReserveOutcome::InsufficientStock) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "insufficient available stock");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    let order_id = Uuid::now_v7();
    // The range was validated above, so this conversion cannot truncate. If it
    // ever failed, the database tax_bps range check would reject the insert.
    let stored_tax_bps = i32::try_from(tax_bps).unwrap_or(i32::MAX);
    let order_row = OrderRow {
        id: order_id,
        vendor_id: req.vendor_id,
        warehouse_id: Some(req.warehouse_id),
        product_id: Some(req.product_id),
        quantity: Some(req.quantity),
        currency: product.currency,
        subtotal_minor,
        tax_minor,
        tax_lines,
        total_minor,
        reservation_id: Some(reserved_id),
        state: "pending".to_owned(),
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: idem_key.to_owned(),
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        tax_bps: stored_tax_bps,
        place_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
        refunded_minor: 0,
        guest_email: None,
        ship_to_state_code,
        tax_provider: tax_outcome.tax_provider,
        payment_provider: None,
        provider_order_id: None,
    };

    let created = match tx.create_order(&order_row).await {
        Ok(existing) if existing.id != order_row.id => {
            // A concurrent create with the same key won. Drop this reservation and return that order.
            let _ = tx.rollback().await;
            let mut replay = match state.store().begin().await {
                Ok(t) => t,
                Err(e) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
                }
            };
            let order = match replay.find_order_by_idempotency_key(idem_key).await {
                Ok(Some(order)) => order,
                Ok(None) => {
                    let _ = replay.rollback().await;
                    return error_response(
                        StatusCode::CONFLICT,
                        "idempotency key is in use; retry",
                    );
                }
                Err(e) => {
                    let _ = replay.rollback().await;
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
                }
            };
            if order.guest_email.is_some() {
                let _ = replay.rollback().await;
                return error_response(StatusCode::CONFLICT, "idempotency key is already in use");
            }
            if let Err(r) = authorize_user(
                &state,
                actor_id,
                Permission::OrderWrite,
                ResourceRef::Vendor(order.vendor_id),
            )
            .await
            {
                let _ = replay.rollback().await;
                return r;
            }
            let lines = match replay.list_order_lines(order.id).await {
                Ok(lines) => lines,
                Err(e) => {
                    let _ = replay.rollback().await;
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
                }
            };
            let _ = replay.commit().await;
            return (
                StatusCode::OK,
                Json(OrderResponse::from(order).with_lines(lines)),
            )
                .into_response();
        }
        Ok(o) => o,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    // The compatibility path writes exactly one line that matches the order scalars and reservation.
    let snap = tax_outcome
        .line_snapshots
        .into_iter()
        .next()
        .unwrap_or_default();
    let line = OrderLineRow {
        id: Uuid::now_v7(),
        order_id: created.id,
        product_id: req.product_id,
        variant_id: None,
        warehouse_id: req.warehouse_id,
        quantity: req.quantity,
        unit_price_minor,
        line_subtotal_minor: subtotal_minor,
        reservation_id: Some(reserved_id),
        fulfillment_state: "open".to_owned(),
        fulfillment_ref: None,
        fulfilled_at: None,
        discount_minor: snap.discount_minor,
        tax_minor: snap.tax_minor,
        cgst_minor: snap.cgst_minor,
        sgst_minor: snap.sgst_minor,
        utgst_minor: snap.utgst_minor,
        igst_minor: snap.igst_minor,
        hsn_code: snap.hsn_code,
        tax_rate_bps: snap.tax_rate_bps,
        tax_provider: snap.tax_provider,
    };
    if let Err(e) = tx.insert_order_line(&line).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.created".to_owned(),
        payload: json!({
            "order_id": created.id,
            "vendor_id": created.vendor_id,
            "total_minor": created.total_minor,
            "tax_minor": created.tax_minor,
            "currency": created.currency,
        }),
        published: false,
    };
    if let Err(e) = tx.append_outbox_event(&event).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let actor_str = actor_id.to_string();
    let subject_str = created.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.created",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    if let Err(e) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    (
        StatusCode::CREATED,
        Json(OrderResponse::from(created).with_lines(vec![line])),
    )
        .into_response()
}

/// `GET /v1/orders` — lists orders.
pub async fn list_orders_route(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderRead,
        ResourceRef::Headquarters,
    )
    .await
    {
        return r;
    }
    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let rows = match tx.list_orders().await {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let _ = tx.commit().await;
    let body: Vec<OrderResponse> = rows.into_iter().map(OrderResponse::from).collect();
    (StatusCode::OK, Json(json!({ "orders": body }))).into_response()
}

/// `GET /v1/orders/{id}` — fetches one order by UUID.
pub async fn get_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let row = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderRead,
        ResourceRef::Vendor(row.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }
    let lines = match tx.list_order_lines(row.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let returns = match tx.list_order_returns(row.id).await {
        Ok(returns) => returns,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let _ = tx.commit().await;
    (
        StatusCode::OK,
        Json(
            OrderResponse::from(row)
                .with_lines(lines)
                .with_returns(returns),
        ),
    )
        .into_response()
}

/// `POST /v1/orders/{id}/authorize` — authorizes manual payment (`pending -> authorized`), separate from capture.
pub async fn authorize_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<AuthorizeOrderRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let payment_ref = match validate_non_empty(&req.payment_ref, "payment_ref") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let idem_key = match validate_optional_key(req.idempotency_key.as_deref()) {
        Ok(k) => k,
        Err(r) => return r,
    };

    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let current = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(current.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }

    if let Some(key) = idem_key
        && current.authorize_idempotency_key.as_deref() == Some(key)
    {
        let _ = tx.commit().await;
        return (StatusCode::OK, Json(OrderResponse::from(current))).into_response();
    }

    let payment_ref = match crate::payment::plugin_payment_ref(
        &state,
        "authorize",
        &current,
        current.total_minor,
        idem_key,
    )
    .await
    {
        Ok(Some(plugin_ref)) => plugin_ref,
        Ok(None) => payment_ref.to_owned(),
        Err(response) => {
            let _ = tx.rollback().await;
            return response;
        }
    };

    let updated = match tx
        .transition_order_state(OrderTransition {
            id,
            expected_state: "pending",
            next_state: "authorized",
            payment_ref: Some(payment_ref.as_str()),
            fulfillment_ref: None,
            authorize_idempotency_key: idem_key,
            pay_idempotency_key: None,
            fulfill_idempotency_key: None,
        })
        .await
    {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                &format!("cannot authorize order from state '{}'", current.state),
            );
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    let event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.authorized".to_owned(),
        payload: json!({
            "order_id": updated.id,
            "payment_ref": updated.payment_ref,
        }),
        published: false,
    };
    if let Err(e) = tx.append_outbox_event(&event).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let actor_str = actor_id.to_string();
    let subject_str = updated.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.authorized",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    if let Err(e) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    (StatusCode::OK, Json(OrderResponse::from(updated))).into_response()
}

/// `POST /v1/orders/{id}/capture` — captures an authorized payment (`authorized -> paid`), commits reservation, and writes outbox + audit.
pub async fn capture_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<PayOrderRequest>,
) -> Response {
    capture_or_pay_inner(state, headers, id, req, true).await
}

/// `POST /v1/orders/{id}/pay` — completes manual payment (`pending | authorized -> paid`), commits reservation, and writes outbox + audit.
pub async fn pay_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<PayOrderRequest>,
) -> Response {
    capture_or_pay_inner(state, headers, id, req, false).await
}

async fn capture_or_pay_inner(
    state: AppState,
    headers: HeaderMap,
    id: Uuid,
    req: PayOrderRequest,
    require_authorized: bool,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let payment_ref = match req.payment_ref.as_deref() {
        Some(raw) => match validate_non_empty(raw, "payment_ref") {
            Ok(v) => Some(v),
            Err(r) => return r,
        },
        None if !require_authorized => {
            return error_response(StatusCode::BAD_REQUEST, "payment_ref is required");
        }
        None => None,
    };
    let idem_key = match validate_optional_key(req.idempotency_key.as_deref()) {
        Ok(k) => k,
        Err(r) => return r,
    };

    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let current = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(current.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }

    if let Some(key) = idem_key
        && current.pay_idempotency_key.as_deref() == Some(key)
    {
        let _ = tx.commit().await;
        return (StatusCode::OK, Json(OrderResponse::from(current))).into_response();
    }

    let expected_state = if require_authorized || current.state == "authorized" {
        "authorized"
    } else {
        "pending"
    };

    let plugin_ref = match crate::payment::plugin_payment_ref(
        &state,
        "capture",
        &current,
        current.total_minor,
        idem_key,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => {
            let _ = tx.rollback().await;
            return response;
        }
    };
    let payment_ref = plugin_ref.as_deref().or(payment_ref);

    let updated = match tx
        .transition_order_state(OrderTransition {
            id,
            expected_state,
            next_state: "paid",
            payment_ref,
            fulfillment_ref: None,
            authorize_idempotency_key: None,
            pay_idempotency_key: idem_key,
            fulfill_idempotency_key: None,
        })
        .await
    {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                &format!("cannot capture/pay order from state '{}'", current.state),
            );
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    let lines = match tx.list_order_lines(updated.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    for reservation_id in lines.iter().filter_map(|line| line.reservation_id) {
        if let Err(e) = tx.commit_reservation(reservation_id).await {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }

    let event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.paid".to_owned(),
        payload: json!({
            "order_id": updated.id,
            "payment_ref": updated.payment_ref,
        }),
        published: false,
    };
    if let Err(e) = tx.append_outbox_event(&event).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let actor_str = actor_id.to_string();
    let subject_str = updated.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.paid",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    if let Err(e) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    (StatusCode::OK, Json(OrderResponse::from(updated))).into_response()
}

/// `POST /v1/orders/{id}/fulfill` — closes every still-open line, then marks the paid order fulfilled.
pub async fn fulfill_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<FulfillOrderRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let fulfillment_ref = match validate_non_empty(&req.fulfillment_ref, "fulfillment_ref") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let idem_key = match validate_optional_key(req.idempotency_key.as_deref()) {
        Ok(k) => k,
        Err(r) => return r,
    };

    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let current = match tx.lock_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Err(r) = require_order_write(&state, actor_id).await {
        let _ = tx.rollback().await;
        return r;
    }

    let lines = match tx.list_order_lines(current.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    // After the order is fulfilled no line stays open. Scope that replay to every
    // line warehouse so an empty open set cannot skip the warehouse check.
    let scope_warehouses: Vec<Uuid> = {
        let open: Vec<Uuid> = lines
            .iter()
            .filter(|line| line.fulfillment_state == "open")
            .map(|line| line.warehouse_id)
            .collect();
        if open.is_empty() {
            lines.iter().map(|line| line.warehouse_id).collect()
        } else {
            open
        }
    };
    if lines.is_empty() {
        if let Err(r) = authorize_user(
            &state,
            actor_id,
            Permission::OrderWrite,
            ResourceRef::Vendor(current.vendor_id),
        )
        .await
        {
            let _ = tx.rollback().await;
            return r;
        }
    } else if let Err(r) =
        authorize_fulfillment_warehouses(&state, actor_id, current.vendor_id, &scope_warehouses)
            .await
    {
        let _ = tx.rollback().await;
        return r;
    }

    if let Some(key) = idem_key
        && current.fulfill_idempotency_key.as_deref() == Some(key)
    {
        let visible = match lines_for_fulfillment_response(
            &state,
            actor_id,
            current.vendor_id,
            lines,
        )
        .await
        {
            Ok(lines) => lines,
            Err(response) => {
                let _ = tx.rollback().await;
                return response;
            }
        };
        let _ = tx.commit().await;
        return (
            StatusCode::OK,
            Json(OrderResponse::from(current).with_lines(visible)),
        )
            .into_response();
    }
    if current.state != "paid" {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::CONFLICT,
            &format!("cannot fulfill order from state '{}'", current.state),
        );
    }

    for line in lines.iter().filter(|line| line.fulfillment_state == "open") {
        match tx
            .fulfill_open_line(current.id, line.id, fulfillment_ref)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::CONFLICT, "line is already fulfilled");
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
        }
    }

    let updated_lines = match tx.list_order_lines(current.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let updated = match complete_paid_order_if_closed(
        &mut tx,
        current,
        fulfillment_ref,
        actor_id,
        &updated_lines,
        idem_key,
    )
    .await
    {
        Ok(order) => order,
        Err(response) => {
            let _ = tx.rollback().await;
            return response;
        }
    };

    let visible =
        match lines_for_fulfillment_response(&state, actor_id, updated.vendor_id, updated_lines)
            .await
        {
            Ok(lines) => lines,
            Err(response) => {
                let _ = tx.rollback().await;
                return response;
            }
        };
    if let Err(e) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    tracing::info!(order_id = %updated.id, "order fulfilled");
    (
        StatusCode::OK,
        Json(OrderResponse::from(updated).with_lines(visible)),
    )
        .into_response()
}

/// `POST /v1/orders/{id}/fulfillments` — fulfills named open lines. The order stays paid while any line is open and becomes fulfilled when every line is closed.
pub async fn fulfill_lines_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<FulfillLinesRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let fulfillment_ref = match validate_non_empty(&req.fulfillment_ref, "fulfillment_ref") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let idempotency_key = match validate_non_empty(&req.idempotency_key, "idempotency_key") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if req.line_ids.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "line_ids must not be empty");
    }
    let mut seen = std::collections::BTreeSet::new();
    if req.line_ids.iter().any(|line_id| !seen.insert(*line_id)) {
        return error_response(StatusCode::BAD_REQUEST, "line_ids must be unique");
    }

    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let current = match tx.lock_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Err(r) = require_order_write(&state, actor_id).await {
        let _ = tx.rollback().await;
        return r;
    }

    let lines = match tx.list_order_lines(current.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    match tx.find_order_fulfillment(current.id, idempotency_key).await {
        Ok(Some(stored)) => {
            let mut stored_warehouses = Vec::with_capacity(stored.len());
            for line_id in &stored {
                let Some(line) = lines.iter().find(|line| line.id == *line_id) else {
                    let _ = tx.rollback().await;
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "stored fulfillment line is missing",
                    );
                };
                stored_warehouses.push(line.warehouse_id);
            }
            if let Err(r) = authorize_fulfillment_warehouses(
                &state,
                actor_id,
                current.vendor_id,
                &stored_warehouses,
            )
            .await
            {
                let _ = tx.rollback().await;
                return r;
            }
            if !same_line_set(&stored, &req.line_ids) {
                let _ = tx.rollback().await;
                return error_response(
                    StatusCode::CONFLICT,
                    "idempotency key was used with a different line set",
                );
            }
            let visible =
                match lines_for_fulfillment_response(&state, actor_id, current.vendor_id, lines)
                    .await
                {
                    Ok(lines) => lines,
                    Err(response) => {
                        let _ = tx.rollback().await;
                        return response;
                    }
                };
            if let Err(e) = tx.rollback().await {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
            return (
                StatusCode::OK,
                Json(OrderResponse::from(current).with_lines(visible)),
            )
                .into_response();
        }
        Ok(None) => {}
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }
    if current.state != "paid" {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::CONFLICT,
            &format!("cannot fulfill lines from state '{}'", current.state),
        );
    }

    let mut requested_warehouses = Vec::with_capacity(req.line_ids.len());
    for line_id in &req.line_ids {
        let Some(line) = lines.iter().find(|line| line.id == *line_id) else {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "line is not on this order",
            );
        };
        requested_warehouses.push(line.warehouse_id);
    }
    if let Err(r) =
        authorize_fulfillment_warehouses(&state, actor_id, current.vendor_id, &requested_warehouses)
            .await
    {
        let _ = tx.rollback().await;
        return r;
    }

    for line_id in &req.line_ids {
        let Some(line) = lines.iter().find(|line| line.id == *line_id) else {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "line is not on this order",
            );
        };
        if line.fulfillment_state != "open" {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "line is not open");
        }
    }

    for line_id in &req.line_ids {
        match tx
            .fulfill_open_line(current.id, *line_id, fulfillment_ref)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::CONFLICT, "line is already fulfilled");
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
        }
    }

    if let Err(e) = tx
        .insert_order_fulfillment(current.id, idempotency_key, &req.line_ids)
        .await
    {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let line_ids: Vec<String> = req.line_ids.iter().map(ToString::to_string).collect();
    let payload = json!({
        "order_id": current.id,
        "line_ids": line_ids,
        "fulfillment_ref": fulfillment_ref,
    })
    .to_string();
    let actor_str = actor_id.to_string();
    let subject_str = current.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.lines_fulfilled",
        subject: Some(&subject_str),
        payload: Some(payload.as_bytes()),
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let updated_lines = match tx.list_order_lines(current.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let order = match complete_paid_order_if_closed(
        &mut tx,
        current,
        fulfillment_ref,
        actor_id,
        &updated_lines,
        None,
    )
    .await
    {
        Ok(order) => order,
        Err(response) => {
            let _ = tx.rollback().await;
            return response;
        }
    };
    let visible = match lines_for_fulfillment_response(
        &state,
        actor_id,
        order.vendor_id,
        updated_lines,
    )
    .await
    {
        Ok(lines) => lines,
        Err(response) => {
            let _ = tx.rollback().await;
            return response;
        }
    };
    if let Err(e) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    tracing::info!(order_id = %order.id, line_count = req.line_ids.len(), "order lines fulfilled");
    (
        StatusCode::OK,
        Json(OrderResponse::from(order).with_lines(visible)),
    )
        .into_response()
}

/// Returns one paid or fulfilled order line, restocks it, and records an optional refund.
pub async fn return_line_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ReturnLineRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let idempotency_key = match validate_non_empty(&req.idempotency_key, "idempotency_key") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let return_ref = match req.return_ref.as_deref() {
        Some(raw) => match validate_non_empty(raw, "return_ref") {
            Ok(v) => Some(v.to_owned()),
            Err(r) => return r,
        },
        None => None,
    };
    let explicit_refund = match req.refund_minor {
        Some(amount) if amount < 1 => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "refund_minor must be greater than 0",
            );
        }
        Some(amount) => Some(amount),
        None => None,
    };

    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let current = match tx.lock_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Err(r) = require_order_write(&state, actor_id).await {
        let _ = tx.rollback().await;
        return r;
    }
    let lines = match tx.list_order_lines(current.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    match tx
        .find_order_return_by_key(current.id, idempotency_key)
        .await
    {
        Ok(Some(stored)) => {
            let Some(stored_line) = lines.iter().find(|line| line.id == stored.line_id) else {
                let _ = tx.rollback().await;
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "stored return line is missing",
                );
            };
            if let Err(r) = authorize_fulfillment_warehouses(
                &state,
                actor_id,
                current.vendor_id,
                &[stored_line.warehouse_id],
            )
            .await
            {
                let _ = tx.rollback().await;
                return r;
            }
            let expected_refund =
                crate::tax::compute_return_refund_minor(stored_line, explicit_refund);
            let same_payload = stored.line_id == req.line_id
                && stored.refund_minor == expected_refund
                && stored.return_ref == return_ref;
            if !same_payload {
                let _ = tx.rollback().await;
                return error_response(
                    StatusCode::CONFLICT,
                    "idempotency key was already used with a different return",
                );
            }
            return finish_return_response(&state, tx, actor_id, current, lines).await;
        }
        Ok(None) => {}
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }

    if current.state != "paid" && current.state != "fulfilled" {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::CONFLICT,
            "returns require a paid or fulfilled order",
        );
    }
    let Some(line) = lines.iter().find(|line| line.id == req.line_id) else {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "line is not on this order",
        );
    };
    let refund_minor = crate::tax::compute_return_refund_minor(line, explicit_refund);
    if let Err(r) =
        authorize_fulfillment_warehouses(&state, actor_id, current.vendor_id, &[line.warehouse_id])
            .await
    {
        let _ = tx.rollback().await;
        return r;
    }
    match tx.find_order_return_by_line(line.id).await {
        Ok(Some(_)) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "line is already returned");
        }
        Ok(None) => {}
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }
    let mut tx = tx;
    let mut razorpay_refund_ref: Option<String> = None;
    if refund_minor > 0
        && current.payment_provider.as_deref() == Some(crate::razorpay::RAZORPAY_PROVIDER)
    {
        use storage_contract::{NewPaymentRefundIntent, PaymentPort};
        let pending = match tx.sum_pending_refund_intents(current.id).await {
            Ok(p) => p,
            Err(e) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
        };
        if current
            .refunded_minor
            .checked_add(pending)
            .and_then(|s| s.checked_add(refund_minor))
            .is_none_or(|sum| sum > current.total_minor)
        {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "refund exceeds the remaining captured amount",
            );
        }
        let Some(payment_ref) = current.payment_ref.clone() else {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                "order has no razorpay payment_ref to refund",
            );
        };
        let intent_id = Uuid::now_v7();
        if let Err(e) = tx
            .insert_refund_intent(&NewPaymentRefundIntent {
                id: intent_id,
                order_id: current.id,
                line_id: line.id,
                provider: crate::razorpay::RAZORPAY_PROVIDER,
                idempotency_key,
                amount_minor: refund_minor,
            })
            .await
        {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, &e.to_string());
        }
        if let Err(e) = tx.commit().await {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }

        // Outbound Razorpay HTTP refund strictly outside any Postgres transaction.
        let rzp_refund_id = match crate::razorpay::execute_razorpay_refund(
            &state,
            &payment_ref,
            refund_minor,
            idempotency_key,
        )
        .await
        {
            Ok(rid) => rid,
            Err(resp) => {
                if let Ok(mut fail_tx) = state.store().begin().await {
                    let _ = fail_tx
                        .complete_refund_intent(intent_id, "failed", None)
                        .await;
                    let _ = fail_tx.commit().await;
                }
                return resp;
            }
        };

        tx = match state.store().begin().await {
            Ok(t) => t,
            Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        };
        if let Err(e) = tx.lock_order(current.id).await {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
        if let Err(e) = tx
            .complete_refund_intent(intent_id, "succeeded", Some(&rzp_refund_id))
            .await
        {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
        razorpay_refund_ref = Some(rzp_refund_id);
    } else if refund_minor > 0 {
        if current
            .refunded_minor
            .checked_add(refund_minor)
            .is_none_or(|sum| sum > current.total_minor)
        {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "refund exceeds the remaining captured amount",
            );
        }
        if let Err(response) = crate::payment::plugin_payment_ref(
            &state,
            "refund",
            &current,
            refund_minor,
            Some(idempotency_key),
        )
        .await
        {
            let _ = tx.rollback().await;
            return response;
        }
    }

    let warehouse_id = line.warehouse_id;
    let product_id = line.product_id;
    let quantity = line.quantity;
    let line_id = line.id;
    match tx.restock_on_hand(warehouse_id, product_id, quantity).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "inventory row is missing",
            );
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }

    let recorded = OrderReturnRow {
        id: Uuid::now_v7(),
        order_id: current.id,
        line_id,
        return_ref: return_ref.clone(),
        refund_ref: razorpay_refund_ref,
        refund_minor,
        idempotency_key: idempotency_key.to_owned(),
    };
    if let Err(e) = tx.insert_order_return(&recorded).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    let updated = if refund_minor > 0 {
        match tx.add_refunded_minor(current.id, refund_minor).await {
            Ok(Some(order)) => order,
            Ok(None) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "order disappeared");
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
        }
    } else {
        current
    };

    let actor_str = actor_id.to_string();
    let subject_str = updated.id.to_string();
    let returned_audit = AuditEvent {
        actor: &actor_str,
        action: "order.returned",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&returned_audit).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    let returned_event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.returned".to_owned(),
        payload: json!({
            "order_id": updated.id,
            "line_id": line_id,
            "return_id": recorded.id,
        }),
        published: false,
    };
    if let Err(e) = tx.append_outbox_event(&returned_event).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if refund_minor > 0 {
        let refund_audit = AuditEvent {
            actor: &actor_str,
            action: "order.refund_recorded",
            subject: Some(&subject_str),
            payload: None,
        };
        if let Err(e) = tx.insert_audit(&refund_audit).await {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
        let refund_event = OutboxEventRow {
            id: Uuid::now_v7(),
            topic: "order.refunded".to_owned(),
            payload: json!({
                "order_id": updated.id,
                "line_id": line_id,
                "refund_minor": refund_minor,
                "refunded_minor": updated.refunded_minor,
            }),
            published: false,
        };
        if let Err(e) = tx.append_outbox_event(&refund_event).await {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }

    finish_return_response(&state, tx, actor_id, updated, lines).await
}

async fn finish_return_response<T>(
    state: &AppState,
    mut tx: T,
    actor_id: Uuid,
    order: OrderRow,
    lines: Vec<OrderLineRow>,
) -> Response
where
    T: OrderOutboxPort + StorageTx,
{
    let returns = match tx.list_order_returns(order.id).await {
        Ok(returns) => returns,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let visible_lines =
        match lines_for_fulfillment_response(state, actor_id, order.vendor_id, lines.clone()).await
        {
            Ok(lines) => lines,
            Err(response) => {
                let _ = tx.rollback().await;
                return response;
            }
        };
    let visible_ids: std::collections::BTreeSet<Uuid> =
        visible_lines.iter().map(|line| line.id).collect();
    let visible_returns = returns
        .into_iter()
        .filter(|row| visible_ids.contains(&row.line_id))
        .collect();
    if let Err(e) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    (
        StatusCode::OK,
        Json(
            OrderResponse::from(order)
                .with_lines(visible_lines)
                .with_returns(visible_returns),
        ),
    )
        .into_response()
}

/// Marks a paid order fulfilled when every line is fulfilled or cancelled.
///
/// Partial fulfillment leaves the order paid and writes no `order.fulfilled` event.
async fn complete_paid_order_if_closed<T>(
    tx: &mut T,
    current: OrderRow,
    fulfillment_ref: &str,
    actor_id: Uuid,
    lines: &[OrderLineRow],
    fulfill_idempotency_key: Option<&str>,
) -> Result<OrderRow, Response>
where
    T: OrderOutboxPort + StorageTx,
{
    if lines.iter().any(|line| line.fulfillment_state == "open") {
        return Ok(current);
    }

    let updated = match tx
        .transition_order_state(OrderTransition {
            id: current.id,
            expected_state: "paid",
            next_state: "fulfilled",
            payment_ref: None,
            fulfillment_ref: Some(fulfillment_ref),
            authorize_idempotency_key: None,
            pay_idempotency_key: None,
            fulfill_idempotency_key,
        })
        .await
    {
        Ok(Some(order)) => order,
        Ok(None) => {
            return Err(error_response(
                StatusCode::CONFLICT,
                &format!("cannot fulfill order from state '{}'", current.state),
            ));
        }
        Err(e) => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &e.to_string(),
            ));
        }
    };

    let event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.fulfilled".to_owned(),
        payload: json!({
            "order_id": updated.id,
            "fulfillment_ref": updated.fulfillment_ref,
        }),
        published: false,
    };
    if let Err(e) = tx.append_outbox_event(&event).await {
        return Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &e.to_string(),
        ));
    }

    let actor_str = actor_id.to_string();
    let subject_str = updated.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.fulfilled",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        return Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &e.to_string(),
        ));
    }
    Ok(updated)
}

/// `POST /v1/orders/{id}/cancel` — cancels an unfulfilled order (`pending | authorized -> cancelled`) and releases reservation.
pub async fn cancel_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };

    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let current = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(current.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }

    let expected_state = match current.state.as_str() {
        "pending" => "pending",
        "authorized" => "authorized",
        other => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                &format!("cannot cancel order from state '{other}'"),
            );
        }
    };

    let updated = match tx
        .transition_order_state(OrderTransition {
            id,
            expected_state,
            next_state: "cancelled",
            payment_ref: None,
            fulfillment_ref: None,
            authorize_idempotency_key: None,
            pay_idempotency_key: None,
            fulfill_idempotency_key: None,
        })
        .await
    {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                &format!("cannot cancel order from state '{}'", current.state),
            );
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    let lines = match tx.list_order_lines(updated.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    for reservation_id in lines.iter().filter_map(|line| line.reservation_id) {
        if let Err(e) = tx.release_reservation(reservation_id).await {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }

    let event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.cancelled".to_owned(),
        payload: json!({
            "order_id": updated.id,
        }),
        published: false,
    };
    if let Err(e) = tx.append_outbox_event(&event).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let actor_str = actor_id.to_string();
    let subject_str = updated.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.cancelled",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    if let Err(e) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    (StatusCode::OK, Json(OrderResponse::from(updated))).into_response()
}

/// `GET /v1/outbox` — lists transactional outbox events.
pub async fn list_outbox_route(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::AuditRead,
        ResourceRef::Headquarters,
    )
    .await
    {
        return r;
    }
    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let rows = match tx.list_outbox_events().await {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let _ = tx.commit().await;
    let body: Vec<OutboxEventResponse> = rows
        .into_iter()
        .map(|r| OutboxEventResponse {
            id: r.id,
            topic: r.topic,
            payload: r.payload,
        })
        .collect();
    (StatusCode::OK, Json(json!({ "events": body }))).into_response()
}

/// `GET /v1/audit` — lists recent audit events (`audit.read` permission required).
pub async fn list_audit_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::AuditRead,
        ResourceRef::Headquarters,
    )
    .await
    {
        return r;
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let rows = match tx.list_audit_records(limit).await {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let _ = tx.commit().await;
    let body: Vec<AuditRecordResponse> = rows
        .into_iter()
        .map(|r| AuditRecordResponse {
            id: r.id,
            actor: r.actor,
            action: r.action,
            subject: r.subject,
        })
        .collect();
    (StatusCode::OK, Json(json!({ "events": body }))).into_response()
}
