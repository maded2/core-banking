//! ATDD Red Suite — Phase 3 / WS 3.1: Account audit-trail completeness,
//! per-product/per-jurisdiction disclosure versioning, outbox GL fee/tax
//! payloads & zero-row guard, foreign-key referential integrity, and
//! hot-path secondary indexes.

mod common;

use common::{TestDb, d, date, gbp};
use corebank_backend::money::Currency;
use corebank_backend::service::audit::{self, TrailRequest};
use corebank_backend::service::disputes::{self, RaiseDisputeRequest};
use corebank_backend::service::fees::{self, FeeKind, SetFeePolicyRequest};
use corebank_backend::service::interest::{self, AccrualRequest, CapitaliseRequest};
use corebank_backend::service::outbox;
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, CreateTransferScheduleRequest, SubmitPaymentRequest,
};
use corebank_backend::service::tenancy::{self, SetDisclosureRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use uuid::Uuid;

#[tokio::test]
async fn account_audit_trail_reproduces_payments_schedules_disputes_and_fee_charges() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 1.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let acct = db.open_account("CURRENT").await;
    let peer = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;

    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "Utility Co".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "audit-pay-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    payments::create_transfer_schedule(
        &db.pool,
        CreateTransferScheduleRequest {
            account_id: acct,
            to_account: peer,
            currency: "GBP".into(),
            amount: d("25.00"),
            frequency: "monthly".into(),
            next_run_date: date("2026-02-01"),
            reference: None,
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    let xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: acct,
            to_account: peer,
            money: gbp("50.00"),
            reference: None,
            idempotency_key: "audit-xfer-1".into(),
            value_date: date("2026-01-10"),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: acct,
            movement_id: xfer.debit_movement_id,
            raised_by: "customer".into(),
            reason: "unrecognised transfer".into(),
            on_date: date("2026-01-11"),
        },
    )
    .await
    .unwrap();

    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: "CURRENT".into(),
            currency: "GBP".into(),
            settlement_currency: "GBP".into(),
            kind: FeeKind::Periodic,
            amount: d("5.00"),
            event_name: None,
            condition_below: None,
            disclosure_text: "monthly fee".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap();
    fees::run_fee_sweep(&db.pool, date("2026-01-31"), "fee-engine")
        .await
        .unwrap();

    let entries = audit::trail(
        &db.pool,
        TrailRequest {
            account_id: acct,
            from: None,
            to: None,
        },
    )
    .await
    .unwrap();
    let actions: Vec<&str> = entries.iter().map(|e| e.action.as_str()).collect();

    assert!(
        actions.contains(&"payment_submitted"),
        "FR-901: audit::trail(account) must include payment_submitted; got {actions:?}"
    );
    assert!(
        actions.contains(&"schedule_created"),
        "FR-901: audit::trail(account) must include schedule_created; got {actions:?}"
    );
    assert!(
        actions.contains(&"dispute_raised"),
        "FR-901: audit::trail(account) must include dispute_raised; got {actions:?}"
    );
}

#[tokio::test]
async fn per_product_and_per_jurisdiction_disclosures_allow_independent_version_1() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    db.seed_product("SAVINGS", &["GBP"], true).await;

    tenancy::set_disclosure(
        &db.pool,
        SetDisclosureRequest {
            tenant_key: "platform".into(),
            product_code: Some("CURRENT".into()),
            doc_type: "terms".into(),
            jurisdiction: Some("UK".into()),
            version: 1,
            text: "UK Current v1".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "legal".into(),
        },
    )
    .await
    .unwrap();

    // Version 1 of 'terms' for a DIFFERENT product in the same tenant.
    tenancy::set_disclosure(
        &db.pool,
        SetDisclosureRequest {
            tenant_key: "platform".into(),
            product_code: Some("SAVINGS".into()),
            doc_type: "terms".into(),
            jurisdiction: Some("UK".into()),
            version: 1,
            text: "UK Savings v1".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "legal".into(),
        },
    )
    .await
    .expect("FR-1009: SAVINGS must be allowed its own version 1 disclosure alongside CURRENT v1");

    // Version 1 of 'terms' for a DIFFERENT jurisdiction on the same product.
    tenancy::set_disclosure(
        &db.pool,
        SetDisclosureRequest {
            tenant_key: "platform".into(),
            product_code: Some("CURRENT".into()),
            doc_type: "terms".into(),
            jurisdiction: Some("SG".into()),
            version: 1,
            text: "SG Current v1".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "legal".into(),
        },
    )
    .await
    .expect(
        "FR-1009: SG jurisdiction must be allowed its own version 1 disclosure alongside UK v1",
    );
}

#[tokio::test]
async fn outbox_record_errors_on_missing_movement_and_payment_outbox_carries_fee_breakdown() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;

    // 1. Recording an outbox event for a nonexistent movement_id must not silently succeed with 0 rows.
    let missing_outbox =
        outbox::record(&db.pool, Uuid::now_v7(), "deposit", serde_json::json!({})).await;
    assert!(
        missing_outbox.is_err(),
        "TR-08: outbox::record for a nonexistent movement_id must fail loudly, not insert 0 rows"
    );

    // 2. Payment reservation outbox event must carry fee_breakdown so the downstream GL can split fees.
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 5.00, 3.00, 2.00)",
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
            name: "Supplier".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "outbox-fee-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    let payload: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox WHERE event_type = 'payment-reservation' ORDER BY seq DESC LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(
        !payload["fee_breakdown"].is_null(),
        "TR-10: payment-reservation outbox event must populate fee_breakdown for GL fee income split; got {payload}"
    );
}

#[tokio::test]
async fn outbox_emits_withholding_tax_event_when_100_percent_withheld_produces_zero_net() {
    let db = TestDb::new().await;
    db.seed_product("SAVINGS", &["GBP"], true).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', '0.0365', 'act_365_fixed', 'monthly', '1.00', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    let acct = db.open_account("SAVINGS").await;
    db.fund_cleared(acct, Currency::Gbp, "10000.00").await;

    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: acct,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    let posting = interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: acct,
            currency: Currency::Gbp,
            period_end: date("2026-01-31"),
            actor: "interest-engine".into(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(posting.withholding, d("1.00"));
    assert_eq!(posting.net, d("0.00"));

    let tax_events: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM event_outbox \
         WHERE account_id = $1 AND payload->>'withholding_tax' IS NOT NULL",
    )
    .bind(acct)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        tax_events, 1,
        "TR-08: 100%-withheld interest capitalisation must still emit an outbox event for GL tax liability"
    );
}

#[tokio::test]
async fn database_enforces_foreign_keys_on_fee_policies_migration_batches_and_movement_balances() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    // 1. fee_policies must reference an existing (tenant_key, product_code) in products.
    let orphan_fee_policy = sqlx::query(
        "INSERT INTO fee_policies (id, tenant_key, product_code, currency, settlement_currency, \
         kind, amount, disclosure_text, effective_from) \
         VALUES ($1, 'platform', 'NONEXISTENT_PRODUCT', 'GBP', 'GBP', 'periodic', '5.00', 'd', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await;
    assert!(
        orphan_fee_policy.is_err(),
        "fee_policies must enforce composite FK (tenant_key, product_code) -> products"
    );

    // 2. migration_batches.tenant must reference tenants(tenant_key).
    let orphan_batch = sqlx::query(
        "INSERT INTO migration_batches (id, tenant, source_name, cutover_date, mapping_version, actor) \
         VALUES ($1, 'unregistered-ghost-tenant', 'Src', '2026-01-31', 'v1', 'ops')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await;
    assert!(
        orphan_batch.is_err(),
        "migration_batches.tenant must enforce FK -> tenants(tenant_key)"
    );

    // 3. movements(account_id, currency) must reference an existing balances(account_id, currency) row.
    let unbacked_movement = sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, value_date, booking_date) \
         VALUES ($1, $2, 'JPY', '500', 'credit', '2026-01-10', '2026-01-10')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .execute(&db.pool)
    .await;
    assert!(
        unbacked_movement.is_err(),
        "movements(account_id, currency) must enforce composite FK -> balances(account_id, currency)"
    );
}

#[tokio::test]
async fn hot_path_tables_have_secondary_indexes_preventing_sequential_scans_under_locks() {
    let db = TestDb::new().await;
    let index_defs: Vec<(String, String)> = sqlx::query_as(
        "SELECT tablename, indexdef FROM pg_indexes WHERE schemaname = current_schema()",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();

    let audit_secondary = index_defs
        .iter()
        .filter(|(t, def)| t == "audit_log" && !def.contains("(id)"))
        .count();
    assert!(
        audit_secondary > 0,
        "audit_log must have secondary indexes (currently 0, causing seq scans under FOR UPDATE)"
    );

    let owner_party_idx = index_defs
        .iter()
        .any(|(t, def)| t == "account_owners" && def.contains("(party_id"));
    assert!(
        owner_party_idx,
        "account_owners must have an index leading on party_id for limits::lock_owner_rows"
    );

    let mig_acct_idx = index_defs
        .iter()
        .any(|(t, def)| t == "migration_openings" && def.contains("(account_id"));
    assert!(
        mig_acct_idx,
        "migration_openings must have an index on account_id for interest & history lookups"
    );
}
