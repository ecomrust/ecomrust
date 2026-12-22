-- Additive idempotency key for product media attach.
ALTER TABLE product_media
    ADD COLUMN IF NOT EXISTS idempotency_key TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS product_media_product_idempotency_key_unique
    ON product_media (product_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
