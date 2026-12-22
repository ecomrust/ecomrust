-- Hardens orders with separate authorize/capture state, country-neutral tax lines,
-- and per-action idempotency keys.

ALTER TABLE orders
    DROP CONSTRAINT IF EXISTS orders_state_check;

ALTER TABLE orders
    ADD CONSTRAINT orders_state_check
    CHECK (state IN ('pending', 'authorized', 'paid', 'fulfilled', 'cancelled'));

ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS tax_lines JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN IF NOT EXISTS authorize_idempotency_key TEXT,
    ADD COLUMN IF NOT EXISTS pay_idempotency_key TEXT,
    ADD COLUMN IF NOT EXISTS fulfill_idempotency_key TEXT;
