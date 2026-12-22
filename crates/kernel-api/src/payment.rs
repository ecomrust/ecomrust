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
    let Some(plugin) = plugins.into_iter().find(|plugin| plugin.kind == "payment") else {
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
