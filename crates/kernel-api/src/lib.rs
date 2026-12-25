//! HTTP API composition root for the ecomrust kernel.
//!
//! `GET /health`, `GET /v1/store/products`, `GET /v1/store/products/{id}`,
//! `GET /v1/store/products/{id}/media`,
//! `GET /v1/store/products/{id}/media/{media_id}/content`,
//! `POST /v1/store/checkout`, and `GET /v1/store/orders/{id}` stay public. Staff sign-in, the
//! session probe, and sign-out are `POST`, `GET`, and `DELETE` `/v1/session`.
//! Vendor and warehouse routes authorize the current grants before they read or
//! write. OpenAPI and `/metrics` stay out.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod admin;
mod catalog;
mod checkout;

pub use catalog::{
    DEFAULT_RESERVATION_TTL_SECONDS, MAX_RESERVATION_TTL_SECONDS, sweep_expired_reservations,
};
mod config;
mod drafts;
mod health;
mod media;
pub(crate) mod notify;
mod openapi;
mod orders;
mod payment;
mod plugins;
mod promotions;
mod razorpay;
mod session;
mod store;
mod tax;
mod webhooks;

pub use config::{Config, ConfigError, RazorpayConfig};
pub use health::{AppState, HealthStatus, health};
pub use notify::{DispatchReport, dispatch_outbox, run_outbox_worker};

use std::time::Duration;

use axum::Router;
use axum::routing::{delete, get, post, put};
use http::header::{AUTHORIZATION, COOKIE};
use http::{HeaderName, StatusCode};
use storage_postgres::PgStore;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

/// Maximum request body size accepted by the HTTP API (2 MiB).
const MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Maximum request handling timeout before returning `408 Request Timeout`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Builds the Axum router: public health, the public product list, product read, media list, media download, guest checkout, and guest order confirmation read, staff session, and scoped staff routes.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route(
            "/v1/session",
            post(session::login_route)
                .get(session::whoami)
                .delete(session::logout_route),
        )
        .route(
            "/v1/vendors",
            post(admin::create_vendor).get(admin::list_vendors),
        )
        .route("/v1/vendors/{id}", get(admin::get_vendor))
        .route("/v1/vendors/{id}/groups", post(admin::create_vendor_group))
        .route(
            "/v1/vendors/{id}/employees",
            post(admin::create_vendor_employee),
        )
        .route("/v1/warehouses", post(admin::create_warehouse))
        .route("/v1/warehouses/{id}", get(admin::get_warehouse))
        .route("/v1/warehouses/{id}/act", post(admin::act_warehouse))
        .route(
            "/v1/warehouses/{id}/employees",
            post(admin::create_warehouse_employee),
        )
        .route("/v1/users/{id}/roles", delete(admin::clear_roles))
        .route("/v1/plugins", get(plugins::list_plugins_route))
        .route("/v1/store/products", get(store::list_public_products_route))
        .route(
            "/v1/store/products/{id}",
            get(store::get_public_product_route),
        )
        .route(
            "/v1/store/products/{id}/media",
            get(store::list_public_media_route),
        )
        .route(
            "/v1/store/products/{id}/media/{media_id}/content",
            get(store::get_public_media_content_route),
        )
        .route(
            "/v1/store/checkout",
            post(checkout::place_guest_checkout_route),
        )
        .route(
            "/v1/store/payment-methods",
            get(razorpay::get_payment_methods_route),
        )
        .route(
            "/v1/store/orders/{id}",
            get(checkout::get_guest_order_route),
        )
        .route(
            "/v1/store/orders/{id}/payment/razorpay",
            post(razorpay::create_razorpay_order_route),
        )
        .route(
            "/v1/store/orders/{id}/payment/razorpay/confirm",
            post(razorpay::confirm_razorpay_payment_route),
        )
        .route(
            "/v1/webhooks/razorpay",
            post(razorpay::razorpay_webhook_route),
        )
        .route(
            "/v1/products",
            post(catalog::create_product_route).get(catalog::list_products_route),
        )
        .route("/v1/products/{id}", get(catalog::get_product_route))
        .route(
            "/v1/products/{id}/media",
            post(media::attach_media_route).get(media::list_media_route),
        )
        .route(
            "/v1/products/{id}/media/{media_id}",
            get(media::get_media_route),
        )
        .route(
            "/v1/products/{id}/media/{media_id}/content",
            get(media::get_media_content_route),
        )
        .route(
            "/v1/products/{id}/variants",
            get(catalog::list_product_variants_route),
        )
        .route(
            "/v1/catalog/warehouses",
            post(catalog::create_warehouse_route).get(catalog::list_warehouses_route),
        )
        .route(
            "/v1/inventory/{warehouse_id}/{product_id}",
            put(catalog::set_inventory_route).get(catalog::get_inventory_route),
        )
        .route("/v1/reservations", post(catalog::reserve_stock_route))
        .route(
            "/v1/reservations/{id}/release",
            post(catalog::release_reservation_route),
        )
        .route(
            "/v1/reservations/{id}/commit",
            post(catalog::commit_reservation_route),
        )
        .route(
            "/v1/orders",
            post(orders::create_order_route).get(orders::list_orders_route),
        )
        .route("/v1/order-drafts", post(drafts::create_draft_route))
        .route(
            "/v1/order-drafts/{id}",
            get(drafts::get_draft_route).put(drafts::replace_draft_route),
        )
        .route(
            "/v1/order-drafts/{id}/place",
            post(drafts::place_draft_route),
        )
        .route(
            "/v1/order-drafts/{id}/cancel",
            post(drafts::cancel_draft_route),
        )
        .route("/v1/promotions", post(promotions::create_promotion_route))
        .route(
            "/v1/orders/{id}/promotion",
            post(promotions::apply_promotion_route),
        )
        .route(
            "/v1/shipping-rates",
            post(promotions::create_shipping_rate_route),
        )
        .route(
            "/v1/orders/{id}/shipping-quote",
            post(promotions::quote_shipping_route),
        )
        .route("/v1/orders/{id}", get(orders::get_order_route))
        .route(
            "/v1/orders/{id}/authorize",
            post(orders::authorize_order_route),
        )
        .route("/v1/orders/{id}/capture", post(orders::capture_order_route))
        .route("/v1/orders/{id}/pay", post(orders::pay_order_route))
        .route("/v1/orders/{id}/fulfill", post(orders::fulfill_order_route))
        .route(
            "/v1/orders/{id}/fulfillments",
            post(orders::fulfill_lines_route),
        )
        .route("/v1/orders/{id}/returns", post(orders::return_line_route))
        .route("/v1/orders/{id}/cancel", post(orders::cancel_order_route))
        .route("/v1/outbox", get(orders::list_outbox_route))
        .route("/v1/audit", get(orders::list_audit_route))
        .route(
            "/v1/webhooks",
            post(webhooks::create_webhook_route).get(webhooks::list_webhooks_route),
        )
        .route(
            "/v1/webhooks/{id}/disable",
            post(webhooks::disable_webhook_route),
        )
        .route(
            "/v1/payments/sandbox",
            put(payment::put_sandbox_processor_route),
        )
        .route("/v1/plugins/seams", get(plugins::list_plugin_seams_route))
        .route("/v1/plugins/inspect", post(plugins::inspect_plugin_route))
        .route("/v1/plugins/install", post(plugins::install_plugin_route))
        .route("/v1/plugins/swap", post(plugins::swap_plugin_route))
        .route("/v1/plugins/{id}", delete(plugins::remove_plugin_route))
        .route(
            "/v1/plugins/{id}/config",
            get(plugins::get_plugin_config_route).put(plugins::put_plugin_config_route),
        )
        .merge(openapi::router())
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY_BYTES))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .layer(SetSensitiveRequestHeadersLayer::new(vec![
            AUTHORIZATION,
            COOKIE,
            HeaderName::from_static("x-ecom-bootstrap"),
            HeaderName::from_static("x-ecom-guest-email"),
            HeaderName::from_static("x-razorpay-signature"),
        ]))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Connects to Postgres from [`Config`] and builds the router.
///
/// # Errors
///
/// Returns when the store cannot be reached during startup. Missing
/// `DATABASE_URL` is rejected by [`Config::from_env`] before this is called.
pub async fn build_app(config: &Config) -> Result<Router, anyhow::Error> {
    let store = PgStore::connect(config.database_url())
        .await
        .map_err(|e| anyhow::anyhow!("store connect failed: {e}"))?;
    tokio::spawn(catalog::run_reservation_sweeper(store.clone()));
    tokio::spawn(notify::run_outbox_worker(store.clone()));
    Ok(router(
        AppState::new(store)
            .with_secure_session_cookie(config.session_cookie_secure())
            .with_bootstrap_token(config.bootstrap_token().map(str::to_owned))
            .with_media_dir(config.media_dir().map(std::path::Path::to_path_buf))
            .with_razorpay(config.razorpay().cloned()),
    ))
}

/// Connects using an explicit URL (integration tests).
///
/// # Errors
///
/// Propagates store connection failures. Empty URLs fail closed at the pool.
pub async fn build_app_from_url(url: &str) -> Result<Router, anyhow::Error> {
    let store = PgStore::connect(url)
        .await
        .map_err(|e| anyhow::anyhow!("store connect failed: {e}"))?;
    Ok(router(AppState::new(store)))
}
