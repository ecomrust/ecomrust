-- Staff identity, sessions, roles, and scope.
-- Additive tables only. No seed rows. kernel_metadata and audit_events stay as they are.

CREATE TABLE IF NOT EXISTS users (
    id UUID PRIMARY KEY,
    email TEXT NOT NULL,
    password_phc TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT users_status_check CHECK (status IN ('active', 'disabled'))
);

CREATE UNIQUE INDEX IF NOT EXISTS users_email_lower_idx ON users (lower(email));

CREATE TABLE IF NOT EXISTS sessions (
    id UUID PRIMARY KEY,
    token_hash BYTEA NOT NULL UNIQUE,
    user_id UUID NOT NULL REFERENCES users (id),
    expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ
);

CREATE TABLE IF NOT EXISTS roles (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS role_permissions (
    role_id UUID NOT NULL REFERENCES roles (id),
    permission_key TEXT NOT NULL,
    PRIMARY KEY (role_id, permission_key)
);

CREATE TABLE IF NOT EXISTS user_roles (
    user_id UUID NOT NULL REFERENCES users (id),
    role_id UUID NOT NULL REFERENCES roles (id),
    PRIMARY KEY (user_id, role_id)
);

CREATE TABLE IF NOT EXISTS brands (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS vendors (
    id UUID PRIMARY KEY,
    brand_id UUID NOT NULL REFERENCES brands (id),
    name TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS vendor_groups (
    id UUID PRIMARY KEY,
    vendor_id UUID NOT NULL REFERENCES vendors (id),
    name TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS warehouses (
    id UUID PRIMARY KEY,
    vendor_id UUID NOT NULL REFERENCES vendors (id),
    name TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS user_hq_scope (
    user_id UUID PRIMARY KEY REFERENCES users (id)
);

CREATE TABLE IF NOT EXISTS user_vendor_scope (
    user_id UUID NOT NULL REFERENCES users (id),
    vendor_id UUID NOT NULL REFERENCES vendors (id),
    PRIMARY KEY (user_id, vendor_id)
);

CREATE TABLE IF NOT EXISTS user_warehouse_scope (
    user_id UUID NOT NULL REFERENCES users (id),
    warehouse_id UUID NOT NULL REFERENCES warehouses (id),
    PRIMARY KEY (user_id, warehouse_id)
);
