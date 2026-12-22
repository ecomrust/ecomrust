-- Catalog hardening: durable size/color product variants and strict ISO-4217 currency check.

CREATE TABLE IF NOT EXISTS product_variants (
    id UUID PRIMARY KEY,
    product_id UUID NOT NULL REFERENCES products(id) ON DELETE CASCADE,
    sku TEXT NOT NULL UNIQUE,
    size TEXT NOT NULL,
    color TEXT NOT NULL,
    price_minor BIGINT,
    active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT product_variants_sku_nonempty CHECK (length(trim(sku)) > 0),
    CONSTRAINT product_variants_size_nonempty CHECK (length(trim(size)) > 0),
    CONSTRAINT product_variants_color_nonempty CHECK (length(trim(color)) > 0),
    CONSTRAINT product_variants_price_nonneg CHECK (price_minor IS NULL OR price_minor >= 0),
    UNIQUE (product_id, size, color)
);

CREATE INDEX IF NOT EXISTS product_variants_product_idx
    ON product_variants (product_id);

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint WHERE conname = 'products_currency_iso'
    ) THEN
        ALTER TABLE products
            ADD CONSTRAINT products_currency_iso CHECK (currency ~ '^[A-Z]{3}$');
    END IF;
END $$;
