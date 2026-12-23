//! Tamper-evident ledger data signing & verification.
//!
//! Combines:
//! 1. A transactional per-`(account_id, currency)` `chain_seq` (`1, 2, 3, ...`)
//!    allocated from `balances.last_seq` inside the same ACID transaction as the
//!    `movements` insert (zero false-positive gaps on rollback).
//! 2. An in-process `HMAC-SHA256` tag (`row_mac`) computed with a secret key
//!    held outside PostgreSQL (`LEDGER_HMAC_SECRET`).

use std::env;

use chrono::NaiveDate;
use hmac::{Hmac, Mac};
use rust_decimal::Decimal;
use sha2::Sha256;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};

type HmacSha256 = Hmac<Sha256>;

const DEFAULT_DEV_HMAC_KEY: &[u8] = b"corebank-dev-ledger-integrity-key";

/// Resolve the ledger signing key from `LEDGER_HMAC_SECRET` (or dev fallback).
pub fn signing_key_from_env() -> Vec<u8> {
    env::var("LEDGER_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.into_bytes())
        .unwrap_or_else(|| DEFAULT_DEV_HMAC_KEY.to_vec())
}

/// Canonical immutable fields covered by `movements.row_mac`.
pub struct MovementMacInput<'a> {
    pub id: Uuid,
    pub account_id: Uuid,
    pub currency: &'a str,
    pub chain_seq: i64,
    pub amount: Decimal,
    pub direction: &'a str,
    pub value_date: NaiveDate,
    pub booking_date: NaiveDate,
}

/// Compute the 32-byte `HMAC-SHA256` tag for a movement row.
pub fn compute_movement_mac(key: &[u8], input: &MovementMacInput<'_>) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    let canonical = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        input.id,
        input.account_id,
        input.currency,
        input.chain_seq,
        input.amount.normalize(),
        input.direction,
        input.value_date,
        input.booking_date,
    );
    mac.update(canonical.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Allocate the next contiguous `chain_seq` on `(account_id, currency)` inside
/// the caller's transaction and sign the movement fields with `LEDGER_HMAC_SECRET`.
#[allow(clippy::too_many_arguments)]
pub async fn allocate_and_sign<'e, E>(
    exec: E,
    id: Uuid,
    account_id: Uuid,
    currency: &str,
    amount: Decimal,
    direction: &str,
    value_date: NaiveDate,
    booking_date: NaiveDate,
) -> Result<(i64, Vec<u8>)>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let chain_seq: i64 = sqlx::query_scalar(
        "UPDATE balances SET last_seq = last_seq + 1 \
         WHERE account_id = $1 AND currency = $2 \
         RETURNING last_seq",
    )
    .bind(account_id)
    .bind(currency)
    .fetch_optional(exec)
    .await?
    .ok_or_else(|| Error::NotFound(format!("balance ({account_id}, {currency})")))?;

    let key = signing_key_from_env();
    let row_mac = compute_movement_mac(
        &key,
        &MovementMacInput {
            id,
            account_id,
            currency,
            chain_seq,
            amount,
            direction,
            value_date,
            booking_date,
        },
    );
    Ok((chain_seq, row_mac))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TamperKind {
    /// `balances.last_seq` disagrees with `MAX(chain_seq)` or `COUNT(*)` (tail deletion).
    TailMismatch {
        expected_last_seq: i64,
        observed_count: i64,
        observed_max_seq: i64,
    },
    /// A `chain_seq` is missing in `1..=last_seq` (middle deletion).
    MissingChainSeq { expected_seq: i64 },
    /// A movement has `chain_seq IS NULL` or `row_mac IS NULL`.
    UnsignedMovement { movement_id: Uuid },
    /// `row_mac` does not match recomputed `HMAC-SHA256` (field tampering).
    InvalidMac { movement_id: Uuid, chain_seq: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TamperViolation {
    pub account_id: Uuid,
    pub currency: String,
    pub kind: TamperKind,
}

#[derive(Debug, Clone)]
pub struct ChainVerificationReport {
    pub account_id: Uuid,
    pub currency: String,
    pub verified_rows: usize,
    pub last_seq: i64,
    pub violations: Vec<TamperViolation>,
}

/// Verify all movements on `(account_id, currency)` for contiguous `chain_seq`,
/// tail consistency against `balances.last_seq`, and valid `HMAC-SHA256` `row_mac`.
pub async fn verify_account_chain(
    pool: &PgPool,
    account_id: Uuid,
    currency: &str,
    key: &[u8],
) -> Result<ChainVerificationReport> {
    let last_seq: i64 =
        sqlx::query_scalar("SELECT last_seq FROM balances WHERE account_id = $1 AND currency = $2")
            .bind(account_id)
            .bind(currency)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("balance ({account_id}, {currency})")))?;

    let rows = sqlx::query(
        "SELECT id, amount, direction, value_date, booking_date, chain_seq, row_mac \
         FROM movements \
         WHERE account_id = $1 AND currency = $2 \
         ORDER BY chain_seq ASC NULLS LAST, recorded_at ASC",
    )
    .bind(account_id)
    .bind(currency)
    .fetch_all(pool)
    .await?;

    let mut violations = Vec::new();
    let mut expected_seq: i64 = 1;
    let mut max_seq: i64 = 0;

    for row in &rows {
        let id: Uuid = row.try_get("id")?;
        let amount: Decimal = row.try_get("amount")?;
        let direction: String = row.try_get("direction")?;
        let value_date: NaiveDate = row.try_get("value_date")?;
        let booking_date: NaiveDate = row.try_get("booking_date")?;
        let chain_seq: Option<i64> = row.try_get("chain_seq")?;
        let row_mac: Option<Vec<u8>> = row.try_get("row_mac")?;

        let (Some(seq), Some(stored_mac)) = (chain_seq, row_mac) else {
            violations.push(TamperViolation {
                account_id,
                currency: currency.to_string(),
                kind: TamperKind::UnsignedMovement { movement_id: id },
            });
            continue;
        };

        while expected_seq < seq {
            violations.push(TamperViolation {
                account_id,
                currency: currency.to_string(),
                kind: TamperKind::MissingChainSeq { expected_seq },
            });
            expected_seq += 1;
        }
        expected_seq = seq + 1;
        max_seq = max_seq.max(seq);

        let mut verifier = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
        let canonical = format!(
            "{}|{}|{}|{}|{}|{}|{}|{}",
            id,
            account_id,
            currency,
            seq,
            amount.normalize(),
            direction,
            value_date,
            booking_date,
        );
        verifier.update(canonical.as_bytes());
        if verifier.verify_slice(&stored_mac).is_err() {
            violations.push(TamperViolation {
                account_id,
                currency: currency.to_string(),
                kind: TamperKind::InvalidMac {
                    movement_id: id,
                    chain_seq: seq,
                },
            });
        }
    }

    let observed_count = rows.len() as i64;
    if last_seq != max_seq || last_seq != observed_count {
        violations.push(TamperViolation {
            account_id,
            currency: currency.to_string(),
            kind: TamperKind::TailMismatch {
                expected_last_seq: last_seq,
                observed_count,
                observed_max_seq: max_seq,
            },
        });
    }

    Ok(ChainVerificationReport {
        account_id,
        currency: currency.to_string(),
        verified_rows: rows.len(),
        last_seq,
        violations,
    })
}

/// Verify every `(account_id, currency)` balance chain on a shard.
pub async fn verify_all_chains(pool: &PgPool, key: &[u8]) -> Result<Vec<TamperViolation>> {
    let pairs: Vec<(Uuid, String)> = sqlx::query_as("SELECT account_id, currency FROM balances")
        .fetch_all(pool)
        .await?;
    let mut all_violations = Vec::new();
    for (account_id, currency) in pairs {
        let rep = verify_account_chain(pool, account_id, &currency, key).await?;
        all_violations.extend(rep.violations);
    }
    Ok(all_violations)
}
