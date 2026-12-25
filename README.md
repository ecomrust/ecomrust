# ecomrust

ecomrust is an open-source commerce kernel. This repository holds product code. Planning notes live in a separate hub.

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).

The official black mark and wordmark need a light background. Default SVG fill is black.

## Promotions and shipping quotes

Staff with `catalog.write` create a vendor promotion or shipping rate. Staff with `order.write` apply a promotion or quote shipping on a draft or pending order.

Order totals use `total = subtotal + tax + shipping - discount` in minor units. Manual tax stays on the subtotal before discount. Shipping quotes use kernel-held rates only. Replacing or placing a draft clears shipping when the stored quote currency no longer matches the order. Quote history stays on the order.

## Split fulfillment

Staff with `order.write` fulfill selected lines with `POST /v1/orders/{id}/fulfillments`. The body requires `fulfillment_ref`, `line_ids`, and `idempotency_key`. Warehouse staff may fulfill only lines in their warehouse binding. A warehouse fulfillment response includes only lines in that binding. Replaying a fulfillment key returns the order only when the caller may fulfill those lines. The order stays paid while any line is open. POST /v1/orders/{id}/fulfill still closes every still-open line. Fulfillment does not move stock. Order reads include each line's `fulfillment_state`, `fulfillment_ref`, and `fulfilled_at`.

## Returns and refunds

Staff with `order.write` return one paid or fulfilled line with `POST /v1/orders/{id}/returns`. The body requires `line_id` and `idempotency_key`. Optional `refund_minor` is recorded on the order and must not push `refunded_minor` above `total_minor`. The kernel restocks the line quantity. A recorded refund calls an installed payment plugin. With no payment plugin the kernel records the refund without a processor. Sale totals stay unchanged. Warehouse staff may return only lines in their warehouse binding. Order reads include `refunded_minor` and `returns`.

## Notifications and webhooks

Order requests append lifecycle events to the outbox and return without waiting for a notifier or a subscriber. A worker claims those rows, writes a log notification, and may call an installed notification plugin. Headquarters register a webhook with `POST /v1/webhooks`. The create response returns the signing secret once. Later reads omit it.

Each delivery is signed with HMAC-SHA256 over `timestamp + "." + raw body`. Subscribers read `X-Ecom-Timestamp` and `X-Ecom-Signature`. Delivery is at-least-once. A failed delivery retries with stored backoff and does not fail the order request.

## Sandbox payment plugin

Manual payment stays the default when no payment plugin is installed. Headquarters store the sandbox processor origin with `PUT /v1/payments/sandbox`. An installed payment plugin needs an explicit `http_outbound` grant. The host then calls `POST /authorize`, `POST /capture`, or `POST /refund` on that origin before authorize, capture, pay, or a recorded refund commits. The plugin does not open a socket. A processor failure leaves the order unchanged. Tests use a local fake and no live merchant credentials.

## Shopper

Shoppers read the public catalog with no staff session. The four reads are `GET /v1/store/products`, `GET /v1/store/products/{id}`, `GET /v1/store/products/{id}/media`, and `GET /v1/store/products/{id}/media/{media_id}/content`.

A public product includes `id`, `vendor_id`, `title`, `currency`, `price_minor`, and `variants`. A public variant includes `id`, `size`, `color`, and `price_minor`. Variant `price_minor` is the effective price. A public media item includes `id`, `product_id`, `content_type`, `byte_size`, and `created_at`.

An inactive or missing product returns 404. A media download returns stored bytes only when the file is a regular file inside the media directory. Staff `/v1/products` routes still require a session. `GET /v1/store/products` supports optional `q` (case-insensitive search over product title and active variant size/color, never SKU), `currency`, `min_price`, `max_price` (minor units), `sort` (`title`, `price_asc`, `price_desc`), `limit` (`1..=100`), and `offset` (`>= 0`) query parameters, returning 400 on invalid inputs.

Shoppers place a guest order with `POST /v1/store/checkout`, needing no staff session. The JSON body sends `email`, `idempotency_key`, and `lines` (`product_id`, `quantity`, optional `variant_id`), and never a `warehouse_id`: the kernel chooses a covering warehouse owned by the cart's vendor. Mixed-vendor or mixed-currency carts are rejected with 422. A new checkout returns 201 with one pending order and every line reserved atomically; repeating the same `idempotency_key` and email returns 200 with the original order without reserving stock again.

Shoppers read a placed guest order with `GET /v1/store/orders/{id}` and the matching shopper email in the `x-ecom-guest-email` header (no staff session). Missing, mismatched, staff, or unknown reads return 404. Staff order reads (`GET /v1/orders` and `GET /v1/orders/{id}`) include `guest_email` on guest orders and still require a staff session.

## Tax plugins and India GST

When no `tax` plugin is installed, the kernel uses its built-in manual fallback (`tax_minor = subtotal * tax_bps / 10_000`) and stores zeroed per-line snapshots.

Headquarters can install at most one ABI v2 `tax` plugin (`POST /v1/plugins/install` or `POST /v1/plugins/swap`) with zero capabilities and zero host imports, and configure it via `GET`/`PUT /v1/plugins/{id}/config` (or `ecomrust plugin config get|set`). The plugin's `ecomrust_validate_config` export validates the JSON document inside the Wasmtime sandbox before persistence, and only a SHA-256 digest is recorded in the audit log.

When a `tax` plugin is active, order discounts are allocated across lines using largest-remainder integer arithmetic before tax is computed via `ecomrust_calculate_tax`. Per-line tax snapshots (`discount_minor`, `tax_minor`, `cgst_minor`, `sgst_minor`, `utgst_minor`, `igst_minor`, `hsn_code`, `tax_rate_bps`, `tax_provider`) are persisted on `order_lines`, and returns default their refund from the stored snapshot without re-invoking the plugin. Validation failures from the plugin return `422` and runtime failures return `502`, rolling back stock reservations atomically.

An example zero-capability India GST plugin lives in `plugins/gst-india/` (excluded from `default-members`):

```bash
rustup target add wasm32-unknown-unknown
cargo build -p gst-india --target wasm32-unknown-unknown --release
```

It ships no built-in tax rates; operators supply `hsn_rates` (basis points) and `union_territories_without_legislature` (two-digit state codes) through `/v1/plugins/ecomrust.tax.india-gst/config`. Warehouses carry an optional `state_code`, products carry an optional `tax_code` (HSN/SAC), and checkout/order requests accept an optional `ship_to_state_code`.

### Razorpay test-mode payment plugin

The optional thin payment plugin in `plugins/razorpay` registers `id = "razorpay"` (`kind = "payment"`, `http_outbound` consent) while the kernel host performs outbound HTTP calls and constant-time HMAC-SHA256 signature verification using environment secrets (`RAZORPAY_KEY_ID`, `RAZORPAY_KEY_SECRET`, `RAZORPAY_WEBHOOK_SECRET`; `rzp_test_` only, `rzp_live_` is refused at boot). Endpoints:

- `POST /v1/store/orders/{id}/payment/razorpay` — idempotently creates a Razorpay order for the exact `total_minor` paise (`INR` only, `>= 100` paise).
- `POST /v1/store/orders/{id}/payment/razorpay/confirm` — verifies checkout signature and captured payment amount/currency, then marks the order `paid` once.
- `POST /v1/webhooks/razorpay` — verifies raw-body `X-Razorpay-Signature` and deduplicates by `X-Razorpay-Event-Id`.
- `POST /v1/orders/{id}/returns` — stages `payment_refund_intents` before calling Razorpay refunds with an explicit integer `amount`, releasing the cap claim on failure.

## Self-hosting with Docker Compose

Copy `.env.example` to `.env` and set `POSTGRES_PASSWORD` (never commit `.env`):

```bash
cp .env.example .env
docker compose up --build
```

This runs PostgreSQL 18.7 (`ecomrust_pgdata`), executes `ecomrust migrate` once, starts `kernel-api` on `127.0.0.1:8080` with persistent media storage (`ecomrust_media`), and starts the outbox `worker`. The built `gst_india.wasm` plugin is bundled inside the image at `/usr/local/share/ecomrust/plugins/gst_india.wasm`.

To run the full stack together when the sibling `../admin` and `../storefront` repositories are cloned alongside `ecomrust/`:

```bash
docker compose --profile fullstack up --build
```

Admin listens on `http://127.0.0.1:3000` and Storefront on `http://127.0.0.1:3001`, both talking to `http://kernel-api:8080` over the internal Compose network.

```
assets/brand/ecomrust-svg-black-logo.svg
```
