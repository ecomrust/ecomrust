-- Outbox claim lease for the notification dispatcher.
-- Later statements in this unreleased migration add webhook tables.

ALTER TABLE outbox_events
    ADD COLUMN IF NOT EXISTS claimed_until TIMESTAMPTZ;

CREATE TABLE IF NOT EXISTS webhook_endpoints (
    id UUID PRIMARY KEY,
    url TEXT NOT NULL,
    secret TEXT NOT NULL,
    disabled BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE installed_plugins DROP CONSTRAINT IF EXISTS installed_plugins_kind_check;
ALTER TABLE installed_plugins
    ADD CONSTRAINT installed_plugins_kind_check
    CHECK (kind IN ('payment', 'fulfillment', 'tax', 'auth', 'notification'));

CREATE TABLE IF NOT EXISTS webhook_deliveries (
    id UUID PRIMARY KEY,
    endpoint_id UUID NOT NULL REFERENCES webhook_endpoints(id) ON DELETE RESTRICT,
    event_id UUID NOT NULL REFERENCES outbox_events(id) ON DELETE RESTRICT,
    attempt INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    status TEXT NOT NULL CHECK (status IN ('pending', 'delivered', 'failed')),
    last_http_status INTEGER,
    next_retry_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (endpoint_id, event_id)
);
