mod common;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::integrity::{
    TamperKind, signing_key_from_env, verify_account_chain, verify_all_chains,
};
use corebank_backend::service::transfers::{self, TransferRequest};

#[tokio::test]
async fn chain_seq_stays_contiguous_across_rollbacks_and_verifies_cleanly() {
    let db = common::TestDb::new().await;
    db.seed_product("CHK", &["USD"], false).await;
    let a = db.open_account("CHK").await;
    let b = db.open_account("CHK").await;

    db.fund_cleared(a, Currency::Usd, "100.00").await;
    db.fund_cleared(a, Currency::Usd, "50.00").await;

    // Transfer 30.00 from a -> b (succeeds: a has chain_seq 1,2,3; b has chain_seq 1)
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: Money::new(common::d("30.00"), Currency::Usd).unwrap(),
            reference: Some("ok".into()),
            idempotency_key: "tx-ok".into(),
            value_date: common::date("2026-06-01"),
            actor: "tester".into(),
        },
    )
    .await
    .unwrap();

    // Failed transfer (insufficient funds) must NOT burn a chain_seq gap.
    let err = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: Money::new(common::d("9999.00"), Currency::Usd).unwrap(),
            reference: Some("fail".into()),
            idempotency_key: "tx-fail".into(),
            value_date: common::date("2026-06-01"),
            actor: "tester".into(),
        },
    )
    .await;
    assert!(err.is_err());

    // Another successful transfer: a must get chain_seq = 4 (no gap).
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: Money::new(common::d("10.00"), Currency::Usd).unwrap(),
            reference: Some("ok-2".into()),
            idempotency_key: "tx-ok-2".into(),
            value_date: common::date("2026-06-01"),
            actor: "tester".into(),
        },
    )
    .await
    .unwrap();

    let key = signing_key_from_env();
    let rep_a = verify_account_chain(&db.pool, a, "USD", &key)
        .await
        .unwrap();
    assert_eq!(rep_a.verified_rows, 4);
    assert_eq!(rep_a.last_seq, 4);
    assert!(rep_a.violations.is_empty(), "{:?}", rep_a.violations);

    let rep_b = verify_account_chain(&db.pool, b, "USD", &key)
        .await
        .unwrap();
    assert_eq!(rep_b.verified_rows, 2);
    assert_eq!(rep_b.last_seq, 2);
    assert!(rep_b.violations.is_empty(), "{:?}", rep_b.violations);

    assert!(verify_all_chains(&db.pool, &key).await.unwrap().is_empty());
}

#[tokio::test]
async fn detects_field_tampering_middle_deletion_and_tail_deletion() {
    let db = common::TestDb::new().await;
    db.seed_product("CHK", &["USD"], false).await;
    let a = db.open_account("CHK").await;

    db.fund_cleared(a, Currency::Usd, "10.00").await;
    db.fund_cleared(a, Currency::Usd, "20.00").await;
    db.fund_cleared(a, Currency::Usd, "30.00").await;

    // Trigger rejects direct modification of chain_seq, row_mac, key_id, or tenant_key (0016).
    let trig_err = sqlx::query("UPDATE movements SET chain_seq = 99 WHERE account_id = $1")
        .bind(a)
        .execute(&db.pool)
        .await;
    assert!(trig_err.is_err());

    let key_id_err =
        sqlx::query("UPDATE movements SET key_id = 99, reason = 'tamper' WHERE account_id = $1")
            .bind(a)
            .execute(&db.pool)
            .await;
    assert!(key_id_err.is_err(), "0016 must freeze movements.key_id");

    let tenant_err = sqlx::query(
        "UPDATE movements SET tenant_key = 'other', reason = 'tamper' WHERE account_id = $1",
    )
    .bind(a)
    .execute(&db.pool)
    .await;
    assert!(tenant_err.is_err(), "0016 must freeze movements.tenant_key");

    let key = signing_key_from_env();

    // 1. Simulate superuser tampering with amount on chain_seq = 1.
    sqlx::query("ALTER TABLE movements DISABLE TRIGGER movements_no_update")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE movements SET amount = 999999.00 WHERE account_id = $1 AND chain_seq = 1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE movements ENABLE TRIGGER movements_no_update")
        .execute(&db.pool)
        .await
        .unwrap();

    let rep = verify_account_chain(&db.pool, a, "USD", &key)
        .await
        .unwrap();
    assert!(
        rep.violations
            .iter()
            .any(|v| matches!(v.kind, TamperKind::InvalidMac { chain_seq: 1, .. })),
        "expected InvalidMac on chain_seq 1, got {:?}",
        rep.violations
    );

    // 2. Simulate middle deletion (chain_seq = 2).
    sqlx::query("ALTER TABLE event_outbox DISABLE TRIGGER event_outbox_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM event_outbox WHERE movement_id IN \
         (SELECT id FROM movements WHERE account_id = $1 AND chain_seq = 2)",
    )
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE event_outbox ENABLE TRIGGER event_outbox_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query("ALTER TABLE movements DISABLE TRIGGER movements_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM movements WHERE account_id = $1 AND chain_seq = 2")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE movements ENABLE TRIGGER movements_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();

    let rep2 = verify_account_chain(&db.pool, a, "USD", &key)
        .await
        .unwrap();
    assert!(
        rep2.violations
            .iter()
            .any(|v| matches!(v.kind, TamperKind::MissingChainSeq { expected_seq: 2 })),
        "expected MissingChainSeq 2, got {:?}",
        rep2.violations
    );

    // 3. Simulate tail deletion (chain_seq = 3).
    sqlx::query("ALTER TABLE event_outbox DISABLE TRIGGER event_outbox_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM event_outbox WHERE movement_id IN \
         (SELECT id FROM movements WHERE account_id = $1 AND chain_seq = 3)",
    )
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE event_outbox ENABLE TRIGGER event_outbox_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query("ALTER TABLE movements DISABLE TRIGGER movements_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM movements WHERE account_id = $1 AND chain_seq = 3")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE movements ENABLE TRIGGER movements_no_delete")
        .execute(&db.pool)
        .await
        .unwrap();

    let rep3 = verify_account_chain(&db.pool, a, "USD", &key)
        .await
        .unwrap();
    assert!(
        rep3.violations.iter().any(|v| matches!(
            v.kind,
            TamperKind::TailMismatch {
                expected_last_seq: 3,
                ..
            }
        )),
        "expected TailMismatch, got {:?}",
        rep3.violations
    );
}
