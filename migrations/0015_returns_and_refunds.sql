-- Additive return rows and a running refund total.
-- Sale totals stay on the order. Earlier migrations stay unchanged.

ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS refunded_minor BIGINT NOT NULL DEFAULT 0;

ALTER TABLE orders
    DROP CONSTRAINT IF EXISTS orders_refunded_minor_check;

ALTER TABLE orders
    ADD CONSTRAINT orders_refunded_minor_check
    CHECK (refunded_minor >= 0);

CREATE TABLE IF NOT EXISTS order_returns (
    id UUID PRIMARY KEY,
    order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
    line_id UUID NOT NULL REFERENCES order_lines(id),
    return_ref TEXT,
    refund_minor BIGINT NOT NULL DEFAULT 0,
    idempotency_key TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (refund_minor >= 0),
    UNIQUE (line_id),
    UNIQUE (order_id, idempotency_key)
);
