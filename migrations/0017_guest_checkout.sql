-- Additive nullable guest email column for unauthenticated storefront checkout.
-- Backwards-compatible: previous release reads and inserts without naming guest_email succeed.

ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS guest_email TEXT;
