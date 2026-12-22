-- Additive per-line fulfillment state and a key-to-line-set record.
-- Earlier order money columns and orders.fulfill_idempotency_key stay as they are.

ALTER TABLE order_lines
    ADD COLUMN IF NOT EXISTS fulfillment_state TEXT NOT NULL DEFAULT 'open',
    ADD COLUMN IF NOT EXISTS fulfillment_ref TEXT,
    ADD COLUMN IF NOT EXISTS fulfilled_at TIMESTAMPTZ;

ALTER TABLE order_lines
    DROP CONSTRAINT IF EXISTS order_lines_fulfillment_state_check;

ALTER TABLE order_lines
    ADD CONSTRAINT order_lines_fulfillment_state_check
    CHECK (fulfillment_state IN ('open', 'fulfilled', 'cancelled'));

UPDATE order_lines
SET fulfillment_state = 'fulfilled',
    fulfillment_ref = orders.fulfillment_ref,
    fulfilled_at = orders.updated_at
FROM orders
WHERE order_lines.order_id = orders.id
  AND orders.state = 'fulfilled';

CREATE TABLE IF NOT EXISTS order_fulfillments (
    order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
    idempotency_key TEXT NOT NULL,
    line_ids UUID[] NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (order_id, idempotency_key)
);
