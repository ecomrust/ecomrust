//! Commerce order FSM, manual payment/tax/fulfillment, outbox, and audit read endpoints.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{Permission, ResourceRef};
use serde::{Deserialize, Serialize};
use serde_json::json;
use storage_contract::{
    AuditEvent, CatalogInventoryPort, OrderOutboxPort, OrderRow, OutboxEventRow, ReserveOutcome,
    StockReservationRow, StoragePort, StorageTx,
};
use time::{Duration as TimeDuration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::{ORDER_RESERVATION_TTL_SECONDS, require_permission};

#[derive(Debug, Deserialize)]
pub(crate) struct CreateOrderRequest {
    vendor_id: Uuid,
    warehouse_id: Uuid,
    product_id: Uuid,
    quantity: i64,
    #[serde(default)]
    tax_bps: Option<i64>,
    idempotency_key: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PayOrderRequest {
    payment_ref: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FulfillOrderRequest {
    fulfillment_ref: String,
}

#[derive(Debug, Serialize)]
struct OrderResponse {
    id: Uuid,
    vendor_id: Uuid,
    warehouse_id: Uuid,
    product_id: Uuid,
    quantity: i64,
    currency: String,
    subtotal_minor: i64,
    tax_minor: i64,
    total_minor: i64,
    reservation_id: Uuid,
    state: String,
    payment_ref: Option<String>,
    fulfillment_ref: Option<String>,
    idempotency_key: String,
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
            total_minor: r.total_minor,
            reservation_id: r.reservation_id,
            state: r.state,
            payment_ref: r.payment_ref,
            fulfillment_ref: r.fulfillment_ref,
            idempotency_key: r.idempotency_key,
        }
    }
}

#[derive(Debug, Serialize)]
struct OutboxResponse {
    id: Uuid,
    topic: String,
    payload: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct AuditResponse {
    id: Uuid,
    actor: String,
    action: String,
    subject: String,
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": code, "message": message }))).into_response()
}

/// `POST /v1/orders` — creates a pending order, reserves stock atomically, and emits an outbox event.
pub(crate) async fn create_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateOrderRequest>,
) -> Response {
    if body.quantity <= 0 || body.idempotency_key.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "bad_input",
            "quantity must be positive and idempotency_key non-empty",
        );
    }

    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::OrderWrite,
        ResourceRef::Vendor(body.vendor_id),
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

    let products = match tx.list_products().await {
        Ok(p) => p,
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(product) = products.into_iter().find(|p| p.id == body.product_id) else {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::NOT_FOUND,
            "product_not_found",
            "product not found",
        );
    };

    let res_req = StockReservationRow {
        id: Uuid::now_v7(),
        warehouse_id: body.warehouse_id,
        product_id: body.product_id,
        quantity: body.quantity,
        status: "active".to_string(),
        idempotency_key: format!("order-res:{}", body.idempotency_key),
        expires_at: OffsetDateTime::now_utc()
            + TimeDuration::seconds(ORDER_RESERVATION_TTL_SECONDS),
    };
    let reserved = match tx.reserve_stock(&res_req).await {
        Ok(ReserveOutcome::Reserved(r)) => r,
        Ok(ReserveOutcome::InsufficientStock) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                "insufficient_stock",
                "insufficient available stock",
            );
        }
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let tax_bps = body.tax_bps.unwrap_or(1000).clamp(0, 10_000);
    let subtotal_minor = product.price_minor.saturating_mul(body.quantity);
    let tax_minor = subtotal_minor.saturating_mul(tax_bps) / 10_000;
    let total_minor = subtotal_minor.saturating_add(tax_minor);

    let order_row = OrderRow {
        id: Uuid::now_v7(),
        vendor_id: body.vendor_id,
        warehouse_id: body.warehouse_id,
        product_id: body.product_id,
        quantity: body.quantity,
        currency: product.currency,
        subtotal_minor,
        tax_minor,
        total_minor,
        reservation_id: reserved.id,
        state: "pending".to_string(),
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: body.idempotency_key,
    };

    let created = match tx.create_order(&order_row).await {
        Ok(o) => o,
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::CONFLICT.into_response();
        }
    };

    let outbox = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.created".to_string(),
        payload: json!({
            "order_id": created.id,
            "vendor_id": created.vendor_id,
            "total_minor": created.total_minor,
            "currency": created.currency,
        }),
    };
    if tx.append_outbox_event(&outbox).await.is_err() {
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("order:{}", created.id);
    let audit = AuditEvent {
        actor: &actor_str,
        action: "order.create",
        subject: Some(&subject_str),
        payload: None,
    };
    let _ = tx.insert_audit(&audit).await;

    if tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (StatusCode::CREATED, Json(OrderResponse::from(created))).into_response()
}

/// `GET /v1/orders` — lists orders.
pub(crate) async fn list_orders_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_permission(
        &state,
        &headers,
        Permission::OrderRead,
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
    let rows = match tx.list_orders().await {
        Ok(r) => r,
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    let items: Vec<OrderResponse> = rows.into_iter().map(OrderResponse::from).collect();
    (StatusCode::OK, Json(json!({ "orders": items }))).into_response()
}

/// `GET /v1/orders/{id}` — fetches one order by UUID.
pub(crate) async fn get_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(order_id): Path<Uuid>,
) -> Response {
    if let Err(resp) = require_permission(
        &state,
        &headers,
        Permission::OrderRead,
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
    let row = match tx.get_order(order_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    (StatusCode::OK, Json(OrderResponse::from(row))).into_response()
}

/// `POST /v1/orders/{id}/pay` — transitions `pending -> paid`, commits stock reservation, and appends outbox event.
pub(crate) async fn pay_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(order_id): Path<Uuid>,
    Json(body): Json<PayOrderRequest>,
) -> Response {
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::OrderWrite,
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

    let updated = match tx
        .transition_order_state(order_id, "pending", "paid", Some(&body.payment_ref), None)
        .await
    {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                "invalid_transition",
                "order not found or not in pending state",
            );
        }
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    match tx.commit_reservation(updated.reservation_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            // The reservation expired or was released before payment; the order stays pending.
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                "reservation_not_active",
                "stock reservation expired or was released; reserve stock again",
            );
        }
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    let outbox = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.paid".to_string(),
        payload: json!({
            "order_id": updated.id,
            "payment_ref": updated.payment_ref,
        }),
    };
    if tx.append_outbox_event(&outbox).await.is_err() {
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("order:{}", updated.id);
    let _ = tx
        .insert_audit(&AuditEvent {
            actor: &actor_str,
            action: "order.pay",
            subject: Some(&subject_str),
            payload: None,
        })
        .await;

    if tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (StatusCode::OK, Json(OrderResponse::from(updated))).into_response()
}

/// `POST /v1/orders/{id}/fulfill` — transitions `paid -> fulfilled` and appends outbox event.
pub(crate) async fn fulfill_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(order_id): Path<Uuid>,
    Json(body): Json<FulfillOrderRequest>,
) -> Response {
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::OrderWrite,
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

    let updated = match tx
        .transition_order_state(
            order_id,
            "paid",
            "fulfilled",
            None,
            Some(&body.fulfillment_ref),
        )
        .await
    {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                "invalid_transition",
                "order not found or not in paid state",
            );
        }
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let outbox = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.fulfilled".to_string(),
        payload: json!({
            "order_id": updated.id,
            "fulfillment_ref": updated.fulfillment_ref,
        }),
    };
    if tx.append_outbox_event(&outbox).await.is_err() {
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("order:{}", updated.id);
    let _ = tx
        .insert_audit(&AuditEvent {
            actor: &actor_str,
            action: "order.fulfill",
            subject: Some(&subject_str),
            payload: None,
        })
        .await;

    if tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (StatusCode::OK, Json(OrderResponse::from(updated))).into_response()
}

/// `POST /v1/orders/{id}/cancel` — transitions `pending -> cancelled`, releases stock reservation, and appends outbox event.
pub(crate) async fn cancel_order_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(order_id): Path<Uuid>,
) -> Response {
    let actor_id = match require_permission(
        &state,
        &headers,
        Permission::OrderWrite,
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

    let updated = match tx
        .transition_order_state(order_id, "pending", "cancelled", None, None)
        .await
    {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx.rollback().await;
            return error_response(
                StatusCode::CONFLICT,
                "invalid_transition",
                "order not found or not in pending state",
            );
        }
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if tx
        .release_reservation(updated.reservation_id)
        .await
        .is_err()
    {
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let outbox = OutboxEventRow {
        id: Uuid::now_v7(),
        topic: "order.cancelled".to_string(),
        payload: json!({ "order_id": updated.id }),
    };
    if tx.append_outbox_event(&outbox).await.is_err() {
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("order:{}", updated.id);
    let _ = tx
        .insert_audit(&AuditEvent {
            actor: &actor_str,
            action: "order.cancel",
            subject: Some(&subject_str),
            payload: None,
        })
        .await;

    if tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (StatusCode::OK, Json(OrderResponse::from(updated))).into_response()
}

/// `GET /v1/outbox` — lists transactional outbox events.
pub(crate) async fn list_outbox_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_permission(
        &state,
        &headers,
        Permission::AuditRead,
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
    let rows = match tx.list_outbox_events().await {
        Ok(r) => r,
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    let items: Vec<OutboxResponse> = rows
        .into_iter()
        .map(|r| OutboxResponse {
            id: r.id,
            topic: r.topic,
            payload: r.payload,
        })
        .collect();
    (StatusCode::OK, Json(json!({ "events": items }))).into_response()
}

/// `GET /v1/audit` — lists recent audit events.
pub(crate) async fn list_audit_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_permission(
        &state,
        &headers,
        Permission::AuditRead,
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
    let rows = match tx.list_audit_records(100).await {
        Ok(r) => r,
        Err(_) => {
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    let items: Vec<AuditResponse> = rows
        .into_iter()
        .map(|r| AuditResponse {
            id: r.id,
            actor: r.actor,
            action: r.action,
            subject: r.subject,
        })
        .collect();
    (StatusCode::OK, Json(json!({ "events": items }))).into_response()
}
