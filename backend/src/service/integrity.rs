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

/// Minimum length in bytes for `LEDGER_HMAC_SECRET` in non-dev deployments (H-1).
pub const MIN_LEDGER_HMAC_SECRET_LEN: usize = 32;

/// H-1: fail-closed startup guard for ledger integrity signing.
///
/// Refuses to start when `LEDGER_HMAC_SECRET` is missing or shorter than 32 bytes
/// unless `ALLOW_INSECURE_DEV_AUTH=true` is explicitly set.
pub fn require_ledger_signing_key_or_dev() -> std::result::Result<(), String> {
    let allow_insecure_dev = env::var("ALLOW_INSECURE_DEV_AUTH")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
    match env::var("LEDGER_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
    {
        Some(secret) => {
            if secret.len() < MIN_LEDGER_HMAC_SECRET_LEN {
                return Err(format!(
                    "LEDGER_HMAC_SECRET is too short ({} bytes); minimum required is {MIN_LEDGER_HMAC_SECRET_LEN} bytes",
                    secret.len()
                ));
            }
            Ok(())
        }
        None if allow_insecure_dev => Ok(()),
        None => Err(format!(
            "refusing to start without LEDGER_HMAC_SECRET (minimum {MIN_LEDGER_HMAC_SECRET_LEN} bytes): \
             set LEDGER_HMAC_SECRET, or set ALLOW_INSECURE_DEV_AUTH=true for local development only."
        )),
    }
}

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
    pub prev_mac: Option<&'a [u8]>,
    pub id: Uuid,
    pub account_id: Uuid,
    pub currency: &'a str,
    pub chain_seq: i64,
    pub amount: Decimal,
    pub direction: &'a str,
    pub value_date: NaiveDate,
    pub booking_date: NaiveDate,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Compute the 32-byte `HMAC-SHA256` tag for a movement row, chained to
/// `prev_mac` (`""` for `chain_seq = 1`).
pub fn compute_movement_mac(key: &[u8], input: &MovementMacInput<'_>) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    let prev_hex = input.prev_mac.map(hex_encode).unwrap_or_default();
    let canonical = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        prev_hex,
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

/// Constant-time verification of a movement's `row_mac` chained to `prev_mac`.
pub fn verify_movement_mac(key: &[u8], input: &MovementMacInput<'_>, stored_mac: &[u8]) -> bool {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    let prev_hex = input.prev_mac.map(hex_encode).unwrap_or_default();
    let canonical = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        prev_hex,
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
    mac.verify_slice(stored_mac).is_ok()
}

/// Allocate the next contiguous `chain_seq` on `(account_id, currency)` inside
/// the caller's transaction, chain from `balances.tip_mac`, sign the movement
/// fields with `LEDGER_HMAC_SECRET`, and persist the new `tip_mac`.
#[allow(clippy::too_many_arguments)]
pub async fn allocate_and_sign(
    tx: &mut sqlx::PgConnection,
    id: Uuid,
    account_id: Uuid,
    currency: &str,
    amount: Decimal,
    direction: &str,
    value_date: NaiveDate,
    booking_date: NaiveDate,
) -> Result<(i64, Vec<u8>)> {
    let (prev_seq, prev_mac): (i64, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT last_seq, tip_mac FROM balances \
         WHERE account_id = $1 AND currency = $2 FOR UPDATE",
    )
    .bind(account_id)
    .bind(currency)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("balance ({account_id}, {currency})")))?;

    let chain_seq = prev_seq + 1;
    let key = signing_key_from_env();
    let row_mac = compute_movement_mac(
        &key,
        &MovementMacInput {
            prev_mac: prev_mac.as_deref(),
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

    sqlx::query(
        "UPDATE balances SET last_seq = $3, tip_mac = $4 \
         WHERE account_id = $1 AND currency = $2",
    )
    .bind(account_id)
    .bind(currency)
    .bind(chain_seq)
    .bind(&row_mac)
    .execute(&mut *tx)
    .await?;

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
    let (last_seq, tip_mac): (i64, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT last_seq, tip_mac FROM balances WHERE account_id = $1 AND currency = $2",
    )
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
    let mut prev_mac: Option<Vec<u8>> = None;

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

        if !verify_movement_mac(
            key,
            &MovementMacInput {
                prev_mac: prev_mac.as_deref(),
                id,
                account_id,
                currency,
                chain_seq: seq,
                amount,
                direction: &direction,
                value_date,
                booking_date,
            },
            &stored_mac,
        ) {
            violations.push(TamperViolation {
                account_id,
                currency: currency.to_string(),
                kind: TamperKind::InvalidMac {
                    movement_id: id,
                    chain_seq: seq,
                },
            });
        }
        prev_mac = Some(stored_mac);
    }

    let observed_count = rows.len() as i64;
    if last_seq != max_seq || last_seq != observed_count || prev_mac != tip_mac {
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
