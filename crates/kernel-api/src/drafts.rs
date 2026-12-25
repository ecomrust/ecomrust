//! Draft orders: save lines, place the draft into a pending order, or cancel it.
//!
//! A draft is an `orders` row in state `draft` plus its `order_lines`. Creating
//! or saving a draft reserves no stock. Placing the draft runs one transaction
//! that snapshots prices, reserves stock per line, and moves the order to
//! `pending`. The payment and fulfillment routes reject drafts through their
//! state check.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{Permission, ResourceRef};
use serde::Deserialize;
use serde_json::json;
use storage_contract::{
    AuditEvent, CatalogInventoryPort, DraftOrderUpdate, OrderLineRow, OrderOutboxPort, OrderRow,
    OrderTransition, OutboxEventRow, PersistError, PromotionShippingPort, ReserveOutcome,
    StockReservationRow, StoragePort, StorageTx,
};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::{ORDER_RESERVATION_TTL_SECONDS, authenticate_session, authorize_user};
use crate::orders::{
    DEFAULT_TAX_BPS, OrderResponse, compute_manual_tax_lines, error_response,
    promotion_discount_minor, validate_non_empty,
};

/// Request payload for `POST /v1/order-drafts`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDraftRequest {
    pub vendor_id: Uuid,
    pub idempotency_key: String,
    /// Optional manual tax rate in basis points (defaults to 1000 = 10%).
    pub tax_bps: Option<i64>,
    /// Optional destination two-digit state code for tax plugins (e.g. India GST).
    pub ship_to_state_code: Option<String>,
}

/// One requested line inside a draft.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftLineRequest {
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub warehouse_id: Uuid,
    pub quantity: i64,
}

/// Request payload for `PUT /v1/order-drafts/{id}`. Replaces every line.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceDraftRequest {
    pub lines: Vec<DraftLineRequest>,
}

/// Request payload for `POST /v1/order-drafts/{id}/place`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaceDraftRequest {
    pub idempotency_key: String,
}

/// A line whose product, variant, warehouse, and price were checked against the vendor.
struct PricedLine {
    product_id: Uuid,
    variant_id: Option<Uuid>,
    warehouse_id: Uuid,
    quantity: i64,
    unit_price_minor: i64,
    currency: String,
}

/// Line fields needed to price a draft, taken from a request or a stored line.
#[derive(Clone, Copy)]
struct LineSpec {
    product_id: Uuid,
    variant_id: Option<Uuid>,
    warehouse_id: Uuid,
    quantity: i64,
}

impl From<DraftLineRequest> for LineSpec {
    fn from(l: DraftLineRequest) -> Self {
        Self {
            product_id: l.product_id,
            variant_id: l.variant_id,
            warehouse_id: l.warehouse_id,
            quantity: l.quantity,
        }
    }
}

impl From<&OrderLineRow> for LineSpec {
    fn from(l: &OrderLineRow) -> Self {
        Self {
            product_id: l.product_id,
            variant_id: l.variant_id,
            warehouse_id: l.warehouse_id,
            quantity: l.quantity,
        }
    }
}

fn internal(err: PersistError) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
}

fn unprocessable(message: &str) -> Response {
    error_response(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// Checks each line against the vendor and snapshots its unit price.
///
/// Every product and warehouse must belong to `vendor_id`, a variant must belong
/// to its product, and all lines must share one currency. The price is the
/// variant price when set, otherwise the product price.
async fn price_lines<T>(
    tx: &mut T,
    vendor_id: Uuid,
    specs: &[LineSpec],
) -> Result<Vec<PricedLine>, Response>
where
    T: CatalogInventoryPort + Send,
{
    let warehouses = tx.list_warehouses().await.map_err(internal)?;
    let mut priced = Vec::with_capacity(specs.len());
    for spec in specs {
        if spec.quantity <= 0 {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "quantity must be > 0",
            ));
        }
        let Some(product) = tx.find_product(spec.product_id).await.map_err(internal)? else {
            return Err(unprocessable("product not found"));
        };
        if product.vendor_id != vendor_id {
            return Err(unprocessable("product belongs to another vendor"));
        }
        if !product.active {
            return Err(unprocessable("product is inactive"));
        }
        if !warehouses
            .iter()
            .any(|w| w.id == spec.warehouse_id && w.vendor_id == vendor_id)
        {
            return Err(unprocessable("warehouse not found for this vendor"));
        }
        let unit_price_minor = match spec.variant_id {
            None => product.price_minor,
            Some(variant_id) => {
                let variants = tx
                    .list_product_variants(product.id)
                    .await
                    .map_err(internal)?;
                let Some(variant) = variants.iter().find(|v| v.id == variant_id) else {
                    return Err(unprocessable("variant does not belong to product"));
                };
                if !variant.active {
                    return Err(unprocessable("variant is inactive"));
                }
                variant.price_minor.unwrap_or(product.price_minor)
            }
        };
        priced.push(PricedLine {
            product_id: spec.product_id,
            variant_id: spec.variant_id,
            warehouse_id: spec.warehouse_id,
            quantity: spec.quantity,
            unit_price_minor,
            currency: product.currency,
        });
    }
    if let Some(first) = priced.first()
        && priced.iter().any(|l| l.currency != first.currency)
    {
        return Err(unprocessable("all lines must use one currency"));
    }
    Ok(priced)
}

/// Totals for priced lines: `(currency, subtotal, tax, tax_lines, total)`.
fn totals(priced: &[PricedLine], tax_bps: i64) -> (String, i64, i64, serde_json::Value, i64) {
    let currency = priced
        .first()
        .map(|l| l.currency.clone())
        .unwrap_or_default();
    let subtotal: i64 = priced
        .iter()
        .map(|l| l.unit_price_minor.saturating_mul(l.quantity))
        .sum();
    let (tax_minor, tax_lines) = compute_manual_tax_lines(subtotal, tax_bps);
    let total = subtotal.saturating_add(tax_minor);
    (currency, subtotal, tax_minor, tax_lines, total)
}

/// Keeps stored shipping only when the chosen quote still matches the order currency.
async fn shipping_for_currency(
    tx: &mut storage_postgres::PgTx,
    row: &OrderRow,
    currency: &str,
) -> Result<(i64, Option<Uuid>), PersistError> {
    let Some(quote_id) = row.shipping_quote_id else {
        if row.shipping_minor == 0 || row.currency == currency {
            return Ok((row.shipping_minor, None));
        }
        return Ok((0, None));
    };
    let quotes = tx.list_shipping_quotes(row.id).await?;
    match quotes.into_iter().find(|quote| quote.id == quote_id) {
        Some(quote) if quote.currency == currency => Ok((row.shipping_minor, Some(quote_id))),
        _ => Ok((0, None)),
    }
}

/// Recomputes discount, tax (through the single tax seam), and per-line snapshots.
async fn recomputed_adjustments(
    tx: &mut storage_postgres::PgTx,
    row: &OrderRow,
    lines: &mut [OrderLineRow],
    subtotal_minor: i64,
    shipping_minor: i64,
) -> Result<(i64, crate::tax::TaxOutcome), Response> {
    let promotion = match row.promotion_id {
        Some(id) => tx.find_promotion(id).await.map_err(internal)?,
        None => None,
    };
    let discount_minor = promotion_discount_minor(subtotal_minor, promotion.as_ref());
    let tax_plugin = crate::tax::find_installed_tax_plugin(tx)
        .await
        .map_err(internal)?;
    let tax_input_lines = crate::tax::load_order_tax_input_lines(tx, lines)
        .await
        .map_err(internal)?;
    let outcome = crate::tax::compute_tax(
        subtotal_minor,
        i64::from(row.tax_bps),
        discount_minor,
        shipping_minor,
        row.ship_to_state_code.as_deref(),
        &tax_input_lines,
        tax_plugin.as_ref(),
    )
    .await
    .map_err(crate::tax::TaxSeamError::into_response)?;
    crate::tax::apply_line_snapshots(lines, &outcome.line_snapshots);
    Ok((discount_minor, outcome))
}

/// Returns the draft already stored under `key` (200), used when a concurrent create won the key.
async fn replay_draft(state: &AppState, actor_id: Uuid, key: &str) -> Response {
    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return internal(e),
    };
    let existing = match tx.find_order_by_idempotency_key(key).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "idempotency key is in use; retry");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    if existing.guest_email.is_some() {
        let _ = tx.rollback().await;
        return error_response(StatusCode::CONFLICT, "idempotency key is already in use");
    }
    if let Err(r) = authorize_user(
        state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(existing.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }
    let lines = match tx.list_order_lines(existing.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    let _ = tx.commit().await;
    (
        StatusCode::OK,
        Json(OrderResponse::from(existing).with_lines(lines)),
    )
        .into_response()
}

/// `POST /v1/order-drafts` — creates an empty draft. Repeated keys return the existing draft.
pub async fn create_draft_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateDraftRequest>,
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
    let key = match validate_non_empty(&req.idempotency_key, "idempotency_key") {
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
        Err(e) => return internal(e),
    };

    match tx.find_order_by_idempotency_key(key).await {
        Ok(Some(existing)) => {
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
            let lines = match tx.list_order_lines(existing.id).await {
                Ok(lines) => lines,
                Err(e) => {
                    let _ = tx.rollback().await;
                    return internal(e);
                }
            };
            let _ = tx.commit().await;
            return (
                StatusCode::OK,
                Json(OrderResponse::from(existing).with_lines(lines)),
            )
                .into_response();
        }
        Ok(None) => {}
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    }

    let row = OrderRow {
        id: Uuid::now_v7(),
        vendor_id: req.vendor_id,
        warehouse_id: None,
        product_id: None,
        quantity: None,
        currency: String::new(),
        subtotal_minor: 0,
        tax_minor: 0,
        tax_lines: json!([]),
        total_minor: 0,
        reservation_id: None,
        state: "draft".to_owned(),
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: key.to_owned(),
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        // Range checked above, so the conversion cannot truncate.
        tax_bps: i32::try_from(tax_bps).unwrap_or(i32::MAX),
        place_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
        refunded_minor: 0,
        guest_email: None,
        ship_to_state_code: req
            .ship_to_state_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        tax_provider: None,
        payment_provider: None,
        provider_order_id: None,
    };
    let created = match tx.create_order(&row).await {
        Ok(existing) if existing.id != row.id => {
            // A concurrent create with the same key committed first. Return that draft.
            let _ = tx.rollback().await;
            return replay_draft(&state, actor_id, key).await;
        }
        Ok(o) => o,
        Err(PersistError::Conflict { .. }) => {
            // A concurrent create with the same key won the unique index. Return its draft.
            let _ = tx.rollback().await;
            return replay_draft(&state, actor_id, key).await;
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };

    let actor_str = actor_id.to_string();
    let subject_str = created.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.draft_created",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return internal(e);
    }
    if let Err(e) = tx.commit().await {
        return internal(e);
    }
    (
        StatusCode::CREATED,
        Json(OrderResponse::from(created).with_lines(Vec::new())),
    )
        .into_response()
}

/// `GET /v1/order-drafts/{id}` — returns a draft with its lines.
pub async fn get_draft_route(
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
        Err(e) => return internal(e),
    };
    let row = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "draft not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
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
    if row.state != "draft" {
        let _ = tx.rollback().await;
        return error_response(StatusCode::NOT_FOUND, "draft not found");
    }
    let lines = match tx.list_order_lines(row.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    let _ = tx.commit().await;
    (
        StatusCode::OK,
        Json(OrderResponse::from(row).with_lines(lines)),
    )
        .into_response()
}

/// `PUT /v1/order-drafts/{id}` — replaces the draft's lines and recomputes totals. Reserves no stock.
pub async fn replace_draft_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ReplaceDraftRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return internal(e),
    };
    let row = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "draft not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(row.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }
    if row.state != "draft" {
        let _ = tx.rollback().await;
        return error_response(StatusCode::CONFLICT, "order is not a draft");
    }
    if req.lines.is_empty() {
        let _ = tx.rollback().await;
        return error_response(StatusCode::BAD_REQUEST, "lines must not be empty");
    }

    let specs: Vec<LineSpec> = req.lines.iter().copied().map(LineSpec::from).collect();
    let priced = match price_lines(&mut tx, row.vendor_id, &specs).await {
        Ok(p) => p,
        Err(r) => {
            let _ = tx.rollback().await;
            return r;
        }
    };

    let mut lines: Vec<OrderLineRow> = priced
        .iter()
        .map(|p| OrderLineRow {
            id: Uuid::now_v7(),
            order_id: row.id,
            product_id: p.product_id,
            variant_id: p.variant_id,
            warehouse_id: p.warehouse_id,
            quantity: p.quantity,
            unit_price_minor: p.unit_price_minor,
            line_subtotal_minor: p.unit_price_minor.saturating_mul(p.quantity),
            reservation_id: None,
            fulfillment_state: "open".to_owned(),
            fulfillment_ref: None,
            fulfilled_at: None,
            discount_minor: 0,
            tax_minor: 0,
            cgst_minor: 0,
            sgst_minor: 0,
            utgst_minor: 0,
            igst_minor: 0,
            hsn_code: None,
            tax_rate_bps: 0,
            tax_provider: None,
        })
        .collect();

    let (currency, subtotal_minor, _, _, _) = totals(&priced, i64::from(row.tax_bps));
    let (shipping_minor, shipping_quote_id) =
        match shipping_for_currency(&mut tx, &row, &currency).await {
            Ok(values) => values,
            Err(e) => {
                let _ = tx.rollback().await;
                return internal(e);
            }
        };
    let (discount_minor, tax_outcome) =
        match recomputed_adjustments(&mut tx, &row, &mut lines, subtotal_minor, shipping_minor)
            .await
        {
            Ok(values) => values,
            Err(resp) => {
                let _ = tx.rollback().await;
                return resp;
            }
        };
    if let Err(e) = tx.replace_order_lines(row.id, &lines).await {
        let _ = tx.rollback().await;
        return internal(e);
    }
    let update = DraftOrderUpdate {
        id: row.id,
        expected_state: "draft",
        next_state: "draft",
        currency: &currency,
        subtotal_minor,
        tax_minor: tax_outcome.tax_minor,
        tax_lines: tax_outcome.tax_lines,
        total_minor: tax_outcome.total_minor,
        warehouse_id: None,
        product_id: None,
        quantity: None,
        reservation_id: None,
        place_idempotency_key: None,
        promotion_id: row.promotion_id,
        discount_minor,
        shipping_minor,
        shipping_quote_id,
        tax_provider: tax_outcome.tax_provider.as_deref(),
    };
    let updated = match tx.update_draft_order(&update).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "order is not a draft");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    if let Err(e) = tx.commit().await {
        return internal(e);
    }
    (
        StatusCode::OK,
        Json(OrderResponse::from(updated).with_lines(lines)),
    )
        .into_response()
}

/// `POST /v1/order-drafts/{id}/place` — reserves stock per line and moves the draft to `pending`.
///
/// One transaction: any insufficient line rolls back every reservation. A
/// repeated call with the same key returns the placed order without reserving again.
pub async fn place_draft_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<PlaceDraftRequest>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let key = match validate_non_empty(&req.idempotency_key, "idempotency_key") {
        Ok(k) => k,
        Err(r) => return r,
    };
    let mut tx = match state.store().begin().await {
        Ok(t) => t,
        Err(e) => return internal(e),
    };
    let row = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "draft not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(row.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }

    if row.state != "draft" {
        let replay = row.place_idempotency_key.as_deref() == Some(key);
        if !replay {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "order is not a draft");
        }
        let lines = match tx.list_order_lines(row.id).await {
            Ok(lines) => lines,
            Err(e) => {
                let _ = tx.rollback().await;
                return internal(e);
            }
        };
        let _ = tx.commit().await;
        return (
            StatusCode::OK,
            Json(OrderResponse::from(row).with_lines(lines)),
        )
            .into_response();
    }

    let stored = match tx.list_order_lines(row.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    if stored.is_empty() {
        let _ = tx.rollback().await;
        return unprocessable("draft has no lines");
    }

    let specs: Vec<LineSpec> = stored.iter().map(LineSpec::from).collect();
    let priced = match price_lines(&mut tx, row.vendor_id, &specs).await {
        Ok(p) => p,
        Err(r) => {
            let _ = tx.rollback().await;
            return r;
        }
    };

    let expires_at = OffsetDateTime::now_utc() + Duration::seconds(ORDER_RESERVATION_TTL_SECONDS);
    let mut placed_lines = Vec::with_capacity(stored.len());
    for (stored_line, p) in stored.iter().zip(priced.iter()) {
        let reservation = StockReservationRow {
            id: Uuid::now_v7(),
            warehouse_id: p.warehouse_id,
            product_id: p.product_id,
            quantity: p.quantity,
            idempotency_key: format!("draft-place:{key}:{}", stored_line.id),
            status: "active".to_owned(),
            expires_at,
        };
        let reservation_id = match tx.reserve_stock(&reservation).await {
            Ok(ReserveOutcome::Reserved(r)) => r.id,
            Ok(ReserveOutcome::InsufficientStock) => {
                let _ = tx.rollback().await;
                return error_response(StatusCode::CONFLICT, "insufficient available stock");
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return internal(e);
            }
        };
        placed_lines.push(OrderLineRow {
            id: stored_line.id,
            order_id: row.id,
            product_id: p.product_id,
            variant_id: p.variant_id,
            warehouse_id: p.warehouse_id,
            quantity: p.quantity,
            unit_price_minor: p.unit_price_minor,
            line_subtotal_minor: p.unit_price_minor.saturating_mul(p.quantity),
            reservation_id: Some(reservation_id),
            fulfillment_state: "open".to_owned(),
            fulfillment_ref: None,
            fulfilled_at: None,
            discount_minor: 0,
            tax_minor: 0,
            cgst_minor: 0,
            sgst_minor: 0,
            utgst_minor: 0,
            igst_minor: 0,
            hsn_code: None,
            tax_rate_bps: 0,
            tax_provider: None,
        });
    }
    let (currency, subtotal_minor, _, _, _) = totals(&priced, i64::from(row.tax_bps));
    let (shipping_minor, shipping_quote_id) =
        match shipping_for_currency(&mut tx, &row, &currency).await {
            Ok(values) => values,
            Err(e) => {
                let _ = tx.rollback().await;
                return internal(e);
            }
        };
    let (discount_minor, tax_outcome) = match recomputed_adjustments(
        &mut tx,
        &row,
        &mut placed_lines,
        subtotal_minor,
        shipping_minor,
    )
    .await
    {
        Ok(values) => values,
        Err(resp) => {
            let _ = tx.rollback().await;
            return resp;
        }
    };
    if let Err(e) = tx.replace_order_lines(row.id, &placed_lines).await {
        let _ = tx.rollback().await;
        return internal(e);
    }
    // The legacy one-line projection is set only when the order has exactly one line.
    let single = match placed_lines.as_slice() {
        [only] => Some(only),
        _ => None,
    };
    let update = DraftOrderUpdate {
        id: row.id,
        expected_state: "draft",
        next_state: "pending",
        currency: &currency,
        subtotal_minor,
        tax_minor: tax_outcome.tax_minor,
        tax_lines: tax_outcome.tax_lines,
        total_minor: tax_outcome.total_minor,
        warehouse_id: single.map(|l| l.warehouse_id),
        product_id: single.map(|l| l.product_id),
        quantity: single.map(|l| l.quantity),
        reservation_id: single.and_then(|l| l.reservation_id),
        place_idempotency_key: Some(key),
        promotion_id: row.promotion_id,
        discount_minor,
        shipping_minor,
        shipping_quote_id,
        tax_provider: tax_outcome.tax_provider.as_deref(),
    };
    let updated = match tx.update_draft_order(&update).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::CONFLICT, "order is not a draft");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            // The placement key is unique across orders, so a reused key fails here.
            if matches!(e, PersistError::Conflict { .. }) {
                return error_response(
                    StatusCode::CONFLICT,
                    "place idempotency_key is already used by another order",
                );
            }
            return internal(e);
        }
    };

    let event = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.placed".to_owned(),
        payload: json!({
            "order_id": updated.id,
            "vendor_id": updated.vendor_id,
            "total_minor": updated.total_minor,
            "tax_minor": updated.tax_minor,
            "currency": updated.currency,
            "line_count": placed_lines.len(),
        }),
        published: false,
    };
    if let Err(e) = tx.append_outbox_event(&event).await {
        let _ = tx.rollback().await;
        return internal(e);
    }
    let actor_str = actor_id.to_string();
    let subject_str = updated.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.placed",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return internal(e);
    }
    if let Err(e) = tx.commit().await {
        return internal(e);
    }
    (
        StatusCode::OK,
        Json(OrderResponse::from(updated).with_lines(placed_lines)),
    )
        .into_response()
}

/// `POST /v1/order-drafts/{id}/cancel` — cancels a draft. Draft lines hold no stock, so nothing is released.
pub async fn cancel_draft_route(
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
        Err(e) => return internal(e),
    };
    let row = match tx.get_order(id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "draft not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::OrderWrite,
        ResourceRef::Vendor(row.vendor_id),
    )
    .await
    {
        let _ = tx.rollback().await;
        return r;
    }
    let cancelled = match tx
        .transition_order_state(OrderTransition {
            id: row.id,
            expected_state: "draft",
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
            return error_response(StatusCode::CONFLICT, "order is not a draft");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    let lines = match tx.list_order_lines(row.id).await {
        Ok(lines) => lines,
        Err(e) => {
            let _ = tx.rollback().await;
            return internal(e);
        }
    };
    let actor_str = actor_id.to_string();
    let subject_str = cancelled.id.to_string();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.draft_cancelled",
        subject: Some(&subject_str),
        payload: None,
    };
    if let Err(e) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return internal(e);
    }
    if let Err(e) = tx.commit().await {
        return internal(e);
    }
    (
        StatusCode::OK,
        Json(OrderResponse::from(cancelled).with_lines(lines)),
    )
        .into_response()
}
