//! Host-mediated Razorpay test-mode payment adapter (order creation, checkout
//! signature confirmation, and constant-time HMAC verification).
//!
//! Outbound HTTP calls NEVER run inside an open Postgres transaction. Secrets live
//! in [`RazorpayConfig`] (`SecretString`) and are never logged or persisted.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use storage_contract::{AuditEvent, OrderOutboxPort, PaymentPort, StoragePort, StorageTx};
use uuid::Uuid;

use crate::checkout::GUEST_EMAIL_HEADER;
use crate::config::RazorpayConfig;
use crate::health::AppState;
use crate::orders::error_response;
use crate::payment::{FinalizePaidOutcome, ensure_razorpay_plugin_installed, finalize_paid_order};

type HmacSha256 = Hmac<Sha256>;

/// Provider identifier stored in `orders.payment_provider` and `inbound_webhook_events.provider`.
pub(crate) const RAZORPAY_PROVIDER: &str = "razorpay";

/// Minimum Razorpay order amount in paise (INR 1.00).
const MIN_INR_MINOR: i64 = 100;

/// Decodes a 64-character hex string into a fixed 32-byte digest without external crates.
pub(crate) fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = nibble(bytes[i * 2])?;
        let lo = nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

/// Verifies Razorpay checkout signature `HMAC-SHA256(key_secret, "{order_id}|{payment_id}")`
/// in constant time.
#[must_use]
pub(crate) fn verify_checkout_signature(
    key_secret: &str,
    razorpay_order_id: &str,
    razorpay_payment_id: &str,
    signature_hex: &str,
) -> bool {
    let Some(expected) = decode_hex_32(signature_hex.trim()) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(key_secret.as_bytes()) else {
        return false;
    };
    mac.update(razorpay_order_id.as_bytes());
    mac.update(b"|");
    mac.update(razorpay_payment_id.as_bytes());
    mac.verify_slice(&expected).is_ok()
}

/// Verifies Razorpay webhook signature `HMAC-SHA256(webhook_secret, raw_body)` in constant time.
#[must_use]
#[allow(dead_code)]
pub(crate) fn verify_webhook_signature(
    webhook_secret: &str,
    raw_body: &[u8],
    signature_hex: &str,
) -> bool {
    let Some(expected) = decode_hex_32(signature_hex.trim()) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(webhook_secret.as_bytes()) else {
        return false;
    };
    mac.update(raw_body);
    mac.verify_slice(&expected).is_ok()
}

#[derive(Debug, Deserialize)]
struct RazorpayOrderApiResponse {
    id: String,
    amount: i64,
    currency: String,
}

#[derive(Debug, Deserialize)]
struct RazorpayPaymentApiResponse {
    id: String,
    order_id: Option<String>,
    amount: i64,
    currency: String,
    status: String,
}

/// Response returned by `POST /v1/store/orders/{id}/payment/razorpay`.
#[derive(Debug, Serialize)]
pub(crate) struct CreateRazorpayOrderResponse {
    pub order_id: Uuid,
    pub razorpay_order_id: String,
    pub amount_minor: i64,
    pub currency: String,
    pub key_id: String,
}

/// Request body for `POST /v1/store/orders/{id}/payment/razorpay/confirm`.
#[derive(Debug, Deserialize)]
pub(crate) struct ConfirmRazorpayPaymentRequest {
    pub razorpay_order_id: String,
    pub razorpay_payment_id: String,
    pub razorpay_signature: String,
}

/// Response returned by `POST /v1/store/orders/{id}/payment/razorpay/confirm`.
#[derive(Debug, Serialize)]
pub(crate) struct ConfirmRazorpayPaymentResponse {
    pub order_id: Uuid,
    pub state: String,
    pub payment_ref: Option<String>,
}

fn build_http_client() -> Result<reqwest::Client, Response> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "http client init failed"))
}

fn require_razorpay_config(state: &AppState) -> Result<RazorpayConfig, Response> {
    state.razorpay().cloned().ok_or_else(|| {
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "razorpay payment gateway is not configured",
        )
    })
}

fn extract_guest_email(headers: &HeaderMap) -> Option<String> {
    headers
        .get(GUEST_EMAIL_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// `POST /v1/store/orders/{id}/payment/razorpay`
///
/// Creates (or returns idempotently) a Razorpay order for a pending guest order.
pub(crate) async fn create_razorpay_order_route(
    State(state): State<AppState>,
    Path(order_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = ensure_razorpay_plugin_installed(&state).await {
        return resp;
    }
    let cfg = match require_razorpay_config(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(guest_email) = extract_guest_email(&headers) else {
        return error_response(StatusCode::NOT_FOUND, "order not found");
    };

    // Tx 1: validate order ownership, state, currency, minimum amount, and fast-path replay.
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let order = match tx.get_order(order_id).await {
        Ok(Some(o)) if o.guest_email.as_deref() == Some(guest_email.as_str()) => o,
        Ok(_) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if let Some(existing_rzp_id) = order.provider_order_id.clone() {
        let _ = tx.commit().await;
        return (
            StatusCode::OK,
            Json(CreateRazorpayOrderResponse {
                order_id: order.id,
                razorpay_order_id: existing_rzp_id,
                amount_minor: order.total_minor,
                currency: order.currency,
                key_id: cfg.key_id().to_owned(),
            }),
        )
            .into_response();
    }
    if order.state != "pending" {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::CONFLICT,
            &format!("cannot start payment for order in state '{}'", order.state),
        );
    }
    if order.currency != "INR" {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "razorpay supports INR orders only",
        );
    }
    if order.total_minor < MIN_INR_MINOR {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "order total must be at least 100 paise (INR 1.00)",
        );
    }
    let _ = tx.commit().await;

    // Outbound HTTP outside any Postgres transaction.
    let client = match build_http_client() {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let payload = json!({
        "amount": order.total_minor,
        "currency": order.currency,
        "receipt": order.id.simple().to_string(),
        "partial_payment": false,
        "notes": {
            "ecomrust_order_id": order.id.to_string(),
        }
    });
    let body = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to encode razorpay order request",
            );
        }
    };
    let url = format!("{}/v1/orders", cfg.api_base_url());
    let resp = match client
        .post(&url)
        .basic_auth(cfg.key_id(), Some(cfg.key_secret()))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return error_response(StatusCode::BAD_GATEWAY, "razorpay request failed"),
    };
    if !resp.status().is_success() {
        return error_response(StatusCode::BAD_GATEWAY, "razorpay rejected order creation");
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return error_response(StatusCode::BAD_GATEWAY, "razorpay response unreadable"),
    };
    let rzp_order: RazorpayOrderApiResponse = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return error_response(StatusCode::BAD_GATEWAY, "invalid razorpay order payload"),
    };
    if rzp_order.amount != order.total_minor || rzp_order.currency != order.currency {
        return error_response(
            StatusCode::BAD_GATEWAY,
            "razorpay order amount or currency mismatch",
        );
    }

    // Tx 2: lock order and persist provider_order_id (handling concurrent-create race).
    let mut tx2 = match state.store().begin().await {
        Ok(tx) => tx,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let locked = match tx2.lock_order(order_id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            let _ = tx2.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx2.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let final_rzp_id = if let Some(existing) = locked.provider_order_id {
        existing
    } else {
        if let Err(e) = tx2
            .set_order_provider_order(order_id, RAZORPAY_PROVIDER, &rzp_order.id)
            .await
        {
            let _ = tx2.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
        let subject = order_id.to_string();
        let audit_bytes = serde_json::to_vec(&json!({
            "razorpay_order_id": rzp_order.id,
            "amount_minor": order.total_minor,
            "currency": order.currency,
        }))
        .unwrap_or_default();
        let audit = AuditEvent {
            actor: "guest",
            action: "payment.razorpay_order_created",
            subject: Some(&subject),
            payload: Some(&audit_bytes),
        };
        if let Err(e) = tx2.insert_audit(&audit).await {
            let _ = tx2.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
        rzp_order.id
    };
    if let Err(e) = tx2.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    (
        StatusCode::OK,
        Json(CreateRazorpayOrderResponse {
            order_id,
            razorpay_order_id: final_rzp_id,
            amount_minor: order.total_minor,
            currency: order.currency,
            key_id: cfg.key_id().to_owned(),
        }),
    )
        .into_response()
}

/// `POST /v1/store/orders/{id}/payment/razorpay/confirm`
///
/// Verifies the Razorpay checkout signature, fetches the authoritative payment from
/// Razorpay outside any DB transaction, cross-checks amount and currency, and marks
/// the order `paid` once.
pub(crate) async fn confirm_razorpay_payment_route(
    State(state): State<AppState>,
    Path(order_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<ConfirmRazorpayPaymentRequest>,
) -> Response {
    if let Err(resp) = ensure_razorpay_plugin_installed(&state).await {
        return resp;
    }
    let cfg = match require_razorpay_config(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(guest_email) = extract_guest_email(&headers) else {
        return error_response(StatusCode::NOT_FOUND, "order not found");
    };

    if !verify_checkout_signature(
        cfg.key_secret(),
        &req.razorpay_order_id,
        &req.razorpay_payment_id,
        &req.razorpay_signature,
    ) {
        return error_response(StatusCode::UNAUTHORIZED, "invalid razorpay signature");
    }

    // Tx 1: check order ownership, provider_order_id match, and fast-path replay.
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let order = match tx.get_order(order_id).await {
        Ok(Some(o)) if o.guest_email.as_deref() == Some(guest_email.as_str()) => o,
        Ok(_) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::NOT_FOUND, "order not found");
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    if order.provider_order_id.as_deref() != Some(req.razorpay_order_id.as_str()) {
        let _ = tx.rollback().await;
        return error_response(
            StatusCode::CONFLICT,
            "razorpay_order_id does not match this order",
        );
    }
    if matches!(order.state.as_str(), "paid" | "fulfilled")
        && order.payment_ref.as_deref() == Some(req.razorpay_payment_id.as_str())
    {
        let _ = tx.commit().await;
        return (
            StatusCode::OK,
            Json(ConfirmRazorpayPaymentResponse {
                order_id: order.id,
                state: order.state,
                payment_ref: order.payment_ref,
            }),
        )
            .into_response();
    }
    let _ = tx.commit().await;

    // Outbound HTTP outside any Postgres transaction: fetch authoritative payment details.
    let client = match build_http_client() {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let url = format!(
        "{}/v1/payments/{}",
        cfg.api_base_url(),
        req.razorpay_payment_id
    );
    let resp = match client
        .get(&url)
        .basic_auth(cfg.key_id(), Some(cfg.key_secret()))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return error_response(StatusCode::BAD_GATEWAY, "razorpay payment fetch failed"),
    };
    if !resp.status().is_success() {
        return error_response(StatusCode::BAD_GATEWAY, "razorpay rejected payment lookup");
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return error_response(StatusCode::BAD_GATEWAY, "razorpay response unreadable"),
    };
    let payment: RazorpayPaymentApiResponse = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            return error_response(StatusCode::BAD_GATEWAY, "invalid razorpay payment payload");
        }
    };

    if payment.id != req.razorpay_payment_id
        || payment.order_id.as_deref() != Some(req.razorpay_order_id.as_str())
        || payment.amount != order.total_minor
        || payment.currency != order.currency
        || payment.status != "captured"
    {
        // Audit the mismatch before refusing.
        if let Ok(mut audit_tx) = state.store().begin().await {
            let subject = order_id.to_string();
            let audit_bytes = serde_json::to_vec(&json!({
                "expected_amount_minor": order.total_minor,
                "actual_amount_minor": payment.amount,
                "expected_currency": order.currency,
                "actual_currency": payment.currency,
                "status": payment.status,
            }))
            .unwrap_or_default();
            let audit = AuditEvent {
                actor: "guest",
                action: "payment.razorpay_mismatch",
                subject: Some(&subject),
                payload: Some(&audit_bytes),
            };
            let _ = audit_tx.insert_audit(&audit).await;
            let _ = audit_tx.commit().await;
        }
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "razorpay payment details do not match order or payment is not captured",
        );
    }

    // Tx 2: finalize order as paid atomically.
    let mut tx2 = match state.store().begin().await {
        Ok(tx) => tx,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let outcome = match finalize_paid_order(&mut tx2, order_id, &payment.id, "guest").await {
        Ok(o) => o,
        Err(e) => {
            let _ = tx2.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    match outcome {
        FinalizePaidOutcome::Paid(updated) | FinalizePaidOutcome::AlreadyPaid(updated) => {
            if let Err(e) = tx2.commit().await {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
            (
                StatusCode::OK,
                Json(ConfirmRazorpayPaymentResponse {
                    order_id: updated.id,
                    state: updated.state,
                    payment_ref: updated.payment_ref,
                }),
            )
                .into_response()
        }
        FinalizePaidOutcome::NotFound => {
            let _ = tx2.rollback().await;
            error_response(StatusCode::NOT_FOUND, "order not found")
        }
        FinalizePaidOutcome::InvalidState(st) => {
            let _ = tx2.rollback().await;
            error_response(
                StatusCode::CONFLICT,
                &format!("cannot confirm payment for order in state '{st}'"),
            )
        }
    }
}
