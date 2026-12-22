-- Phase 3: Durable installed plugin registry with capability consent records.

CREATE TABLE installed_plugins (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('payment', 'fulfillment', 'tax', 'auth')),
    abi_version TEXT NOT NULL,
    checksum_sha256 TEXT NOT NULL,
    entrypoint TEXT NOT NULL,
    granted_capabilities JSONB NOT NULL,
    consented_by UUID NOT NULL,
    installed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
