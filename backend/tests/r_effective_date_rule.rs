//! T7 — effective-date collision rule (pins last-write-wins).
//!
//! Config tables are append-only and effective-dated. When two configs share
//! the same (tenant, customer/scope, effective_from), the resolution rule is
//! **last-write-wins**: the lookup orders by `effective_from DESC, id DESC`,
//! so the most recently inserted row prevails. This is deliberate — in an
//! append-only model a same-day correction inserts a new row with the same
//! `effective_from` to supersede the prior one, so refusing same-day writes
//! would break corrections. This test pins the rule so it cannot drift
//! silently.

mod common;

use common::{TestDb, d, date};
use corebank_backend::money::Currency;
use corebank_backend::service::limits::{self, LimitScope, SetLimitRequest};
use uuid::Uuid;

#[tokio::test]
async fn same_day_limit_writes_resolve_last_write_wins() {
    let db = TestDb::new().await;
    let customer = Uuid::now_v7();

    // Two daily_out limits with the same effective_from — both must succeed
    // (no refusal); the later-written one (higher id) prevails.
    for amount in ["100.00", "200.00"] {
        limits::set_limit(
            &db.pool,
            SetLimitRequest {
                tenant_key: "platform".into(),
                customer_id: customer,
                scope: LimitScope::DailyOut,
                reference_currency: Currency::Gbp,
                limit_amount: d(amount),
                effective_from: date("2026-01-01"),
                effective_to: None,
                actor: "risk".into(),
            },
        )
        .await
        .unwrap();
    }

    // 150 is above the first limit (100) but below the latest (200): it is
    // allowed only if the lookup resolves last-write-wins. If the rule were
    // first-write-wins (100), 150 would be refused.
    limits::check_outflow(
        &db.pool,
        customer,
        Currency::Gbp,
        d("150.00"),
        date("2026-01-01"),
        "platform",
    )
    .await
    .expect("150 must be allowed — the 200 limit (written last) prevails");
}
