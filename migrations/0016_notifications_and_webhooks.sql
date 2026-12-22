-- Outbox claim lease for the notification dispatcher.
-- Later statements in this unreleased migration add webhook tables.

ALTER TABLE outbox_events
    ADD COLUMN IF NOT EXISTS claimed_until TIMESTAMPTZ;
