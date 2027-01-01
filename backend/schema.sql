-- Core banking schema.
-- Each test run applies this file inside its own isolated Postgres schema
-- (see backend/tests/common/mod.rs); production applies it to the ledger DB.
--
-- Ground rules from the requirements baseline:
--   * TR-13 / FR-901 / FR-902: money-moving state is append-only.
--     `movements` and `audit_log` may be inserted but never updated or
--     deleted — enforced by triggers below, not by convention.
--   * BR-01: every movement carries currency, amount, value date, booking date.
--   * DR-01: one account identity, N per-currency balances.

-- ---------------------------------------------------------------------------
-- Tenancy (US-901, Epic 9). FR-1008/DR-07: product configuration is
-- tenant-scoped — one tenant's rates, currencies, limits and disclosures
-- never apply to another. The platform is the implicit tenant; every
-- configuration table defaults to it, so tenancy is additive isolation,
-- never a retrofit risk.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS tenants (
    tenant_key  TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    -- Q-29 (negotiable): the jurisdictions this tenant operates in —
    -- configurable per tenant; composition semantics land with Q-29's
    -- answer (R-09).
    jurisdiction_scope JSONB NOT NULL DEFAULT '[]',
    status      TEXT NOT NULL DEFAULT 'active'
                CHECK (status IN ('active', 'suspended')),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor       TEXT NOT NULL
);

INSERT INTO tenants (tenant_key, name, actor)
VALUES ('platform', 'Platform', 'system')
ON CONFLICT (tenant_key) DO NOTHING;

-- FR-1009: disclosure text is per tenant and per jurisdiction, versioned
-- with the product. Versions are append-only rows — never edited.
CREATE TABLE IF NOT EXISTS tenant_disclosures (
    id              UUID PRIMARY KEY,
    tenant_key      TEXT NOT NULL REFERENCES tenants(tenant_key),
    -- Versioned with the product: NULL product_code is the tenant-wide
    -- disclosure; a product_code ties the text to that product.
    product_code    TEXT,
    doc_type        TEXT NOT NULL,
    jurisdiction    TEXT,
    version         INT NOT NULL CHECK (version > 0),
    text            TEXT NOT NULL,
    effective_from  DATE NOT NULL,
    effective_to    DATE,
    actor           TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (true)
);

-- FR-1009: each product and jurisdiction carries its own version 1.
CREATE UNIQUE INDEX IF NOT EXISTS tenant_disclosures_version_idx
    ON tenant_disclosures (tenant_key, doc_type, (coalesce(product_code, '')),
                           (coalesce(jurisdiction, '')), version);

-- ---------------------------------------------------------------------------
-- Change authority (US-902, Epic 9).
--
-- Q-31 (negotiable) — who may change rates, fees and limits, per tenant,
-- with what approval: automatic passthrough, single approver,
-- maker-checker, or committee quorum. NFR-15: changes are effective-dated
-- and reversible without corrupting history — a correction is a new row,
-- never an edit, so nothing is retroactive (FR-1002). FR-901: every step
-- is recorded who/what/when/why. Until a tenant chooses, changes pass
-- through automatically — audited, never silent.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS tenant_change_authority (
    tenant_key  TEXT PRIMARY KEY REFERENCES tenants(tenant_key),
    mode        TEXT NOT NULL
                CHECK (mode IN ('automatic', 'single', 'maker_checker', 'committee')),
    rules       JSONB NOT NULL DEFAULT '{}',
    actor       TEXT NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS tenant_change_requests (
    id            UUID PRIMARY KEY,
    tenant_key    TEXT NOT NULL REFERENCES tenants(tenant_key),
    change_class  TEXT NOT NULL
                  CHECK (change_class IN ('interest_terms', 'customer_limit', 'disclosure')),
    payload       JSONB NOT NULL,
    maker         TEXT NOT NULL,
    why           TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('pending', 'applied', 'rejected')),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_at    TIMESTAMPTZ,
    decided_by    TEXT,
    reject_reason TEXT,
    applied_at    TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS tenant_change_requests_tenant_idx
    ON tenant_change_requests (tenant_key, status);

CREATE TABLE IF NOT EXISTS tenant_change_approvals (
    id          UUID PRIMARY KEY,
    request_id  UUID NOT NULL REFERENCES tenant_change_requests(id),
    approver    TEXT NOT NULL,
    approved_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (request_id, approver)
);

-- ---------------------------------------------------------------------------
-- Accounts and ownership (US-001, FR-101..FR-107)
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS products (
    id              UUID PRIMARY KEY,
    -- FR-1008: the product belongs to a tenant; the platform's products
    -- are the default.
    tenant_key      TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    code            TEXT NOT NULL,          -- e.g. 'CURRENT', 'SAVINGS'
    name            TEXT NOT NULL,
    -- Interest behaviour is determined by the account type (FR-102).
    pays_interest   BOOLEAN NOT NULL DEFAULT FALSE,
    -- Currencies this product may hold. Closed by default (FR-204):
    -- an empty list means nothing is eligible.
    eligible_currencies TEXT[] NOT NULL DEFAULT '{}',
    -- Fee schedule and minimum-balance conditions, disclosed before
    -- commitment (FR-1003, J-1). JSON for now; structured later.
    fee_schedule    JSONB NOT NULL DEFAULT '{}',
    min_balance     JSONB NOT NULL DEFAULT '{}',
    -- FR-1008: the code is unique within a tenant — two tenants may each
    -- offer their own 'SAVINGS'.
    UNIQUE (tenant_key, code)
);

CREATE TABLE IF NOT EXISTS accounts (
    id              UUID PRIMARY KEY,
    -- Identifier counterparties can use (FR-1003, US-001).
    identifier      TEXT NOT NULL UNIQUE,
    product_id      UUID NOT NULL REFERENCES products(id),
    -- Exactly one account type, via its product (FR-102).
    -- Lifecycle states (FR-107): open | frozen | dormant | closed.
    status          TEXT NOT NULL DEFAULT 'open'
                    CHECK (status IN ('open', 'frozen', 'dormant', 'closed')),
    -- FR-106: joint-account operating instructions, enforced on every
    -- movement. 'any' — one holder may act; 'all' — money out moves only
    -- through the approval rail (a second holder must approve).
    operating_instructions TEXT NOT NULL DEFAULT 'any'
                    CHECK (operating_instructions IN ('any', 'all')),
    -- FR-1005: when dormancy took effect (US-702); NULL unless dormant.
    dormant_since     DATE,
    -- FR-1005: reactivation restarts the dormancy episode clock.
    reactivated_on    DATE,
    opened_on       DATE NOT NULL,
    -- Terms snapshot in force at opening, reproducible later (FR-109).
    terms_snapshot  JSONB NOT NULL DEFAULT '{}'
);

-- FR-502 / DR-02: an ownership relationship is an evidence standard, not a
-- data field — corroborated by registry verification, timestamped and
-- versioned. FR-514: evidence expires on a defined cadence; a stale graph
-- degrades to third-party rather than persisting a stale exemption.
CREATE TABLE IF NOT EXISTS ownership_relationships (
    id              UUID PRIMARY KEY,
    from_account    UUID NOT NULL REFERENCES accounts(id),
    to_account      UUID NOT NULL REFERENCES accounts(id),
    relationship    TEXT NOT NULL CHECK (relationship = 'related_party'),
    evidence_source TEXT NOT NULL,
    verified_at     TIMESTAMPTZ NOT NULL,
    valid_until     TIMESTAMPTZ,
    version         INT NOT NULL DEFAULT 1,
    CHECK (from_account <> to_account)
);

CREATE INDEX IF NOT EXISTS ownership_relationships_pair_idx
    ON ownership_relationships (from_account, to_account);

CREATE TABLE IF NOT EXISTS account_owners (
    account_id      UUID NOT NULL REFERENCES accounts(id),
    -- Legal owner and beneficial owner are recorded separately (FR-103).
    party_id        UUID NOT NULL,
    role            TEXT NOT NULL CHECK (role IN ('legal_owner', 'beneficial_owner')),
    PRIMARY KEY (account_id, party_id, role)
);

-- ---------------------------------------------------------------------------
-- Balances (DR-01, FR-201): one row per (account, currency).
-- Booked balance is derived from movements; this table tracks holds and
-- availability state (FR-701, FR-704) and which balances exist (FR-201c).
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS balances (
    account_id      UUID NOT NULL REFERENCES accounts(id),
    currency        TEXT NOT NULL,
    -- How this balance came to exist: 'opened' or 'auto_created'
    -- (a recorded, notified creation event — FR-201c, DR-04).
    origin          TEXT NOT NULL DEFAULT 'opened'
                    CHECK (origin IN ('opened', 'auto_created')),
    created_on      DATE NOT NULL,
    -- FR-214 / DR-11: internal market marker. The CNY balance is offshore
    -- renminbi (CNH); every customer-facing surface still displays CNY.
    -- NULL for all other currencies.
    market_marker   TEXT CHECK (market_marker IS NULL OR market_marker = 'CNH'),
    PRIMARY KEY (account_id, currency)
);

-- ---------------------------------------------------------------------------
-- Movements (append-only, TR-13/FR-901/FR-902).
-- Every movement is attributable to exactly one currency (FR-202) and has
-- a counterpart (BR-03): `counterpart_movement_id` links the two legs.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS movements (
    id                      UUID PRIMARY KEY,
    account_id              UUID NOT NULL REFERENCES accounts(id),
    currency                TEXT NOT NULL,
    amount                  NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    -- 'credit' adds to the balance, 'debit' subtracts.
    direction               TEXT NOT NULL CHECK (direction IN ('credit', 'debit')),
    value_date              DATE NOT NULL,
    booking_date            DATE NOT NULL,
    -- Channel and counterparty (FR-301).
    channel                 TEXT,
    counterparty            TEXT,
    -- Deposit lifecycle (FR-302): received | cleared | held | failed |
    -- reversed | cancelled. Held is a status here; expiry/authoriser in
    -- `hold_details` until US-503 gives holds their own table.
    status                  TEXT NOT NULL DEFAULT 'received'
                            CHECK (status IN ('received', 'cleared', 'held',
                                              'failed', 'reversed', 'cancelled')),
    -- Refusal / reversal reasons, in plain terms (FR-307, FR-402, FR-806).
    reason                  TEXT,
    -- Linked legs: reversals point at the original (FR-402a, FR-902);
    -- transfer legs point at each other (FR-505, FR-510).
    counterpart_movement_id UUID,
    -- Reference preserved end-to-end (FR-412, FR-510).
    reference               TEXT,
    -- Source of funds where required (FR-308).
    source_of_funds         TEXT,
    -- FR-502 / DR-02: ownership classification for transfer movements
    -- (same_owner | related_party | third_party); NULL elsewhere.
    ownership_class         TEXT
                            CHECK (ownership_class IS NULL OR ownership_class IN
                                   ('same_owner', 'related_party', 'third_party')),
    -- FR-801: every movement has an identified initiator; where an
    -- approval was required, the approver is identified too.
    initiated_by            TEXT,
    approved_by             TEXT,
    recorded_at             TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS operations (
    -- FR-411 / TR-14: every command carries a tenant-scoped idempotency
    -- key; a duplicate within the tenant returns the original outcome and
    -- moves no money. The same key under two tenants is two commands.
    tenant_key      TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    kind            TEXT NOT NULL,
    result          JSONB NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_key, idempotency_key)
);

-- ---------------------------------------------------------------------------
-- Suspense (FR-306, FR-312, FR-207b): unidentified or unroutable inbound
-- value waits here with a reason and a defined resolution path — it is
-- never silently converted or defaulted into another balance.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS suspense (
    id          UUID PRIMARY KEY,
    account_id  UUID NOT NULL REFERENCES accounts(id),
    currency    TEXT NOT NULL,
    amount      NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    value_date  DATE NOT NULL,
    reason      TEXT NOT NULL,
    reference   TEXT,
    status      TEXT NOT NULL DEFAULT 'held'
                CHECK (status IN ('held', 'resolved', 'returned')),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ---------------------------------------------------------------------------
-- FX rates and conversion quotes (US-103, FR-205/FR-207).
-- The rate *policy* is Q-09 (negotiable); the quote record carries every
-- disclosure component so execution can be checked against what the
-- customer saw before committing.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS fx_rates (
    tenant_key TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    from_ccy   TEXT NOT NULL,
    to_ccy     TEXT NOT NULL,
    rate       NUMERIC(20,10) NOT NULL CHECK (rate > 0),
    PRIMARY KEY (tenant_key, from_ccy, to_ccy)
);

CREATE TABLE IF NOT EXISTS fx_quotes (
    id             UUID PRIMARY KEY,
    account_id     UUID NOT NULL REFERENCES accounts(id),
    -- FR-504: cross-currency *own-account* transfers debit one account and
    -- credit another; NULL means both legs on `account_id` (US-103).
    credit_account UUID REFERENCES accounts(id),
    from_ccy       TEXT NOT NULL,
    to_ccy       TEXT NOT NULL,
    amount_from  NUMERIC(20,6) NOT NULL CHECK (amount_from > 0),
    rate         NUMERIC(20,10) NOT NULL,
    spread       NUMERIC(10,6) NOT NULL CHECK (spread >= 0),
    amount_to    NUMERIC(20,6) NOT NULL CHECK (amount_to > 0),
    quoted_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ NOT NULL,
    status       TEXT NOT NULL DEFAULT 'open'
                 CHECK (status IN ('open', 'executed', 'expired')),
    actor        TEXT NOT NULL
);

-- ---------------------------------------------------------------------------
-- Payments out (US-201…, Epic 2). Beneficiaries, per-currency payment
-- configuration (the three layers: vendor / scheme / funding — DR-17),
-- the payment itself (three customer states — DR-19), and screening
-- decisions with their origin (FR-418).
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS beneficiaries (
    id             UUID PRIMARY KEY,
    account_id     UUID NOT NULL REFERENCES accounts(id),
    name           TEXT NOT NULL,
    currency       TEXT NOT NULL,
    scheme_details JSONB NOT NULL DEFAULT '{}',
    first_seen_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (account_id, name, currency)
);

-- Per-currency payment configuration: cut-offs from all three layers
-- (FR-421: the customer's effective cut-off is the earliest binding
-- constraint), instant-route availability (FR-420), value-date lag, and
-- the three fee layers that collapse into one customer-visible price
-- (FR-419, DR-17).
CREATE TABLE IF NOT EXISTS payment_configs (
    tenant_key         TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    currency           TEXT NOT NULL,
    vendor_cut_off     TIME NOT NULL,
    scheme_cut_off     TIME NOT NULL,
    funding_cut_off    TIME NOT NULL,
    instant_available  BOOLEAN NOT NULL DEFAULT FALSE,
    value_date_lag_days INT NOT NULL DEFAULT 1,
    fee_vendor         NUMERIC(20,6) NOT NULL DEFAULT 0,
    fee_correspondent  NUMERIC(20,6) NOT NULL DEFAULT 0,
    fee_scheme         NUMERIC(20,6) NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_key, currency)
);

CREATE TABLE IF NOT EXISTS payments (
    id                     UUID PRIMARY KEY,
    account_id             UUID NOT NULL REFERENCES accounts(id),
    beneficiary_id         UUID NOT NULL REFERENCES beneficiaries(id),
    currency               TEXT NOT NULL,
    amount                 NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    fee_total              NUMERIC(20,6) NOT NULL DEFAULT 0,
    -- DR-19 / FR-402: exactly three customer states; returns and recalls
    -- are events attached to a payment (later stories), never statuses.
    status                 TEXT NOT NULL DEFAULT 'pending'
                           CHECK (status IN ('pending', 'completed', 'failed')),
    failure_reason         TEXT,
    -- FR-402b: every state carries a time — Pending has an expected-by,
    -- Failed a timestamp, Completed is final (the scheme's finality).
    expected_by            TIMESTAMPTZ,
    completed_at           TIMESTAMPTZ,
    failed_at              TIMESTAMPTZ,
    expected_value_date    DATE,
    effective_cut_off      TIMESTAMPTZ,
    instant                BOOLEAN NOT NULL DEFAULT FALSE,
    -- FR-422: post-funding explicitly accepted at submission — the
    -- distinction between refusal-before-submission and failure-after is
    -- visible on the payment itself.
    post_funding_accepted  BOOLEAN NOT NULL DEFAULT FALSE,
    reference              TEXT,
    -- TR-22: submission reserves capacity at acceptance (a held debit
    -- movement), not only at processing.
    reservation_movement_id UUID,
    -- WS 2.4 / DR-18: the confirmed-funding position reserved at
    -- acceptance (amount + fees). Restored when the payment fails
    -- before settlement; NULL = nothing was reserved (post-funding
    -- acceptance, or no funding record for the currency).
    funding_reserved       NUMERIC(20,6),
    submitted_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- FR-416 / FR-417 / DR-19: every customer state is traceable to a scheme
-- status through a **declared mapping**. An unmapped code raises an alarm
-- and never defaults to Pending. One vocabulary across all schemes and
-- currencies; scheme-native codes never surface to the customer.
CREATE TABLE IF NOT EXISTS scheme_status_mappings (
    scheme         TEXT NOT NULL,
    scheme_code    TEXT NOT NULL,
    customer_state TEXT NOT NULL CHECK (customer_state IN ('pending', 'completed', 'failed')),
    PRIMARY KEY (scheme, scheme_code)
);

-- FR-402: returns, recalls and scheme rejections are **events attached to
-- a payment**, never statuses. Schedule-level events (skipped runs) attach
-- to a schedule instead — at least one of the two must be present.
CREATE TABLE IF NOT EXISTS payment_events (
    id          UUID PRIMARY KEY,
    payment_id  UUID REFERENCES payments(id),
    schedule_id UUID,
    event_type  TEXT NOT NULL,
    scheme      TEXT,
    scheme_code TEXT,
    occurred_at TIMESTAMPTZ NOT NULL,
    detail      JSONB NOT NULL DEFAULT '{}',
    CHECK (payment_id IS NOT NULL OR schedule_id IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS payment_events_payment_idx ON payment_events (payment_id, occurred_at);
CREATE UNIQUE INDEX IF NOT EXISTS payment_events_single_return_idx
    ON payment_events (payment_id) WHERE event_type = 'return';

-- FR-408: scheduled and recurring instructions with skip/amend/cancel.
-- FR-508: schedules are payments (beneficiary-targeted) or own-account
-- transfers (to_account-targeted); exactly one target per kind, so the
-- same skip/amend/cancel engine serves both.
CREATE TABLE IF NOT EXISTS payment_schedules (
    id             UUID PRIMARY KEY,
    account_id     UUID NOT NULL REFERENCES accounts(id),
    kind           TEXT NOT NULL DEFAULT 'payment'
                   CHECK (kind IN ('payment', 'transfer')),
    beneficiary_id UUID REFERENCES beneficiaries(id),
    to_account     UUID REFERENCES accounts(id),
    currency       TEXT NOT NULL,
    amount         NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    -- 'daily' | 'weekly' | 'monthly'
    frequency      TEXT NOT NULL CHECK (frequency IN ('daily', 'weekly', 'monthly')),
    reference      TEXT,
    next_run_date  DATE NOT NULL,
    status         TEXT NOT NULL DEFAULT 'active'
                   CHECK (status IN ('active', 'paused', 'cancelled')),
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by     TEXT NOT NULL,
    CHECK ((kind = 'payment' AND beneficiary_id IS NOT NULL AND to_account IS NULL)
        OR (kind = 'transfer' AND to_account IS NOT NULL AND beneficiary_id IS NULL))
);

-- FR-411: the run log is the schedule's idempotency rail — one run per
-- (schedule, date), enforced by the primary key. A retry or a second
-- pass on the same day can never duplicate a payment.
CREATE TABLE IF NOT EXISTS schedule_runs (
    schedule_id UUID NOT NULL REFERENCES payment_schedules(id),
    run_date    DATE NOT NULL,
    outcome     TEXT NOT NULL CHECK (outcome IN ('submitted',
                                                 'skipped_insufficient_funds',
                                                 'skipped_by_customer')),
    payment_id  UUID REFERENCES payments(id),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (schedule_id, run_date)
);

-- FR-409: bulk/batch submission with per-item results and a reconcilable
-- batch total. FR-411: the batch idempotency rail (operations) plus
-- per-item outcomes recorded as they happen make a restart unable to
-- duplicate submitted items.
CREATE TABLE IF NOT EXISTS payment_batches (
    id           UUID PRIMARY KEY,
    account_id   UUID NOT NULL REFERENCES accounts(id),
    currency     TEXT NOT NULL,
    status       TEXT NOT NULL DEFAULT 'open'
                 CHECK (status IN ('open', 'closed')),
    total_amount NUMERIC(20,6) NOT NULL DEFAULT 0,
    total_fee    NUMERIC(20,6) NOT NULL DEFAULT 0,
    item_count   INT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS payment_batch_items (
    id               UUID PRIMARY KEY,
    batch_id         UUID NOT NULL REFERENCES payment_batches(id),
    seq              INT NOT NULL,
    beneficiary_id   UUID NOT NULL REFERENCES beneficiaries(id),
    amount           NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    reference        TEXT,
    outcome          TEXT NOT NULL DEFAULT 'pending'
                     CHECK (outcome IN ('pending', 'submitted', 'rejected')),
    rejection_reason TEXT,
    payment_id       UUID REFERENCES payments(id),
    UNIQUE (batch_id, seq)
);

CREATE INDEX IF NOT EXISTS payments_account_idx ON payments (account_id, submitted_at);

-- FR-422 / DR-18 / A-17: funding per currency. A payment is not submitted
-- when funding cannot be confirmed, unless post-funding is explicitly
-- accepted. `route_confirmed` is the A-17 verification outcome; a currency
-- with no row here is ungated at runtime (deliverability is decided at
-- tenant level by Treasury, not silently by the platform).
CREATE TABLE IF NOT EXISTS funding_positions (
    tenant_key      TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    currency        TEXT NOT NULL,
    route_confirmed BOOLEAN NOT NULL DEFAULT FALSE,
    partner         TEXT,
    -- Confirmed funding available for today, per currency.
    available       NUMERIC(20,6) NOT NULL DEFAULT 0,
    fallback_currency TEXT,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_key, currency)
);

-- FR-418: screening is the institution's obligation with exactly one
-- decision-maker; the three refusal origins are distinguished by reason
-- code, and the funding partner's block is a hard stop.
CREATE TABLE IF NOT EXISTS screening_decisions (
    id             UUID PRIMARY KEY,
    origin         TEXT NOT NULL CHECK (origin IN ('ours', 'funding_partner', 'scheme')),
    account_id     UUID REFERENCES accounts(id),
    beneficiary_id UUID REFERENCES beneficiaries(id),
    currency       TEXT,
    decision       TEXT NOT NULL CHECK (decision IN ('block', 'allow')),
    reason_code    TEXT NOT NULL,
    reason         TEXT,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS movements_account_currency_idx
    ON movements (account_id, currency, value_date);
CREATE UNIQUE INDEX IF NOT EXISTS movements_single_reversal_idx
    ON movements (counterpart_movement_id)
    WHERE channel IN ('deposit-reversal', 'transfer-reversal', 'fee-waiver')
      AND status NOT IN ('failed', 'cancelled');

-- ---------------------------------------------------------------------------
-- Mandates and approvals (US-501, Epic 5).
--
-- FR-104: mandate roles (view, initiate, approve, administer) with
-- per-currency per-operation limits. One role per principal keeps
-- segregation of duties (FR-802) structural. Authority is enforced at the
-- moment of action (FR-105); revocation is a date on the row, and the
-- audit log records every grant and revocation — no one changes the rules
-- mid-transaction silently.
--
-- FR-106 / Q-04 (binding choice): under 'all' operating instructions, a
-- transfer is submitted to the approval rail and the movement is created
-- only when a second principal approves — the point of irrevocability. A
-- revocation before that point voids the pending request.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS account_mandates (
    id          UUID PRIMARY KEY,
    account_id  UUID NOT NULL REFERENCES accounts(id),
    principal   TEXT NOT NULL,
    role        TEXT NOT NULL CHECK (role IN ('view', 'initiate', 'approve', 'administer')),
    -- Per-currency per-operation caps (FR-104); a currency absent from the
    -- map is uncapped for this mandate. Composition across currencies and
    -- accounts is US-502 (Q-27).
    limits      JSONB NOT NULL DEFAULT '{}',
    granted_on  DATE NOT NULL,
    granted_by  TEXT,
    revoked_on  DATE
);

CREATE INDEX IF NOT EXISTS account_mandates_account_idx
    ON account_mandates (account_id, principal);
CREATE UNIQUE INDEX IF NOT EXISTS account_mandates_single_active_idx
    ON account_mandates (account_id, principal) WHERE revoked_on IS NULL;

CREATE TABLE IF NOT EXISTS approval_requests (
    id           UUID PRIMARY KEY,
    account_id   UUID NOT NULL REFERENCES accounts(id),
    operation    TEXT NOT NULL CHECK (operation IN ('transfer')),
    payload      JSONB NOT NULL,
    initiated_by TEXT NOT NULL,
    status       TEXT NOT NULL DEFAULT 'pending'
                 CHECK (status IN ('pending', 'approved', 'rejected', 'cancelled')),
    decided_by   TEXT,
    decided_at   TIMESTAMPTZ,
    reason       TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS approval_requests_account_idx
    ON approval_requests (account_id, status);

-- ---------------------------------------------------------------------------
-- Customer limits (US-502, Epic 5).
--
-- FR-803/FR-804: limits that apply across currencies, channels and
-- accounts on a defined basis, so splitting cannot circumvent them.
-- FR-208: the reference currency and the conversion basis are declared on
-- the row. Effective-dated parameters (FR-1002 pattern): append-only — a
-- changed limit is a new row, never an edit. Composition is Q-27
-- (negotiable); the layered scopes below are the story's decision.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS customer_limits (
    id                 UUID PRIMARY KEY,
    -- FR-1008: limits resolve within a tenant.
    tenant_key         TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    -- The customer: an owner party (account_owners), not an account.
    customer_id        UUID NOT NULL,
    scope              TEXT NOT NULL CHECK (scope IN ('per_transaction', 'daily_out')),
    reference_currency TEXT NOT NULL,
    limit_amount       NUMERIC(20,6) NOT NULL CHECK (limit_amount > 0),
    conversion_basis   TEXT NOT NULL DEFAULT 'fx_rates',
    effective_from     DATE NOT NULL,
    effective_to       DATE,
    actor              TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS customer_limits_customer_idx
    ON customer_limits (customer_id, scope, effective_from);

-- ---------------------------------------------------------------------------
-- Fraud controls and holds (US-503, Epic 5).
--
-- FR-304: holds carry reason, amount, currency, expiry and authorising
-- party — their own record, not just a movement status. FR-805: the
-- controls (first-time beneficiary, velocity, unusual amount) are
-- parameters — enabled by configuration, inert without it (the A-17
-- precedent); Q-12 (hold maxima): risk-based within a disclosed cap —
-- `hold_expiry_hours`, default 72. FR-807: freezes carry reason, scope,
-- duration and audit trail. FR-418: screening overrides are recorded,
-- append-only, and can never touch a funding-partner hard stop.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS hold_details (
    id                 UUID PRIMARY KEY,
    movement_id        UUID REFERENCES movements(id),
    payment_id         UUID REFERENCES payments(id),
    account_id         UUID NOT NULL REFERENCES accounts(id),
    kind               TEXT NOT NULL CHECK (kind IN ('first_time_beneficiary',
                          'velocity', 'unusual_amount', 'deposit_hold',
                          'migration_hold')),
    reason             TEXT NOT NULL,
    amount             NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    currency           TEXT NOT NULL,
    expires_at         TIMESTAMPTZ NOT NULL,
    authorising_party  TEXT NOT NULL,
    status             TEXT NOT NULL DEFAULT 'active'
                       CHECK (status IN ('active', 'released', 'expired', 'cancelled')),
    released_by        TEXT,
    released_at        TIMESTAMPTZ,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (movement_id IS NOT NULL OR payment_id IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS hold_details_payment_idx
    ON hold_details (payment_id, status);
CREATE INDEX IF NOT EXISTS hold_details_movement_idx
    ON hold_details (movement_id, status);

CREATE TABLE IF NOT EXISTS fraud_control_settings (
    tenant_key TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    setting    TEXT NOT NULL,
    value      JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor      TEXT,
    PRIMARY KEY (tenant_key, setting)
);

CREATE TABLE IF NOT EXISTS account_freezes (
    id           UUID PRIMARY KEY,
    account_id   UUID NOT NULL REFERENCES accounts(id),
    reason       TEXT NOT NULL,
    scope        TEXT NOT NULL,
    requested_by TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ NOT NULL,
    ended_at     TIMESTAMPTZ,
    end_reason   TEXT
);

CREATE INDEX IF NOT EXISTS account_freezes_account_idx
    ON account_freezes (account_id, ended_at);

CREATE TABLE IF NOT EXISTS screening_overrides (
    id            UUID PRIMARY KEY,
    decision_id   UUID NOT NULL REFERENCES screening_decisions(id),
    overridden_by TEXT NOT NULL,
    reason        TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ---------------------------------------------------------------------------
-- Disputes and tracked clocks (US-602, Epic 6).
--
-- FR-905: a dispute links claim, movement, investigation, outcome and any
-- provisional credit — the link table (dispute_events) is append-only.
-- FR-911: one dispute carries multiple concurrent deadlines, each tracked
-- separately. Q-30 (negotiable, depends on unresolved Q-36): the clocks
-- themselves are configuration (dispute_clock_settings), never hard-
-- coded; deadlines are materialised at raise time and never moved after.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS disputes (
    id           UUID PRIMARY KEY,
    account_id   UUID NOT NULL REFERENCES accounts(id),
    movement_id  UUID NOT NULL REFERENCES movements(id),
    currency     TEXT NOT NULL,
    amount       NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    raised_by    TEXT NOT NULL,
    reason       TEXT NOT NULL,
    status       TEXT NOT NULL DEFAULT 'open'
                 CHECK (status IN ('open', 'investigating',
                                   'resolved_upheld', 'resolved_rejected')),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    resolved_at  TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS disputes_account_idx ON disputes (account_id, status);
CREATE UNIQUE INDEX IF NOT EXISTS disputes_single_active_idx
    ON disputes (movement_id)
    WHERE status IN ('open', 'investigating', 'resolved_upheld');

CREATE TABLE IF NOT EXISTS dispute_deadlines (
    id          UUID PRIMARY KEY,
    dispute_id  UUID NOT NULL REFERENCES disputes(id),
    kind        TEXT NOT NULL,
    due_on      DATE NOT NULL,
    status      TEXT NOT NULL DEFAULT 'open'
                CHECK (status IN ('open', 'met', 'breached')),
    settled_at  TIMESTAMPTZ,
    note        TEXT
);

CREATE INDEX IF NOT EXISTS dispute_deadlines_dispute_idx
    ON dispute_deadlines (dispute_id, status);

CREATE TABLE IF NOT EXISTS dispute_events (
    id          UUID PRIMARY KEY,
    dispute_id  UUID NOT NULL REFERENCES disputes(id),
    kind        TEXT NOT NULL CHECK (kind IN ('investigation_note',
                  'provisional_credit', 'outcome')),
    actor       TEXT NOT NULL,
    detail      JSONB NOT NULL DEFAULT '{}',
    movement_id UUID,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS dispute_clock_settings (
    tenant_key TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    clock      TEXT NOT NULL,
    days       INT NOT NULL CHECK (days > 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor      TEXT,
    PRIMARY KEY (tenant_key, clock)
);

-- ---------------------------------------------------------------------------
-- Push-payment fraud reimbursement (US-603, Epic 6).
--
-- FR-909: where the market imposes push-payment fraud reimbursement, the
-- system supports a claim, a decision, a payment out and the deadline
-- clock. FR-910: a claim records vulnerability indicators and the basis
-- for any excess or refusal. S-13/S-14: decisions are auditable and
-- unreimbursed fraud is made visible.
--
-- The story's blocking dependency is honoured in the schema itself: Q-36
-- (which markets, what cap, what excess, what evidence) is unresolved,
-- so the regime is configuration (reimbursement_markets) — a market
-- without a configured obligation carries none, and the answer will be
-- pure configuration. interest_rate is declared but not computed: the
-- computation machinery awaits Q-36.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS reimbursement_markets (
    tenant_key    TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    market        TEXT NOT NULL,
    enabled       BOOLEAN NOT NULL DEFAULT TRUE,
    cap           NUMERIC(20,6),
    deadline_days INT NOT NULL CHECK (deadline_days > 0),
    interest_rate NUMERIC(8,6) NOT NULL DEFAULT 0,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor         TEXT,
    PRIMARY KEY (tenant_key, market)
);

CREATE TABLE IF NOT EXISTS reimbursement_claims (
    id                       UUID PRIMARY KEY,
    tenant_key               TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    market                   TEXT NOT NULL,
    account_id               UUID NOT NULL REFERENCES accounts(id),
    payment_id               UUID NOT NULL REFERENCES payments(id),
    currency                 TEXT NOT NULL,
    amount_claimed           NUMERIC(20,6) NOT NULL CHECK (amount_claimed > 0),
    raised_by                TEXT NOT NULL,
    vulnerability_indicators JSONB NOT NULL DEFAULT '[]',
    status                   TEXT NOT NULL DEFAULT 'filed'
                             CHECK (status IN ('filed', 'decided_upheld',
                                               'decided_refused', 'paid')),
    decision_basis           TEXT,
    reimbursed_amount        NUMERIC(20,6),
    excess_amount            NUMERIC(20,6),
    deadline                 DATE NOT NULL,
    decided_at               TIMESTAMPTZ,
    decided_by               TEXT,
    paid_at                  TIMESTAMPTZ,
    paid_movement_id         UUID,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (tenant_key, market) REFERENCES reimbursement_markets(tenant_key, market)
);

CREATE INDEX IF NOT EXISTS reimbursement_claims_market_idx
    ON reimbursement_claims (market, status, deadline);

-- ---------------------------------------------------------------------------
-- Dormancy (US-702, Epic 7).
--
-- FR-1005: trigger, notice, restrictions, fees, reactivation and
-- escheatment are defined by a DISCLOSED policy — configuration, never a
-- silent platform default (the A-17 precedent): inert until configured.
-- The trigger is account-level: activity in one currency keeps the
-- account out of dormancy. Escheatment candidates are surfaced with
-- their cause, never silently moved. The dormant fee is a disclosed
-- parameter; charging arrives with the US-703 fee engine.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS dormancy_settings (
    tenant_key TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    setting    TEXT NOT NULL,
    value      JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor      TEXT,
    PRIMARY KEY (tenant_key, setting)
);

CREATE TABLE IF NOT EXISTS dormancy_notices (
    id          UUID PRIMARY KEY,
    account_id  UUID NOT NULL REFERENCES accounts(id),
    issued_on   DATE NOT NULL,
    issued_by   TEXT NOT NULL,
    notice_text TEXT NOT NULL,
    closed_on   DATE,
    close_reason TEXT
);

CREATE INDEX IF NOT EXISTS dormancy_notices_account_idx
    ON dormancy_notices (account_id, closed_on);
CREATE UNIQUE INDEX IF NOT EXISTS dormancy_notices_single_active_idx
    ON dormancy_notices (account_id) WHERE closed_on IS NULL;

-- ---------------------------------------------------------------------------
-- Fees (US-703, Epic 7).
--
-- FR-1006: periodic, event-based and conditional fees, per currency with
-- a defined settlement currency. FR-209/DR-03: a fee in a currency the
-- product does not offer is skipped with a reason, never forced into
-- another balance; DR-04/FR-201c: a balance created to charge a fee is
-- recorded and notified. FR-1007: waivers/refunds are auditable
-- compensating operations. FR-1009/DR-07: the disclosure text travels
-- with the policy; effective-dated append-only rows ARE the versioning
-- with the product (per-tenant/per-jurisdiction overlays land with
-- US-901; householding, FR-110, is a documented boundary).
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS fee_policies (
    id                  UUID PRIMARY KEY,
    tenant_key          TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    product_code        TEXT NOT NULL,
    currency            TEXT NOT NULL,             -- the charge currency
    settlement_currency TEXT NOT NULL,             -- FR-1006: defined
    kind                TEXT NOT NULL CHECK (kind IN ('periodic', 'event', 'conditional')),
    amount              NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    event_name          TEXT,                      -- kind = 'event'
    condition_below     NUMERIC(20,6),             -- kind = 'conditional'
    disclosure_text     TEXT NOT NULL,
    effective_from      DATE NOT NULL,
    effective_to        DATE,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor               TEXT,
    CHECK ((kind = 'event' AND event_name IS NOT NULL)
        OR (kind = 'conditional' AND condition_below IS NOT NULL)
        OR kind = 'periodic')
);

CREATE INDEX IF NOT EXISTS fee_policies_product_idx
    ON fee_policies (product_code, effective_from);

-- ---------------------------------------------------------------------------
-- Migration and cut-over (US-801, Epic 8).
--
-- FR-1101: receiving a book is a repeatable operation, per tenant, at any
-- time — a batch is received (staged) and committed once. FR-1102: each
-- currency balance is carried separately (one row per source account and
-- currency); the accrued-to-date is an opening figure, declared with its
-- disclosure (FR-1108) or zero (FR-1114, A-15), never recomputed under
-- the new convention. FR-1110/DR-08: the ledger's own model carries the
-- book — opening movements on the exact cutover date, the source's
-- labels in the reference. FR-1112's rule starts here: an unmapped field
-- (unknown product, unoffered currency, split mapping) fails the stage.
-- FR-1109 (DoD): every batch carries its tenant and every query is
-- tenant-scoped here; platform-level isolation lands with US-901.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS migration_batches (
    id              UUID PRIMARY KEY,
    tenant          TEXT NOT NULL,
    source_name     TEXT NOT NULL,
    cutover_date    DATE NOT NULL,
    mapping_version TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'staged'
                    CHECK (status IN ('staged', 'committed', 'rejected')),
    control_totals  JSONB,
    actor           TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    committed_at    TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS migration_batches_tenant_idx
    ON migration_batches (tenant, created_at);

CREATE TABLE IF NOT EXISTS migration_openings (
    id                 UUID PRIMARY KEY,
    batch_id           UUID NOT NULL REFERENCES migration_batches(id),
    source_account_id  TEXT NOT NULL,
    account_id         UUID REFERENCES accounts(id),
    product_code       TEXT NOT NULL,
    legal_owner        UUID NOT NULL,
    currency           TEXT NOT NULL,
    opening_balance    NUMERIC(20,6) NOT NULL,
    opening_accrued    NUMERIC(20,6) NOT NULL DEFAULT 0 CHECK (opening_accrued >= 0),
    accrued_disclosure TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS migration_openings_batch_idx
    ON migration_openings (batch_id, source_account_id);
CREATE UNIQUE INDEX IF NOT EXISTS migration_openings_unique_idx
    ON migration_openings (batch_id, source_account_id, currency);

-- ---------------------------------------------------------------------------
-- Open items across the seam (US-802, Epic 8).
--
-- FR-1103: holds, in-flight payments, scheduled/recurring instructions
-- and beneficiaries continue. FR-1106/DR-17: an item in flight at a
-- scheme or correspondent is SHADOWED until settled, then reconciled —
-- the R-21 path: never re-sent, settled once, audited. FR-1112: an
-- unmapped or malformed item fails the stage. FR-1105: imported dates
-- are exact — the payload carries the source's own dates as issued.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS migration_open_items (
    id                 UUID PRIMARY KEY,
    batch_id           UUID NOT NULL REFERENCES migration_batches(id),
    kind               TEXT NOT NULL CHECK (kind IN ('beneficiary', 'schedule',
                          'hold', 'inflight_payment')),
    source_account_id  TEXT NOT NULL,
    payload            JSONB NOT NULL,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS migration_open_items_batch_idx
    ON migration_open_items (batch_id, kind);

CREATE TABLE IF NOT EXISTS migration_shadows (
    id                 UUID PRIMARY KEY,
    batch_id           UUID NOT NULL REFERENCES migration_batches(id),
    account_id         UUID NOT NULL REFERENCES accounts(id),
    source_payment_ref TEXT NOT NULL,
    currency           TEXT NOT NULL,
    amount             NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    in_flight_at       TEXT NOT NULL CHECK (in_flight_at IN ('scheme', 'correspondent')),
    state              TEXT NOT NULL DEFAULT 'shadowed'
                       CHECK (state IN ('shadowed', 'settled_completed', 'settled_failed')),
    settled_at         TIMESTAMPTZ,
    settlement_detail  TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS migration_shadows_batch_idx
    ON migration_shadows (batch_id, state);
CREATE UNIQUE INDEX IF NOT EXISTS migration_shadows_unique_idx
    ON migration_shadows (batch_id, source_payment_ref);

-- ---------------------------------------------------------------------------
-- History and documents across the seam (US-803, Epic 8).
--
-- FR-1104: history carries over to a stated depth, and documents carry
-- as issued — not only transactions. FR-907: retention and
-- retrievability extend to migrated documents — issued records are
-- append-only, never edited, never purged here. FR-1108: the seam is
-- disclosed — what the opening balance includes and how pre-migration
-- interest was calculated — the disclosure is generated at commit and
-- retained as a document. FR-1105: imported dates are exact.
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS migration_history (
    id                 UUID PRIMARY KEY,
    batch_id           UUID NOT NULL REFERENCES migration_batches(id),
    source_account_id  TEXT NOT NULL,
    currency           TEXT NOT NULL,
    direction          TEXT NOT NULL CHECK (direction IN ('credit', 'debit')),
    amount             NUMERIC(20,6) NOT NULL CHECK (amount > 0),
    value_date         DATE NOT NULL,
    booking_date       DATE,
    status             TEXT NOT NULL DEFAULT 'cleared'
                       CHECK (status IN ('received', 'cleared', 'held', 'failed',
                                         'reversed', 'cancelled')),
    channel            TEXT,
    counterparty       TEXT,
    reference          TEXT,
    reason             TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS migration_history_batch_idx
    ON migration_history (batch_id, source_account_id);

CREATE TABLE IF NOT EXISTS migration_documents (
    id                 UUID PRIMARY KEY,
    batch_id           UUID NOT NULL REFERENCES migration_batches(id),
    source_account_id  TEXT,
    doc_type           TEXT NOT NULL,
    title              TEXT NOT NULL,
    issued_on          DATE,
    content            JSONB NOT NULL,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS migration_documents_batch_idx
    ON migration_documents (batch_id);

-- ---------------------------------------------------------------------------
-- Parity proof (US-804, Epic 8) — R-08: under replacement mode, "the
-- feature works" is no longer the acceptance bar; migration parity is.
--
-- FR-1111: reconciliation to the source's control totals per currency,
-- per account and in aggregate. FR-1107: parallel-run tolerances for
-- balances, accruals and fees; differences outside them are explained
-- before cut-over is complete. A-14: a source that cannot supply
-- control totals bounds the migration by declared exception — never
-- silently absorbed. FR-1113: mapping definitions are versioned,
-- retained and attributable (the batch carries the version).
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS migration_control_totals (
    id                 UUID PRIMARY KEY,
    batch_id           UUID NOT NULL REFERENCES migration_batches(id),
    scope              TEXT NOT NULL CHECK (scope IN ('account', 'currency', 'accrued')),
    source_account_id  TEXT,
    currency           TEXT NOT NULL,
    amount             NUMERIC(20,6) NOT NULL,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by         TEXT,
    CHECK ((scope = 'account' AND source_account_id IS NOT NULL) OR scope <> 'account')
);

CREATE INDEX IF NOT EXISTS migration_control_totals_batch_idx
    ON migration_control_totals (batch_id, scope);
CREATE UNIQUE INDEX IF NOT EXISTS migration_control_totals_unique_idx
    ON migration_control_totals (batch_id, scope, coalesce(source_account_id, ''), currency);

CREATE TABLE IF NOT EXISTS migration_exceptions (
    id          UUID PRIMARY KEY,
    batch_id    UUID NOT NULL REFERENCES migration_batches(id),
    kind        TEXT NOT NULL CHECK (kind IN ('declared_exception', 'difference_explanation')),
    scope       TEXT,
    diff_key    TEXT,
    reason      TEXT NOT NULL,
    actor       TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((kind = 'declared_exception' AND scope IS NOT NULL AND diff_key IS NULL)
        OR (kind = 'difference_explanation' AND diff_key IS NOT NULL AND scope IS NULL))
);

CREATE INDEX IF NOT EXISTS migration_exceptions_batch_idx
    ON migration_exceptions (batch_id, kind);

CREATE TABLE IF NOT EXISTS migration_tolerance_settings (
    tenant_key TEXT NOT NULL DEFAULT 'platform' REFERENCES tenants(tenant_key),
    kind       TEXT NOT NULL CHECK (kind IN ('balance', 'accrual', 'fee')),
    amount     NUMERIC(20,6) NOT NULL CHECK (amount >= 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor      TEXT,
    PRIMARY KEY (tenant_key, kind)
);

-- ---------------------------------------------------------------------------
-- Audit log (FR-901): who / what / when / why for every state change
-- affecting money or entitlement. Append-only.
-- ---------------------------------------------------------------------------

-- ---------------------------------------------------------------------------
-- Interest engine (US-401…, Epic 4). Terms are effective-dated parameters
-- per product and currency (FR-616, DR-07) — rate, day-count basis,
-- capitalisation frequency and withholding are configuration, never
-- hard-coded constants. Append-only: a changed convention is a new
-- effective-dated row, never an edit (FR-1002).
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS interest_terms (
    id                UUID PRIMARY KEY,
    -- FR-1008: terms belong to a tenant's product.
    tenant_key        TEXT NOT NULL DEFAULT 'platform',
    product_code      TEXT NOT NULL,
    currency          TEXT NOT NULL,
    annual_rate       NUMERIC(12,8) NOT NULL CHECK (annual_rate >= 0),
    -- FR-616: the day-count basis is a parameter. DR-15 decides the launch
    -- value: 'act_365_fixed' — 1/365 in every year, leap years included.
    -- The engine refuses any basis it does not implement.
    day_count_basis   TEXT NOT NULL DEFAULT 'act_365_fixed',
    -- FR-616: capitalisation frequency is a parameter; DR-13 decides the
    -- launch value: 'monthly'.
    capitalisation    TEXT NOT NULL DEFAULT 'monthly',
    -- FR-610: withholding where applicable (0 = none).
    withholding_rate  NUMERIC(8,6) NOT NULL DEFAULT 0
                      CHECK (withholding_rate >= 0 AND withholding_rate <= 1),
    -- FR-605: tiered rates — 'flat' applies annual_rate to the whole
    -- balance; 'marginal' applies each band's rate to the portion of the
    -- balance within that band; 'whole_balance' applies the matched
    -- band's rate to the entire balance. Bands: [{"up_to": "10000.00",
    -- "rate": "0.03650000"}, {"up_to": null, "rate": "0.01000000"}] —
    -- the last band must be unbounded (up_to null).
    tier_mode         TEXT NOT NULL DEFAULT 'flat'
                      CHECK (tier_mode IN ('flat', 'marginal', 'whole_balance')),
    tiers             JSONB NOT NULL DEFAULT '[]',
    -- FR-606: minimum-balance condition, per currency (NULL = none).
    min_balance       NUMERIC(20,6),
    effective_from    DATE NOT NULL,
    effective_to      DATE,
    -- FR-1008: the (tenant, product code) pair resolves within the
    -- tenant's own products.
    CONSTRAINT interest_terms_tenant_product_fk
        FOREIGN KEY (tenant_key, product_code) REFERENCES products(tenant_key, code),
    CHECK (effective_to IS NULL OR effective_to >= effective_from)
);

CREATE INDEX IF NOT EXISTS interest_terms_lookup_idx
    ON interest_terms (tenant_key, product_code, currency, effective_from);

-- Daily accrual records (FR-601). Append-only: corrections are explicit
-- auditable adjustments (US-403, FR-603/FR-613), never edits. Amounts are
-- stored unrounded (FR-206a); rounding happens once, at capitalisation
-- (DR-16). The inputs are recorded so every accrual is reproducible
-- (FR-602).
CREATE TABLE IF NOT EXISTS interest_accruals (
    id                UUID PRIMARY KEY,
    account_id        UUID NOT NULL REFERENCES accounts(id),
    currency          TEXT NOT NULL,
    -- The value date the accrual is attributed to (DR-12).
    accrual_date      DATE NOT NULL,
    -- The closing booked balance the accrual was computed on (FR-601).
    booked_balance    NUMERIC(20,6) NOT NULL,
    annual_rate       NUMERIC(12,8) NOT NULL,
    day_count_basis   TEXT NOT NULL,
    accrued_amount    NUMERIC(30,18) NOT NULL,
    -- FR-606: why nothing accrued despite a positive balance, when the
    -- minimum-balance condition suppressed it (NULL = normal accrual).
    suppression       TEXT,
    -- FR-602 reproducibility for tiered accruals: the mode and the
    -- bands/portions actually applied; '{}' for flat.
    tier_detail       JSONB NOT NULL DEFAULT '{}',
    terms_id          UUID NOT NULL REFERENCES interest_terms(id),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (account_id, currency, accrual_date)
);

CREATE INDEX IF NOT EXISTS interest_accruals_account_idx
    ON interest_accruals (account_id, currency, accrual_date);

-- Capitalisation postings (US-402, FR-608/DR-13): accrued interest paid
-- into the balance as principal, monthly on the last calendar day. The
-- unrounded total and the once-rounded figure (DR-16) are both recorded,
-- with the withholding breakdown (FR-610). Append-only: corrections are
-- adjustments (US-403), never edits.
CREATE TABLE IF NOT EXISTS interest_postings (
    id               UUID PRIMARY KEY,
    account_id       UUID NOT NULL REFERENCES accounts(id),
    currency         TEXT NOT NULL,
    period_start     DATE NOT NULL,
    period_end       DATE NOT NULL,
    -- The unrounded sum of the accruals in the period (FR-206a).
    accrued_total    NUMERIC(30,18) NOT NULL,
    -- Rounded exactly once, at capitalisation (DR-16).
    gross            NUMERIC(20,6) NOT NULL,
    withholding_rate NUMERIC(8,6) NOT NULL DEFAULT 0,
    withholding      NUMERIC(20,6) NOT NULL DEFAULT 0,
    -- What was paid into the balance as principal.
    net              NUMERIC(20,6) NOT NULL,
    -- The credit movement that paid it in.
    movement_id      UUID,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (account_id, currency, period_end)
);

-- Corrections (US-403, FR-603/FR-613): explicit, auditable adjustments.
-- Append-only: the target accrual or posting is never edited — what the
-- customer was told stands, and the correction is a new record beside it.
CREATE TABLE IF NOT EXISTS interest_adjustments (
    id             UUID PRIMARY KEY,
    account_id     UUID NOT NULL REFERENCES accounts(id),
    currency       TEXT NOT NULL,
    kind           TEXT NOT NULL
                   CHECK (kind IN ('accrual_restatement', 'posting_reversal')),
    target_id      UUID NOT NULL,
    -- Signed delta, unrounded.
    delta          NUMERIC(30,18) NOT NULL,
    -- The business date the delta is attributed to (the target's date).
    effective_date DATE NOT NULL,
    reason         TEXT NOT NULL,
    actor          TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS interest_adjustments_target_idx
    ON interest_adjustments (target_id);
CREATE UNIQUE INDEX IF NOT EXISTS interest_adjustments_single_reversal_idx
    ON interest_adjustments (target_id) WHERE kind = 'posting_reversal';

CREATE TABLE IF NOT EXISTS audit_log (
    id          BIGSERIAL PRIMARY KEY,
    occurred_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor       TEXT NOT NULL,
    action      TEXT NOT NULL,
    entity_type TEXT NOT NULL,
    entity_id   TEXT NOT NULL,
    detail      JSONB NOT NULL DEFAULT '{}',
    reason      TEXT
);

-- ---------------------------------------------------------------------------
-- Append-only enforcement (TR-13: "enforceable, not merely conventional").
-- Money-bearing fields are frozen at insertion. Lifecycle status (received
-- → cleared → held, FR-302) and the reason are the only mutable columns —
-- a status transition is a lifecycle event, not a correction (FR-902).
-- ---------------------------------------------------------------------------

CREATE OR REPLACE FUNCTION reject_mutation() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
    END IF;
    -- movements: UPDATE allowed only for status/reason transitions.
    IF TG_TABLE_NAME = 'movements' THEN
        IF NEW.id IS DISTINCT FROM OLD.id
          OR NEW.account_id IS DISTINCT FROM OLD.account_id
          OR NEW.currency IS DISTINCT FROM OLD.currency
          OR NEW.amount IS DISTINCT FROM OLD.amount
          OR NEW.direction IS DISTINCT FROM OLD.direction
          OR NEW.value_date IS DISTINCT FROM OLD.value_date
          OR NEW.booking_date IS DISTINCT FROM OLD.booking_date
          OR NEW.channel IS DISTINCT FROM OLD.channel
          OR NEW.counterparty IS DISTINCT FROM OLD.counterparty
          OR NEW.counterpart_movement_id IS DISTINCT FROM OLD.counterpart_movement_id
          OR NEW.reference IS DISTINCT FROM OLD.reference
          OR NEW.source_of_funds IS DISTINCT FROM OLD.source_of_funds
          OR NEW.ownership_class IS DISTINCT FROM OLD.ownership_class
          OR NEW.recorded_at IS DISTINCT FROM OLD.recorded_at
          OR NEW.initiated_by IS DISTINCT FROM OLD.initiated_by
          OR NEW.approved_by IS DISTINCT FROM OLD.approved_by
        THEN
            RAISE EXCEPTION '% is append-only: only status and reason may change',
                TG_TABLE_NAME;
        END IF;
        -- Explicit lifecycle transition allowlist (FR-302 / WS 1.1):
        -- received -> cleared | held | failed | cancelled
        -- held     -> cleared | failed | cancelled
        -- cleared  -> reversed
        -- Same-status updates are allowed only to amend `reason`.
        IF NEW.status = OLD.status THEN
            IF NEW.reason IS DISTINCT FROM OLD.reason THEN
                RETURN NEW;
            END IF;
            RAISE EXCEPTION 'movements update must change status or reason';
        END IF;
        IF NOT (
            (OLD.status = 'received' AND NEW.status IN ('cleared', 'held', 'failed', 'cancelled'))
            OR (OLD.status = 'held' AND NEW.status IN ('cleared', 'failed', 'cancelled'))
            OR (OLD.status = 'cleared' AND NEW.status = 'reversed')
            OR (OLD.status = 'cleared' AND OLD.direction = 'credit' AND NEW.status = 'held')
        ) THEN
            RAISE EXCEPTION 'movement is % — it cannot move to %',
                OLD.status, NEW.status;
        END IF;
        RETURN NEW;
    ELSIF TG_TABLE_NAME = 'event_outbox' THEN
        -- Outbox rows are immutable except for marking `published_at` once.
        IF NEW.seq IS DISTINCT FROM OLD.seq
            OR NEW.event_id IS DISTINCT FROM OLD.event_id
            OR NEW.tenant_key IS DISTINCT FROM OLD.tenant_key
            OR NEW.account_id IS DISTINCT FROM OLD.account_id
            OR NEW.currency IS DISTINCT FROM OLD.currency
            OR NEW.event_type IS DISTINCT FROM OLD.event_type
            OR NEW.schema_version IS DISTINCT FROM OLD.schema_version
            OR NEW.payload IS DISTINCT FROM OLD.payload
            OR NEW.created_at IS DISTINCT FROM OLD.created_at
            OR OLD.published_at IS NOT NULL
            OR NEW.published_at IS NULL
        THEN
            RAISE EXCEPTION 'event_outbox is append-only: only unpublished -> published_at is permitted';
        END IF;
        RETURN NEW;
    END IF;
    RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS movements_no_update ON movements;
CREATE TRIGGER movements_no_update
    BEFORE UPDATE ON movements
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS movements_no_delete ON movements;
CREATE TRIGGER movements_no_delete
    BEFORE DELETE ON movements
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS audit_no_update ON audit_log;
CREATE TRIGGER audit_no_update
    BEFORE UPDATE ON audit_log
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS audit_no_delete ON audit_log;
CREATE TRIGGER audit_no_delete
    BEFORE DELETE ON audit_log
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_terms_no_update ON interest_terms;
CREATE TRIGGER interest_terms_no_update
    BEFORE UPDATE ON interest_terms
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_terms_no_delete ON interest_terms;
CREATE TRIGGER interest_terms_no_delete
    BEFORE DELETE ON interest_terms
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS customer_limits_no_update ON customer_limits;
CREATE TRIGGER customer_limits_no_update
    BEFORE UPDATE ON customer_limits
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS customer_limits_no_delete ON customer_limits;
CREATE TRIGGER customer_limits_no_delete
    BEFORE DELETE ON customer_limits
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS screening_overrides_no_update ON screening_overrides;
CREATE TRIGGER screening_overrides_no_update
    BEFORE UPDATE ON screening_overrides
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS screening_overrides_no_delete ON screening_overrides;
CREATE TRIGGER screening_overrides_no_delete
    BEFORE DELETE ON screening_overrides
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS dispute_events_no_update ON dispute_events;
CREATE TRIGGER dispute_events_no_update
    BEFORE UPDATE ON dispute_events
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS dispute_events_no_delete ON dispute_events;
CREATE TRIGGER dispute_events_no_delete
    BEFORE DELETE ON dispute_events
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS fee_policies_no_update ON fee_policies;
CREATE TRIGGER fee_policies_no_update
    BEFORE UPDATE ON fee_policies
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS fee_policies_no_delete ON fee_policies;
CREATE TRIGGER fee_policies_no_delete
    BEFORE DELETE ON fee_policies
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS migration_history_no_update ON migration_history;
CREATE TRIGGER migration_history_no_update
    BEFORE UPDATE ON migration_history
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS migration_history_no_delete ON migration_history;
CREATE TRIGGER migration_history_no_delete
    BEFORE DELETE ON migration_history
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS migration_documents_no_update ON migration_documents;
CREATE TRIGGER migration_documents_no_update
    BEFORE UPDATE ON migration_documents
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS migration_documents_no_delete ON migration_documents;
CREATE TRIGGER migration_documents_no_delete
    BEFORE DELETE ON migration_documents
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS migration_exceptions_no_update ON migration_exceptions;
CREATE TRIGGER migration_exceptions_no_update
    BEFORE UPDATE ON migration_exceptions
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS migration_exceptions_no_delete ON migration_exceptions;
CREATE TRIGGER migration_exceptions_no_delete
    BEFORE DELETE ON migration_exceptions
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS tenant_disclosures_no_update ON tenant_disclosures;
CREATE TRIGGER tenant_disclosures_no_update
    BEFORE UPDATE ON tenant_disclosures
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS tenant_disclosures_no_delete ON tenant_disclosures;
CREATE TRIGGER tenant_disclosures_no_delete
    BEFORE DELETE ON tenant_disclosures
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS tenant_change_approvals_no_update ON tenant_change_approvals;
CREATE TRIGGER tenant_change_approvals_no_update
    BEFORE UPDATE ON tenant_change_approvals
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS tenant_change_approvals_no_delete ON tenant_change_approvals;
CREATE TRIGGER tenant_change_approvals_no_delete
    BEFORE DELETE ON tenant_change_approvals
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_accruals_no_update ON interest_accruals;
CREATE TRIGGER interest_accruals_no_update
    BEFORE UPDATE ON interest_accruals
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_accruals_no_delete ON interest_accruals;
CREATE TRIGGER interest_accruals_no_delete
    BEFORE DELETE ON interest_accruals
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_postings_no_update ON interest_postings;
CREATE TRIGGER interest_postings_no_update
    BEFORE UPDATE ON interest_postings
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_postings_no_delete ON interest_postings;
CREATE TRIGGER interest_postings_no_delete
    BEFORE DELETE ON interest_postings
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_adjustments_no_update ON interest_adjustments;
CREATE TRIGGER interest_adjustments_no_update
    BEFORE UPDATE ON interest_adjustments
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS interest_adjustments_no_delete ON interest_adjustments;
CREATE TRIGGER interest_adjustments_no_delete
    BEFORE DELETE ON interest_adjustments
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

-- ---------------------------------------------------------------------------
-- WS 2.6 (TR-06, TR-08, TR-09, TR-10, DR-21): the transactional outbox —
-- the event stream for the downstream GL consumer. Recording rides the
-- same ACID transaction as every movements write: a committed movement is
-- never missing from the stream, and no event exists for a movement that
-- did not commit. Publishing is a seam (decision (a)): seq order and the
-- (tenant_key, account_id) key are the per-account ordering contract a
-- deployment-layer relay honours (TR-09).
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS event_outbox (
    seq            BIGSERIAL PRIMARY KEY,
    event_id       UUID NOT NULL UNIQUE,
    tenant_key     TEXT NOT NULL,
    account_id     UUID NOT NULL REFERENCES accounts(id),
    currency       TEXT,
    event_type     TEXT NOT NULL,
    schema_version INT NOT NULL,
    payload        JSONB NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    published_at   TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS event_outbox_unpublished_idx
    ON event_outbox (seq) WHERE published_at IS NULL;

CREATE INDEX IF NOT EXISTS event_outbox_account_idx
    ON event_outbox (tenant_key, account_id, seq);

DROP TRIGGER IF EXISTS event_outbox_no_update ON event_outbox;
CREATE TRIGGER event_outbox_no_update
    BEFORE UPDATE ON event_outbox
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

DROP TRIGGER IF EXISTS event_outbox_no_delete ON event_outbox;
CREATE TRIGGER event_outbox_no_delete
    BEFORE DELETE ON event_outbox
    FOR EACH ROW EXECUTE FUNCTION reject_mutation();

-- ---------------------------------------------------------------------------
-- WS 3.1: referential integrity and hot-path indexes. Added NOT VALID so an
-- existing deployment keeps its history while every new row is enforced.
-- ---------------------------------------------------------------------------
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'fee_policies_product_fk' AND conrelid = 'fee_policies'::regclass) THEN
        ALTER TABLE fee_policies ADD CONSTRAINT fee_policies_product_fk
            FOREIGN KEY (tenant_key, product_code) REFERENCES products (tenant_key, code) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'migration_batches_tenant_fk' AND conrelid = 'migration_batches'::regclass) THEN
        ALTER TABLE migration_batches ADD CONSTRAINT migration_batches_tenant_fk
            FOREIGN KEY (tenant) REFERENCES tenants (tenant_key) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'movements_balance_fk' AND conrelid = 'movements'::regclass) THEN
        ALTER TABLE movements ADD CONSTRAINT movements_balance_fk
            FOREIGN KEY (account_id, currency) REFERENCES balances (account_id, currency) NOT VALID;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS audit_log_entity_idx ON audit_log (entity_type, entity_id);
CREATE INDEX IF NOT EXISTS audit_log_occurred_idx ON audit_log (occurred_at);
CREATE INDEX IF NOT EXISTS audit_log_account_idx ON audit_log ((detail->>'account_id'));
CREATE INDEX IF NOT EXISTS account_owners_party_idx ON account_owners (party_id, role);
CREATE INDEX IF NOT EXISTS migration_openings_account_idx ON migration_openings (account_id);
-- WS 3.1: remaining referential integrity constraints and hot-path indexes.
-- Added NOT VALID so existing deployments retain history while all new rows
-- are enforced by the database.

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'movements_counterpart_fk' AND conrelid = 'movements'::regclass) THEN
        ALTER TABLE movements ADD CONSTRAINT movements_counterpart_fk
            FOREIGN KEY (counterpart_movement_id) REFERENCES movements (id) DEFERRABLE INITIALLY DEFERRED NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'operations_tenant_fk' AND conrelid = 'operations'::regclass) THEN
        ALTER TABLE operations ADD CONSTRAINT operations_tenant_fk
            FOREIGN KEY (tenant_key) REFERENCES tenants (tenant_key) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'event_outbox_tenant_fk' AND conrelid = 'event_outbox'::regclass) THEN
        ALTER TABLE event_outbox ADD CONSTRAINT event_outbox_tenant_fk
            FOREIGN KEY (tenant_key) REFERENCES tenants (tenant_key) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'payments_reservation_fk' AND conrelid = 'payments'::regclass) THEN
        ALTER TABLE payments ADD CONSTRAINT payments_reservation_fk
            FOREIGN KEY (reservation_movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'payment_events_schedule_fk' AND conrelid = 'payment_events'::regclass) THEN
        ALTER TABLE payment_events ADD CONSTRAINT payment_events_schedule_fk
            FOREIGN KEY (schedule_id) REFERENCES payment_schedules (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'dispute_events_movement_fk' AND conrelid = 'dispute_events'::regclass) THEN
        ALTER TABLE dispute_events ADD CONSTRAINT dispute_events_movement_fk
            FOREIGN KEY (movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'reimbursement_claims_paid_fk' AND conrelid = 'reimbursement_claims'::regclass) THEN
        ALTER TABLE reimbursement_claims ADD CONSTRAINT reimbursement_claims_paid_fk
            FOREIGN KEY (paid_movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'interest_postings_movement_fk' AND conrelid = 'interest_postings'::regclass) THEN
        ALTER TABLE interest_postings ADD CONSTRAINT interest_postings_movement_fk
            FOREIGN KEY (movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS movements_reference_idx
    ON movements (reference) WHERE reference IS NOT NULL;
CREATE INDEX IF NOT EXISTS payments_beneficiary_status_idx
    ON payments (beneficiary_id, status);
CREATE INDEX IF NOT EXISTS payments_pending_expected_idx
    ON payments (status, expected_by) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS payment_schedules_due_idx
    ON payment_schedules (status, next_run_date) WHERE status = 'active';
CREATE INDEX IF NOT EXISTS screening_decisions_beneficiary_idx
    ON screening_decisions (beneficiary_id);
CREATE INDEX IF NOT EXISTS screening_decisions_account_idx
    ON screening_decisions (account_id);
CREATE INDEX IF NOT EXISTS fee_policies_lookup_idx
    ON fee_policies (tenant_key, product_code, effective_from DESC, id DESC);
CREATE INDEX IF NOT EXISTS customer_limits_lookup_idx
    ON customer_limits (tenant_key, customer_id, scope, effective_from DESC, id DESC);
-- WS 3.1 follow-up: first-class tenant_key / account_id on audit_log
-- and indexed movement_id on event_outbox.

ALTER TABLE audit_log
    ADD COLUMN IF NOT EXISTS tenant_key TEXT,
    ADD COLUMN IF NOT EXISTS account_id UUID;

CREATE INDEX IF NOT EXISTS audit_log_account_time_idx
    ON audit_log (account_id, occurred_at, id) WHERE account_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS audit_log_tenant_time_idx
    ON audit_log (tenant_key, occurred_at, id) WHERE tenant_key IS NOT NULL;

ALTER TABLE event_outbox
    ADD COLUMN IF NOT EXISTS movement_id UUID;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'event_outbox_movement_fk'
          AND conrelid = 'event_outbox'::regclass
    ) THEN
        ALTER TABLE event_outbox
            ADD CONSTRAINT event_outbox_movement_fk
            FOREIGN KEY (movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS event_outbox_movement_idx
    ON event_outbox (movement_id) WHERE movement_id IS NOT NULL;

-- ---------------------------------------------------------------------------
-- R10: tenant FX pricing bounds (migration 0004).
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS fx_pricing_policies (
    tenant_key      TEXT PRIMARY KEY REFERENCES tenants(tenant_key),
    min_spread      NUMERIC(20,10) NOT NULL CHECK (min_spread >= 0),
    max_ttl_seconds BIGINT NOT NULL CHECK (max_ttl_seconds > 0),
    actor           TEXT NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ---------------------------------------------------------------------------
-- R12: database-enforced uniqueness for carried holds (migration 0005).
-- ---------------------------------------------------------------------------
CREATE UNIQUE INDEX IF NOT EXISTS migration_open_items_hold_unique_idx
    ON migration_open_items (batch_id, source_account_id, (payload->>'currency'))
    WHERE kind = 'hold';

-- ---------------------------------------------------------------------------
-- 0007: Native PostgreSQL declarative partitioning for per-account sharding
-- within each physical shard (`event_outbox` partitioned by HASH (account_id)
-- across 16 partitions).
-- ---------------------------------------------------------------------------

CREATE OR REPLACE FUNCTION reject_mutation() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
    END IF;
    -- movements: UPDATE allowed only for status/reason transitions.
    IF TG_TABLE_NAME = 'movements' THEN
        IF NEW.id IS DISTINCT FROM OLD.id
          OR NEW.account_id IS DISTINCT FROM OLD.account_id
          OR NEW.currency IS DISTINCT FROM OLD.currency
          OR NEW.amount IS DISTINCT FROM OLD.amount
          OR NEW.direction IS DISTINCT FROM OLD.direction
          OR NEW.value_date IS DISTINCT FROM OLD.value_date
          OR NEW.booking_date IS DISTINCT FROM OLD.booking_date
          OR NEW.channel IS DISTINCT FROM OLD.channel
          OR NEW.counterparty IS DISTINCT FROM OLD.counterparty
          OR NEW.counterpart_movement_id IS DISTINCT FROM OLD.counterpart_movement_id
          OR NEW.reference IS DISTINCT FROM OLD.reference
          OR NEW.source_of_funds IS DISTINCT FROM OLD.source_of_funds
          OR NEW.ownership_class IS DISTINCT FROM OLD.ownership_class
          OR NEW.recorded_at IS DISTINCT FROM OLD.recorded_at
          OR NEW.initiated_by IS DISTINCT FROM OLD.initiated_by
          OR NEW.approved_by IS DISTINCT FROM OLD.approved_by
        THEN
            RAISE EXCEPTION '% is append-only: only status and reason may change',
                TG_TABLE_NAME;
        END IF;
        IF NEW.status = OLD.status THEN
            IF NEW.reason IS DISTINCT FROM OLD.reason THEN
                RETURN NEW;
            END IF;
            RAISE EXCEPTION 'movements update must change status or reason';
        END IF;
        IF NOT (
            (OLD.status = 'received' AND NEW.status IN ('cleared', 'held', 'failed', 'cancelled'))
            OR (OLD.status = 'held' AND NEW.status IN ('cleared', 'failed', 'cancelled'))
            OR (OLD.status = 'cleared' AND NEW.status = 'reversed')
        ) THEN
            RAISE EXCEPTION 'illegal movement status transition: % -> %',
                OLD.status, NEW.status;
        END IF;
        RETURN NEW;
    ELSIF TG_TABLE_NAME = 'event_outbox' OR TG_TABLE_NAME LIKE 'event_outbox_p%' THEN
        IF OLD.published_at IS NULL
          AND NEW.published_at IS NOT NULL
          AND NEW.seq = OLD.seq
          AND NEW.event_id = OLD.event_id
          AND NEW.tenant_key = OLD.tenant_key
          AND NEW.account_id = OLD.account_id
          AND NEW.currency IS NOT DISTINCT FROM OLD.currency
          AND NEW.event_type = OLD.event_type
          AND NEW.schema_version = OLD.schema_version
          AND NEW.payload = OLD.payload
          AND NEW.created_at = OLD.created_at
          AND NEW.movement_id IS NOT DISTINCT FROM OLD.movement_id
        THEN
            RETURN NEW;
        END IF;
        RAISE EXCEPTION 'event_outbox is append-only: only unpublished -> published_at is permitted';
    END IF;
    RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
END;
$$ LANGUAGE plpgsql;

DO $$
DECLARE
    is_partitioned CHAR;
BEGIN
    SELECT relkind INTO is_partitioned
    FROM pg_class
    WHERE oid = 'event_outbox'::regclass;

    IF is_partitioned <> 'p' THEN
        CREATE TABLE event_outbox_partitioned (
            seq            BIGINT GENERATED BY DEFAULT AS IDENTITY,
            event_id       UUID NOT NULL,
            tenant_key     TEXT NOT NULL,
            account_id     UUID NOT NULL REFERENCES accounts(id),
            currency       TEXT,
            event_type     TEXT NOT NULL,
            schema_version INT NOT NULL,
            payload        JSONB NOT NULL,
            created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
            published_at   TIMESTAMPTZ,
            movement_id    UUID,
            PRIMARY KEY (account_id, seq),
            UNIQUE (account_id, event_id)
        ) PARTITION BY HASH (account_id);

        FOR i IN 0..15 LOOP
            EXECUTE format(
                'CREATE TABLE event_outbox_p%s PARTITION OF event_outbox_partitioned FOR VALUES WITH (MODULUS 16, REMAINDER %s)',
                i, i
            );
        END LOOP;

        INSERT INTO event_outbox_partitioned (
            seq, event_id, tenant_key, account_id, currency, event_type,
            schema_version, payload, created_at, published_at, movement_id
        )
        SELECT
            seq, event_id, tenant_key, account_id, currency, event_type,
            schema_version, payload, created_at, published_at, movement_id
        FROM event_outbox;

        PERFORM setval(
            pg_get_serial_sequence('event_outbox_partitioned', 'seq'),
            COALESCE((SELECT MAX(seq) FROM event_outbox_partitioned), 1),
            (SELECT EXISTS (SELECT 1 FROM event_outbox_partitioned))
        );

        DROP TABLE event_outbox;
        ALTER TABLE event_outbox_partitioned RENAME TO event_outbox;

        ALTER TABLE event_outbox ADD CONSTRAINT event_outbox_tenant_fk
            FOREIGN KEY (tenant_key) REFERENCES tenants (tenant_key);
        ALTER TABLE event_outbox ADD CONSTRAINT event_outbox_movement_fk
            FOREIGN KEY (movement_id) REFERENCES movements (id);

        CREATE INDEX event_outbox_unpublished_idx
            ON event_outbox (seq) WHERE published_at IS NULL;
        CREATE INDEX event_outbox_account_idx
            ON event_outbox (tenant_key, account_id, seq);
        CREATE INDEX event_outbox_movement_idx
            ON event_outbox (movement_id) WHERE movement_id IS NOT NULL;

        CREATE TRIGGER event_outbox_no_update
            BEFORE UPDATE ON event_outbox
            FOR EACH ROW EXECUTE FUNCTION reject_mutation();
        CREATE TRIGGER event_outbox_no_delete
            BEFORE DELETE ON event_outbox
            FOR EACH ROW EXECUTE FUNCTION reject_mutation();
    END IF;
END $$;

-- ---------------------------------------------------------------------------
-- 0008: Tamper-evident ledger data signing (per-(account_id, currency)
-- transactional `chain_seq` + HMAC-SHA256 `row_mac` on `movements`).
-- ---------------------------------------------------------------------------

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS last_seq BIGINT NOT NULL DEFAULT 0;

ALTER TABLE movements
    ADD COLUMN IF NOT EXISTS chain_seq BIGINT,
    ADD COLUMN IF NOT EXISTS row_mac BYTEA;

CREATE UNIQUE INDEX IF NOT EXISTS movements_account_currency_chain_seq_idx
    ON movements (account_id, currency, chain_seq)
    WHERE chain_seq IS NOT NULL;

CREATE OR REPLACE FUNCTION reject_mutation() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
    END IF;
    IF TG_TABLE_NAME = 'movements' THEN
        IF NEW.id IS DISTINCT FROM OLD.id
          OR NEW.account_id IS DISTINCT FROM OLD.account_id
          OR NEW.currency IS DISTINCT FROM OLD.currency
          OR NEW.amount IS DISTINCT FROM OLD.amount
          OR NEW.direction IS DISTINCT FROM OLD.direction
          OR NEW.value_date IS DISTINCT FROM OLD.value_date
          OR NEW.booking_date IS DISTINCT FROM OLD.booking_date
          OR NEW.channel IS DISTINCT FROM OLD.channel
          OR NEW.counterparty IS DISTINCT FROM OLD.counterparty
          OR NEW.counterpart_movement_id IS DISTINCT FROM OLD.counterpart_movement_id
          OR NEW.reference IS DISTINCT FROM OLD.reference
          OR NEW.source_of_funds IS DISTINCT FROM OLD.source_of_funds
          OR NEW.ownership_class IS DISTINCT FROM OLD.ownership_class
          OR NEW.recorded_at IS DISTINCT FROM OLD.recorded_at
          OR NEW.initiated_by IS DISTINCT FROM OLD.initiated_by
          OR NEW.approved_by IS DISTINCT FROM OLD.approved_by
          OR NEW.chain_seq IS DISTINCT FROM OLD.chain_seq
          OR NEW.row_mac IS DISTINCT FROM OLD.row_mac
        THEN
            RAISE EXCEPTION '% is append-only: only status and reason may change',
                TG_TABLE_NAME;
        END IF;
        IF NEW.status = OLD.status THEN
            IF NEW.reason IS DISTINCT FROM OLD.reason THEN
                RETURN NEW;
            END IF;
            RAISE EXCEPTION 'movements update must change status or reason';
        END IF;
        IF NOT (
            (OLD.status = 'received' AND NEW.status IN ('cleared', 'held', 'failed', 'cancelled'))
            OR (OLD.status = 'held' AND NEW.status IN ('cleared', 'failed', 'cancelled'))
            OR (OLD.status = 'cleared' AND NEW.status = 'reversed')
        ) THEN
            RAISE EXCEPTION 'illegal movement status transition: % -> %',
                OLD.status, NEW.status;
        END IF;
        RETURN NEW;
    ELSIF TG_TABLE_NAME = 'event_outbox' OR TG_TABLE_NAME LIKE 'event_outbox_p%' THEN
        IF OLD.published_at IS NULL
          AND NEW.published_at IS NOT NULL
          AND NEW.seq = OLD.seq
          AND NEW.event_id = OLD.event_id
          AND NEW.tenant_key = OLD.tenant_key
          AND NEW.account_id = OLD.account_id
          AND NEW.currency IS NOT DISTINCT FROM OLD.currency
          AND NEW.event_type = OLD.event_type
          AND NEW.schema_version = OLD.schema_version
          AND NEW.payload = OLD.payload
          AND NEW.created_at = OLD.created_at
          AND NEW.movement_id IS NOT DISTINCT FROM OLD.movement_id
        THEN
            RETURN NEW;
        END IF;
        RAISE EXCEPTION 'event_outbox is append-only: only unpublished -> published_at is permitted';
    END IF;
    RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
END;
$$ LANGUAGE plpgsql;

-- ---------------------------------------------------------------------------
-- 0009: Security hardening (C-2 SoD, H-2 fee uniqueness, H-6 immutability).
-- ---------------------------------------------------------------------------

CREATE OR REPLACE FUNCTION reject_mutation() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
    END IF;
    -- movements: UPDATE allowed only for status/reason transitions.
    IF TG_TABLE_NAME = 'movements' THEN
        IF NEW.id IS DISTINCT FROM OLD.id
          OR NEW.account_id IS DISTINCT FROM OLD.account_id
          OR NEW.currency IS DISTINCT FROM OLD.currency
          OR NEW.amount IS DISTINCT FROM OLD.amount
          OR NEW.direction IS DISTINCT FROM OLD.direction
          OR NEW.value_date IS DISTINCT FROM OLD.value_date
          OR NEW.booking_date IS DISTINCT FROM OLD.booking_date
          OR NEW.channel IS DISTINCT FROM OLD.channel
          OR NEW.counterparty IS DISTINCT FROM OLD.counterparty
          OR NEW.counterpart_movement_id IS DISTINCT FROM OLD.counterpart_movement_id
          OR NEW.reference IS DISTINCT FROM OLD.reference
          OR NEW.source_of_funds IS DISTINCT FROM OLD.source_of_funds
          OR NEW.ownership_class IS DISTINCT FROM OLD.ownership_class
          OR NEW.recorded_at IS DISTINCT FROM OLD.recorded_at
          OR NEW.initiated_by IS DISTINCT FROM OLD.initiated_by
          OR NEW.approved_by IS DISTINCT FROM OLD.approved_by
          OR NEW.chain_seq IS DISTINCT FROM OLD.chain_seq
          OR NEW.row_mac IS DISTINCT FROM OLD.row_mac
        THEN
            RAISE EXCEPTION '% is append-only: only status and reason may change',
                TG_TABLE_NAME;
        END IF;
        IF NEW.status = OLD.status THEN
            IF NEW.reason IS DISTINCT FROM OLD.reason THEN
                RETURN NEW;
            END IF;
            RAISE EXCEPTION 'movements update must change status or reason';
        END IF;
        IF NOT (
            (OLD.status = 'received' AND NEW.status IN ('cleared', 'held', 'failed', 'cancelled'))
            OR (OLD.status = 'held' AND NEW.status IN ('cleared', 'failed', 'cancelled'))
            OR (OLD.status = 'cleared' AND NEW.status = 'reversed')
            OR (OLD.status = 'cleared' AND OLD.direction = 'credit' AND NEW.status = 'held')
        ) THEN
            RAISE EXCEPTION 'movement is % — it cannot move to %',
                OLD.status, NEW.status;
        END IF;
        RETURN NEW;
    ELSIF TG_TABLE_NAME = 'event_outbox' OR TG_TABLE_NAME LIKE 'event_outbox_p%' THEN
        IF OLD.published_at IS NULL
          AND NEW.published_at IS NOT NULL
          AND NEW.seq = OLD.seq
          AND NEW.event_id = OLD.event_id
          AND NEW.tenant_key = OLD.tenant_key
          AND NEW.account_id = OLD.account_id
          AND NEW.currency IS NOT DISTINCT FROM OLD.currency
          AND NEW.event_type = OLD.event_type
          AND NEW.schema_version = OLD.schema_version
          AND NEW.payload = OLD.payload
          AND NEW.created_at = OLD.created_at
          AND NEW.movement_id IS NOT DISTINCT FROM OLD.movement_id
        THEN
            RETURN NEW;
        END IF;
        RAISE EXCEPTION 'event_outbox is append-only: only unpublished -> published_at is permitted';
    END IF;
    RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION reject_truncate() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION '% is append-only: TRUNCATE not permitted', TG_TABLE_NAME;
END;
$$ LANGUAGE plpgsql;

DO $$
DECLARE
    tbl TEXT;
    append_only_tables TEXT[] := ARRAY[
        'movements',
        'audit_log',
        'event_outbox',
        'interest_terms',
        'customer_limits',
        'screening_overrides',
        'dispute_events',
        'fee_policies',
        'migration_history',
        'migration_documents',
        'migration_exceptions',
        'tenant_disclosures',
        'tenant_change_approvals',
        'interest_accruals',
        'interest_postings',
        'interest_adjustments'
    ];
BEGIN
    FOREACH tbl IN ARRAY append_only_tables LOOP
        EXECUTE format('DROP TRIGGER IF EXISTS %I ON %I', tbl || '_no_truncate', tbl);
        EXECUTE format(
            'CREATE TRIGGER %I BEFORE TRUNCATE ON %I FOR EACH STATEMENT EXECUTE FUNCTION reject_truncate()',
            tbl || '_no_truncate',
            tbl
        );
    END LOOP;
END $$;

CREATE UNIQUE INDEX IF NOT EXISTS movements_fee_unique_idx
    ON movements (account_id, reference)
    WHERE channel = 'fee' AND reference IS NOT NULL;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'reimbursement_claims_sod_chk'
          AND conrelid = 'reimbursement_claims'::regclass
    ) THEN
        ALTER TABLE reimbursement_claims
            ADD CONSTRAINT reimbursement_claims_sod_chk
            CHECK (decided_by IS NULL OR btrim(decided_by) <> btrim(raised_by))
            NOT VALID;
    END IF;
END $$;

-- ---------------------------------------------------------------------------
-- 0010: Ledger hash-chain tip MAC (H-1) & tenant Row-Level Security (H-6).
-- ---------------------------------------------------------------------------

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS tip_mac BYTEA;

DO $$
DECLARE
    tbl TEXT;
    tenant_tables TEXT[] := ARRAY[
        'products',
        'tenant_disclosures',
        'tenant_change_authority',
        'tenant_change_requests',
        'fx_rates',
        'fx_pricing_policies',
        'payment_configs',
        'funding_positions',
        'customer_limits',
        'fraud_control_settings',
        'dispute_clock_settings',
        'reimbursement_markets',
        'reimbursement_claims',
        'dormancy_settings',
        'fee_policies',
        'operations',
        'event_outbox'
    ];
    account_scoped_tables TEXT[] := ARRAY[
        'account_owners',
        'balances',
        'movements',
        'beneficiaries',
        'payments',
        'account_mandates',
        'hold_details',
        'disputes'
    ];
BEGIN
    FOREACH tbl IN ARRAY tenant_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            ) WITH CHECK (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            )',
            tbl || '_tenant_isolation',
            tbl
        );
    END LOOP;

    ALTER TABLE accounts ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS accounts_tenant_isolation ON accounts;
    CREATE POLICY accounts_tenant_isolation ON accounts
        USING (
            EXISTS (
                SELECT 1 FROM products p
                WHERE p.id = accounts.product_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1 FROM products p
                WHERE p.id = accounts.product_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    FOREACH tbl IN ARRAY account_scoped_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = %I.account_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            ) WITH CHECK (
                EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = %I.account_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            )',
            tbl || '_tenant_isolation',
            tbl,
            tbl,
            tbl
        );
    END LOOP;
END $$;

-- ---------------------------------------------------------------------------
-- 0012: Fail-closed tenant RLS on `audit_log` (H-2 Round 3).
-- ---------------------------------------------------------------------------
ALTER TABLE audit_log ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS audit_log_tenant_isolation ON audit_log;
CREATE POLICY audit_log_tenant_isolation ON audit_log
    USING (
        tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
    )
    WITH CHECK (
        tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
    );

-- ---------------------------------------------------------------------------
-- 0013: Denormalize `tenant_key` for direct RLS on `balances`, `movements`,
--       and `payments` & index `audit_log` JSONB account lookup (P2-3, P1-2).
-- ---------------------------------------------------------------------------
ALTER TABLE balances ADD COLUMN IF NOT EXISTS tenant_key TEXT;
ALTER TABLE movements ADD COLUMN IF NOT EXISTS tenant_key TEXT;
ALTER TABLE payments ADD COLUMN IF NOT EXISTS tenant_key TEXT;

UPDATE balances b
SET tenant_key = p.tenant_key
FROM accounts a
JOIN products p ON p.id = a.product_id
WHERE a.id = b.account_id AND b.tenant_key IS NULL;

UPDATE movements m
SET tenant_key = p.tenant_key
FROM accounts a
JOIN products p ON p.id = a.product_id
WHERE a.id = m.account_id AND m.tenant_key IS NULL;

UPDATE payments pay
SET tenant_key = p.tenant_key
FROM accounts a
JOIN products p ON p.id = a.product_id
WHERE a.id = pay.account_id AND pay.tenant_key IS NULL;

CREATE OR REPLACE FUNCTION set_tenant_key_from_account()
RETURNS TRIGGER AS $$
DECLARE
    acct_tenant TEXT;
BEGIN
    SELECT p.tenant_key INTO acct_tenant
    FROM accounts a
    JOIN products p ON p.id = a.product_id
    WHERE a.id = NEW.account_id;

    IF acct_tenant IS NULL THEN
        RAISE EXCEPTION 'cannot resolve tenant_key for account %', NEW.account_id;
    END IF;

    IF NEW.tenant_key IS NOT NULL AND NEW.tenant_key <> acct_tenant THEN
        RAISE EXCEPTION 'tenant_key % does not match account % tenant %',
            NEW.tenant_key, NEW.account_id, acct_tenant;
    END IF;

    NEW.tenant_key := acct_tenant;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS balances_set_tenant_key ON balances;
CREATE TRIGGER balances_set_tenant_key
    BEFORE INSERT ON balances
    FOR EACH ROW EXECUTE FUNCTION set_tenant_key_from_account();

DROP TRIGGER IF EXISTS movements_set_tenant_key ON movements;
CREATE TRIGGER movements_set_tenant_key
    BEFORE INSERT ON movements
    FOR EACH ROW EXECUTE FUNCTION set_tenant_key_from_account();

DROP TRIGGER IF EXISTS payments_set_tenant_key ON payments;
CREATE TRIGGER payments_set_tenant_key
    BEFORE INSERT ON payments
    FOR EACH ROW EXECUTE FUNCTION set_tenant_key_from_account();

CREATE INDEX IF NOT EXISTS balances_tenant_account_idx
    ON balances (tenant_key, account_id);
CREATE INDEX IF NOT EXISTS movements_tenant_account_idx
    ON movements (tenant_key, account_id);
CREATE INDEX IF NOT EXISTS payments_tenant_account_idx
    ON payments (tenant_key, account_id);

DO $$
DECLARE
    tbl TEXT;
    fast_rls_tables TEXT[] := ARRAY['balances', 'movements', 'payments'];
BEGIN
    FOREACH tbl IN ARRAY fast_rls_tables LOOP
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            ) WITH CHECK (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            )',
            tbl || '_tenant_isolation',
            tbl
        );
    END LOOP;
END $$;

CREATE INDEX IF NOT EXISTS audit_log_detail_account_idx
    ON audit_log ((detail->>'account_id'))
    WHERE detail->>'account_id' IS NOT NULL;

-- ---------------------------------------------------------------------------
-- 0014: Ledger MAC key-versioning (`key_id`) for zero-downtime secret
--       rotation (H-3).
-- ---------------------------------------------------------------------------
ALTER TABLE movements
    ADD COLUMN IF NOT EXISTS key_id SMALLINT NOT NULL DEFAULT 1;

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS key_id SMALLINT NOT NULL DEFAULT 1;

-- ---------------------------------------------------------------------------
-- 0015: Hot-path indexes for Back Office queues and cursor pagination
--       (`BE-103`, `docs/back-office-openapi.yaml`).
-- ---------------------------------------------------------------------------

CREATE INDEX IF NOT EXISTS accounts_status_opened_id_idx
    ON accounts (status, opened_on, id DESC);

CREATE INDEX IF NOT EXISTS payments_tenant_status_submitted_id_idx
    ON payments (tenant_key, status, submitted_at, id DESC);

CREATE INDEX IF NOT EXISTS screening_decisions_queue_idx
    ON screening_decisions (decision, origin, created_at, id DESC);

CREATE INDEX IF NOT EXISTS hold_details_status_expires_idx
    ON hold_details (status, expires_at, id DESC);

CREATE INDEX IF NOT EXISTS audit_log_tenant_id_desc_idx
    ON audit_log (tenant_key, id DESC);

-- ---------------------------------------------------------------------------
-- 0016: Freeze `movements.tenant_key` and `movements.key_id` in
--       `reject_mutation()`, and sync `movements.key_id` from `balances.key_id`
--       on insert so rotated `MacKeyRing` versions are stamped atomically.
-- ---------------------------------------------------------------------------

CREATE OR REPLACE FUNCTION reject_mutation() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
    END IF;
    IF TG_TABLE_NAME = 'movements' THEN
        IF NEW.id IS DISTINCT FROM OLD.id
          OR NEW.account_id IS DISTINCT FROM OLD.account_id
          OR NEW.currency IS DISTINCT FROM OLD.currency
          OR NEW.amount IS DISTINCT FROM OLD.amount
          OR NEW.direction IS DISTINCT FROM OLD.direction
          OR NEW.value_date IS DISTINCT FROM OLD.value_date
          OR NEW.booking_date IS DISTINCT FROM OLD.booking_date
          OR NEW.channel IS DISTINCT FROM OLD.channel
          OR NEW.counterparty IS DISTINCT FROM OLD.counterparty
          OR NEW.counterpart_movement_id IS DISTINCT FROM OLD.counterpart_movement_id
          OR NEW.reference IS DISTINCT FROM OLD.reference
          OR NEW.source_of_funds IS DISTINCT FROM OLD.source_of_funds
          OR NEW.ownership_class IS DISTINCT FROM OLD.ownership_class
          OR NEW.recorded_at IS DISTINCT FROM OLD.recorded_at
          OR NEW.initiated_by IS DISTINCT FROM OLD.initiated_by
          OR NEW.approved_by IS DISTINCT FROM OLD.approved_by
          OR NEW.chain_seq IS DISTINCT FROM OLD.chain_seq
          OR NEW.row_mac IS DISTINCT FROM OLD.row_mac
          OR NEW.tenant_key IS DISTINCT FROM OLD.tenant_key
          OR NEW.key_id IS DISTINCT FROM OLD.key_id
        THEN
            RAISE EXCEPTION '% is append-only: only status and reason may change',
                TG_TABLE_NAME;
        END IF;
        IF NEW.status = OLD.status THEN
            IF NEW.reason IS DISTINCT FROM OLD.reason THEN
                RETURN NEW;
            END IF;
            RAISE EXCEPTION 'movements update must change status or reason';
        END IF;
        IF NOT (
            (OLD.status = 'received' AND NEW.status IN ('cleared', 'held', 'failed', 'cancelled'))
            OR (OLD.status = 'held' AND NEW.status IN ('cleared', 'failed', 'cancelled'))
            OR (OLD.status = 'cleared' AND NEW.status = 'reversed')
            OR (OLD.status = 'cleared' AND OLD.direction = 'credit' AND NEW.status = 'held')
        ) THEN
            RAISE EXCEPTION 'movement is % — it cannot move to %',
                OLD.status, NEW.status;
        END IF;
        RETURN NEW;
    ELSIF TG_TABLE_NAME = 'event_outbox' OR TG_TABLE_NAME LIKE 'event_outbox_p%' THEN
        IF OLD.published_at IS NULL
          AND NEW.published_at IS NOT NULL
          AND NEW.seq = OLD.seq
          AND NEW.event_id = OLD.event_id
          AND NEW.tenant_key = OLD.tenant_key
          AND NEW.account_id = OLD.account_id
          AND NEW.currency IS NOT DISTINCT FROM OLD.currency
          AND NEW.event_type = OLD.event_type
          AND NEW.schema_version = OLD.schema_version
          AND NEW.payload = OLD.payload
          AND NEW.created_at = OLD.created_at
          AND NEW.movement_id IS NOT DISTINCT FROM OLD.movement_id
        THEN
            RETURN NEW;
        END IF;
        RAISE EXCEPTION 'event_outbox is append-only: only unpublished -> published_at is permitted';
    END IF;
    RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION sync_movement_key_id() RETURNS trigger AS $$
DECLARE
    bal_key_id SMALLINT;
BEGIN
    IF NEW.chain_seq IS NOT NULL THEN
        SELECT b.key_id INTO bal_key_id
        FROM balances b
        WHERE b.account_id = NEW.account_id AND b.currency = NEW.currency;
        IF bal_key_id IS NOT NULL THEN
            NEW.key_id := bal_key_id;
        END IF;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS movements_sync_key_id ON movements;
CREATE TRIGGER movements_sync_key_id
    BEFORE INSERT ON movements
    FOR EACH ROW EXECUTE FUNCTION sync_movement_key_id();

-- ---------------------------------------------------------------------------
-- 0017: Domain & operational spec completeness (DOM-01, DOM-03, DOM-04, DOM-05).
-- ---------------------------------------------------------------------------

ALTER TABLE tenants
    ADD COLUMN IF NOT EXISTS require_funding_route BOOLEAN NOT NULL DEFAULT false;

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS debit_policy TEXT NOT NULL DEFAULT 'transient_only'
        CHECK (debit_policy IN ('transient_only'));

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS negative_cause TEXT;

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS negative_since TIMESTAMPTZ;

ALTER TABLE interest_postings
    ADD COLUMN IF NOT EXISTS rounding_residue NUMERIC(30, 18) NOT NULL DEFAULT 0;

ALTER TABLE interest_postings
    ADD COLUMN IF NOT EXISTS rounding_attributed_to TEXT NOT NULL
        DEFAULT 'bank_interest_rounding_account';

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


-- ---------------------------------------------------------------------------
-- 0018: Complete fail-closed Row-Level Security coverage across remaining
--       tenant- and account-scoped domain tables (58/59 tables; only global
--       dictionary `scheme_status_mappings` is non-tenant).
-- ---------------------------------------------------------------------------

DO $$
DECLARE
    tbl TEXT;
    direct_tenant_tables TEXT[] := ARRAY[
        'tenants',
        'interest_terms',
        'migration_tolerance_settings'
    ];
    direct_account_tables TEXT[] := ARRAY[
        'suspense',
        'payment_schedules',
        'payment_batches',
        'approval_requests',
        'account_freezes',
        'dormancy_notices',
        'interest_accruals',
        'interest_postings',
        'interest_adjustments'
    ];
    migration_batch_tables TEXT[] := ARRAY[
        'migration_openings',
        'migration_open_items',
        'migration_shadows',
        'migration_history',
        'migration_documents',
        'migration_control_totals',
        'migration_exceptions'
    ];
    dispute_child_tables TEXT[] := ARRAY[
        'dispute_deadlines',
        'dispute_events'
    ];
BEGIN
    FOREACH tbl IN ARRAY direct_tenant_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            ) WITH CHECK (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            )',
            tbl || '_tenant_isolation',
            tbl
        );
    END LOOP;

    ALTER TABLE migration_batches ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS migration_batches_tenant_isolation ON migration_batches;
    CREATE POLICY migration_batches_tenant_isolation ON migration_batches
        USING (
            tenant = NULLIF(current_setting('app.tenant_key', true), '')
        )
        WITH CHECK (
            tenant = NULLIF(current_setting('app.tenant_key', true), '')
        );

    FOREACH tbl IN ARRAY direct_account_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = %I.account_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            ) WITH CHECK (
                EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = %I.account_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            )',
            tbl || '_tenant_isolation',
            tbl,
            tbl,
            tbl
        );
    END LOOP;

    ALTER TABLE fx_quotes ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS fx_quotes_tenant_isolation ON fx_quotes;
    CREATE POLICY fx_quotes_tenant_isolation ON fx_quotes
        USING (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = fx_quotes.account_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND (
                fx_quotes.credit_account IS NULL
                OR EXISTS (
                    SELECT 1
                    FROM accounts ca
                    JOIN products cp ON cp.id = ca.product_id
                    WHERE ca.id = fx_quotes.credit_account
                      AND cp.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = fx_quotes.account_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND (
                fx_quotes.credit_account IS NULL
                OR EXISTS (
                    SELECT 1
                    FROM accounts ca
                    JOIN products cp ON cp.id = ca.product_id
                    WHERE ca.id = fx_quotes.credit_account
                      AND cp.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        );

    FOREACH tbl IN ARRAY migration_batch_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                EXISTS (
                    SELECT 1
                    FROM migration_batches mb
                    WHERE mb.id = %I.batch_id
                      AND mb.tenant = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            ) WITH CHECK (
                EXISTS (
                    SELECT 1
                    FROM migration_batches mb
                    WHERE mb.id = %I.batch_id
                      AND mb.tenant = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            )',
            tbl || '_tenant_isolation',
            tbl,
            tbl,
            tbl
        );
    END LOOP;

    FOREACH tbl IN ARRAY dispute_child_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                EXISTS (
                    SELECT 1
                    FROM disputes d
                    JOIN accounts a ON a.id = d.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE d.id = %I.dispute_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            ) WITH CHECK (
                EXISTS (
                    SELECT 1
                    FROM disputes d
                    JOIN accounts a ON a.id = d.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE d.id = %I.dispute_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            )',
            tbl || '_tenant_isolation',
            tbl,
            tbl,
            tbl
        );
    END LOOP;

    ALTER TABLE tenant_change_approvals ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS tenant_change_approvals_tenant_isolation ON tenant_change_approvals;
    CREATE POLICY tenant_change_approvals_tenant_isolation ON tenant_change_approvals
        USING (
            EXISTS (
                SELECT 1
                FROM tenant_change_requests r
                WHERE r.id = tenant_change_approvals.request_id
                  AND r.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM tenant_change_requests r
                WHERE r.id = tenant_change_approvals.request_id
                  AND r.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    ALTER TABLE ownership_relationships ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS ownership_relationships_tenant_isolation ON ownership_relationships;
    CREATE POLICY ownership_relationships_tenant_isolation ON ownership_relationships
        USING (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = ownership_relationships.from_account
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND EXISTS (
                SELECT 1
                FROM accounts a2
                JOIN products p2 ON p2.id = a2.product_id
                WHERE a2.id = ownership_relationships.to_account
                  AND p2.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = ownership_relationships.from_account
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND EXISTS (
                SELECT 1
                FROM accounts a2
                JOIN products p2 ON p2.id = a2.product_id
                WHERE a2.id = ownership_relationships.to_account
                  AND p2.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    ALTER TABLE payment_events ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS payment_events_tenant_isolation ON payment_events;
    CREATE POLICY payment_events_tenant_isolation ON payment_events
        USING (
            (
                payment_events.payment_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payments pay
                    WHERE pay.id = payment_events.payment_id
                      AND pay.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                payment_events.schedule_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payment_schedules ps
                    JOIN accounts a ON a.id = ps.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE ps.id = payment_events.schedule_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        )
        WITH CHECK (
            (
                payment_events.payment_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payments pay
                    WHERE pay.id = payment_events.payment_id
                      AND pay.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                payment_events.schedule_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payment_schedules ps
                    JOIN accounts a ON a.id = ps.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE ps.id = payment_events.schedule_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        );

    ALTER TABLE schedule_runs ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS schedule_runs_tenant_isolation ON schedule_runs;
    CREATE POLICY schedule_runs_tenant_isolation ON schedule_runs
        USING (
            EXISTS (
                SELECT 1
                FROM payment_schedules ps
                JOIN accounts a ON a.id = ps.account_id
                JOIN products p ON p.id = a.product_id
                WHERE ps.id = schedule_runs.schedule_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM payment_schedules ps
                JOIN accounts a ON a.id = ps.account_id
                JOIN products p ON p.id = a.product_id
                WHERE ps.id = schedule_runs.schedule_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    ALTER TABLE payment_batch_items ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS payment_batch_items_tenant_isolation ON payment_batch_items;
    CREATE POLICY payment_batch_items_tenant_isolation ON payment_batch_items
        USING (
            EXISTS (
                SELECT 1
                FROM payment_batches pb
                JOIN accounts a ON a.id = pb.account_id
                JOIN products p ON p.id = a.product_id
                WHERE pb.id = payment_batch_items.batch_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM payment_batches pb
                JOIN accounts a ON a.id = pb.account_id
                JOIN products p ON p.id = a.product_id
                WHERE pb.id = payment_batch_items.batch_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    ALTER TABLE screening_decisions ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS screening_decisions_tenant_isolation ON screening_decisions;
    CREATE POLICY screening_decisions_tenant_isolation ON screening_decisions
        USING (
            (
                screening_decisions.account_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = screening_decisions.account_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                screening_decisions.beneficiary_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM beneficiaries b
                    JOIN accounts a ON a.id = b.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE b.id = screening_decisions.beneficiary_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        )
        WITH CHECK (
            (
                screening_decisions.account_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = screening_decisions.account_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                screening_decisions.beneficiary_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM beneficiaries b
                    JOIN accounts a ON a.id = b.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE b.id = screening_decisions.beneficiary_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        );

    ALTER TABLE screening_overrides ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS screening_overrides_tenant_isolation ON screening_overrides;
    CREATE POLICY screening_overrides_tenant_isolation ON screening_overrides
        USING (
            EXISTS (
                SELECT 1
                FROM screening_decisions sd
                LEFT JOIN accounts a ON a.id = sd.account_id
                LEFT JOIN products p ON p.id = a.product_id
                LEFT JOIN beneficiaries b ON b.id = sd.beneficiary_id
                LEFT JOIN accounts ab ON ab.id = b.account_id
                LEFT JOIN products pb ON pb.id = ab.product_id
                WHERE sd.id = screening_overrides.decision_id
                  AND COALESCE(p.tenant_key, pb.tenant_key) = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM screening_decisions sd
                LEFT JOIN accounts a ON a.id = sd.account_id
                LEFT JOIN products p ON p.id = a.product_id
                LEFT JOIN beneficiaries b ON b.id = sd.beneficiary_id
                LEFT JOIN accounts ab ON ab.id = b.account_id
                LEFT JOIN products pb ON pb.id = ab.product_id
                WHERE sd.id = screening_overrides.decision_id
                  AND COALESCE(p.tenant_key, pb.tenant_key) = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );
END $$;
