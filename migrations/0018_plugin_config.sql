-- Additive plugin configuration and a single active tax plugin.
-- Backwards-compatible: the previous release never names `config` and inserts still succeed
-- because the column has a default. The partial unique index only constrains kind = 'tax'.

ALTER TABLE installed_plugins
    ADD COLUMN IF NOT EXISTS config JSONB NOT NULL DEFAULT '{}'::jsonb;

CREATE UNIQUE INDEX IF NOT EXISTS installed_plugins_one_tax_idx
    ON installed_plugins (kind)
    WHERE kind = 'tax';
