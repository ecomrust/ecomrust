//! Sandbox payment plugin calls through host-mediated HTTP.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use plugin_host::{Capability, ConsentGrant, ExecutionLimits, PluginManifest, authorize_install};
use serde::Deserialize;
use serde_json::json;
use storage_contract::{OrderRow, PluginPort, StoragePort, StorageTx};
use tracing::info;

use crate::health::AppState;
use crate::orders::error_response;
use crate::webhooks::require_hq_order_write;

const PROCESSOR_URL_KEY: &str = "sandbox_processor_url";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SandboxProcessorRequest {
    base_url: String,
}

/// `PUT /v1/payments/sandbox` — headquarters stores the sandbox processor origin.
pub(crate) async fn put_sandbox_processor_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SandboxProcessorRequest>,
) -> Response {
    if let Err(response) = require_hq_order_write(&state, &headers).await {
        return response;
    }
    let base_url = match processor_origin(&body.base_url) {
        Ok(origin) => origin,
        Err(response) => return response,
    };
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    if let Err(err) = tx
        .put_metadata(PROCESSOR_URL_KEY, base_url.as_bytes())
        .await
    {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
    }
    if let Err(err) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Calls the installed payment plugin and sandbox processor for one operation.
///
/// Returns `Ok(None)` when no payment plugin is installed, so the manual path stays.
pub(crate) async fn plugin_payment_ref(
    state: &AppState,
    operation: &str,
    order: &OrderRow,
    amount_minor: i64,
    idempotency_key: Option<&str>,
) -> Result<Option<String>, Response> {
    if !matches!(operation, "authorize" | "capture" | "refund") {
        return Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sandbox processor operation is invalid",
        ));
    }
    let mut tx = state
        .store()
        .begin()
        .await
        .map_err(|err| error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()))?;
    let plugins = tx
        .list_installed_plugins()
        .await
        .map_err(|err| error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()))?;
    let processor = tx
        .get_metadata(PROCESSOR_URL_KEY)
        .await
        .map_err(|err| error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()))?;
    let _ = tx.commit().await;
    let Some(plugin) = plugins
        .into_iter()
        .find(|plugin| plugin.kind == "payment" && plugin.id != "razorpay")
    else {
        return Ok(None);
    };
    if !plugin
        .granted_capabilities
        .iter()
        .any(|capability| capability == "http_outbound")
    {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "payment plugin requires http_outbound",
        ));
    }
    let granted = plugin
        .granted_capabilities
        .iter()
        .filter_map(|name| Capability::parse(name))
        .collect();
    let manifest = PluginManifest {
        id: plugin.id.clone(),
        name: plugin.name.clone(),
        version: plugin.version.clone(),
        kind: plugin_host::PluginKind::Payment,
        abi_version: plugin.abi_version.clone(),
        checksum_sha256: plugin.checksum_sha256.clone(),
        requested_capabilities: plugin
            .granted_capabilities
            .iter()
            .filter_map(|name| Capability::parse(name))
            .collect(),
        entrypoint: plugin.entrypoint.clone(),
    };
    let consent = ConsentGrant {
        consented_by: plugin.consented_by,
        granted,
    };
    let (_, sandbox) = authorize_install(&manifest, &plugin.artifact_bytes, Some(&consent))
        .map_err(|_| {
            error_response(
                StatusCode::BAD_GATEWAY,
                "payment plugin authorization failed",
            )
        })?;
    sandbox
        .execute_entrypoint(
            &plugin.artifact_bytes,
            &plugin.entrypoint,
            ExecutionLimits::default(),
        )
        .map_err(|_| error_response(StatusCode::BAD_GATEWAY, "payment plugin failed"))?;

    let Some(processor) = processor else {
        return Err(error_response(
            StatusCode::BAD_GATEWAY,
            "sandbox processor url is not configured",
        ));
    };
    let base = String::from_utf8(processor).map_err(|_| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sandbox processor url is invalid",
        )
    })?;
    let origin = processor_origin(&base).map_err(|_| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sandbox processor url is invalid",
        )
    })?;
    let url = format!("{origin}/{operation}");
    if !url.starts_with(&format!("{origin}/")) {
        return Err(error_response(
            StatusCode::BAD_GATEWAY,
            "sandbox processor origin is not allowed",
        ));
    }
    info!(operation, order_id = %order.id, "sandbox processor call");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| error_response(StatusCode::BAD_GATEWAY, "sandbox processor client failed"))?;
    let payload = json!({
        "order_id": order.id,
        "amount_minor": amount_minor,
        "currency": order.currency,
        "idempotency_key": idempotency_key,
    })
    .to_string();
    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .body(payload)
        .send()
        .await
        .map_err(|_| error_response(StatusCode::BAD_GATEWAY, "sandbox processor request failed"))?;
    if response.url().as_str() != url && !response.url().as_str().starts_with(&format!("{origin}/"))
    {
        return Err(error_response(
            StatusCode::BAD_GATEWAY,
            "sandbox processor origin is not allowed",
        ));
    }
    if !response.status().is_success() {
        return Err(error_response(
            StatusCode::BAD_GATEWAY,
            "sandbox processor declined the payment",
        ));
    }
    let bytes = response.bytes().await.map_err(|_| {
        error_response(
            StatusCode::BAD_GATEWAY,
            "sandbox processor response is invalid",
        )
    })?;
    let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
        error_response(
            StatusCode::BAD_GATEWAY,
            "sandbox processor response is invalid",
        )
    })?;
    let payment_ref = body
        .get("payment_ref")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            error_response(
                StatusCode::BAD_GATEWAY,
                "sandbox processor response is invalid",
            )
        })?;
    Ok(Some(payment_ref.to_owned()))
}

fn processor_origin(raw: &str) -> Result<String, Response> {
    let parsed = reqwest::Url::parse(raw.trim()).map_err(|_| {
        error_response(
            StatusCode::BAD_REQUEST,
            "sandbox processor url must be an http or https origin",
        )
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "sandbox processor url must be an http or https origin",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "sandbox processor url must not include credentials",
        ));
    }
    if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "sandbox processor url must be an origin",
        ));
    }
    let host = parsed.host_str().ok_or_else(|| {
        error_response(
            StatusCode::BAD_REQUEST,
            "sandbox processor url must be an origin",
        )
    })?;
    Ok(match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    })
}

/// Checks that the `razorpay` payment plugin is installed with `http_outbound` consent.
pub(crate) async fn ensure_razorpay_plugin_installed(state: &AppState) -> Result<(), Response> {
    let mut tx = state
        .store()
        .begin()
        .await
        .map_err(|err| error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()))?;
    let plugins = tx
        .list_installed_plugins()
        .await
        .map_err(|err| error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()))?;
    let _ = tx.commit().await;
    let Some(plugin) = plugins
        .into_iter()
        .find(|p| p.kind == "payment" && p.id == "razorpay")
    else {
        return Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "razorpay payment plugin is not installed",
        ));
    };
    if !plugin
        .granted_capabilities
        .iter()
        .any(|c| c == "http_outbound")
    {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "razorpay payment plugin requires http_outbound capability",
        ));
    }
    Ok(())
}

/// Outcome of attempting to finalize an order as paid inside one Postgres transaction.
pub(crate) enum FinalizePaidOutcome {
    /// Order transitioned to `paid` and reservations were committed.
    Paid(OrderRow),
    /// Order was already `paid` or `fulfilled` with the same payment reference.
    AlreadyPaid(OrderRow),
    /// Order was not found.
    NotFound,
    /// Order was in a state that cannot transition to `paid` (for example `cancelled`).
    InvalidState(String),
}

/// Transitions a `pending` or `authorized` order to `paid`, commits every line's
/// stock reservation, and appends the `order.paid` outbox + audit records atomically.
///
/// Shared by both the shopper confirm route and the inbound Razorpay webhook so
/// concurrent confirm + webhook races are completely idempotent.
pub(crate) async fn finalize_paid_order(
    tx: &mut storage_postgres::PgTx,
    order_id: uuid::Uuid,
    payment_id: &str,
    actor: &str,
) -> Result<FinalizePaidOutcome, storage_contract::PersistError> {
    use serde_json::json;
    use storage_contract::{
        AuditEvent, CatalogInventoryPort, OrderOutboxPort, OrderTransition, OutboxEventRow,
    };

    let Some(current) = tx.lock_order(order_id).await? else {
        return Ok(FinalizePaidOutcome::NotFound);
    };
    if matches!(current.state.as_str(), "paid" | "fulfilled")
        && current.payment_ref.as_deref() == Some(payment_id)
    {
        return Ok(FinalizePaidOutcome::AlreadyPaid(current));
    }
    if !matches!(current.state.as_str(), "pending" | "authorized") {
        return Ok(FinalizePaidOutcome::InvalidState(current.state));
    }

    let expected_state = current.state.as_str();
    let Some(updated) = tx
        .transition_order_state(OrderTransition {
            id: order_id,
            expected_state,
            next_state: "paid",
            payment_ref: Some(payment_id),
            fulfillment_ref: None,
            authorize_idempotency_key: None,
            pay_idempotency_key: Some(payment_id),
            fulfill_idempotency_key: None,
        })
        .await?
    else {
        return Ok(FinalizePaidOutcome::InvalidState(current.state));
    };

    let lines = tx.list_order_lines(updated.id).await?;
    for reservation_id in lines.iter().filter_map(|line| line.reservation_id) {
        tx.commit_reservation(reservation_id).await?;
    }

    let event = OutboxEventRow {
        id: uuid::Uuid::now_v7(),
        topic: "order.paid".to_owned(),
        payload: json!({
            "order_id": updated.id,
            "payment_ref": updated.payment_ref,
        }),
        published: false,
    };
    tx.append_outbox_event(&event).await?;

    let subject_str = updated.id.to_string();
    let audit_bytes = serde_json::to_vec(&json!({
        "payment_provider": "razorpay",
        "payment_ref": updated.payment_ref,
    }))
    .unwrap_or_default();
    let audit = AuditEvent {
        actor,
        action: "order.paid",
        subject: Some(&subject_str),
        payload: Some(&audit_bytes),
    };
    tx.insert_audit(&audit).await?;

    Ok(FinalizePaidOutcome::Paid(updated))
}
