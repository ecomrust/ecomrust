-- Phase 5: Commerce orders FSM and transactional outbox.

CREATE TABLE IF NOT EXISTS orders (
    id UUID PRIMARY KEY,
    vendor_id UUID NOT NULL,
    warehouse_id UUID NOT NULL REFERENCES catalog_warehouses(id) ON DELETE RESTRICT,
    product_id UUID NOT NULL REFERENCES products(id) ON DELETE RESTRICT,
    quantity BIGINT NOT NULL CHECK (quantity > 0),
    currency TEXT NOT NULL,
    subtotal_minor BIGINT NOT NULL CHECK (subtotal_minor >= 0),
    tax_minor BIGINT NOT NULL CHECK (tax_minor >= 0),
    total_minor BIGINT NOT NULL CHECK (total_minor >= 0),
    reservation_id UUID NOT NULL REFERENCES stock_reservations(id) ON DELETE RESTRICT,
    state TEXT NOT NULL CHECK (state IN ('pending', 'paid', 'fulfilled', 'cancelled')),
    payment_ref TEXT,
    fulfillment_ref TEXT,
    idempotency_key TEXT NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_orders_vendor ON orders (vendor_id, created_at DESC);

CREATE TABLE IF NOT EXISTS outbox_events (
    id UUID PRIMARY KEY,
    topic TEXT NOT NULL,
    payload JSONB NOT NULL,
    published_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_outbox_unpublished ON outbox_events (created_at ASC) WHERE published_at IS NULL;
