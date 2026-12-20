//! R8 — injectable domain clock (ATDD RED phase).
//!
//! User story: "As a tester, I want the domain clock injectable so
//! date-cutoff rules (schedule window, quote expiry, fraud velocity 'today',
//! payment value date) are deterministic."
//!
//! Acceptance criteria:
//!  1. A schedule whose `next_run_date` is the injected clock's "today"
//!     cannot be amended; with the clock one day earlier it can.
//!  2. A quote is expired against the injected clock (not wall clock).
//!  3. The fixed clock is reachable through `corebank_backend::clock`.

mod common;

use std::sync::Arc;

use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestDb, d};
use corebank_backend::clock::{Clock, FixedClock};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, AmendScheduleRequest, CreateScheduleRequest,
};

fn fixed_at(y: i32, m: u32, day: u32, h: u32, min: u32, s: u32) -> Arc<dyn Clock> {
    Arc::new(FixedClock::at(
        Utc.with_ymd_and_hms(y, m, day, h, min, s).unwrap(),
    ))
}

async fn seed_rail(db: &TestDb) {
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn add_benef(db: &TestDb, account_id: uuid::Uuid) -> uuid::Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id,
            name: "Vendor Co".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn schedule_amend_cutoff_uses_the_injected_clock_not_wall_clock() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_rail(&db).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, corebank_backend::money::Currency::Gbp, "1000.00")
        .await;
    let benef = add_benef(&db, acct).await;

    // A run day far from the real wall clock so "today" can only be the
    // injected value.
    let run_day: NaiveDate = NaiveDate::from_ymd_opt(2030, 1, 15).unwrap();
    let sched = payments::create_schedule(
        &db.pool,
        CreateScheduleRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("10.00"),
            frequency: "monthly".into(),
            next_run_date: run_day,
            reference: None,
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    let on_run_day = fixed_at(2030, 1, 15, 12, 0, 0);
    let res = payments::amend_schedule_at(
        &db.pool,
        AmendScheduleRequest {
            schedule_id: sched.id,
            amount: Some(d("20.00")),
            reference: None,
            next_run_date: None,
            actor: "customer".into(),
        },
        on_run_day.as_ref(),
    )
    .await;
    assert!(
        res.is_err(),
        "a schedule whose run day is the injected 'today' must refuse the amend"
    );

    let day_before = fixed_at(2030, 1, 14, 12, 0, 0);
    let res = payments::amend_schedule_at(
        &db.pool,
        AmendScheduleRequest {
            schedule_id: sched.id,
            amount: Some(d("20.00")),
            reference: None,
            next_run_date: None,
            actor: "customer".into(),
        },
        day_before.as_ref(),
    )
    .await;
    assert!(
        res.is_ok(),
        "the day before the run day the window is open: {res:?}"
    );
}
