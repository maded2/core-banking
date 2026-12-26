-- ---------------------------------------------------------------------------
-- 0017: Domain & operational spec completeness (DOM-01, DOM-03, DOM-04, DOM-05).
--
--  * DOM-01 (FR-422 / DR-18): `tenants.require_funding_route` enables strict
--    fail-closed funding-route gating when no `funding_positions` row exists.
--  * DOM-05 (DR-14 / FR-211): per-currency `balances.debit_policy`
--    ('transient_only' at launch), `negative_cause`, and `negative_since`.
--  * DOM-04 (DR-16 Rule 4 / BR-05): explicit `interest_postings.rounding_residue`
--    and named-party `rounding_attributed_to`.
--  * DOM-03 (TR-24): DB-backed `command_dead_letters` operator queue with age,
--    retry count, ownership, resolution state, and fail-closed tenant RLS.
-- ---------------------------------------------------------------------------

-- DOM-01: tenant opt-in fail-closed funding route enforcement.
ALTER TABLE tenants
    ADD COLUMN IF NOT EXISTS require_funding_route BOOLEAN NOT NULL DEFAULT false;

-- DOM-05 (DR-14): per-currency debit policy + negative-balance cause & age.
ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS debit_policy TEXT NOT NULL DEFAULT 'transient_only'
        CHECK (debit_policy IN ('transient_only'));

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS negative_cause TEXT;

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS negative_since TIMESTAMPTZ;

-- DOM-04 (DR-16 Rule 4 / BR-05): attributed rounding residue on capitalisation.
ALTER TABLE interest_postings
    ADD COLUMN IF NOT EXISTS rounding_residue NUMERIC(30, 18) NOT NULL DEFAULT 0;

ALTER TABLE interest_postings
    ADD COLUMN IF NOT EXISTS rounding_attributed_to TEXT NOT NULL
        DEFAULT 'bank_interest_rounding_account';

-- DOM-03 (TR-24): dead-letter / stuck command operator queue.
CREATE TABLE IF NOT EXISTS command_dead_letters (
    id              UUID PRIMARY KEY,
    command_id      UUID NOT NULL,
    tenant_key      TEXT NOT NULL REFERENCES tenants(tenant_key),
    account_id      UUID,
    idempotency_key TEXT NOT NULL,
    topic           TEXT NOT NULL,
    command_type    TEXT NOT NULL,
    payload         JSONB NOT NULL,
    error_reason    TEXT NOT NULL,
    retry_count     INT NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'acknowledged', 'resolved')),
    owner           TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    resolved_at     TIMESTAMPTZ,
    resolved_by     TEXT,
    resolution_note TEXT,
    UNIQUE (tenant_key, command_id)
);

CREATE INDEX IF NOT EXISTS command_dead_letters_queue_idx
    ON command_dead_letters (tenant_key, status, created_at ASC, id DESC);

ALTER TABLE command_dead_letters ENABLE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS command_dead_letters_tenant_isolation ON command_dead_letters;
CREATE POLICY command_dead_letters_tenant_isolation ON command_dead_letters
    USING (
        tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
    )
    WITH CHECK (
        tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
    );
