-- Additive promotions, kernel-held shipping rates, quote history, and order money columns.
-- Existing order totals are not rewritten. New money columns default to zero.

CREATE TABLE IF NOT EXISTS promotions (
    id UUID PRIMARY KEY,
    vendor_id UUID NOT NULL,
    code TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('fixed', 'percent_bps')),
    value BIGINT NOT NULL CHECK (value > 0),
    active BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (vendor_id, code)
);

CREATE TABLE IF NOT EXISTS shipping_rates (
    id UUID PRIMARY KEY,
    vendor_id UUID NOT NULL,
    method_code TEXT NOT NULL,
    amount_minor BIGINT NOT NULL CHECK (amount_minor >= 0),
    currency TEXT NOT NULL,
    active BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (vendor_id, method_code)
);

CREATE TABLE IF NOT EXISTS shipping_quotes (
    id UUID PRIMARY KEY,
    order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
    method_code TEXT NOT NULL,
    amount_minor BIGINT NOT NULL CHECK (amount_minor >= 0),
    currency TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_shipping_quotes_order ON shipping_quotes (order_id, created_at ASC);

ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS promotion_id UUID REFERENCES promotions(id) ON DELETE RESTRICT,
    ADD COLUMN IF NOT EXISTS discount_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS shipping_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS shipping_quote_id UUID REFERENCES shipping_quotes(id) ON DELETE RESTRICT;

ALTER TABLE orders
    DROP CONSTRAINT IF EXISTS orders_discount_minor_nonnegative;

ALTER TABLE orders
    ADD CONSTRAINT orders_discount_minor_nonnegative CHECK (discount_minor >= 0);

ALTER TABLE orders
    DROP CONSTRAINT IF EXISTS orders_shipping_minor_nonnegative;

ALTER TABLE orders
    ADD CONSTRAINT orders_shipping_minor_nonnegative CHECK (shipping_minor >= 0);
