//! Unauthenticated storefront guest checkout.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use storage_contract::{
    AuditEvent, CatalogInventoryPort, OrderLineRow, OrderOutboxPort, OrderRow, OutboxEventRow,
    PersistError, ReserveOutcome, StockReservationRow, StoragePort, StorageTx,
};
use time::{Duration, OffsetDateTime};
use uuid::{ContextV7, Timestamp, Uuid};

use crate::catalog::ORDER_RESERVATION_TTL_SECONDS;
use crate::health::AppState;
use crate::orders::{DEFAULT_TAX_BPS, error_response, validate_non_empty};

/// Maximum normalized guest email length accepted by checkout and confirmation reads.
pub(crate) const MAX_EMAIL_LEN: usize = 254;
/// Maximum trimmed idempotency key length accepted by guest checkout.
pub(crate) const MAX_IDEMPOTENCY_KEY_LEN: usize = 200;
/// Maximum number of lines accepted in a single guest checkout cart.
pub(crate) const MAX_CHECKOUT_LINES: usize = 100;
/// Request header carrying the shopper email for guest confirmation reads.
pub(crate) const GUEST_EMAIL_HEADER: &str = "x-ecom-guest-email";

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
    #[serde(default)]
    ship_to_state_code: Option<String>,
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
    tax_minor: i64,
    cgst_minor: i64,
    sgst_minor: i64,
    utgst_minor: i64,
    igst_minor: i64,
    hsn_code: Option<String>,
    tax_rate_bps: i32,
}

impl From<OrderLineRow> for ShopperOrderLineView {
    fn from(line: OrderLineRow) -> Self {
        Self {
            product_id: line.product_id,
            variant_id: line.variant_id,
            quantity: line.quantity,
            unit_price_minor: line.unit_price_minor,
            line_subtotal_minor: line.line_subtotal_minor,
            tax_minor: line.tax_minor,
            cgst_minor: line.cgst_minor,
            sgst_minor: line.sgst_minor,
            utgst_minor: line.utgst_minor,
            igst_minor: line.igst_minor,
            hsn_code: line.hsn_code,
            tax_rate_bps: line.tax_rate_bps,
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
    tax_lines: serde_json::Value,
    total_minor: i64,
    ship_to_state_code: Option<String>,
    tax_provider: Option<String>,
    payment_provider: Option<String>,
    provider_order_id: Option<String>,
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
            tax_lines: order.tax_lines,
            total_minor: order.total_minor,
            ship_to_state_code: order.ship_to_state_code,
            tax_provider: order.tax_provider,
            payment_provider: order.payment_provider,
            provider_order_id: order.provider_order_id,
            lines: lines.into_iter().map(ShopperOrderLineView::from).collect(),
        }
    }
}

struct ResolvedLine {
    line_id: Uuid,
    product_id: Uuid,
    variant_id: Option<Uuid>,
    quantity: i64,
    unit_price_minor: i64,
    line_subtotal_minor: i64,
    tax_code: Option<String>,
}

struct ResolvedCart {
    vendor_id: Uuid,
    currency: String,
    lines: Vec<ResolvedLine>,
}

/// Trims and ASCII-lowercases a guest email, enforcing length and printable ASCII graphic bytes.
pub(crate) fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_EMAIL_LEN
        || !trimmed.bytes().all(|b| b.is_ascii_graphic())
    {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let (local, domain) = lowered.split_once('@')?;
    if local.is_empty() || domain.is_empty() {
        return None;
    }
    Some(lowered)
}

fn validate_idempotency_key(raw: &str) -> Result<String, Response> {
    if raw.chars().any(char::is_control) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid idempotency_key",
        ));
    }
    let trimmed = validate_non_empty(raw, "idempotency_key")?;
    if trimmed.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "idempotency_key exceeds maximum length",
        ));
    }
    Ok(trimmed.to_owned())
}

fn storage_failure(context: &'static str, err: &PersistError) -> Response {
    tracing::error!(error = %err, context, "guest checkout storage error");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

async fn finish_guest_replay<T: OrderOutboxPort + StorageTx>(
    mut tx: T,
    existing: OrderRow,
    normalized_email: &str,
) -> Response {
    if existing.guest_email.as_deref() != Some(normalized_email) {
        let _ = tx.rollback().await;
        return error_response(StatusCode::CONFLICT, "idempotency key is already in use");
    }
    let lines = match tx.list_order_lines(existing.id).await {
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
        StatusCode::OK,
        Json(ShopperOrderView::from_stored(existing, lines)),
    )
        .into_response()
}

async fn replay_guest_order(
    state: &AppState,
    idem_key: &str,
    normalized_email: &str,
    fallback: Response,
) -> Response {
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.find_order_by_idempotency_key(idem_key).await {
        Ok(Some(existing)) => finish_guest_replay(tx, existing, normalized_email).await,
        Ok(None) => {
            let _ = tx.rollback().await;
            fallback
        }
        Err(err) => {
            let _ = tx.rollback().await;
            storage_failure("find_order_by_idempotency_key", &err)
        }
    }
}

enum ReserveLineError {
    InsufficientStock,
    Storage(Response),
}

async fn reserve_best<T: CatalogInventoryPort>(
    tx: &mut T,
    vendor_warehouses: &[Uuid],
    product_id: Uuid,
    quantity: i64,
    line_id: Uuid,
    expires_at: OffsetDateTime,
) -> Result<(Uuid, Uuid), ReserveLineError> {
    let mut candidates: Vec<(Uuid, i64)> = Vec::new();
    for &wh_id in vendor_warehouses {
        let level = tx
            .get_inventory_level(wh_id, product_id)
            .await
            .map_err(|err| {
                ReserveLineError::Storage(storage_failure("get_inventory_level", &err))
            })?;
        let available = level
            .map(|row| row.on_hand.saturating_sub(row.reserved))
            .unwrap_or(0);
        if available >= quantity {
            candidates.push((wh_id, available));
        }
    }

    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (wh_id, _) in candidates {
        let reservation = StockReservationRow {
            id: Uuid::now_v7(),
            warehouse_id: wh_id,
            product_id,
            quantity,
            idempotency_key: format!("guest-checkout:{line_id}"),
            status: "active".to_owned(),
            expires_at,
        };
        match tx.reserve_stock(&reservation).await {
            Ok(ReserveOutcome::Reserved(reserved)) => return Ok((wh_id, reserved.id)),
            Ok(ReserveOutcome::InsufficientStock) => continue,
            Err(err) => {
                return Err(ReserveLineError::Storage(storage_failure(
                    "reserve_stock",
                    &err,
                )));
            }
        }
    }

    Err(ReserveLineError::InsufficientStock)
}

async fn resolve_cart<T: CatalogInventoryPort>(
    tx: &mut T,
    req_lines: &[CheckoutLine],
) -> Result<ResolvedCart, Response> {
    let mut resolved = Vec::with_capacity(req_lines.len());
    let mut vendors = Vec::with_capacity(req_lines.len());
    let mut currencies = Vec::with_capacity(req_lines.len());
    let v7_ctx = ContextV7::new();

    for req_line in req_lines {
        let product = match tx.find_product(req_line.product_id).await {
            Ok(Some(p)) if p.active => p,
            Ok(_) => return Err(StatusCode::NOT_FOUND.into_response()),
            Err(err) => return Err(storage_failure("find_product", &err)),
        };

        let unit_price_minor = if let Some(variant_id) = req_line.variant_id {
            let variants = match tx.list_product_variants(product.id).await {
                Ok(rows) => rows,
                Err(err) => return Err(storage_failure("list_product_variants", &err)),
            };
            let Some(variant) = variants
                .into_iter()
                .find(|v| v.id == variant_id && v.active)
            else {
                return Err(StatusCode::NOT_FOUND.into_response());
            };
            variant.price_minor.unwrap_or(product.price_minor)
        } else {
            product.price_minor
        };

        let line_subtotal_minor = unit_price_minor.saturating_mul(req_line.quantity);
        vendors.push(product.vendor_id);
        currencies.push(product.currency);
        resolved.push(ResolvedLine {
            line_id: Uuid::new_v7(Timestamp::now(&v7_ctx)),
            product_id: product.id,
            variant_id: req_line.variant_id,
            quantity: req_line.quantity,
            unit_price_minor,
            line_subtotal_minor,
            tax_code: product.tax_code,
        });
    }

    let first_vendor = vendors[0];
    if vendors.iter().any(|&v| v != first_vendor) {
        return Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cart lines must belong to one vendor",
        ));
    }

    let first_currency = &currencies[0];
    if currencies.iter().any(|c| c != first_currency) {
        return Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cart lines must share one currency",
        ));
    }

    Ok(ResolvedCart {
        vendor_id: first_vendor,
        currency: currencies.swap_remove(0),
        lines: resolved,
    })
}

/// `POST /v1/store/checkout` — unauthenticated guest checkout placing one pending order.
pub(crate) async fn place_guest_checkout_route(
    State(state): State<AppState>,
    Json(req): Json<CheckoutRequest>,
) -> Response {
    let Some(email) = normalize_email(&req.email) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid email");
    };
    let idem_key = match validate_idempotency_key(&req.idempotency_key) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    if req.lines.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "lines must not be empty");
    }
    if req.lines.len() > MAX_CHECKOUT_LINES {
        return error_response(StatusCode::BAD_REQUEST, "too many cart lines");
    }
    for line in &req.lines {
        if line.quantity <= 0 {
            return error_response(StatusCode::BAD_REQUEST, "quantity must be > 0");
        }
    }

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    match tx.find_order_by_idempotency_key(&idem_key).await {
        Ok(Some(existing)) => return finish_guest_replay(tx, existing, &email).await,
        Ok(None) => {}
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("find_order_by_idempotency_key", &err);
        }
    }

    let cart = match resolve_cart(&mut tx, &req.lines).await {
        Ok(cart) => cart,
        Err(resp) => {
            let _ = tx.rollback().await;
            return resp;
        }
    };

    let warehouses = match tx.list_warehouses().await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("list_warehouses", &err);
        }
    };
    let warehouse_states: std::collections::HashMap<Uuid, Option<String>> = warehouses
        .iter()
        .map(|w| (w.id, w.state_code.clone()))
        .collect();
    let vendor_warehouses: Vec<Uuid> = warehouses
        .into_iter()
        .filter(|w| w.vendor_id == cart.vendor_id)
        .map(|w| w.id)
        .collect();

    let mut reserve_order: Vec<usize> = (0..cart.lines.len()).collect();
    reserve_order.sort_by_key(|&idx| (cart.lines[idx].product_id, idx));

    let expires_at = OffsetDateTime::now_utc() + Duration::seconds(ORDER_RESERVATION_TTL_SECONDS);
    let mut reserved_for_line: Vec<Option<(Uuid, Uuid)>> = vec![None; cart.lines.len()];

    for idx in reserve_order {
        let line = &cart.lines[idx];
        match reserve_best(
            &mut tx,
            &vendor_warehouses,
            line.product_id,
            line.quantity,
            line.line_id,
            expires_at,
        )
        .await
        {
            Ok(picked) => reserved_for_line[idx] = Some(picked),
            Err(ReserveLineError::InsufficientStock) => {
                let _ = tx.rollback().await;
                return replay_guest_order(
                    &state,
                    &idem_key,
                    &email,
                    error_response(StatusCode::CONFLICT, "insufficient available stock"),
                )
                .await;
            }
            Err(ReserveLineError::Storage(resp)) => {
                let _ = tx.rollback().await;
                return resp;
            }
        }
    }

    let subtotal_minor = cart.lines.iter().fold(0_i64, |acc, line| {
        acc.saturating_add(line.line_subtotal_minor)
    });
    let ship_to_state_code = req
        .ship_to_state_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tax_plugin = match crate::tax::find_installed_tax_plugin(&mut tx).await {
        Ok(plugin) => plugin,
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("list_plugins", &err);
        }
    };
    let tax_inputs: Vec<crate::tax::TaxInputLine> = cart
        .lines
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            let origin_state_code = reserved_for_line[idx]
                .and_then(|(wh_id, _)| warehouse_states.get(&wh_id).cloned().flatten());
            crate::tax::TaxInputLine {
                line_subtotal_minor: line.line_subtotal_minor,
                hsn_code: line.tax_code.clone(),
                origin_state_code,
            }
        })
        .collect();
    let tax_outcome = match crate::tax::compute_tax(
        subtotal_minor,
        DEFAULT_TAX_BPS,
        0,
        0,
        ship_to_state_code.as_deref(),
        &tax_inputs,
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
    let stored_tax_bps = i32::try_from(DEFAULT_TAX_BPS).unwrap_or(1000);

    let (legacy_wh, legacy_prod, legacy_qty, legacy_res) = if cart.lines.len() == 1 {
        let Some((wh_id, res_id)) = reserved_for_line[0] else {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        (
            Some(wh_id),
            Some(cart.lines[0].product_id),
            Some(cart.lines[0].quantity),
            Some(res_id),
        )
    } else {
        (None, None, None, None)
    };

    let order_id = Uuid::now_v7();
    let order_row = OrderRow {
        id: order_id,
        vendor_id: cart.vendor_id,
        warehouse_id: legacy_wh,
        product_id: legacy_prod,
        quantity: legacy_qty,
        currency: cart.currency,
        subtotal_minor,
        tax_minor,
        tax_lines,
        total_minor,
        reservation_id: legacy_res,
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
        ship_to_state_code,
        tax_provider: tax_outcome.tax_provider,
        payment_provider: None,
        provider_order_id: None,
    };

    let created = match tx.create_order(&order_row).await {
        Ok(existing) if existing.id != order_row.id => {
            let _ = tx.rollback().await;
            return replay_guest_order(
                &state,
                &order_row.idempotency_key,
                order_row.guest_email.as_deref().unwrap_or(""),
                error_response(StatusCode::CONFLICT, "idempotency key is already in use"),
            )
            .await;
        }
        Ok(order) => order,
        Err(PersistError::Conflict { .. }) => {
            let _ = tx.rollback().await;
            return replay_guest_order(
                &state,
                &order_row.idempotency_key,
                order_row.guest_email.as_deref().unwrap_or(""),
                error_response(StatusCode::CONFLICT, "idempotency key is already in use"),
            )
            .await;
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("create_order", &err);
        }
    };

    for (idx, line) in cart.lines.iter().enumerate() {
        let Some((warehouse_id, reservation_id)) = reserved_for_line[idx] else {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let snap = tax_outcome
            .line_snapshots
            .get(idx)
            .cloned()
            .unwrap_or_default();
        let order_line = OrderLineRow {
            id: line.line_id,
            order_id: created.id,
            product_id: line.product_id,
            variant_id: line.variant_id,
            warehouse_id,
            quantity: line.quantity,
            unit_price_minor: line.unit_price_minor,
            line_subtotal_minor: line.line_subtotal_minor,
            reservation_id: Some(reservation_id),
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
        if let Err(err) = tx.insert_order_line(&order_line).await {
            let _ = tx.rollback().await;
            return storage_failure("insert_order_line", &err);
        }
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
            "line_count": cart.lines.len(),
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

/// `GET /v1/store/orders/{id}` — unauthenticated guest order confirmation read.
pub(crate) async fn get_guest_order_route(
    State(state): State<AppState>,
    Path(order_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let Some(email) = headers
        .get(GUEST_EMAIL_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(normalize_email)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let order = match tx.get_order(order_id).await {
        Ok(Some(order)) if order.guest_email.as_deref() == Some(email.as_str()) => order,
        Ok(_) => {
            let _ = tx.rollback().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return storage_failure("get_order", &err);
        }
    };

    let stored_lines = match tx.list_order_lines(order.id).await {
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
        StatusCode::OK,
        Json(ShopperOrderView::from_stored(order, stored_lines)),
    )
        .into_response()
}
