//! R6 — customer-facing errors never leak scheme-native codes (FR-417).
//!
//! ATDD RED phase. User story: "As a customer, I want refusals to be in plain
//! language so no internal scheme code is ever shown to me."
//!
//! GIVEN a scheme status with an unmapped scheme code
//! WHEN record_scheme_status refuses
//! THEN the returned reason does not contain the raw code.

mod common;

use chrono::Utc;
use common::{TestDb, d};
use corebank_backend::money::Currency;
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};

#[tokio::test]
async fn unmapped_scheme_code_is_not_echoed_in_the_customer_facing_refusal() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "Vendor Co".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef.id,
            currency: "GBP".into(),
            amount: d("10.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "r6-pay-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    let raw_code = "ZZ99_WEIRD_CODE";
    let err = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub.payment_id,
            scheme: "fps".into(),
            scheme_code: raw_code.into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .expect_err("an unmapped scheme code must refuse");
    let msg = err.to_string();
    assert!(
        !msg.contains(raw_code),
        "FR-417: the refusal leaked the scheme-native code: {msg}"
    );
    assert!(
        msg.to_lowercase().contains("status") || msg.to_lowercase().contains("network"),
        "the refusal should still be plain-language: {msg}"
    );
}
