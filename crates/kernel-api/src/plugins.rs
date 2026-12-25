//! HTTP routes for plugin manifest inspection, capability-consented install, and listing.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use kernel::{
    KernelError, Permission, ResourceRef, authorize_and_audit, load_session, load_staff_scope,
};
use plugin_host::{
    ABI_VERSION_V2, Capability, ConsentGrant, MAX_JSON_INPUT_BYTES, PluginError, PluginManifest,
    V2_VALIDATE_CONFIG_EXPORT, authorize_install, call_json_v2, inspect_manifest, sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use storage_contract::{AuditEvent, InstalledPluginRow, PluginPort, StoragePort, StorageTx};
use tracing::{error, warn};
use uuid::Uuid;

use crate::health::AppState;
use crate::session::token_from_headers;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectRequest {
    pub manifest: PluginManifest,
    pub artifact_base64: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallRequest {
    pub manifest: PluginManifest,
    pub artifact_base64: String,
    #[serde(default)]
    pub consent_granted: Option<Vec<Capability>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SwapRequest {
    pub replace_id: String,
    pub manifest: PluginManifest,
    pub artifact_base64: String,
    #[serde(default)]
    pub consent_granted: Option<Vec<Capability>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PluginSeamView {
    pub seam: &'static str,
    pub active_plugin_id: String,
    pub version: String,
    pub builtin: bool,
    pub default_plugin_id: &'static str,
}

const BUILTIN_SEAMS: [(&str, &str); 5] = [
    ("payment", "builtin.payment.manual"),
    ("fulfillment", "builtin.fulfillment.manual"),
    ("tax", "builtin.tax.manual"),
    ("auth", "builtin.auth.email_password"),
    ("notification", "builtin.notification.log"),
];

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

fn decode_artifact(encoded: &str) -> Result<Vec<u8>, Response> {
    BASE64_STANDARD.decode(encoded).map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("invalid base64 artifact: {err}") })),
        )
            .into_response()
    })
}

pub(crate) async fn inspect_plugin_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<InspectRequest>,
) -> Response {
    if let Err(resp) = require_hq_permission(&state, &headers, Permission::PluginRead).await {
        return resp;
    }
    let artifact_bytes = match decode_artifact(&body.artifact_base64) {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    match inspect_manifest(&body.manifest, &artifact_bytes) {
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
    let artifact_bytes = match decode_artifact(&body.artifact_base64) {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };

    // Absent or empty consent is zero consent. Plugins that request capabilities still need an exact grant.
    let consent = Some(ConsentGrant {
        consented_by: actor_id,
        granted: body
            .consent_granted
            .unwrap_or_default()
            .into_iter()
            .collect::<BTreeSet<_>>(),
    });

    let (inspection, sandbox) =
        match authorize_install(&body.manifest, &artifact_bytes, consent.as_ref()) {
            Ok(ok) => ok,
            Err(err) => {
                record_install_denial(&state, actor_id, &body.manifest.id, &err).await;
                return plugin_error_response(err);
            }
        };

    if let Err(resp) = check_tax_abi(
        inspection.kind.as_str(),
        &inspection.abi_version,
        &body.manifest.entrypoint,
    ) {
        return resp;
    }

    let granted_capabilities: Vec<String> = sandbox
        .granted_capabilities()
        .iter()
        .map(|c| c.as_str().to_string())
        .collect();

    let row = InstalledPluginRow {
        id: inspection.id.clone(),
        name: inspection.name.clone(),
        version: inspection.version.clone(),
        kind: inspection.kind.as_str().to_string(),
        abi_version: inspection.abi_version.clone(),
        checksum_sha256: inspection.checksum_sha256.clone(),
        entrypoint: body.manifest.entrypoint.clone(),
        granted_capabilities,
        consented_by: actor_id,
        artifact_bytes,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => {
            error!(error = ?err, "failed to open transaction for plugin install");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    if let Err(resp) = check_single_tax_plugin(&mut tx, &row.kind).await {
        let _ = tx.rollback().await;
        return resp;
    }
    match tx.insert_installed_plugin(&row).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.rollback().await;
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": format!("plugin '{}' is already installed", row.id) })),
            )
                .into_response();
        }
        Err(storage_contract::PersistError::Conflict { .. }) => {
            let _ = tx.rollback().await;
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "a tax plugin is already installed; swap it instead" })),
            )
                .into_response();
        }
        Err(err) => {
            error!(error = ?err, plugin_id = %row.id, "failed to persist installed plugin");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("plugin:{}", row.id);
    let payload_bytes = match serde_json::to_vec(&json!({
        "version": row.version,
        "kind": row.kind,
        "abi_version": row.abi_version,
        "checksum_sha256": row.checksum_sha256,
        "entrypoint": row.entrypoint,
        "granted_capabilities": row.granted_capabilities,
    })) {
        Ok(bytes) => bytes,
        Err(err) => {
            error!(error = ?err, plugin_id = %row.id, "failed to serialize plugin.install audit payload");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let audit = AuditEvent {
        actor: &actor_str,
        action: "plugin.install",
        subject: Some(&subject_str),
        payload: Some(&payload_bytes),
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        error!(error = ?err, plugin_id = %row.id, "failed to append plugin.install audit");
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Err(err) = tx.commit().await {
        error!(error = ?err, plugin_id = %row.id, "failed to commit plugin install transaction");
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
        Err(err) => {
            error!(error = ?err, "failed to open transaction for plugin listing");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    match tx.list_installed_plugins().await {
        Ok(rows) => {
            let _ = tx.commit().await;
            let views: Vec<InstalledPluginView> =
                rows.into_iter().map(InstalledPluginView::from).collect();
            (StatusCode::OK, Json(views)).into_response()
        }
        Err(err) => {
            error!(error = ?err, "failed to list installed plugins");
            let _ = tx.rollback().await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn list_plugin_seams_route(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_hq_permission(&state, &headers, Permission::PluginRead).await {
        return resp;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => {
            error!(error = ?err, "failed to open transaction for plugin seams");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let installed = match tx.list_installed_plugins().await {
        Ok(rows) => {
            let _ = tx.commit().await;
            rows
        }
        Err(err) => {
            error!(error = ?err, "failed to load installed plugins for seams");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let seams: Vec<PluginSeamView> = BUILTIN_SEAMS
        .iter()
        .map(|&(seam, default_id)| {
            if let Some(active) = installed.iter().find(|p| p.kind == seam) {
                PluginSeamView {
                    seam,
                    active_plugin_id: active.id.clone(),
                    version: active.version.clone(),
                    builtin: false,
                    default_plugin_id: default_id,
                }
            } else {
                PluginSeamView {
                    seam,
                    active_plugin_id: default_id.to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    builtin: true,
                    default_plugin_id: default_id,
                }
            }
        })
        .collect();

    (StatusCode::OK, Json(seams)).into_response()
}

pub(crate) async fn swap_plugin_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SwapRequest>,
) -> Response {
    let actor_id = match require_hq_permission(&state, &headers, Permission::PluginManage).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let replace_id = body.replace_id.trim();
    if replace_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "replace_id must not be empty" })),
        )
            .into_response();
    }
    let artifact_bytes = match decode_artifact(&body.artifact_base64) {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };

    // Absent or empty consent is zero consent. Plugins that request capabilities still need an exact grant.
    let consent = Some(ConsentGrant {
        consented_by: actor_id,
        granted: body
            .consent_granted
            .unwrap_or_default()
            .into_iter()
            .collect::<BTreeSet<_>>(),
    });

    // Validate & authorize the replacement plugin BEFORE mutating Postgres so any
    // failure leaves the previous plugin intact and running.
    let (inspection, sandbox) =
        match authorize_install(&body.manifest, &artifact_bytes, consent.as_ref()) {
            Ok(ok) => ok,
            Err(err) => {
                record_plugin_denial(
                    &state,
                    actor_id,
                    "plugin.swap_denied",
                    &body.manifest.id,
                    &err,
                )
                .await;
                return plugin_error_response(err);
            }
        };

    if let Err(resp) = check_tax_abi(
        inspection.kind.as_str(),
        &inspection.abi_version,
        &body.manifest.entrypoint,
    ) {
        return resp;
    }

    let granted_capabilities: Vec<String> = sandbox
        .granted_capabilities()
        .iter()
        .map(|c| c.as_str().to_string())
        .collect();

    let new_row = InstalledPluginRow {
        id: inspection.id.clone(),
        name: inspection.name.clone(),
        version: inspection.version.clone(),
        kind: inspection.kind.as_str().to_string(),
        abi_version: inspection.abi_version.clone(),
        checksum_sha256: inspection.checksum_sha256.clone(),
        entrypoint: body.manifest.entrypoint.clone(),
        granted_capabilities,
        consented_by: actor_id,
        artifact_bytes,
    };

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => {
            error!(error = ?err, "failed to open transaction for plugin swap");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };

    let replacing_builtin = BUILTIN_SEAMS
        .iter()
        .any(|&(seam, default_id)| default_id == replace_id && seam == new_row.kind);

    if !replacing_builtin {
        let existing = match tx.find_installed_plugin(replace_id).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                let _ = tx.rollback().await;
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": format!("plugin '{replace_id}' not found") })),
                )
                    .into_response();
            }
            Err(err) => {
                error!(error = ?err, "failed to look up plugin for swap");
                let _ = tx.rollback().await;
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        if existing.kind != new_row.kind {
            let _ = tx.rollback().await;
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": format!(
                        "cannot swap plugin kind '{}' with '{}'",
                        existing.kind, new_row.kind
                    )
                })),
            )
                .into_response();
        }
        if let Err(err) = tx.delete_installed_plugin(replace_id).await {
            error!(error = ?err, "failed to delete previous plugin during swap");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    if let Err(resp) = check_single_tax_plugin(&mut tx, &new_row.kind).await {
        let _ = tx.rollback().await;
        return resp;
    }
    match tx.insert_installed_plugin(&new_row).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.rollback().await;
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": format!("plugin '{}' is already installed", new_row.id) })),
            )
                .into_response();
        }
        Err(storage_contract::PersistError::Conflict { .. }) => {
            let _ = tx.rollback().await;
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "a tax plugin is already installed; swap it instead" })),
            )
                .into_response();
        }
        Err(err) => {
            error!(error = ?err, plugin_id = %new_row.id, "failed to insert swapped plugin");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("plugin:{}", new_row.id);
    let payload_bytes = match serde_json::to_vec(&json!({
        "replaced_id": replace_id,
        "new_id": new_row.id,
        "version": new_row.version,
        "kind": new_row.kind,
        "checksum_sha256": new_row.checksum_sha256,
        "granted_capabilities": new_row.granted_capabilities,
    })) {
        Ok(bytes) => bytes,
        Err(err) => {
            error!(error = ?err, "failed to serialize plugin.swap audit payload");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let audit = AuditEvent {
        actor: &actor_str,
        action: "plugin.swap",
        subject: Some(&subject_str),
        payload: Some(&payload_bytes),
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        error!(error = ?err, "failed to append plugin.swap audit");
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Err(err) = tx.commit().await {
        error!(error = ?err, "failed to commit plugin swap transaction");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (StatusCode::OK, Json(InstalledPluginView::from(new_row))).into_response()
}

pub(crate) async fn remove_plugin_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let actor_id = match require_hq_permission(&state, &headers, Permission::PluginManage).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if BUILTIN_SEAMS
        .iter()
        .any(|&(_, default_id)| default_id == id)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("built-in default plugin '{id}' cannot be removed") })),
        )
            .into_response();
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => {
            error!(error = ?err, "failed to open transaction for plugin remove");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    match tx.delete_installed_plugin(&id).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.rollback().await;
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("plugin '{id}' not found") })),
            )
                .into_response();
        }
        Err(err) => {
            error!(error = ?err, plugin_id = %id, "failed to delete installed plugin");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("plugin:{id}");
    let payload_bytes = match serde_json::to_vec(&json!({ "removed_id": id })) {
        Ok(bytes) => bytes,
        Err(err) => {
            error!(error = ?err, "failed to serialize plugin.remove audit payload");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let audit = AuditEvent {
        actor: &actor_str,
        action: "plugin.remove",
        subject: Some(&subject_str),
        payload: Some(&payload_bytes),
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        error!(error = ?err, "failed to append plugin.remove audit");
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Err(err) = tx.commit().await {
        error!(error = ?err, "failed to commit plugin remove transaction");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (StatusCode::OK, Json(json!({ "removed": id }))).into_response()
}

/// Tax plugins compute order tax through the JSON ABI, so they must declare abi v2
/// and export `ecomrust_calculate_tax` as their entrypoint.
fn check_tax_abi(kind: &str, abi_version: &str, entrypoint: &str) -> Result<(), Response> {
    if kind == "tax" && abi_version != ABI_VERSION_V2 {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "tax plugins must use abi v2" })),
        )
            .into_response());
    }
    if kind == "tax" && entrypoint != crate::tax::TAX_CALCULATE_EXPORT {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": format!(
                    "tax plugins must declare entrypoint '{}'",
                    crate::tax::TAX_CALCULATE_EXPORT
                )
            })),
        )
            .into_response());
    }
    Ok(())
}

/// Refuses a second tax plugin. Swaps delete the old row before this check runs.
async fn check_single_tax_plugin<T: PluginPort>(tx: &mut T, kind: &str) -> Result<(), Response> {
    if kind != "tax" {
        return Ok(());
    }
    match tx.list_installed_plugins().await {
        Ok(rows) if rows.iter().any(|row| row.kind == "tax") => Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "a tax plugin is already installed; swap it instead" })),
        )
            .into_response()),
        Ok(_) => Ok(()),
        Err(err) => {
            error!(error = ?err, "failed to list plugins for tax seam check");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PluginConfigRequest {
    pub config: Value,
}

/// `GET /v1/plugins/{id}/config`: returns the stored configuration for an installed plugin.
pub(crate) async fn get_plugin_config_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = require_hq_permission(&state, &headers, Permission::PluginRead).await {
        return resp;
    }
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => {
            error!(error = ?err, "failed to open transaction for plugin config read");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let config = tx.get_plugin_config(&id).await;
    let _ = tx.rollback().await;
    match config {
        Ok(Some(config)) => {
            (StatusCode::OK, Json(json!({ "id": id, "config": config }))).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("plugin '{id}' not found") })),
        )
            .into_response(),
        Err(err) => {
            error!(error = ?err, "failed to read plugin config");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `PUT /v1/plugins/{id}/config`: validates the config with the plugin's own ABI v2 validator
/// before storing it, and audits the change with a digest of the stored document.
pub(crate) async fn put_plugin_config_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PluginConfigRequest>,
) -> Response {
    let actor_id = match require_hq_permission(&state, &headers, Permission::PluginManage).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let config_bytes = match serde_json::to_vec(&body.config) {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("config is not serializable: {err}") })),
            )
                .into_response();
        }
    };
    let validator_input = match serde_json::to_vec(&json!({ "config": &body.config })) {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("config is not serializable: {err}") })),
            )
                .into_response();
        }
    };
    if validator_input.len() > MAX_JSON_INPUT_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "config exceeds the size limit" })),
        )
            .into_response();
    }

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(err) => {
            error!(error = ?err, "failed to open transaction for plugin config write");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let row = match tx.find_installed_plugin(&id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = tx.rollback().await;
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("plugin '{id}' not found") })),
            )
                .into_response();
        }
        Err(err) => {
            error!(error = ?err, "failed to load plugin for config write");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if row.abi_version != ABI_VERSION_V2 {
        let _ = tx.rollback().await;
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "plugin does not accept configuration (abi v1)" })),
        )
            .into_response();
    }

    // The plugin's validator runs in the sandbox on a blocking thread, never on the async runtime.
    let artifact = row.artifact_bytes.clone();
    let verdict = tokio::task::spawn_blocking(move || {
        call_json_v2(&artifact, V2_VALIDATE_CONFIG_EXPORT, &validator_input)
    })
    .await;
    let output = match verdict {
        Ok(Ok(bytes)) => serde_json::from_slice::<Value>(&bytes).ok(),
        Ok(Err(err)) => {
            warn!(plugin_id = %id, error = %err, "plugin config validator failed to run");
            let _ = tx.rollback().await;
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": format!("config validation did not complete: {err}") })),
            )
                .into_response();
        }
        Err(err) => {
            error!(error = ?err, "config validation task failed");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let accepted = output
        .as_ref()
        .and_then(|value| value.get("ok"))
        .and_then(Value::as_bool)
        == Some(true);
    if !accepted {
        let _ = tx.rollback().await;
        let reason = output
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("plugin rejected the configuration")
            .to_string();
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": reason })),
        )
            .into_response();
    }

    match tx.set_plugin_config(&id, &body.config).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.rollback().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            error!(error = ?err, "failed to store plugin config");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("plugin:{id}");
    let payload_bytes = match serde_json::to_vec(&json!({
        "config_sha256": sha256_hex(&config_bytes),
    })) {
        Ok(bytes) => bytes,
        Err(err) => {
            error!(error = ?err, "failed to serialize plugin.config_update audit payload");
            let _ = tx.rollback().await;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let audit = AuditEvent {
        actor: &actor_str,
        action: "plugin.config_update",
        subject: Some(&subject_str),
        payload: Some(&payload_bytes),
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        error!(error = ?err, "failed to append plugin.config_update audit");
        let _ = tx.rollback().await;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Err(err) = tx.commit().await {
        error!(error = ?err, "failed to commit plugin config transaction");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (
        StatusCode::OK,
        Json(json!({ "id": id, "config": body.config })),
    )
        .into_response()
}

async fn record_install_denial(
    state: &AppState,
    actor_id: Uuid,
    plugin_id: &str,
    err: &PluginError,
) {
    record_plugin_denial(state, actor_id, "plugin.install_denied", plugin_id, err).await;
}

async fn record_plugin_denial(
    state: &AppState,
    actor_id: Uuid,
    action: &str,
    plugin_id: &str,
    err: &PluginError,
) {
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(db_err) => {
            warn!(error = ?db_err, action, "failed to open tx for plugin denial audit");
            return;
        }
    };
    let actor_str = format!("staff:{actor_id}");
    let subject_str = format!("plugin:{plugin_id}");
    let payload_bytes = match serde_json::to_vec(&json!({ "reason": err.to_string() })) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    let audit = AuditEvent {
        actor: &actor_str,
        action,
        subject: Some(&subject_str),
        payload: Some(&payload_bytes),
    };
    if let Err(db_err) = tx.insert_audit(&audit).await {
        warn!(error = ?db_err, action, "failed to insert plugin denial audit");
        let _ = tx.rollback().await;
        return;
    }
    if let Err(db_err) = tx.commit().await {
        warn!(error = ?db_err, action, "failed to commit plugin denial audit");
    }
}

async fn require_hq_permission(
    state: &AppState,
    headers: &HeaderMap,
    permission: Permission,
) -> Result<Uuid, Response> {
    let raw_token =
        token_from_headers(headers).ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
    let user = match load_session(state.store(), &raw_token).await {
        Ok(user) => user,
        Err(KernelError::Persist { source }) => {
            error!(error = ?source, "failed to load session for plugin route");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        Err(_) => return Err(StatusCode::UNAUTHORIZED.into_response()),
    };
    let scope = load_staff_scope(state.store(), user.user_id)
        .await
        .map_err(|err| {
            error!(error = ?err, "failed to load staff scope for plugin route");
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
            error!(error = ?err, "failed to authorize plugin route");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

fn plugin_error_response(err: PluginError) -> Response {
    let status = match err {
        PluginError::InvalidManifest(_)
        | PluginError::InvalidField(_)
        | PluginError::InvalidArtifact(_)
        | PluginError::AbiMismatch { .. }
        | PluginError::ChecksumMismatch { .. } => StatusCode::BAD_REQUEST,
        PluginError::ConsentRequired(_)
        | PluginError::CapabilityDenied(_)
        | PluginError::UnrequestedConsent(_) => StatusCode::FORBIDDEN,
        PluginError::FuelExhausted
        | PluginError::MemoryLimitExceeded(_)
        | PluginError::TimeoutExceeded
        | PluginError::ExecutionFailed(_)
        | _ => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}
