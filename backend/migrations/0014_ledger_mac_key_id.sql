-- ---------------------------------------------------------------------------
-- 0014: Ledger MAC key-versioning (`key_id`) for zero-downtime secret
--       rotation (H-3).
-- ---------------------------------------------------------------------------
-- Adds `key_id` to `movements` and `balances` (defaulting to 1 for existing
-- rows) so `LEDGER_HMAC_SECRET` can be rotated without invalidating
-- verification of historical movements.

ALTER TABLE movements
    ADD COLUMN IF NOT EXISTS key_id SMALLINT NOT NULL DEFAULT 1;

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS key_id SMALLINT NOT NULL DEFAULT 1;
