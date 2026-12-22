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

Staff with `order.write` return one paid or fulfilled line with `POST /v1/orders/{id}/returns`. The body requires `line_id` and `idempotency_key`. Optional `refund_minor` is recorded on the order and must not push `refunded_minor` above `total_minor`. The kernel restocks the line quantity and does not call a processor. Sale totals stay unchanged. Warehouse staff may return only lines in their warehouse binding. Order reads include `refunded_minor` and `returns`.

```
assets/brand/ecomrust-svg-black-logo.svg
```
