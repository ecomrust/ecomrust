# ecomrust

ecomrust is an open-source commerce kernel. This repository holds product code. Planning notes live in a separate hub.

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).

The official black mark and wordmark need a light background. Default SVG fill is black.

## Promotions and shipping quotes

Staff with `catalog.write` create a vendor promotion or shipping rate. Staff with `order.write` apply a promotion or quote shipping on a draft or pending order.

Order totals use `total = subtotal + tax + shipping - discount` in minor units. Manual tax stays on the subtotal before discount. Shipping quotes use kernel-held rates only. Replacing or placing a draft clears shipping when the stored quote currency no longer matches the order. Quote history stays on the order.

```
assets/brand/ecomrust-svg-black-logo.svg
```
