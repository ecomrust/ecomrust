//! Unauthenticated storefront catalog reads.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderValue, X_CONTENT_TYPE_OPTIONS};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use storage_contract::{
    CatalogInventoryPort, ProductMediaRow, ProductRow, ProductVariantRow, StoragePort, StorageTx,
};
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use crate::health::AppState;
use crate::media::{io_failure, media_root, problem, safe_relative_path};

/// Public variant JSON. `price_minor` is the variant price when set, otherwise the product price.
#[derive(Debug, Serialize)]
pub(crate) struct PublicVariantView {
    id: Uuid,
    size: String,
    color: String,
    price_minor: i64,
}

/// Public media JSON. Staff fields `storage_key` and `checksum` are omitted.
#[derive(Debug, Serialize)]
pub(crate) struct PublicMediaView {
    id: Uuid,
    product_id: Uuid,
    content_type: String,
    byte_size: i64,
    created_at: String,
}

impl From<ProductMediaRow> for PublicMediaView {
    fn from(row: ProductMediaRow) -> Self {
        Self {
            id: row.id,
            product_id: row.product_id,
            content_type: row.content_type,
            byte_size: row.byte_size,
            created_at: row.created_at.format(&Rfc3339).unwrap_or_default(),
        }
    }
}

/// Public product JSON. Staff fields `sku` and `active` are omitted.
#[derive(Debug, Serialize)]
pub(crate) struct PublicProductView {
    id: Uuid,
    vendor_id: Uuid,
    title: String,
    currency: String,
    price_minor: i64,
    variants: Vec<PublicVariantView>,
}

/// `GET /v1/store/products` — every active product, with no session check.
pub(crate) async fn list_public_products_route(State(state): State<AppState>) -> Response {
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let products = match tx.list_products().await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to list public products");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let all_variants = match tx.list_all_product_variants().await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to list public product variants");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    (
        StatusCode::OK,
        Json(public_products(products, all_variants)),
    )
        .into_response()
}

fn public_products(
    products: Vec<ProductRow>,
    variants: Vec<ProductVariantRow>,
) -> Vec<PublicProductView> {
    let mut by_product: BTreeMap<Uuid, Vec<ProductVariantRow>> = BTreeMap::new();
    for variant in variants {
        if variant.active {
            by_product
                .entry(variant.product_id)
                .or_default()
                .push(variant);
        }
    }

    let mut active: Vec<ProductRow> = products
        .into_iter()
        .filter(|product| product.active)
        .collect();
    active.sort_by(|left, right| left.title.cmp(&right.title).then(left.id.cmp(&right.id)));

    active
        .into_iter()
        .map(|product| {
            let mut rows = by_product.remove(&product.id).unwrap_or_default();
            rows.sort_by_key(|variant| variant.id);
            let product_price = product.price_minor;
            PublicProductView {
                id: product.id,
                vendor_id: product.vendor_id,
                title: product.title,
                currency: product.currency,
                price_minor: product.price_minor,
                variants: rows
                    .into_iter()
                    .map(|variant| PublicVariantView {
                        id: variant.id,
                        size: variant.size,
                        color: variant.color,
                        price_minor: variant.price_minor.unwrap_or(product_price),
                    })
                    .collect(),
            }
        })
        .collect()
}

/// `GET /v1/store/products/{id}` — one active product, with no session check.
pub(crate) async fn get_public_product_route(
    State(state): State<AppState>,
    Path(product_id): Path<Uuid>,
) -> Response {
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let product = match tx.find_product(product_id).await {
        Ok(Some(row)) if row.active => row,
        Ok(_) => {
            let _ = tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load public product");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let variants = match tx.list_product_variants(product_id).await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load public product variants");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    let product_price = product.price_minor;
    let mut active_variants: Vec<ProductVariantRow> = variants
        .into_iter()
        .filter(|variant| variant.active)
        .collect();
    active_variants.sort_by_key(|variant| variant.id);

    (
        StatusCode::OK,
        Json(PublicProductView {
            id: product.id,
            vendor_id: product.vendor_id,
            title: product.title,
            currency: product.currency,
            price_minor: product.price_minor,
            variants: active_variants
                .into_iter()
                .map(|variant| PublicVariantView {
                    id: variant.id,
                    size: variant.size,
                    color: variant.color,
                    price_minor: variant.price_minor.unwrap_or(product_price),
                })
                .collect(),
        }),
    )
        .into_response()
}

/// `GET /v1/store/products/{id}/media` — public media list for one active product.
///
/// A missing or inactive product returns the same empty `404` as the public product read.
/// Rows stay in the catalog order: `created_at`, then `id`.
pub(crate) async fn list_public_media_route(
    State(state): State<AppState>,
    Path(product_id): Path<Uuid>,
) -> Response {
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.find_product(product_id).await {
        Ok(Some(row)) if row.active => {}
        Ok(_) => {
            let _ = tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load public media product");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let rows = match tx.list_product_media(product_id).await {
        Ok(rows) => rows,
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to list public media");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;
    let views: Vec<PublicMediaView> = rows.into_iter().map(PublicMediaView::from).collect();
    (StatusCode::OK, Json(views)).into_response()
}

/// `GET /v1/store/products/{id}/media/{media_id}/content` — stored bytes for one active product.
///
/// A missing or inactive product returns the same empty `404` as the public product read.
/// A missing file returns `404` and never invents bytes.
pub(crate) async fn get_public_media_content_route(
    State(state): State<AppState>,
    Path((product_id, media_id)): Path<(Uuid, Uuid)>,
) -> Response {
    let mut tx = match state.store().begin().await {
        Ok(tx) => tx,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match tx.find_product(product_id).await {
        Ok(Some(row)) if row.active => {}
        Ok(_) => {
            let _ = tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load public media product");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let media = match tx.find_product_media(product_id, media_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = tx.commit().await;
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(err) => {
            let _ = tx.rollback().await;
            tracing::error!(error = %err, "failed to load public media");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let _ = tx.commit().await;

    let root = match media_root(&state) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let Some(relative) = safe_relative_path(&media.storage_key) else {
        tracing::error!("stored media key is not a safe relative path");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let mut file = match tokio::fs::File::open(root.join(relative)).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::error!(media_id = %media_id, "stored media bytes are missing");
            return problem(StatusCode::NOT_FOUND, "media bytes are not available");
        }
        Err(err) => return io_failure(err),
    };
    let mut bytes = Vec::new();
    if let Err(err) = file.read_to_end(&mut bytes).await {
        return io_failure(err);
    }
    let Ok(content_type) = HeaderValue::from_str(&media.content_type) else {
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
