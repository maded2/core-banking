//! HTTP boundary fuzzing and stateful PostgreSQL model-based ledger fuzzing.
//!
//! - `fuzz_http_router_boundaries_and_signed_auth_middleware`:
//!   Feeds malformed, adversarial, multibyte UTF-8, oversized, deeply-nested JSON,
//!   and signature-mutated HTTP requests into the Axum router (`verify_signed_request`
//!   and `/v1/**` handlers) and asserts zero panics, zero 500s on client input, and
//!   strict RFC 9457 + security-header responses.
//! - `stateful_fuzz_ledger_operations_preserve_balance_mac_chain_and_outbox_invariants`:
//!   Executes randomized multi-account, multi-currency sequences of deposits, clears,
//!   holds, releases, reversals, and same-owner internal transfers (including
//!   idempotency replays and out-of-bounds refusals) against real PostgreSQL triggers,
//!   checking an exact in-memory reference model, per-(account, currency) HMAC hash
//!   chains (`verify_all_chains`), and transactional outbox parity (`detect_divergence`).

mod common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::api::auth::compute_auth_signature_for;
use corebank_backend::api::{self, ApiConfig};
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::balance;
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::integrity;
use corebank_backend::service::outbox;
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn build_deep_json(depth: usize) -> Value {
    let mut v = json!("leaf");
    for _ in 0..depth {
        v = json!({ "n": v });
    }
    v
}

#[tokio::test]
async fn fuzz_http_router_boundaries_and_signed_auth_middleware() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP", "USD", "JPY"], false)
        .await;
    let acct = db.open_account("CURRENT").await;

    let secret = b"0123456789abcdef0123456789abcdef".to_vec();
    let signed_app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: Some(secret.clone()),
        },
    );
    let open_app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );

    let now = chrono::Utc::now().timestamp();

    // 1. Adversarial auth header corpus against `verify_signed_request`.
    let long_val = "x".repeat(300);
    let auth_fuzz_cases: Vec<(Vec<(&str, String)>, &str)> = vec![
        (vec![], "missing all headers"),
        (
            vec![("x-principal", "alice|bob".into())],
            "delimiter in principal",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "plat|form".into()),
            ],
            "delimiter in tenant",
        ),
        (
            vec![
                ("x-principal", long_val.clone()),
                ("x-tenant-key", "platform".into()),
            ],
            "oversized principal",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "platform".into()),
                ("x-role", "root_superuser".into()),
            ],
            "unknown role",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "platform".into()),
                ("x-auth-timestamp", "not-an-i64".into()),
            ],
            "non-numeric timestamp",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "platform".into()),
                ("x-auth-timestamp", (now - 3600).to_string()),
            ],
            "expired timestamp",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "platform".into()),
                ("x-auth-timestamp", now.to_string()),
                ("x-auth-nonce", "bad|nonce".into()),
            ],
            "delimiter in nonce",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "platform".into()),
                ("x-auth-timestamp", now.to_string()),
                ("x-auth-nonce", "n-utf8-sig".into()),
                ("x-auth-signature", "€a".into()),
            ],
            "4-byte multibyte UTF-8 signature",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "platform".into()),
                ("x-auth-timestamp", now.to_string()),
                ("x-auth-nonce", "n-odd-sig".into()),
                ("x-auth-signature", "abc".into()),
            ],
            "odd-length hex signature",
        ),
        (
            vec![
                ("x-principal", "alice".into()),
                ("x-tenant-key", "platform".into()),
                ("x-auth-timestamp", now.to_string()),
                ("x-auth-nonce", "n-long-idem".into()),
                ("idempotency-key", long_val.clone()),
                ("x-auth-signature", "00".repeat(32)),
            ],
            "oversized idempotency-key in signed middleware",
        ),
    ];

    for (headers, label) in auth_fuzz_cases {
        let mut builder = Request::builder()
            .method("GET")
            .uri("/v1/accounts")
            .header("x-role", "auditor");
        for (k, v) in headers {
            builder = builder.header(
                k,
                axum::http::HeaderValue::from_bytes(v.as_bytes()).unwrap(),
            );
        }
        let res = signed_app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(
            res.status().is_client_error(),
            "case '{label}' must return 4xx, got {}",
            res.status()
        );
        assert_eq!(res.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(
            res.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
    }

    // 2.Randomized mutation fuzzer over endpoints, query parameters, and JSON payloads.
    let deep_json = build_deep_json(12);
    let huge_string = "Z".repeat(5000);
    let endpoints: Vec<(&str, String, Value)> = vec![
        ("GET", "/v1/accounts?limit=0".into(), Value::Null),
        ("GET", "/v1/accounts?limit=999".into(), Value::Null),
        ("GET", "/v1/accounts?status=bogus".into(), Value::Null),
        ("GET", "/v1/accounts?cursor=not-a-uuid".into(), Value::Null),
        (
            "GET",
            format!("/v1/accounts/{acct}/movements?status=bogus"),
            Value::Null,
        ),
        (
            "GET",
            format!("/v1/accounts/{acct}/holds?status=bogus"),
            Value::Null,
        ),
        (
            "GET",
            format!("/v1/accounts/{acct}/statements?currency=GBP&from=2024-01-01&to=2026-01-01"),
            Value::Null,
        ),
        ("GET", "/v1/payments?status=bogus".into(), Value::Null),
        (
            "GET",
            "/v1/reconciliation/breaks?kind=bogus".into(),
            Value::Null,
        ),
        (
            "GET",
            "/v1/audit-trail?cursor=not-an-int".into(),
            Value::Null,
        ),
        (
            "GET",
            "/v1/audit-trail/export?format=xml&from=2026-01-01&to=2026-01-02".into(),
            Value::Null,
        ),
        (
            "GET",
            "/v1/audit-trail/export?format=csv&from=2026-06-01&to=2026-01-01".into(),
            Value::Null,
        ),
        (
            "GET",
            "/v1/aml/screening-decisions?decision=maybe".into(),
            Value::Null,
        ),
        (
            "GET",
            "/v1/aml/screening-decisions?origin=alien".into(),
            Value::Null,
        ),
        ("GET", "/v1/fraud/holds?status=bogus".into(), Value::Null),
        (
            "GET",
            "/v1/change-authority/requests?status=bogus".into(),
            Value::Null,
        ),
        (
            "GET",
            "/v1/ops/dead-letters?status=bogus".into(),
            Value::Null,
        ),
        (
            "POST",
            format!("/v1/accounts/{acct}/beneficiaries"),
            json!({
                "name": "Deep Nest",
                "currency": "GBP",
                "scheme_details": deep_json,
            }),
        ),
        (
            "POST",
            format!("/v1/accounts/{acct}/deposits"),
            json!({
                "amount": "10.999",
                "currency": "JPY",
                "channel": "wire",
                "counterparty": huge_string,
                "value_date": "2026-01-01",
                "booking_date": "2026-01-01",
                "idempotency_key": "fuzz-dep-bad"
            }),
        ),
        (
            "POST",
            "/v1/limits".into(),
            json!({
                "customer_id": Uuid::now_v7(),
                "scope": "invalid_scope",
                "reference_currency": "GBP",
                "limit_amount": "100.00",
                "effective_from": "2026-01-01"
            }),
        ),
        (
            "POST",
            "/v1/fees/policies".into(),
            json!({
                "product_code": "CURRENT",
                "currency": "GBP",
                "settlement_currency": "GBP",
                "kind": "invalid_kind",
                "amount": "5.00",
                "disclosure_text": "fee",
                "effective_from": "2026-01-01"
            }),
        ),
        (
            "PUT",
            "/v1/fraud/settings/unknown_knob".into(),
            json!({ "value": true }),
        ),
        (
            "POST",
            format!("/v1/ops/dead-letters/{}/resolve", Uuid::now_v7()),
            json!({ "action": "explode" }),
        ),
    ];

    for (idx, (method, uri, payload)) in endpoints.into_iter().enumerate() {
        let body_bytes = if payload.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&payload).unwrap()
        };
        let res = open_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("content-type", "application/json")
                    .header("x-principal", "fuzz-admin")
                    .header("x-tenant-key", "platform")
                    .header("x-role", "platform_admin")
                    .header("x-step-up", "verified")
                    .body(Body::from(body_bytes.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            res.status().is_client_error(),
            "endpoint #{idx} ({method} {uri}) must reject invalid input with 4xx, got {}",
            res.status()
        );
        let raw = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let problem: Value = serde_json::from_slice(&raw).unwrap();
        assert!(problem["status"].is_number());
        assert!(problem["detail"].is_string());

        // Also send with a 1-byte mutated HMAC signature against `signed_app`:
        // must always be stopped at the auth gate with 401.
        let nonce = format!("fuzz-nonce-{idx}");
        let mut sig = compute_auth_signature_for(
            &secret,
            "fuzz-admin",
            "platform",
            "platform_admin",
            true,
            now,
            &nonce,
            method,
            &uri,
            "",
            &body_bytes,
        );
        let replacement = if sig.starts_with('0') { "1" } else { "0" };
        sig.replace_range(0..1, replacement);
        let bad_sig_res = signed_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("content-type", "application/json")
                    .header("x-principal", "fuzz-admin")
                    .header("x-tenant-key", "platform")
                    .header("x-role", "platform_admin")
                    .header("x-step-up", "verified")
                    .header("x-auth-timestamp", now.to_string())
                    .header("x-auth-nonce", &nonce)
                    .header("x-auth-signature", sig)
                    .body(Body::from(body_bytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_sig_res.status(), StatusCode::UNAUTHORIZED);
    }
}

#[derive(Debug, Clone)]
struct RefDeposit {
    id: Uuid,
    account_idx: usize,
    ccy: Currency,
    amount: Decimal,
    status: &'static str,
    held: bool,
    reversed: bool,
}

#[derive(Clone)]
struct PastTransfer {
    idem: String,
    from_idx: usize,
    to_idx: usize,
    money: Money,
    reference: Option<String>,
    value_date: NaiveDate,
    debit_id: Uuid,
    credit_id: Uuid,
}

#[derive(Default, Clone, Copy)]
struct RefBalance {
    booked: Decimal,
    held: Decimal,
    pending: Decimal,
}

impl RefBalance {
    fn available(&self) -> Decimal {
        self.booked - self.held - self.pending
    }
}

#[tokio::test]
async fn stateful_fuzz_ledger_operations_preserve_balance_mac_chain_and_outbox_invariants() {
    let db = TestDb::new().await;
    let ccys = [Currency::Gbp, Currency::Usd, Currency::Jpy];
    db.seed_product("FUZZ", &["GBP", "USD", "JPY"], false).await;

    // Share one legal owner across 3 accounts so internal transfers are fast-path eligible.
    let shared_owner = Uuid::now_v7();
    let d0 = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
    let mut accounts_list = Vec::new();
    for _ in 0..3 {
        let opened = accounts::open_account(
            &db.pool,
            OpenAccountRequest {
                product_code: "FUZZ".into(),
                legal_owner: shared_owner,
                beneficial_owners: vec![],
                initial_funding: None,
                opened_on: d0,
                actor: "fuzz-init".into(),
            },
        )
        .await
        .unwrap();
        accounts_list.push(opened.account.id);
    }

    let mut ref_balances: HashMap<(usize, Currency), RefBalance> = HashMap::new();
    let mut ref_deposits: Vec<RefDeposit> = Vec::new();
    let mut past_deposits: Vec<(String, Uuid, Money, NaiveDate)> = Vec::new();
    let mut past_transfers: Vec<PastTransfer> = Vec::new();

    let mut rng = XorShift64(0x5eed_cafe_1234_9876);

    for step in 0..120usize {
        let op = rng.range(7);
        let acct_idx = rng.range(accounts_list.len());
        let ccy = ccys[rng.range(ccys.len())];
        let amount = if ccy == Currency::Jpy {
            Decimal::from((rng.range(5000) + 100) as i64)
        } else {
            Decimal::new((rng.range(50_000) + 100) as i64, 2)
        };
        let money = Money::new(amount, ccy).unwrap();
        let vdate = d0 + chrono::Days::new((step % 25) as u64);

        match op {
            // 0 & 1: New deposit (received -> increases booked & pending, available unchanged).
            0 | 1 => {
                let idem = format!("fuzz-dep-{step}");
                let mv = deposits::deposit(
                    &db.pool,
                    DepositRequest {
                        account_id: accounts_list[acct_idx],
                        money,
                        channel: "wire".into(),
                        counterparty: Some("FuzzSender".into()),
                        value_date: vdate,
                        booking_date: vdate,
                        source_of_funds: None,
                        idempotency_key: idem.clone(),
                        actor: "fuzzer".into(),
                    },
                )
                .await
                .unwrap();
                let entry = ref_balances.entry((acct_idx, ccy)).or_default();
                entry.booked += amount;
                entry.pending += amount;
                ref_deposits.push(RefDeposit {
                    id: mv.id,
                    account_idx: acct_idx,
                    ccy,
                    amount,
                    status: "received",
                    held: false,
                    reversed: false,
                });
                past_deposits.push((idem, accounts_list[acct_idx], money, vdate));
            }
            // 2: Clear a `received` deposit (and verify double-clear is refused).
            2 => {
                let candidates: Vec<usize> = ref_deposits
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| d.status == "received")
                    .map(|(i, _)| i)
                    .collect();
                if !candidates.is_empty() {
                    let idx = candidates[rng.range(candidates.len())];
                    let dep = ref_deposits[idx].clone();
                    deposits::clear_deposit(&db.pool, dep.id, "fuzzer")
                        .await
                        .unwrap();
                    let entry = ref_balances.entry((dep.account_idx, dep.ccy)).or_default();
                    entry.pending -= dep.amount;
                    ref_deposits[idx].status = "cleared";
                    // Second clear on an already-cleared movement must fail closed.
                    assert!(
                        deposits::clear_deposit(&db.pool, dep.id, "fuzzer")
                            .await
                            .is_err()
                    );
                }
            }
            // 3: Place a hold on a `received` or `cleared` un-reversed deposit.
            3 => {
                let candidates: Vec<usize> = ref_deposits
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| matches!(d.status, "received" | "cleared") && !d.reversed)
                    .map(|(i, _)| i)
                    .collect();
                if !candidates.is_empty() {
                    let idx = candidates[rng.range(candidates.len())];
                    let dep = ref_deposits[idx].clone();
                    deposits::hold_deposit(&db.pool, dep.id, "fuzz risk check", "fuzzer")
                        .await
                        .unwrap();
                    let entry = ref_balances.entry((dep.account_idx, dep.ccy)).or_default();
                    if dep.status == "received" {
                        entry.pending -= dep.amount;
                    }
                    entry.held += dep.amount;
                    ref_deposits[idx].status = "held";
                    ref_deposits[idx].held = true;
                }
            }
            // 4: Release an active deposit hold -> transitions movement to `cleared`.
            4 => {
                let candidates: Vec<usize> = ref_deposits
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| d.status == "held" && d.held)
                    .map(|(i, _)| i)
                    .collect();
                if !candidates.is_empty() {
                    let idx = candidates[rng.range(candidates.len())];
                    let dep = ref_deposits[idx].clone();
                    deposits::release_hold(&db.pool, dep.id, "fuzzer")
                        .await
                        .unwrap();
                    let entry = ref_balances.entry((dep.account_idx, dep.ccy)).or_default();
                    entry.held -= dep.amount;
                    ref_deposits[idx].status = "cleared";
                    ref_deposits[idx].held = false;
                }
            }
            // 5: Internal transfer (tests both funded transfers and insufficient-funds refusals).
            5 => {
                let to_idx =
                    (acct_idx + 1 + rng.range(accounts_list.len() - 1)) % accounts_list.len();
                let from_avail = ref_balances
                    .get(&(acct_idx, ccy))
                    .copied()
                    .unwrap_or_default()
                    .available();
                let idem = format!("fuzz-xfer-{step}");
                let reference = Some(format!("step-{step}"));
                let res = transfers::transfer(
                    &db.pool,
                    TransferRequest {
                        from_account: accounts_list[acct_idx],
                        to_account: accounts_list[to_idx],
                        money,
                        reference: reference.clone(),
                        idempotency_key: idem.clone(),
                        value_date: vdate,
                        actor: "fuzzer".into(),
                    },
                )
                .await;

                if from_avail >= amount {
                    let ok = res.expect("funded same-owner transfer must succeed");
                    assert!(!ok.duplicated);
                    ref_balances.entry((acct_idx, ccy)).or_default().booked -= amount;
                    ref_balances.entry((to_idx, ccy)).or_default().booked += amount;
                    past_transfers.push(PastTransfer {
                        idem,
                        from_idx: acct_idx,
                        to_idx,
                        money,
                        reference,
                        value_date: vdate,
                        debit_id: ok.debit_movement_id,
                        credit_id: ok.credit_movement_id,
                    });
                } else {
                    assert!(
                        res.is_err(),
                        "over-available transfer must fail closed without moving money"
                    );
                }
            }
            // 6: Idempotency replay OR once-only deposit reversal.
            _ => {
                if rng.range(2) == 0 && !past_transfers.is_empty() {
                    let pt = past_transfers[rng.range(past_transfers.len())].clone();
                    // Exact payload replay returns original transfer with duplicated=true.
                    let replay = transfers::transfer(
                        &db.pool,
                        TransferRequest {
                            from_account: accounts_list[pt.from_idx],
                            to_account: accounts_list[pt.to_idx],
                            money: pt.money,
                            reference: pt.reference,
                            idempotency_key: pt.idem.clone(),
                            value_date: pt.value_date,
                            actor: "fuzzer".into(),
                        },
                    )
                    .await
                    .unwrap();
                    assert!(replay.duplicated);
                    assert_eq!(replay.debit_movement_id, pt.debit_id);
                    assert_eq!(replay.credit_movement_id, pt.credit_id);

                    // Mutated payload reusing the same idempotency key must fail closed (TR-14).
                    let conflict = transfers::transfer(
                        &db.pool,
                        TransferRequest {
                            from_account: accounts_list[pt.from_idx],
                            to_account: accounts_list[pt.to_idx],
                            money: pt.money,
                            reference: Some("mutated-payload".into()),
                            idempotency_key: pt.idem,
                            value_date: pt.value_date,
                            actor: "fuzzer".into(),
                        },
                    )
                    .await;
                    assert!(conflict.is_err());
                } else if !past_deposits.is_empty() && rng.range(2) == 0 {
                    let (idem, acct_id, m, orig_vd) =
                        past_deposits[rng.range(past_deposits.len())].clone();
                    let replay = deposits::deposit(
                        &db.pool,
                        DepositRequest {
                            account_id: acct_id,
                            money: m,
                            channel: "wire".into(),
                            counterparty: Some("FuzzSender".into()),
                            value_date: orig_vd,
                            booking_date: orig_vd,
                            source_of_funds: None,
                            idempotency_key: idem,
                            actor: "fuzzer".into(),
                        },
                    )
                    .await
                    .unwrap();
                    assert_eq!(replay.amount, m.amount);
                } else {
                    let candidates: Vec<usize> = ref_deposits
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| d.status == "cleared" && !d.reversed)
                        .map(|(i, _)| i)
                        .collect();
                    if !candidates.is_empty() {
                        let idx = candidates[rng.range(candidates.len())];
                        let dep = ref_deposits[idx].clone();
                        let rev_money = Money::new(dep.amount, dep.ccy).unwrap();
                        deposits::reverse_deposit(
                            &db.pool,
                            ReverseRequest {
                                movement_id: dep.id,
                                amount: rev_money,
                                reason: "fuzz chargeback".into(),
                                value_date: vdate,
                                actor: "fuzzer".into(),
                            },
                        )
                        .await
                        .unwrap();
                        ref_balances
                            .entry((dep.account_idx, dep.ccy))
                            .or_default()
                            .booked -= dep.amount;
                        ref_deposits[idx].reversed = true;

                        // Second reversal on the same deposit MUST always be refused (once-only guard).
                        let second = deposits::reverse_deposit(
                            &db.pool,
                            ReverseRequest {
                                movement_id: dep.id,
                                amount: rev_money,
                                reason: "duplicate reversal".into(),
                                value_date: vdate,
                                actor: "fuzzer".into(),
                            },
                        )
                        .await;
                        assert!(second.is_err());
                    }
                }
            }
        }
    }

    // Verify every (account, currency) snapshot matches the reference model and formula.
    for (acct_idx, &acct_id) in accounts_list.iter().enumerate() {
        for &ccy in &ccys {
            let snap = balance::compute_balance_snapshot(&db.pool, acct_id, ccy, None)
                .await
                .unwrap();
            let expected = ref_balances
                .get(&(acct_idx, ccy))
                .copied()
                .unwrap_or_default();
            assert_eq!(
                snap.booked, expected.booked,
                "booked mismatch on account #{acct_idx} {ccy}"
            );
            assert_eq!(
                snap.held, expected.held,
                "held mismatch on account #{acct_idx} {ccy}"
            );
            assert_eq!(
                snap.pending, expected.pending,
                "pending mismatch on account #{acct_idx} {ccy}"
            );
            assert_eq!(snap.pending_debits, Decimal::ZERO);
            assert_eq!(
                snap.available,
                snap.booked - snap.held - snap.pending - snap.pending_debits,
                "canonical available formula violated on account #{acct_idx} {ccy}"
            );
        }
    }

    // Verify 100% of HMAC-SHA256 movement chains across all fuzzed balances have zero violations.
    let key = integrity::signing_key_from_env();
    let violations = integrity::verify_all_chains(&db.pool, &key).await.unwrap();
    assert!(
        violations.is_empty(),
        "expected 0 HMAC chain violations after stateful fuzz run, got: {violations:?}"
    );

    // Verify transactional outbox parity: zero movements without events and zero orphan events.
    let div = outbox::detect_divergence(&db.pool).await.unwrap();
    assert_eq!(div.movements_without_events, 0);
    assert_eq!(div.events_without_movements, 0);
}
