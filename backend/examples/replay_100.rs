//! 100-Account Synthetic Replay & Verification Harness
//!
//! Reads the deterministic CSV fixtures produced by `backend/replay/generate_dataset.py`
//! (modeled on mbazouz/synthetic-bank-dataset, kavyaturlapati/Synthetic-Financial-Data-
//! Generator-Feature-Pipeline, namebrandon/Sparkov_Data_Generation, and
//! nandoabreu/mass-data-generator), replays all 100 accounts and ~1,556 transactions
//! into an isolated PostgreSQL schema using the real `corebank_backend` domain services,
//! and verifies:
//!   1) Functionality
//!   2) Audit & Integrity
//!   3) End of Day (EOD)
//!   4) Statements
//!   5) Performance
//!
//! Run with:
//!   cargo run --manifest-path backend/Cargo.toml --example replay_100
//! Optional flags:
//!   --fixtures <dir>   (default: backend/replay/fixtures)
//!   --keep-schema      do not drop the isolated replay schema on exit
//!   --report <file>    write JSON report (default: backend/replay/last_report.json)

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::postgres::{PgConnection, PgPoolOptions};
use sqlx::{Connection, Executor, PgPool};
use tokio::task::JoinSet;
use uuid::Uuid;

use corebank_backend::db;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::audit::{self, TrailRequest};
use corebank_backend::service::conversion::{self, ExecuteRequest, QuoteRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::fees::{self, FeeKind, SetFeePolicyRequest};
use corebank_backend::service::integrity;
use corebank_backend::service::interest::{self, AccrualRequest, CapitaliseRequest};
use corebank_backend::service::lifecycle;
use corebank_backend::service::outbox;
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};
use corebank_backend::service::statements::{self, StatementRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use corebank_backend::workers::scheduler::{self, JobWatermarks};

const DEFAULT_DATABASE_URL: &str = "postgres://corebank:corebank_dev@localhost:5432/corebank";
const DEFAULT_TENANT: &str = "platform";
const ACTOR: &str = "replay-harness";

#[derive(Debug, Clone)]
struct AccountRow {
    account_ref: String,
    customer_id: Uuid,
    product_code: String,
    base_currency: Currency,
    opened_on: NaiveDate,
    initial_funding: Decimal,
    dormancy_candidate: bool,
}

#[derive(Debug, Clone)]
struct TxnRow {
    txn_id: String,
    idempotency_key: String,
    value_date: NaiveDate,
    kind: String,
    account_ref: String,
    counterparty_account_ref: String,
    currency: Currency,
    target_currency: Option<Currency>,
    amount: Decimal,
    channel: String,
    counterparty: String,
    note: String,
}

#[derive(Debug, serde::Serialize)]
struct LatencyStats {
    count: usize,
    total_ms: f64,
    ops_per_sec: f64,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

impl LatencyStats {
    fn from_samples(mut samples: Vec<Duration>) -> Self {
        let count = samples.len();
        if count == 0 {
            return Self {
                count: 0,
                total_ms: 0.0,
                ops_per_sec: 0.0,
                min_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                max_ms: 0.0,
            };
        }
        samples.sort();
        let total: Duration = samples.iter().copied().sum();
        let total_ms = total.as_secs_f64() * 1000.0;
        let ops_per_sec = if total.as_secs_f64() > 0.0 {
            count as f64 / total.as_secs_f64()
        } else {
            0.0
        };
        let pct = |p: f64| -> f64 {
            let idx = ((count as f64 * p).ceil() as usize)
                .saturating_sub(1)
                .min(count - 1);
            samples[idx].as_secs_f64() * 1000.0
        };
        Self {
            count,
            total_ms: round2(total_ms),
            ops_per_sec: round2(ops_per_sec),
            min_ms: round2(samples[0].as_secs_f64() * 1000.0),
            p50_ms: round2(pct(0.50)),
            p95_ms: round2(pct(0.95)),
            p99_ms: round2(pct(0.99)),
            max_ms: round2(samples[count - 1].as_secs_f64() * 1000.0),
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn parse_csv(path: &PathBuf) -> Vec<HashMap<String, String>> {
    let raw = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let mut lines = raw.lines();
    let header_line = lines
        .next()
        .unwrap_or_else(|| panic!("empty CSV: {}", path.display()));
    let headers = split_csv_line(header_line);
    lines
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let cols = split_csv_line(line);
            headers
                .iter()
                .enumerate()
                .map(|(i, h)| (h.clone(), cols.get(i).cloned().unwrap_or_default()))
                .collect()
        })
        .collect()
}

fn split_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    out.push(cur);
    out
}

fn pin_search_path_url(url: &str, schema: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}options=-c%20search_path%3D{schema}")
}

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s.trim()).unwrap_or_else(|e| panic!("bad decimal '{s}': {e}"))
}

fn parse_date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .unwrap_or_else(|e| panic!("bad date '{s}': {e}"))
}

async fn seed_reference_data(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let eligible: Vec<&str> = vec!["GBP", "EUR", "USD", "HKD", "SGD", "JPY", "AUD", "CNY"];

    // Products: CURRENT (no interest) and SAVINGS (pays interest)
    for (code, name, pays_interest) in [
        ("CURRENT", "Everyday Multi-Currency Current", false),
        ("SAVINGS", "High-Yield Multi-Currency Savings", true),
    ] {
        sqlx::query(
            "INSERT INTO products (id, tenant_key, code, name, pays_interest, eligible_currencies) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (tenant_key, code) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(DEFAULT_TENANT)
        .bind(code)
        .bind(name)
        .bind(pays_interest)
        .bind(&eligible)
        .execute(pool)
        .await?;
    }

    // FX rates (directional pairs)
    let pairs = [
        ("GBP", "EUR", "1.1700000000"),
        ("EUR", "GBP", "0.8547000000"),
        ("GBP", "USD", "1.2700000000"),
        ("USD", "GBP", "0.7874000000"),
        ("EUR", "USD", "1.0850000000"),
        ("USD", "EUR", "0.9216000000"),
        ("GBP", "JPY", "195.5000000000"),
        ("USD", "JPY", "153.9000000000"),
        ("EUR", "SGD", "1.4550000000"),
    ];
    for (from_ccy, to_ccy, rate) in pairs {
        sqlx::query(
            "INSERT INTO fx_rates (tenant_key, from_ccy, to_ccy, rate) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (tenant_key, from_ccy, to_ccy) DO UPDATE SET rate = EXCLUDED.rate",
        )
        .bind(DEFAULT_TENANT)
        .bind(from_ccy)
        .bind(to_ccy)
        .bind(dec(rate))
        .execute(pool)
        .await?;
    }

    // Interest terms for SAVINGS (Act/365 fixed, monthly capitalisation)
    for (ccy, rate) in [("GBP", "0.0425"), ("USD", "0.0380"), ("EUR", "0.0275")] {
        sqlx::query(
            "INSERT INTO interest_terms \
             (id, tenant_key, product_code, currency, annual_rate, day_count_basis, capitalisation, effective_from) \
             VALUES ($1, $2, 'SAVINGS', $3, $4, 'act_365_fixed', 'monthly', $5)",
        )
        .bind(Uuid::now_v7())
        .bind(DEFAULT_TENANT)
        .bind(ccy)
        .bind(dec(rate))
        .bind(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap())
        .execute(pool)
        .await?;
    }

    // Periodic monthly fee policy on CURRENT (GBP/USD/EUR)
    for (ccy, amt) in [("GBP", "4.00"), ("USD", "5.00"), ("EUR", "4.50")] {
        fees::set_fee_policy(
            pool,
            SetFeePolicyRequest {
                tenant_key: DEFAULT_TENANT.into(),
                product_code: "CURRENT".into(),
                currency: ccy.into(),
                settlement_currency: ccy.into(),
                kind: FeeKind::Periodic,
                amount: dec(amt),
                event_name: None,
                condition_below: None,
                disclosure_text: format!("Monthly account maintenance fee: {amt} {ccy}"),
                effective_from: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                effective_to: None,
                actor: ACTOR.into(),
            },
        )
        .await?;
    }

    // Payment rail configs for GBP/USD/EUR (fail-closed otherwise)
    for ccy in ["GBP", "USD", "EUR"] {
        sqlx::query(
            "INSERT INTO payment_configs \
             (tenant_key, currency, vendor_cut_off, scheme_cut_off, funding_cut_off, \
              instant_available, value_date_lag_days, fee_vendor, fee_correspondent, fee_scheme) \
             VALUES ($1, $2, '16:00', '17:00', '16:30', true, 0, 0, 0, 0) \
             ON CONFLICT (tenant_key, currency) DO NOTHING",
        )
        .bind(DEFAULT_TENANT)
        .bind(ccy)
        .execute(pool)
        .await?;
    }

    // Scheme status mappings for outbound payments (FR-416)
    for (scheme, code, state) in [
        ("replay_scheme", "ACSC", "completed"),
        ("replay_scheme", "RJCT", "failed"),
    ] {
        sqlx::query(
            "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (scheme, scheme_code) DO NOTHING",
        )
        .bind(scheme)
        .bind(code)
        .bind(state)
        .execute(pool)
        .await?;
    }

    // Dormancy policy: notice after 1 month idle, dormant 14 days after notice
    // (the 2 quiet accounts were opened 2026-10-02 with no Nov activity).
    lifecycle::set_dormancy_setting_in_tenant(
        pool,
        DEFAULT_TENANT,
        "trigger_inactive_months",
        serde_json::json!(1),
        ACTOR,
    )
    .await?;
    lifecycle::set_dormancy_setting_in_tenant(
        pool,
        DEFAULT_TENANT,
        "notice_period_days",
        serde_json::json!(14),
        ACTOR,
    )
    .await?;

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let keep_schema = args.iter().any(|a| a == "--keep-schema");
    let target_schema = args
        .windows(2)
        .find(|w| w[0] == "--target-schema")
        .map(|w| w[1].clone());
    let fixtures_dir = args
        .windows(2)
        .find(|w| w[0] == "--fixtures")
        .map(|w| PathBuf::from(&w[1]))
        .unwrap_or_else(|| PathBuf::from("backend/replay/fixtures"));
    let report_path = args
        .windows(2)
        .find(|w| w[0] == "--report")
        .map(|w| PathBuf::from(&w[1]))
        .unwrap_or_else(|| PathBuf::from("backend/replay/last_report.json"));

    // Use LEDGER_HMAC_SECRET from env if provided (matches a running server),
    // otherwise fall back to a deterministic key for isolated replay runs.
    let ledger_key = env::var("LEDGER_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.into_bytes())
        .unwrap_or_else(|| b"replay-harness-hmac-signing-key-32bytes!".to_vec());
    integrity::init_signing_key(ledger_key.clone());

    let db_url = env::var("DATABASE_URL").unwrap_or_else(|_| DEFAULT_DATABASE_URL.to_string());
    let using_existing_schema = target_schema.is_some();
    let schema = target_schema.unwrap_or_else(|| format!("replay_100_{:x}", std::process::id()));

    println!("=== Core-Banking 100-Account Synthetic Replay ===");
    println!("Fixtures : {}", fixtures_dir.display());
    println!(
        "Schema   : {schema}{}",
        if using_existing_schema {
            " (existing, persistent)"
        } else {
            " (isolated)"
        }
    );

    let mut admin_conn = PgConnection::connect(&db_url).await?;
    if !using_existing_schema {
        admin_conn
            .execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str())
            .await?;
        admin_conn
            .execute(format!("CREATE SCHEMA {schema}").as_str())
            .await?;
        admin_conn
            .execute(format!("SET search_path TO {schema}").as_str())
            .await?;
        db::apply_schema(&mut admin_conn).await?;
    }

    let pinned_url = pin_search_path_url(&db_url, &schema);
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .connect(&pinned_url)
        .await?;

    seed_reference_data(&pool).await?;

    // Load fixtures
    let acc_maps = parse_csv(&fixtures_dir.join("accounts.csv"));
    let txn_maps = parse_csv(&fixtures_dir.join("transactions.csv"));

    let accounts_data: Vec<AccountRow> = acc_maps
        .into_iter()
        .map(|m| AccountRow {
            account_ref: m["account_ref"].clone(),
            customer_id: Uuid::parse_str(&m["customer_id"]).unwrap(),
            product_code: m["product_code"].clone(),
            base_currency: Currency::parse(&m["base_currency"]).unwrap(),
            opened_on: parse_date(&m["opened_on"]),
            initial_funding: dec(&m["initial_funding"]),
            dormancy_candidate: m["dormancy_candidate"] == "true",
        })
        .collect();

    let txns_data: Vec<TxnRow> = txn_maps
        .into_iter()
        .map(|m| TxnRow {
            txn_id: m["txn_id"].clone(),
            idempotency_key: m["idempotency_key"].clone(),
            value_date: parse_date(&m["value_date"]),
            kind: m["kind"].clone(),
            account_ref: m["account_ref"].clone(),
            counterparty_account_ref: m["counterparty_account_ref"].clone(),
            currency: Currency::parse(&m["currency"]).unwrap(),
            target_currency: if m["target_currency"].is_empty() {
                None
            } else {
                Some(Currency::parse(&m["target_currency"]).unwrap())
            },
            amount: dec(&m["amount"]),
            channel: m["channel"].clone(),
            counterparty: m["counterparty"].clone(),
            note: m["note"].clone(),
        })
        .collect();

    println!(
        "Loaded   : {} accounts, {} transactions",
        accounts_data.len(),
        txns_data.len()
    );

    // -----------------------------------------------------------------------
    // 1) FUNCTIONALITY — open 100 accounts & replay all transactions
    // -----------------------------------------------------------------------
    let mut ref_to_id: HashMap<String, Uuid> = HashMap::new();
    let mut ref_to_bene: HashMap<String, Uuid> = HashMap::new();
    let mut open_latencies = Vec::with_capacity(accounts_data.len());
    let t_open_start = Instant::now();

    for a in &accounts_data {
        let t0 = Instant::now();
        let opened = accounts::open_account(
            &pool,
            OpenAccountRequest {
                product_code: a.product_code.clone(),
                legal_owner: a.customer_id,
                beneficial_owners: vec![a.customer_id],
                initial_funding: Some(Money::new(a.initial_funding, a.base_currency)?),
                opened_on: a.opened_on,
                actor: ACTOR.into(),
            },
        )
        .await?;
        open_latencies.push(t0.elapsed());
        ref_to_id.insert(a.account_ref.clone(), opened.account.id);

        // Pre-register a default beneficiary per account for outbound payment replay
        let bene = payments::add_beneficiary(
            &pool,
            AddBeneficiaryRequest {
                account_id: opened.account.id,
                name: format!("Default Merchant/Payee ({})", a.account_ref),
                currency: a.base_currency.code().into(),
                scheme_details: serde_json::json!({
                    "scheme": "replay_scheme",
                    "routing": "000000",
                    "account": a.account_ref,
                }),
                actor: ACTOR.into(),
            },
        )
        .await?;
        ref_to_bene.insert(a.account_ref.clone(), bene.id);
    }
    let open_wall_ms = round2(t_open_start.elapsed().as_secs_f64() * 1000.0);

    let mut kind_counts: HashMap<String, usize> = HashMap::new();
    let mut kind_failures: HashMap<String, usize> = HashMap::new();
    let mut txn_latencies = Vec::with_capacity(txns_data.len());
    let mut fx_sample_account: Option<Uuid> = None;
    type DepositReplayKey = (
        Uuid,
        Currency,
        Decimal,
        NaiveDate,
        String,
        String,
        Option<String>,
        Option<String>,
    );
    let mut first_deposit_key: Option<DepositReplayKey> = None;
    let mut first_transfer_key: Option<(Uuid, Uuid, Currency, Decimal, NaiveDate, String, String)> =
        None;
    let mut first_funded_account: Option<Uuid> = None;
    let t_replay_start = Instant::now();

    for t in &txns_data {
        let acc_id = ref_to_id[&t.account_ref];
        if first_funded_account.is_none() {
            first_funded_account = Some(acc_id);
        }
        let t0 = Instant::now();
        let res: Result<(), Box<dyn std::error::Error>> = async {
            match t.kind.as_str() {
                "deposit_cleared" => {
                    let mv = deposits::deposit(
                        &pool,
                        DepositRequest {
                            account_id: acc_id,
                            money: Money::new(t.amount, t.currency)?,
                            channel: t.channel.clone(),
                            counterparty: Some(t.counterparty.clone()),
                            value_date: t.value_date,
                            booking_date: t.value_date,
                            source_of_funds: Some(t.note.clone()),
                            idempotency_key: t.idempotency_key.clone(),
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    deposits::clear_deposit(&pool, mv.id, ACTOR).await?;
                    if first_deposit_key.is_none() {
                        first_deposit_key = Some((
                            acc_id,
                            t.currency,
                            t.amount,
                            t.value_date,
                            t.idempotency_key.clone(),
                            t.channel.clone(),
                            Some(t.counterparty.clone()),
                            Some(t.note.clone()),
                        ));
                    }
                    Ok(())
                }
                "deposit_hold_release" => {
                    let mv = deposits::deposit(
                        &pool,
                        DepositRequest {
                            account_id: acc_id,
                            money: Money::new(t.amount, t.currency)?,
                            channel: t.channel.clone(),
                            counterparty: Some(t.counterparty.clone()),
                            value_date: t.value_date,
                            booking_date: t.value_date,
                            source_of_funds: Some(t.note.clone()),
                            idempotency_key: t.idempotency_key.clone(),
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    deposits::hold_deposit(&pool, mv.id, "compliance_review", ACTOR).await?;
                    deposits::release_hold(&pool, mv.id, ACTOR).await?;
                    Ok(())
                }
                "deposit_reversal" => {
                    let mv = deposits::deposit(
                        &pool,
                        DepositRequest {
                            account_id: acc_id,
                            money: Money::new(t.amount, t.currency)?,
                            channel: t.channel.clone(),
                            counterparty: Some(t.counterparty.clone()),
                            value_date: t.value_date,
                            booking_date: t.value_date,
                            source_of_funds: Some(t.note.clone()),
                            idempotency_key: t.idempotency_key.clone(),
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    deposits::clear_deposit(&pool, mv.id, ACTOR).await?;
                    deposits::reverse_deposit(
                        &pool,
                        ReverseRequest {
                            movement_id: mv.id,
                            amount: Money::new(t.amount, t.currency)?,
                            reason: "Sender recalled deposit".into(),
                            value_date: t.value_date,
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    Ok(())
                }
                "internal_transfer" => {
                    let to_id = ref_to_id[&t.counterparty_account_ref];
                    let tr = transfers::transfer(
                        &pool,
                        TransferRequest {
                            from_account: acc_id,
                            to_account: to_id,
                            money: Money::new(t.amount, t.currency)?,
                            reference: Some(t.txn_id.clone()),
                            idempotency_key: t.idempotency_key.clone(),
                            value_date: t.value_date,
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    assert!(!tr.duplicated);
                    if first_transfer_key.is_none() {
                        first_transfer_key = Some((
                            acc_id,
                            to_id,
                            t.currency,
                            t.amount,
                            t.value_date,
                            t.idempotency_key.clone(),
                            t.txn_id.clone(),
                        ));
                    }
                    Ok(())
                }
                "fx_conversion" => {
                    let to_ccy = t.target_currency.expect("fx target_currency");
                    let quote = conversion::quote_conversion(
                        &pool,
                        QuoteRequest {
                            account_id: acc_id,
                            from_currency: t.currency,
                            to_currency: to_ccy,
                            amount_from: t.amount,
                            ttl_seconds: 300,
                            spread: dec("0.0025"),
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    conversion::execute_conversion(
                        &pool,
                        ExecuteRequest {
                            quote_id: quote.id,
                            idempotency_key: t.idempotency_key.clone(),
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    if fx_sample_account.is_none() {
                        fx_sample_account = Some(acc_id);
                    }
                    Ok(())
                }
                "payment_completed" | "payment_failed" => {
                    let bene_id = ref_to_bene[&t.account_ref];
                    let sub = payments::submit_payment(
                        &pool,
                        SubmitPaymentRequest {
                            account_id: acc_id,
                            beneficiary_id: bene_id,
                            currency: t.currency.code().into(),
                            amount: t.amount,
                            reference: Some(format!("{} {}", t.txn_id, t.counterparty)),
                            instant_requested: false,
                            accept_post_funding: true,
                            idempotency_key: t.idempotency_key.clone(),
                            actor: ACTOR.into(),
                        },
                    )
                    .await?;
                    let code = if t.kind == "payment_completed" {
                        "ACSC"
                    } else {
                        "RJCT"
                    };
                    payments::record_scheme_status(
                        &pool,
                        RecordSchemeStatusRequest {
                            payment_id: sub.payment_id,
                            scheme: "replay_scheme".into(),
                            scheme_code: code.into(),
                            occurred_at: Utc::now(),
                            reason: if code == "RJCT" {
                                Some("Beneficiary bank rejected payment".into())
                            } else {
                                None
                            },
                        },
                    )
                    .await?;
                    Ok(())
                }
                other => Err(format!("unknown txn kind: {other}").into()),
            }
        }
        .await;

        txn_latencies.push(t0.elapsed());
        *kind_counts.entry(t.kind.clone()).or_insert(0) += 1;
        if let Err(e) = res {
            *kind_failures.entry(t.kind.clone()).or_insert(0) += 1;
            // Print first few failures for diagnostics
            if kind_failures.values().sum::<usize>() <= 5 {
                eprintln!("  [warn] txn {} ({}) refused/failed: {e}", t.txn_id, t.kind);
            }
        }
    }
    let replay_wall_ms = round2(t_replay_start.elapsed().as_secs_f64() * 1000.0);

    // Extra functionality probes: idempotency replay + fail-closed refusal + closure guard
    let mut idempotency_deposit_ok = false;
    let mut idempotency_mismatch_refused = false;
    if let Some((acc_id, ccy, amt, vdate, key, channel, counterparty, note)) = first_deposit_key {
        let before: i64 =
            sqlx::query_scalar("SELECT count(*) FROM movements WHERE account_id = $1")
                .bind(acc_id)
                .fetch_one(&pool)
                .await?;
        let _ = deposits::deposit(
            &pool,
            DepositRequest {
                account_id: acc_id,
                money: Money::new(amt, ccy)?,
                channel,
                counterparty,
                value_date: vdate,
                booking_date: vdate,
                source_of_funds: note,
                idempotency_key: key.clone(),
                actor: ACTOR.into(),
            },
        )
        .await?;
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM movements WHERE account_id = $1")
            .bind(acc_id)
            .fetch_one(&pool)
            .await?;
        idempotency_deposit_ok = before == after;

        // Same key with mutated payload MUST be refused (TR-14)
        idempotency_mismatch_refused = deposits::deposit(
            &pool,
            DepositRequest {
                account_id: acc_id,
                money: Money::new(amt + Decimal::ONE, ccy)?,
                channel: "tampered_payload".into(),
                counterparty: Some("Mismatch Check".into()),
                value_date: vdate,
                booking_date: vdate,
                source_of_funds: None,
                idempotency_key: key,
                actor: ACTOR.into(),
            },
        )
        .await
        .is_err();
    }

    let mut idempotency_transfer_ok = false;
    if let Some((from_id, to_id, ccy, amt, vdate, key, orig_ref)) = first_transfer_key {
        let tr = transfers::transfer(
            &pool,
            TransferRequest {
                from_account: from_id,
                to_account: to_id,
                money: Money::new(amt, ccy)?,
                reference: Some(orig_ref),
                idempotency_key: key,
                value_date: vdate,
                actor: ACTOR.into(),
            },
        )
        .await?;
        idempotency_transfer_ok = tr.duplicated;
    }

    let missing_fx_refused = conversion::quote_conversion(
        &pool,
        QuoteRequest {
            account_id: first_funded_account.unwrap(),
            from_currency: Currency::Gbp,
            to_currency: Currency::Cny, // no rate seeded for GBP->CNY
            amount_from: dec("50.00"),
            ttl_seconds: 60,
            spread: dec("0.001"),
            actor: ACTOR.into(),
        },
    )
    .await
    .is_err();

    let closure_refused_with_balance = lifecycle::close_account(
        &pool,
        lifecycle::CloseAccountRequest {
            account_id: first_funded_account.unwrap(),
            residual_account: None,
            on_date: NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(),
            actor: ACTOR.into(),
        },
    )
    .await
    .is_err();

    // -----------------------------------------------------------------------
    // 2) AUDIT & INTEGRITY
    // -----------------------------------------------------------------------
    let t_audit = Instant::now();
    let mut accounts_with_audit = 0usize;
    let mut total_audit_entries = 0usize;
    for id in ref_to_id.values() {
        let entries = audit::trail(
            &pool,
            TrailRequest {
                account_id: *id,
                from: None,
                to: None,
            },
        )
        .await?;
        if !entries.is_empty() {
            accounts_with_audit += 1;
        }
        total_audit_entries += entries.len();
    }

    // Append-only trigger verification (must reject UPDATE/DELETE/TRUNCATE)
    let update_blocked = sqlx::query("UPDATE movements SET amount = 0")
        .execute(&pool)
        .await
        .is_err();
    let delete_blocked = sqlx::query("DELETE FROM movements")
        .execute(&pool)
        .await
        .is_err();
    let truncate_blocked = sqlx::query("TRUNCATE TABLE movements")
        .execute(&pool)
        .await
        .is_err();
    let audit_delete_blocked = sqlx::query("DELETE FROM audit_log")
        .execute(&pool)
        .await
        .is_err();
    let audit_wall_ms = round2(t_audit.elapsed().as_secs_f64() * 1000.0);

    let t_hmac = Instant::now();
    let tamper_violations = integrity::verify_all_chains(&pool, &ledger_key).await?;
    let hmac_scan_ms = round2(t_hmac.elapsed().as_secs_f64() * 1000.0);

    let divergence = outbox::detect_divergence(&pool).await?;

    // -----------------------------------------------------------------------
    // 3) END OF DAY (EOD) — daily accrual, monthly capitalisation, scheduler
    // -----------------------------------------------------------------------
    let savings_accounts: Vec<&AccountRow> = accounts_data
        .iter()
        .filter(|a| a.product_code == "SAVINGS")
        .collect();
    let mut accrual_latencies = Vec::with_capacity(savings_accounts.len() * 30);
    let mut accrual_created = 0usize;
    let t_accrual_start = Instant::now();
    for day in 1..=30u32 {
        let on_date = NaiveDate::from_ymd_opt(2026, 11, day).unwrap();
        for a in &savings_accounts {
            let acc_id = ref_to_id[&a.account_ref];
            let t0 = Instant::now();
            let res = interest::accrue_day(
                &pool,
                AccrualRequest {
                    account_id: acc_id,
                    currency: a.base_currency,
                    on_date,
                },
            )
            .await?;
            accrual_latencies.push(t0.elapsed());
            if res.created {
                accrual_created += 1;
            }
        }
    }
    let accrual_wall_ms = round2(t_accrual_start.elapsed().as_secs_f64() * 1000.0);

    // Idempotency check: re-running 2026-11-30 accrual must create 0 new rows
    let eod_date = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
    let rerun = interest::accrue_day(
        &pool,
        AccrualRequest {
            account_id: ref_to_id[&savings_accounts[0].account_ref],
            currency: savings_accounts[0].base_currency,
            on_date: eod_date,
        },
    )
    .await?;
    let accrual_idempotent = !rerun.created;

    // Monthly capitalisation on 2026-11-30
    let mut capitalised_count = 0usize;
    let mut total_interest_posted = Decimal::ZERO;
    let t_cap = Instant::now();
    for a in &savings_accounts {
        let acc_id = ref_to_id[&a.account_ref];
        if let Some(posting) = interest::capitalise_month(
            &pool,
            CapitaliseRequest {
                account_id: acc_id,
                currency: a.base_currency,
                period_end: eod_date,
                actor: ACTOR.into(),
            },
        )
        .await?
        {
            capitalised_count += 1;
            total_interest_posted += posting.net;
        }
    }
    let cap_wall_ms = round2(t_cap.elapsed().as_secs_f64() * 1000.0);

    // Periodic worker pass (schedules, dormancy scan, fee sweep, reconciliation)
    let mut watermarks = JobWatermarks::default();
    let periodic =
        scheduler::run_periodic_jobs_once(&pool, eod_date, ACTOR, &mut watermarks).await?;
    let dormant_candidates = accounts_data
        .iter()
        .filter(|a| a.dormancy_candidate)
        .count();

    // -----------------------------------------------------------------------
    // 4) STATEMENTS — full-month reconciliation across all 100 accounts
    // -----------------------------------------------------------------------
    let stmt_from = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    let stmt_to = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
    let mut stmt_latencies = Vec::with_capacity(accounts_data.len());
    let mut stmt_reconciled = 0usize;
    let mut stmt_mismatches = 0usize;
    let mut total_stmt_lines = 0usize;
    let t_stmt_start = Instant::now();

    for a in &accounts_data {
        let acc_id = ref_to_id[&a.account_ref];
        let t0 = Instant::now();
        let st = statements::statement(
            &pool,
            StatementRequest {
                account_id: acc_id,
                currency: a.base_currency,
                from: stmt_from,
                to: stmt_to,
            },
        )
        .await?;
        stmt_latencies.push(t0.elapsed());
        total_stmt_lines += st.lines.len();

        let last_running = st
            .lines
            .last()
            .map(|l| l.running_booked)
            .unwrap_or(st.opening.booked);
        if last_running == st.closing.booked {
            stmt_reconciled += 1;
        } else {
            stmt_mismatches += 1;
        }
    }
    let stmt_wall_ms = round2(t_stmt_start.elapsed().as_secs_f64() * 1000.0);

    // Consolidated statement + JSON export + mid-month temporal balance check
    let mut consolidated_ccys = 0usize;
    if let Some(fx_acc) = fx_sample_account {
        let cons =
            statements::consolidated_statement(&pool, fx_acc, stmt_from, stmt_to, Currency::Gbp)
                .await?;
        consolidated_ccys = cons.per_currency.len();
    }
    let export_json = statements::export_statement(
        &pool,
        StatementRequest {
            account_id: first_funded_account.unwrap(),
            currency: accounts_data[0].base_currency,
            from: stmt_from,
            to: stmt_to,
        },
    )
    .await?;
    let export_ok = export_json.is_object();
    let mid_month_ok = statements::balance_as_of(
        &pool,
        first_funded_account.unwrap(),
        accounts_data[0].base_currency,
        NaiveDate::from_ymd_opt(2026, 11, 15).unwrap(),
    )
    .await
    .is_ok();

    // Re-verify HMAC chains AFTER EOD capitalisation & fee sweep
    let post_eod_violations = integrity::verify_all_chains(&pool, &ledger_key).await?;

    // -----------------------------------------------------------------------
    // 5) PERFORMANCE — concurrent burst load (50 parallel deposits)
    // -----------------------------------------------------------------------
    let burst_count = 50usize;
    let mut join_set = JoinSet::new();
    let t_burst_start = Instant::now();
    for i in 0..burst_count {
        let a = &accounts_data[i % accounts_data.len()];
        let acc_id = ref_to_id[&a.account_ref];
        let ccy = a.base_currency;
        let pool_c = pool.clone();
        join_set.spawn(async move {
            let t0 = Instant::now();
            let res = deposits::deposit(
                &pool_c,
                DepositRequest {
                    account_id: acc_id,
                    money: Money::new(Decimal::from(10), ccy).unwrap(),
                    channel: "perf_burst".into(),
                    counterparty: Some("Concurrency Load".into()),
                    value_date: stmt_to,
                    booking_date: stmt_to,
                    source_of_funds: None,
                    idempotency_key: format!("perf-burst-{i}"),
                    actor: ACTOR.into(),
                },
            )
            .await;
            (t0.elapsed(), res.is_ok())
        });
    }
    let mut burst_latencies = Vec::with_capacity(burst_count);
    let mut burst_ok = 0usize;
    while let Some(joined) = join_set.join_next().await {
        let (d, ok) = joined?;
        burst_latencies.push(d);
        if ok {
            burst_ok += 1;
        }
    }
    let burst_wall_ms = round2(t_burst_start.elapsed().as_secs_f64() * 1000.0);

    // Build structured report
    let report = serde_json::json!({
        "schema": schema,
        "fixtures_dir": fixtures_dir.display().to_string(),
        "1_functionality": {
            "accounts_opened": ref_to_id.len(),
            "transactions_attempted": txns_data.len(),
            "transactions_by_kind": kind_counts,
            "failures_by_kind": kind_failures,
            "total_failures": kind_failures.values().sum::<usize>(),
            "idempotency_deposit_ok": idempotency_deposit_ok,
            "idempotency_mismatch_refused": idempotency_mismatch_refused,
            "idempotency_transfer_ok": idempotency_transfer_ok,
            "missing_fx_refused": missing_fx_refused,
            "closure_refused_with_balance": closure_refused_with_balance,
        },
        "2_audit": {
            "accounts_with_audit_trail": accounts_with_audit,
            "total_audit_entries": total_audit_entries,
            "append_only_triggers": {
                "movements_update_blocked": update_blocked,
                "movements_delete_blocked": delete_blocked,
                "movements_truncate_blocked": truncate_blocked,
                "audit_log_delete_blocked": audit_delete_blocked,
            },
            "hmac_tamper_violations_pre_eod": tamper_violations.len(),
            "hmac_tamper_violations_post_eod": post_eod_violations.len(),
            "outbox_divergence": {
                "missing_events": divergence.movements_without_events,
                "orphan_events": divergence.events_without_movements,
            },
        },
        "3_end_of_day": {
            "savings_accounts": savings_accounts.len(),
            "accrual_rows_created": accrual_created,
            "accrual_idempotent_rerun": accrual_idempotent,
            "capitalised_accounts": capitalised_count,
            "total_interest_posted_nominal": total_interest_posted.to_string(),
            "dormancy_candidates_in_dataset": dormant_candidates,
            "periodic_worker": {
                "schedules_due": periodic.schedules_due,
                "dormancy_noticed": periodic.dormancy_noticed,
                "dormancy_made_dormant": periodic.dormancy_made_dormant,
                "fee_sweep_charged": periodic.fee_sweep_charged,
                "fee_sweep_skipped": periodic.fee_sweep_skipped,
                "reconciliation_breaks": periodic.reconciliation_breaks,
            },
        },
        "4_statements": {
            "statements_generated": accounts_data.len(),
            "total_statement_lines": total_stmt_lines,
            "reconciled_exact": stmt_reconciled,
            "mismatches": stmt_mismatches,
            "consolidated_fx_currencies": consolidated_ccys,
            "json_export_ok": export_ok,
            "mid_month_temporal_ok": mid_month_ok,
        },
        "5_performance": {
            "account_opening": {
                "wall_ms": open_wall_ms,
                "latency": LatencyStats::from_samples(open_latencies),
            },
            "transaction_replay": {
                "wall_ms": replay_wall_ms,
                "latency": LatencyStats::from_samples(txn_latencies),
            },
            "concurrent_deposit_burst": {
                "concurrency": burst_count,
                "succeeded": burst_ok,
                "wall_ms": burst_wall_ms,
                "throughput_ops_sec": round2(burst_ok as f64 / (burst_wall_ms / 1000.0)),
                "latency": LatencyStats::from_samples(burst_latencies),
            },
            "audit_and_hmac_scan": {
                "audit_wall_ms": audit_wall_ms,
                "hmac_scan_ms": hmac_scan_ms,
            },
            "eod_accrual_and_capitalisation": {
                "accrual_wall_ms": accrual_wall_ms,
                "capitalisation_wall_ms": cap_wall_ms,
                "accrual_latency": LatencyStats::from_samples(accrual_latencies),
            },
            "statement_generation": {
                "wall_ms": stmt_wall_ms,
                "latency": LatencyStats::from_samples(stmt_latencies),
            },
        },
    });

    if let Some(parent) = report_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&report_path, serde_json::to_string_pretty(&report)? + "\n")?;

    println!("\n=== Replay Report Summary ===");
    println!("{}", serde_json::to_string_pretty(&report)?);
    println!("Saved report to {}", report_path.display());

    // Cleanup isolated schema unless --keep-schema or --target-schema was passed
    pool.close().await;
    if !keep_schema && !using_existing_schema {
        admin_conn
            .execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str())
            .await?;
        println!("Dropped isolated schema {schema}");
    } else {
        println!("Kept schema {schema}");
    }
    admin_conn.close().await?;

    Ok(())
}
