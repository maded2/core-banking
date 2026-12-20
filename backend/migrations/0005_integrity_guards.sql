-- R12: database-enforced uniqueness for carried holds — one hold per
-- (batch, source account, currency). A concurrent duplicate staging race
-- previously both passed the in-Rust pre-check and inserted two rows.
CREATE UNIQUE INDEX IF NOT EXISTS migration_open_items_hold_unique_idx
    ON migration_open_items (batch_id, source_account_id, (payload->>'currency'))
    WHERE kind = 'hold';
