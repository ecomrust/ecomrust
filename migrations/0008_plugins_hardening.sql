-- Phase 3 hardening: persist verified Wasm artifact bytes, enforce checksum/capability
-- integrity, and bind consented_by to staff users.

ALTER TABLE installed_plugins
    ADD COLUMN IF NOT EXISTS artifact_bytes BYTEA NOT NULL DEFAULT '\x'::bytea;

ALTER TABLE installed_plugins
    ADD CONSTRAINT installed_plugins_checksum_hex_check
    CHECK (checksum_sha256 ~ '^[0-9a-f]{64}$');

ALTER TABLE installed_plugins
    ADD CONSTRAINT installed_plugins_granted_caps_array_check
    CHECK (jsonb_typeof(granted_capabilities) = 'array');

ALTER TABLE installed_plugins
    ADD CONSTRAINT installed_plugins_consented_by_fk
    FOREIGN KEY (consented_by) REFERENCES users(id);
