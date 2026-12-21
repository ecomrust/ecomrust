-- Phase 1 kernel metadata (additive). Keys are upserted through StorageTx::put_metadata.
-- Primary keys are UUIDv7-capable (uuid crate); timestamps use timestamptz.

CREATE TABLE IF NOT EXISTS kernel_metadata (
    id UUID PRIMARY KEY,
    key TEXT NOT NULL,
    value BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT kernel_metadata_key_unique UNIQUE (key)
);

CREATE INDEX IF NOT EXISTS kernel_metadata_key_idx ON kernel_metadata (key);
