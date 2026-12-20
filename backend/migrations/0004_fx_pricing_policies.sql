-- R10: tenant FX pricing bounds — a caller may not set a zero spread or a
-- 24-hour locked rate. Absent row keeps the pre-R10 behaviour (request
-- values honoured), so existing tenants are not broken.
CREATE TABLE IF NOT EXISTS fx_pricing_policies (
    tenant_key      TEXT PRIMARY KEY REFERENCES tenants(tenant_key),
    min_spread      NUMERIC(20,10) NOT NULL CHECK (min_spread >= 0),
    max_ttl_seconds BIGINT NOT NULL CHECK (max_ttl_seconds > 0),
    actor           TEXT NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
