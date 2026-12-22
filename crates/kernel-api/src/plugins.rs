//! HTTP routes for plugin manifest inspection, capability-consented install, and listing.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kernel::{
    KernelError, Permission, ResourceRef, authorize_and_audit, load_session, load_staff_scope,
};
use plugin_host::{
    Capability, ConsentGrant, PluginError, PluginManifest, authorize_install, inspect_manifest,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use storage_contract::{AuditEvent, InstalledPluginRow, PluginPort, StoragePort, StorageTx};
use uuid::Uuid;

use crate::health::AppState;
use crate::session::token_from_headers;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectRequest {
    pub manifest: PluginManifest,
    pub artifact_utf8: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallRequest {
    pub manifest: PluginManifest,
    pub artifact_utf8: String,
    #[serde(default)]
    pub consent_granted: Option<Vec<Capability>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct InstalledPluginView {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    pub abi_version: String,
    pub checksum_sha256: String,
    pub entrypoint: String,
    pub granted_capabilities: Vec<String>,
    pub consented_by: Uuid,
}

impl From<InstalledPluginRow> for InstalledPluginView {
    fn from(r: InstalledPluginRow) -> Self {
        Self {
            id: r.id,
            name: r.name,
            version: r.version,
            kind: r.kind,
            abi_version: r.abi_version,
            checksum_sha256: r.checksum_sha256,
            entrypoint: r.entrypoint,
            granted_capabilities: r.granted_capabilities,
            consented_by: r.consented_by,
        }
    }
}

pub(crate) async fn inspect_plugin_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<InspectRequest>,
) -> Response {
    if let Err(resp) = require_hq_permission(&state, &headers, Permission::PluginRead).await {
        return resp;
    }
    match inspect_manifest(&body.manifest, body.artifact_utf8.as_bytes()) {
        Ok(inspection) => (StatusCode::OK, Json(inspection)).into_response(),
        Err(err) => plugin_error_response(err),
    }
}

pub(crate) async fn install_plugin_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<InstallRequest>,
) -> Response {
    let actor_id = match require_hq_permission(&state, &headers, Permission::PluginManage).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let consent = body.consent_granted.map(|caps| ConsentGrant {
        consented_by: actor_id,
        granted: caps.into_iter().collect::<BTreeSet<_>>(),
    });

    let (inspection, _sandbox) = match authorize_install(
        &body.manifest,
        body.artifact_utf8.as_bytes(),
        consent.as_ref(),
    ) {
        Ok(ok) => ok,
        Err(err) => return plugin_error_response(err),
    };

    let row = InstalledPluginRow {
        id: inspection.id.clone(),
        name: inspection.name.clone(),
        version: inspection.version.clone(),
        kind: inspection.kind.as_str().to_string(),
        abi_version: inspection.abi_version.clone(),
        checksum_sha256: inspection.checksum_sha256.clone(),
        entrypoint: body.manifest.entrypoint.clone(),
        granted_capabilities: inspection
            .requested_capabilities
            .iter()
            .map(|c| c.as_str().to_string())
            .collect(),
        consented_by: actor_id,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if tx.upsert_installed_plugin(&row).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("plugin:{}", row.id);
    let payload_bytes = serde_json::to_vec(&json!({
        "version": row.version,
        "kind": row.kind,
        "abi_version": row.abi_version,
        "granted_capabilities": row.granted_capabilities,
    }))
    .ok();
    let audit = AuditEvent {
        actor: &actor_str,
        action: "plugin.install",
        subject: Some(&subject_str),
        payload: payload_bytes.as_deref(),
    };
    if tx.insert_audit(&audit).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if tx.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (StatusCode::CREATED, Json(InstalledPluginView::from(row))).into_response()
}

pub(crate) async fn list_plugins_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_hq_permission(&state, &headers, Permission::PluginRead).await {
        return resp;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.list_installed_plugins().await {
        Ok(rows) => {
            let _ = tx.commit().await;
            let views: Vec<InstalledPluginView> =
                rows.into_iter().map(InstalledPluginView::from).collect();
            (StatusCode::OK, Json(views)).into_response()
        }
        Err(_) => {
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn require_hq_permission(
    state: &AppState,
    headers: &HeaderMap,
    permission: Permission,
) -> Result<Uuid, Response> {
    let raw_token =
        token_from_headers(headers).ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
    let user = load_session(state.store(), &raw_token)
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED.into_response())?;
    let scope = load_staff_scope(state.store(), user.user_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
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
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

fn plugin_error_response(err: PluginError) -> Response {
    let status = match err {
        PluginError::InvalidManifest(_)
        | PluginError::InvalidField(_)
        | PluginError::AbiMismatch { .. }
        | PluginError::ChecksumMismatch { .. } => StatusCode::BAD_REQUEST,
        PluginError::ConsentRequired(_) | PluginError::CapabilityDenied(_) => StatusCode::FORBIDDEN,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}
