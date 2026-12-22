//! Headquarters webhook endpoint routes.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{
    KernelError, Permission, ResourceRef, authorize_and_audit, load_session, load_staff_scope,
};
use serde::Deserialize;
use serde_json::json;
use storage_contract::{OrderOutboxPort, StoragePort, StorageTx, WebhookEndpointRow};
use tracing::error;
use uuid::Uuid;

use crate::health::AppState;
use crate::orders::error_response;
use crate::session::token_from_headers;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateWebhookRequest {
    url: String,
}

/// `POST /v1/webhooks` — headquarters registers a subscriber and receives the secret once.
pub(crate) async fn create_webhook_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateWebhookRequest>,
) -> Response {
    if let Err(response) = require_hq(&state, &headers, Permission::OrderWrite).await {
        return response;
    }
    let url = body.url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || url.contains(char::is_whitespace)
    {
        return error_response(StatusCode::BAD_REQUEST, "webhook url must be http or https");
    }
    let secret = match random_secret() {
        Ok(secret) => secret,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "webhook secret unavailable",
            );
        }
    };
    let endpoint = WebhookEndpointRow {
        id: Uuid::now_v7(),
        url: url.to_owned(),
        secret: secret.clone(),
        disabled: false,
    };
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    if let Err(err) = tx.insert_webhook_endpoint(&endpoint).await {
        let _ = tx.rollback().await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
    }
    if let Err(err) = tx.commit().await {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "id": endpoint.id,
            "url": endpoint.url,
            "secret": secret,
            "disabled": false,
        })),
    )
        .into_response()
}

/// `GET /v1/webhooks` — lists endpoints without the signing secret.
pub(crate) async fn list_webhooks_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_hq(&state, &headers, Permission::AuditRead).await {
        return response;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    let rows = match tx.list_webhook_endpoints().await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    };
    let _ = tx.commit().await;
    let endpoints: Vec<_> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "url": row.url,
                "disabled": row.disabled,
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({ "endpoints": endpoints }))).into_response()
}

/// `POST /v1/webhooks/{id}/disable` — stops future deliveries to one endpoint.
pub(crate) async fn disable_webhook_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(endpoint_id): Path<Uuid>,
) -> Response {
    if let Err(response) = require_hq(&state, &headers, Permission::OrderWrite).await {
        return response;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    match tx.disable_webhook_endpoint(endpoint_id).await {
        Ok(true) => {
            if let Err(err) = tx.commit().await {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => {
            let _ = tx.rollback().await;
            error_response(StatusCode::NOT_FOUND, "webhook endpoint not found")
        }
        Err(err) => {
            let _ = tx.rollback().await;
            error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
        }
    }
}

pub(crate) async fn require_hq_order_write(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<uuid::Uuid, Response> {
    require_hq(state, headers, Permission::OrderWrite).await
}

async fn require_hq(
    state: &AppState,
    headers: &HeaderMap,
    permission: Permission,
) -> Result<Uuid, Response> {
    let raw_token =
        token_from_headers(headers).ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
    let user = match load_session(state.store(), &raw_token).await {
        Ok(user) => user,
        Err(KernelError::Persist { source }) => {
            error!(error = ?source, "failed to load session for webhook route");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        Err(_) => return Err(StatusCode::UNAUTHORIZED.into_response()),
    };
    let scope = load_staff_scope(state.store(), user.user_id)
        .await
        .map_err(|err| {
            error!(error = ?err, "failed to load staff scope for webhook route");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?;
    let vendors: BTreeSet<Uuid> = scope.vendor_ids.into_iter().collect();
    let warehouses: BTreeSet<Uuid> = scope.warehouse_ids.into_iter().collect();
    match authorize_and_audit(
        state.store(),
        Some(user.user_id),
        permission,
        ResourceRef::Headquarters,
        scope.headquarters,
        &vendors,
        &warehouses,
    )
    .await
    {
        Ok(()) => Ok(user.user_id),
        Err(KernelError::Denied) => Err(StatusCode::FORBIDDEN.into_response()),
        Err(err) => {
            error!(error = ?err, "failed to authorize webhook route");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

fn random_secret() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
