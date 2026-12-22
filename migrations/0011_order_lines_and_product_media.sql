-- Order lines, draft orders, and product media metadata.
-- Legacy single-line scalars on orders stay as a one-line compatibility projection.

ALTER TABLE orders
    DROP CONSTRAINT IF EXISTS orders_state_check;

ALTER TABLE orders
    ADD CONSTRAINT orders_state_check
    CHECK (state IN ('draft', 'pending', 'authorized', 'paid', 'fulfilled', 'cancelled'));

ALTER TABLE orders
    ALTER COLUMN warehouse_id DROP NOT NULL,
    ALTER COLUMN product_id DROP NOT NULL,
    ALTER COLUMN quantity DROP NOT NULL,
    ALTER COLUMN reservation_id DROP NOT NULL;

ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS tax_bps INTEGER NOT NULL DEFAULT 1000,
    ADD COLUMN IF NOT EXISTS place_idempotency_key TEXT;

ALTER TABLE orders
    DROP CONSTRAINT IF EXISTS orders_tax_bps_range;

ALTER TABLE orders
    ADD CONSTRAINT orders_tax_bps_range CHECK (tax_bps BETWEEN 0 AND 10000);

CREATE UNIQUE INDEX IF NOT EXISTS orders_place_idempotency_key_unique
    ON orders (place_idempotency_key)
    WHERE place_idempotency_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS order_lines (
    id UUID PRIMARY KEY,
    order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
    product_id UUID NOT NULL REFERENCES products(id) ON DELETE RESTRICT,
    variant_id UUID REFERENCES product_variants(id) ON DELETE RESTRICT,
    warehouse_id UUID NOT NULL REFERENCES catalog_warehouses(id) ON DELETE RESTRICT,
    quantity BIGINT NOT NULL CHECK (quantity > 0),
    unit_price_minor BIGINT NOT NULL CHECK (unit_price_minor >= 0),
    line_subtotal_minor BIGINT NOT NULL CHECK (line_subtotal_minor >= 0),
    reservation_id UUID REFERENCES stock_reservations(id) ON DELETE RESTRICT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS order_lines_order_idx ON order_lines (order_id);
CREATE INDEX IF NOT EXISTS order_lines_reservation_idx ON order_lines (reservation_id);

-- Backfill: every existing order becomes exactly one line copied from its scalars.
INSERT INTO order_lines (
    id, order_id, product_id, variant_id, warehouse_id, quantity,
    unit_price_minor, line_subtotal_minor, reservation_id, created_at
)
SELECT
    gen_random_uuid(),
    o.id,
    o.product_id,
    NULL,
    o.warehouse_id,
    o.quantity,
    CASE WHEN o.quantity > 0 THEN o.subtotal_minor / o.quantity ELSE 0 END,
    o.subtotal_minor,
    o.reservation_id,
    o.created_at
FROM orders o
WHERE o.product_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM order_lines l WHERE l.order_id = o.id);

CREATE TABLE IF NOT EXISTS product_media (
    id UUID PRIMARY KEY,
    product_id UUID NOT NULL REFERENCES products(id) ON DELETE RESTRICT,
    content_type TEXT NOT NULL CHECK (length(trim(content_type)) > 0),
    byte_size BIGINT NOT NULL CHECK (byte_size >= 0),
    checksum TEXT NOT NULL CHECK (checksum ~ '^[0-9a-f]{64}$'),
    storage_key TEXT NOT NULL UNIQUE CHECK (length(trim(storage_key)) > 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS product_media_product_idx ON product_media (product_id, created_at);
