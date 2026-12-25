-- Additive payment provider binding, inbound webhook dedupe, and staged refund intents.
-- Strictly backwards-compatible: earlier releases select explicit column lists and never
-- reference the new nullable columns or tables.

ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS payment_provider TEXT,
    ADD COLUMN IF NOT EXISTS provider_order_id TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_orders_provider_order_id
    ON orders (payment_provider, provider_order_id)
    WHERE provider_order_id IS NOT NULL;

ALTER TABLE order_returns
    ADD COLUMN IF NOT EXISTS refund_ref TEXT;

CREATE TABLE IF NOT EXISTS inbound_webhook_events (
    id UUID PRIMARY KEY,
    provider TEXT NOT NULL,
    event_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    order_id UUID REFERENCES orders(id) ON DELETE SET NULL,
    provider_payment_id TEXT,
    payload_sha256 TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('received', 'processed', 'ignored', 'mismatch')),
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    processed_at TIMESTAMPTZ,
    UNIQUE (provider, event_id)
);

CREATE INDEX IF NOT EXISTS idx_inbound_webhook_events_order
    ON inbound_webhook_events (order_id)
    WHERE order_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS payment_refund_intents (
    id UUID PRIMARY KEY,
    order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
    line_id UUID NOT NULL REFERENCES order_lines(id),
    provider TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    amount_minor BIGINT NOT NULL CHECK (amount_minor > 0),
    status TEXT NOT NULL CHECK (status IN ('pending', 'succeeded', 'failed')),
    refund_ref TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (order_id, idempotency_key)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_payment_refund_intents_active_line
    ON payment_refund_intents (line_id)
    WHERE status IN ('pending', 'succeeded');
