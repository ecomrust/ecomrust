-- Additive tax seam columns for warehouse origin state, product HSN/tax code,
-- order ship-to state / provider, and per-line tax snapshots.
-- Backwards-compatible: previous releases ignore the new columns; existing rows
-- default to NULL / 0 (manual-path semantics).

ALTER TABLE catalog_warehouses
    ADD COLUMN IF NOT EXISTS state_code TEXT;

ALTER TABLE products
    ADD COLUMN IF NOT EXISTS tax_code TEXT;

ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS ship_to_state_code TEXT,
    ADD COLUMN IF NOT EXISTS tax_provider TEXT;

ALTER TABLE order_lines
    ADD COLUMN IF NOT EXISTS discount_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS tax_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS cgst_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS sgst_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS utgst_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS igst_minor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS hsn_code TEXT,
    ADD COLUMN IF NOT EXISTS tax_rate_bps INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS tax_provider TEXT;
