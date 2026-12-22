-- Reservations carry a deadline so an abandoned checkout releases its stock
-- after a process restart, not only when a request is made.
ALTER TABLE stock_reservations
    ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ NOT NULL DEFAULT (now() + interval '15 minutes');

CREATE INDEX IF NOT EXISTS stock_reservations_active_expiry_idx
    ON stock_reservations (expires_at)
    WHERE status = 'active';
