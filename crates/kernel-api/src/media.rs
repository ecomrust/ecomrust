//! Product media routes.
//!
//! Metadata lives in Postgres through `CatalogInventoryPort`. Bytes live under the
//! directory configured by `ECOMRUST_MEDIA_DIR`. Every route loads the product first
//! and authorizes against its stored `vendor_id`. A media write never touches
//! product price or inventory, and it never runs inside an order or stock
//! transaction.

use std::path::{Component, Path, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{CONTENT_TYPE, HeaderValue, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use kernel::{Permission, ResourceRef};
use serde::{Deserialize, Serialize};
use serde_json::json;
use storage_contract::{
    AuditEvent, CatalogInventoryPort, ProductMediaRow, ProductRow, StoragePort, StorageTx,
};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::{authenticate_session, authorize_user, map_write_error};

/// Longest accepted content type, in bytes.
const MAX_CONTENT_TYPE_BYTES: usize = 255;

/// Audit action appended for each successful media attach.
const MEDIA_ATTACHED_ACTION: &str = "product.media_attached";

/// JSON body for an attach. Raw uploads use any non-JSON content type instead.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachMediaJson {
    /// MIME content type of the media.
    pub content_type: String,
    /// Base64 bytes to store. When absent, the body is metadata-only.
    pub content_base64: Option<String>,
    /// Relative key of bytes the operator already stored (metadata-only attach).
    pub storage_key: Option<String>,
    /// Lowercase SHA-256 hex of the stored bytes (metadata-only attach).
    pub checksum: Option<String>,
    /// Exact byte length of the stored bytes (metadata-only attach).
    pub byte_size: Option<i64>,
    /// Optional client idempotency key; a repeat returns the existing media row (200).
    pub idempotency_key: Option<String>,
}

/// Media metadata JSON DTO.
#[derive(Debug, Serialize)]
pub struct ProductMediaView {
    /// Media identifier.
    pub id: Uuid,
    /// Owning product identifier.
    pub product_id: Uuid,
    /// MIME content type.
    pub content_type: String,
    /// Stored byte length.
    pub byte_size: i64,
    /// Lowercase SHA-256 hex of the stored bytes.
    pub checksum: String,
    /// Relative key of the stored bytes.
    pub storage_key: String,
    /// Creation instant in RFC 3339.
    pub created_at: String,
}

impl From<ProductMediaRow> for ProductMediaView {
    fn from(r: ProductMediaRow) -> Self {
        Self {
            id: r.id,
            product_id: r.product_id,
            content_type: r.content_type,
            byte_size: r.byte_size,
            checksum: r.checksum,
            storage_key: r.storage_key,
            created_at: r.created_at.format(&Rfc3339).unwrap_or_default(),
        }
    }
}

/// Where the bytes for one attach come from.
enum Upload {
    /// Bytes arrive in the request and this attach writes them.
    Bytes {
        content_type: String,
        bytes: Vec<u8>,
    },
    /// The operator already stored the bytes. This attach only records metadata.
    Stored {
        content_type: String,
        storage_key: String,
        checksum: String,
        byte_size: i64,
    },
}

pub(crate) fn problem(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

pub(crate) fn io_failure(err: std::io::Error) -> Response {
    tracing::error!(error = %err, "product media file operation failed");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

pub(crate) fn media_root(state: &AppState) -> Result<&Path, Response> {
    state.media_dir().ok_or_else(|| {
        problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "media storage is not configured",
        )
    })
}

/// Opens stored media only when the path is a regular file inside `root`.
///
/// A symlink, a non-file, or a resolved path outside the media directory returns
/// 500. A missing file returns the same 404 problem as a missing download.
pub(crate) async fn open_contained_media(
    root: &Path,
    relative: &Path,
) -> Result<tokio::fs::File, Response> {
    let joined = root.join(relative);
    let meta = match tokio::fs::symlink_metadata(&joined).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::error!("stored media bytes are missing");
            return Err(problem(
                StatusCode::NOT_FOUND,
                "media bytes are not available",
            ));
        }
        Err(err) => return Err(io_failure(err)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        tracing::error!("stored media path is not a regular file inside the media directory");
        return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let root_canon = tokio::fs::canonicalize(root).await.map_err(io_failure)?;
    let file_canon = match tokio::fs::canonicalize(&joined).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::error!("stored media bytes are missing");
            return Err(problem(
                StatusCode::NOT_FOUND,
                "media bytes are not available",
            ));
        }
        Err(err) => return Err(io_failure(err)),
    };
    if !file_canon.starts_with(&root_canon) {
        tracing::error!("stored media path resolves outside the media directory");
        return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    match tokio::fs::File::open(&file_canon).await {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::error!("stored media bytes are missing");
            Err(problem(
                StatusCode::NOT_FOUND,
                "media bytes are not available",
            ))
        }
        Err(err) => Err(io_failure(err)),
    }
}

/// Returns `key` as a relative path made only of normal components.
///
/// Empty, absolute, `.`, and `..` segments are rejected, so the resolved path
/// stays inside the media directory.
pub(crate) fn safe_relative_path(key: &str) -> Option<PathBuf> {
    let path = Path::new(key);
    let ok = !key.trim().is_empty()
        && !path.is_absolute()
        && path.components().all(|c| matches!(c, Component::Normal(_)));
    ok.then(|| path.to_path_buf())
}

fn is_lower_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_content_type(raw: &str) -> Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_CONTENT_TYPE_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "content_type must be a non-empty MIME type",
        ));
    }
    Ok(trimmed.to_owned())
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

fn header_idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Response> {
    let Some(raw) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let text = raw.to_str().map_err(|_| {
        problem(
            StatusCode::BAD_REQUEST,
            "Idempotency-Key must be valid UTF-8",
        )
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "Idempotency-Key must not be empty",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn merge_idempotency_key(
    header_key: Option<String>,
    body_key: Option<String>,
) -> Result<Option<String>, Response> {
    let body_key = match body_key {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(problem(
                    StatusCode::BAD_REQUEST,
                    "idempotency_key must not be empty",
                ));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    match (header_key, body_key) {
        (Some(h), Some(b)) if h != b => Err(problem(
            StatusCode::BAD_REQUEST,
            "Idempotency-Key header and body idempotency_key do not match",
        )),
        (Some(h), _) => Ok(Some(h)),
        (None, b) => Ok(b),
    }
}

async fn find_existing_media(
    state: &AppState,
    product_id: Uuid,
    key: &str,
) -> Result<Option<ProductMediaRow>, Response> {
    let mut tx = state
        .store()
        .begin()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    match tx
        .find_product_media_by_idempotency_key(product_id, key)
        .await
    {
        Ok(row) => {
            let _ = tx.commit().await;
            Ok(row)
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(map_write_error(
                "find product media by idempotency key",
                &err,
            ))
        }
    }
}

fn parse_upload(headers: &HeaderMap, body: &Bytes) -> Result<(Upload, Option<String>), Response> {
    let header_key = header_idempotency_key(headers)?;
    if !is_json(headers) {
        let raw_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| problem(StatusCode::BAD_REQUEST, "Content-Type header is required"))?;
        let content_type = validate_content_type(raw_type)?;
        if body.is_empty() {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "media bytes must not be empty",
            ));
        }
        return Ok((
            Upload::Bytes {
                content_type,
                bytes: body.to_vec(),
            },
            header_key,
        ));
    }

    let parsed: AttachMediaJson = serde_json::from_slice(body)
        .map_err(|_| problem(StatusCode::BAD_REQUEST, "invalid media JSON body"))?;
    let content_type = validate_content_type(&parsed.content_type)?;
    let idem_key = merge_idempotency_key(header_key, parsed.idempotency_key)?;
    match parsed.content_base64 {
        Some(encoded) => {
            let bytes = BASE64_STANDARD.decode(encoded.trim()).map_err(|_| {
                problem(
                    StatusCode::BAD_REQUEST,
                    "content_base64 is not valid base64",
                )
            })?;
            if bytes.is_empty() {
                return Err(problem(
                    StatusCode::BAD_REQUEST,
                    "media bytes must not be empty",
                ));
            }
            Ok((
                Upload::Bytes {
                    content_type,
                    bytes,
                },
                idem_key,
            ))
        }
        None => match (parsed.storage_key, parsed.checksum, parsed.byte_size) {
            (Some(storage_key), Some(checksum), Some(byte_size)) => Ok((
                Upload::Stored {
                    content_type,
                    storage_key,
                    checksum,
                    byte_size,
                },
                idem_key,
            )),
            _ => Err(problem(
                StatusCode::BAD_REQUEST,
                "metadata-only attach needs storage_key, checksum, and byte_size",
            )),
        },
    }
}

/// Loads the product and closes the read transaction before any authorization.
async fn load_product(state: &AppState, product_id: Uuid) -> Result<ProductRow, Response> {
    let mut tx = state
        .store()
        .begin()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    match tx.find_product(product_id).await {
        Ok(Some(row)) => {
            let _ = tx.commit().await;
            Ok(row)
        }
        Ok(None) => {
            let _ = tx.commit().await;
            Err(StatusCode::NOT_FOUND.into_response())
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(map_write_error("load product for media", &err))
        }
    }
}

/// Loads one media row scoped to `product_id`. Another product's media id is a 404.
async fn load_media(
    state: &AppState,
    product_id: Uuid,
    media_id: Uuid,
) -> Result<ProductMediaRow, Response> {
    let mut tx = state
        .store()
        .begin()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    match tx.find_product_media(product_id, media_id).await {
        Ok(Some(row)) => {
            let _ = tx.commit().await;
            Ok(row)
        }
        Ok(None) => {
            let _ = tx.commit().await;
            Err(StatusCode::NOT_FOUND.into_response())
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(map_write_error("load product media", &err))
        }
    }
}

/// Creates a new file. An existing key is never overwritten.
async fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), Response> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(io_failure)?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(io_failure)?;
    if let Err(err) = file.write_all(bytes).await {
        drop(file);
        let _ = tokio::fs::remove_file(path).await;
        return Err(io_failure(err));
    }
    file.sync_all().await.map_err(io_failure)
}

/// Inserts metadata and appends the audit record in one short transaction.
async fn persist_media(
    state: &AppState,
    actor_id: Uuid,
    row: &ProductMediaRow,
) -> Result<(), Response> {
    let mut tx = state
        .store()
        .begin()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    if let Err(err) = tx.insert_product_media(row).await {
        let _ = tx.rollback().await;
        return Err(map_write_error("insert product media", &err));
    }
    let actor = actor_id.to_string();
    let subject = format!("product:{}", row.product_id);
    let audit = AuditEvent {
        actor: &actor,
        action: MEDIA_ATTACHED_ACTION,
        subject: Some(&subject),
        payload: None,
    };
    if let Err(err) = tx.insert_audit(&audit).await {
        let _ = tx.rollback().await;
        return Err(map_write_error("audit product media", &err));
    }
    tx.commit()
        .await
        .map_err(|err| map_write_error("commit product media", &err))
}

/// `POST /v1/products/{id}/media` — attaches media bytes or records stored bytes.
pub(crate) async fn attach_media_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(product_id): AxumPath<Uuid>,
    body: Bytes,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let product = match load_product(&state, product_id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::CatalogWrite,
        ResourceRef::Vendor(product.vendor_id),
    )
    .await
    {
        return r;
    }
    let root = match media_root(&state) {
        Ok(root) => root,
        Err(r) => return r,
    };
    let (upload, idempotency_key) = match parse_upload(&headers, &body) {
        Ok(pair) => pair,
        Err(r) => return r,
    };
    if let Some(ref key) = idempotency_key {
        match find_existing_media(&state, product_id, key).await {
            Ok(Some(existing)) => {
                return (StatusCode::OK, Json(ProductMediaView::from(existing))).into_response();
            }
            Ok(None) => {}
            Err(r) => return r,
        }
    }

    let row = match upload {
        Upload::Bytes {
            content_type,
            bytes,
        } => {
            let media_id = Uuid::now_v7();
            let storage_key = format!("{product_id}/{media_id}");
            let path = root.join(&storage_key);
            if let Err(r) = write_new_file(&path, &bytes).await {
                return r;
            }
            let row = ProductMediaRow {
                id: media_id,
                product_id,
                content_type,
                byte_size: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
                checksum: plugin_host::sha256_hex(&bytes),
                storage_key,
                idempotency_key,
                created_at: OffsetDateTime::now_utc(),
            };
            if let Err(r) = persist_media(&state, actor_id, &row).await {
                // This attach wrote the file, so a failed metadata insert removes it.
                let _ = tokio::fs::remove_file(&path).await;
                return r;
            }
            row
        }
        Upload::Stored {
            content_type,
            storage_key,
            checksum,
            byte_size,
        } => {
            let Some(relative) = safe_relative_path(&storage_key) else {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "storage_key must be a relative path inside the media directory",
                );
            };
            if !is_lower_sha256_hex(&checksum) {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "checksum must be 64 lowercase hex characters",
                );
            }
            if byte_size < 0 {
                return problem(StatusCode::BAD_REQUEST, "byte_size must not be negative");
            }
            let stored = match tokio::fs::read(root.join(relative)).await {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return problem(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "no stored bytes exist for storage_key",
                    );
                }
                Err(err) => return io_failure(err),
            };
            let actual_size = i64::try_from(stored.len()).unwrap_or(i64::MAX);
            if actual_size != byte_size || plugin_host::sha256_hex(&stored) != checksum {
                return problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "stored bytes do not match checksum and byte_size",
                );
            }
            // Operator-stored bytes are not owned by this attach, so a failed insert never deletes them.
            let row = ProductMediaRow {
                id: Uuid::now_v7(),
                product_id,
                content_type,
                byte_size,
                checksum,
                storage_key,
                idempotency_key,
                created_at: OffsetDateTime::now_utc(),
            };
            if let Err(r) = persist_media(&state, actor_id, &row).await {
                return r;
            }
            row
        }
    };

    (StatusCode::CREATED, Json(ProductMediaView::from(row))).into_response()
}

/// `GET /v1/products/{id}/media` — lists media metadata in insertion order.
pub(crate) async fn list_media_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(product_id): AxumPath<Uuid>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let product = match load_product(&state, product_id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::CatalogRead,
        ResourceRef::Vendor(product.vendor_id),
    )
    .await
    {
        return r;
    }

    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match tx.list_product_media(product_id).await {
        Ok(rows) => {
            let _ = tx.commit().await;
            let views: Vec<ProductMediaView> =
                rows.into_iter().map(ProductMediaView::from).collect();
            (StatusCode::OK, Json(views)).into_response()
        }
        Err(err) => {
            let _ = tx.rollback().await;
            map_write_error("list product media", &err)
        }
    }
}

/// `GET /v1/products/{id}/media/{media_id}` — returns one media metadata row.
pub(crate) async fn get_media_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((product_id, media_id)): AxumPath<(Uuid, Uuid)>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let product = match load_product(&state, product_id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::CatalogRead,
        ResourceRef::Vendor(product.vendor_id),
    )
    .await
    {
        return r;
    }
    match load_media(&state, product_id, media_id).await {
        Ok(row) => (StatusCode::OK, Json(ProductMediaView::from(row))).into_response(),
        Err(r) => r,
    }
}

/// `GET /v1/products/{id}/media/{media_id}/content` — streams the stored bytes.
///
/// A missing file returns `404` and never invents bytes.
pub(crate) async fn get_media_content_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((product_id, media_id)): AxumPath<(Uuid, Uuid)>,
) -> Response {
    let actor_id = match authenticate_session(&state, &headers).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let product = match load_product(&state, product_id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = authorize_user(
        &state,
        actor_id,
        Permission::CatalogRead,
        ResourceRef::Vendor(product.vendor_id),
    )
    .await
    {
        return r;
    }
    let root = match media_root(&state) {
        Ok(root) => root,
        Err(r) => return r,
    };
    let row = match load_media(&state, product_id, media_id).await {
        Ok(row) => row,
        Err(r) => return r,
    };
    let Some(relative) = safe_relative_path(&row.storage_key) else {
        tracing::error!("stored media key is not a safe relative path");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let mut file = match open_contained_media(root, &relative).await {
        Ok(file) => file,
        Err(response) => return response,
    };
    let mut bytes = Vec::new();
    if let Err(err) = file.read_to_end(&mut bytes).await {
        return io_failure(err);
    }
    let Ok(content_type) = HeaderValue::from_str(&row.content_type) else {
        tracing::error!(media_id = %media_id, "stored media content type is not a valid header");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, content_type),
            (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        bytes,
    )
        .into_response()
}
