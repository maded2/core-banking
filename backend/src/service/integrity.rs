//! Tamper-evident ledger data signing & verification.
//!
//! Combines:
//! 1. A transactional per-`(account_id, currency)` `chain_seq` (`1, 2, 3, ...`)
//!    allocated from `balances.last_seq` inside the same ACID transaction as the
//!    `movements` insert (zero false-positive gaps on rollback).
//! 2. An in-process `HMAC-SHA256` tag (`row_mac`) computed with a secret key
//!    held outside PostgreSQL (`LEDGER_HMAC_SECRET`).

use std::env;
use std::sync::OnceLock;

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
    let allow_insecure_dev = crate::db::allow_insecure_dev_auth();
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

/// Cached signing key ring initialized once at startup by `init_signing_keyring` (H-3 / OPS-02).
static CACHED_KEYRING: OnceLock<MacKeyRing> = OnceLock::new();

/// H-3: cache the validated `LEDGER_HMAC_SECRET` once at startup (single key_id = 1).
pub fn init_signing_key(key: Vec<u8>) {
    init_signing_keyring(MacKeyRing::single(1, key));
}

/// OPS-02: cache the full [`MacKeyRing`] (active key + retired keys) once at startup
/// so hot-path inserts and verification never re-read environment variables.
pub fn init_signing_keyring(keyring: MacKeyRing) {
    let _ = CACHED_KEYRING.set(keyring);
}

/// Parse `LEDGER_HMAC_SECRET`, optional `LEDGER_HMAC_KEY_ID` (default `1`), and
/// optional `LEDGER_HMAC_RETIRED_KEYS` (JSON object `{"1": "old-secret", ...}`)
/// into a validated [`MacKeyRing`].
pub fn keyring_from_env() -> std::result::Result<MacKeyRing, String> {
    let allow_insecure_dev = crate::db::allow_insecure_dev_auth();
    let active_key_id: i16 = match env::var("LEDGER_HMAC_KEY_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        Some(raw) => {
            let parsed: i16 = raw.trim().parse().map_err(|_| {
                format!("LEDGER_HMAC_KEY_ID must be a positive integer, got '{raw}'")
            })?;
            if parsed < 1 {
                return Err(format!("LEDGER_HMAC_KEY_ID must be >= 1, got {parsed}"));
            }
            parsed
        }
        None => 1,
    };
    let active_key = match env::var("LEDGER_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
    {
        Some(secret) => {
            if !allow_insecure_dev && secret.len() < MIN_LEDGER_HMAC_SECRET_LEN {
                return Err(format!(
                    "LEDGER_HMAC_SECRET is too short ({} bytes); minimum required is {MIN_LEDGER_HMAC_SECRET_LEN} bytes",
                    secret.len()
                ));
            }
            secret.into_bytes()
        }
        None if allow_insecure_dev => DEFAULT_DEV_HMAC_KEY.to_vec(),
        None => {
            return Err(format!(
                "refusing to start without LEDGER_HMAC_SECRET (minimum {MIN_LEDGER_HMAC_SECRET_LEN} bytes): \
                 set LEDGER_HMAC_SECRET, or set ALLOW_INSECURE_DEV_AUTH=true for local development only."
            ));
        }
    };
    let mut ring = MacKeyRing::single(active_key_id, active_key);
    if let Some(raw) = env::var("LEDGER_HMAC_RETIRED_KEYS")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        let retired = parse_retired_keys_json(&raw, allow_insecure_dev)?;
        for (kid, key) in retired {
            if kid != active_key_id {
                ring.add_retired_key(kid, key);
            }
        }
    }
    Ok(ring)
}

fn parse_retired_keys_json(
    raw: &str,
    allow_insecure_dev: bool,
) -> std::result::Result<Vec<(i16, Vec<u8>)>, String> {
    let map: std::collections::BTreeMap<String, String> = serde_json::from_str(raw)
        .map_err(|e| format!("invalid LEDGER_HMAC_RETIRED_KEYS JSON: {e}"))?;
    let mut out = Vec::with_capacity(map.len());
    for (k, v) in map {
        let kid: i16 = k
            .trim()
            .parse()
            .map_err(|_| format!("invalid key_id '{k}' in LEDGER_HMAC_RETIRED_KEYS"))?;
        if kid < 1 {
            return Err(format!(
                "LEDGER_HMAC_RETIRED_KEYS key_id must be >= 1, got {kid}"
            ));
        }
        if !allow_insecure_dev && v.len() < MIN_LEDGER_HMAC_SECRET_LEN {
            return Err(format!(
                "retired key_id {kid} in LEDGER_HMAC_RETIRED_KEYS is too short ({} bytes); minimum is {MIN_LEDGER_HMAC_SECRET_LEN}",
                v.len()
            ));
        }
        if v.is_empty() {
            return Err(format!(
                "retired key_id {kid} in LEDGER_HMAC_RETIRED_KEYS must not be empty"
            ));
        }
        out.push((kid, v.into_bytes()));
    }
    Ok(out)
}

/// Resolve the active [`MacKeyRing`] from the startup cache, or from environment
/// variables (with dev fallback) when invoked directly in tests.
pub fn active_keyring() -> MacKeyRing {
    if let Some(ring) = CACHED_KEYRING.get() {
        return ring.clone();
    }
    keyring_from_env().unwrap_or_else(|_| {
        let key = env::var("LEDGER_HMAC_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.into_bytes())
            .unwrap_or_else(|| DEFAULT_DEV_HMAC_KEY.to_vec());
        MacKeyRing::single(1, key)
    })
}

/// Resolve the active ledger signing key from the startup cache, or from
/// `LEDGER_HMAC_SECRET` (dev fallback) when invoked directly in tests.
pub fn signing_key_from_env() -> Vec<u8> {
    active_keyring().active_key().to_vec()
}

/// H-3: key ring supporting zero-downtime `LEDGER_HMAC_SECRET` rotation.
///
/// New movements are signed with `active_key_id`; verification resolves each
/// movement's stored `key_id` so historical rows signed under older keys
/// continue to verify cleanly.
#[derive(Debug, Clone)]
pub struct MacKeyRing {
    pub active_key_id: i16,
    keys: std::collections::HashMap<i16, Vec<u8>>,
}

impl MacKeyRing {
    pub fn single(key_id: i16, key: Vec<u8>) -> Self {
        let mut keys = std::collections::HashMap::new();
        keys.insert(key_id, key);
        Self {
            active_key_id: key_id,
            keys,
        }
    }

    pub fn add_retired_key(&mut self, key_id: i16, key: Vec<u8>) {
        self.keys.insert(key_id, key);
    }

    pub fn get(&self, key_id: i16) -> Option<&[u8]> {
        self.keys.get(&key_id).map(Vec::as_slice)
    }

    pub fn active_key(&self) -> &[u8] {
        self.keys
            .get(&self.active_key_id)
            .map(Vec::as_slice)
            .expect("active_key_id must exist in MacKeyRing")
    }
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

fn append_len_prefixed(out: &mut Vec<u8>, field: &str) {
    out.extend_from_slice(&(field.len() as u64).to_be_bytes());
    out.extend_from_slice(field.as_bytes());
}

fn movement_mac_payload(input: &MovementMacInput<'_>) -> Vec<u8> {
    let prev_hex = input.prev_mac.map(hex_encode).unwrap_or_default();
    let id_str = input.id.to_string();
    let acct_str = input.account_id.to_string();
    let seq_str = input.chain_seq.to_string();
    let amt_str = input.amount.normalize().to_string();
    let vd_str = input.value_date.to_string();
    let bd_str = input.booking_date.to_string();
    let mut out = Vec::with_capacity(
        prev_hex.len() + id_str.len() + acct_str.len() + input.currency.len() + 160,
    );
    append_len_prefixed(&mut out, &prev_hex);
    append_len_prefixed(&mut out, &id_str);
    append_len_prefixed(&mut out, &acct_str);
    append_len_prefixed(&mut out, input.currency);
    append_len_prefixed(&mut out, &seq_str);
    append_len_prefixed(&mut out, &amt_str);
    append_len_prefixed(&mut out, input.direction);
    append_len_prefixed(&mut out, &vd_str);
    append_len_prefixed(&mut out, &bd_str);
    out
}

/// Compute the 32-byte `HMAC-SHA256` tag for a movement row, chained to
/// `prev_mac` (`""` for `chain_seq = 1`) using length-prefixed framing.
pub fn compute_movement_mac(key: &[u8], input: &MovementMacInput<'_>) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(&movement_mac_payload(input));
    mac.finalize().into_bytes().to_vec()
}

/// Constant-time verification of a movement's `row_mac` chained to `prev_mac`.
pub fn verify_movement_mac(key: &[u8], input: &MovementMacInput<'_>, stored_mac: &[u8]) -> bool {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(&movement_mac_payload(input));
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
    let keyring = active_keyring();
    let row_mac = compute_movement_mac(
        keyring.active_key(),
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
        "UPDATE balances SET last_seq = $3, tip_mac = $4, key_id = $5 \
         WHERE account_id = $1 AND currency = $2",
    )
    .bind(account_id)
    .bind(currency)
    .bind(chain_seq)
    .bind(&row_mac)
    .bind(keyring.active_key_id)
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
    pub key_id: i16,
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
    let keyring = MacKeyRing::single(1, key.to_vec());
    verify_account_chain_with_keyring(pool, account_id, currency, &keyring).await
}

/// H-3: verify all movements on `(account_id, currency)` using a [`MacKeyRing`]
/// keyed by each row's stored `key_id`, supporting zero-downtime secret rotation.
pub async fn verify_account_chain_with_keyring(
    pool: &PgPool,
    account_id: Uuid,
    currency: &str,
    keyring: &MacKeyRing,
) -> Result<ChainVerificationReport> {
    let mut conn = pool.acquire().await?;
    verify_account_chain_with_keyring_conn(&mut conn, account_id, currency, keyring).await
}

/// SEC-09: verify `(account_id, currency)` on an existing connection/transaction
/// (such as a tenant-scoped `begin_tenant_tx` under fail-closed RLS).
pub async fn verify_account_chain_with_keyring_conn(
    conn: &mut sqlx::PgConnection,
    account_id: Uuid,
    currency: &str,
    keyring: &MacKeyRing,
) -> Result<ChainVerificationReport> {
    let (last_seq, tip_mac, balance_key_id): (i64, Option<Vec<u8>>, i16) = sqlx::query_as(
        "SELECT last_seq, tip_mac, key_id FROM balances WHERE account_id = $1 AND currency = $2",
    )
    .bind(account_id)
    .bind(currency)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| Error::NotFound(format!("balance ({account_id}, {currency})")))?;

    let rows = sqlx::query(
        "SELECT id, amount, direction, value_date, booking_date, chain_seq, row_mac, key_id \
         FROM movements \
         WHERE account_id = $1 AND currency = $2 \
         ORDER BY chain_seq ASC NULLS LAST, recorded_at ASC",
    )
    .bind(account_id)
    .bind(currency)
    .fetch_all(&mut *conn)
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
        let key_id: i16 = row.try_get("key_id")?;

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

        let Some(row_key) = keyring.get(key_id) else {
            violations.push(TamperViolation {
                account_id,
                currency: currency.to_string(),
                kind: TamperKind::InvalidMac {
                    movement_id: id,
                    chain_seq: seq,
                },
            });
            prev_mac = Some(stored_mac);
            continue;
        };

        if !verify_movement_mac(
            row_key,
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
        key_id: balance_key_id,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn movement_mac_round_trips_chains_prev_mac_and_detects_tampering() {
        let key = b"0123456789abcdef0123456789abcdef";
        let id = Uuid::nil();
        let acct = Uuid::nil();
        let d = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        let input = MovementMacInput {
            prev_mac: None,
            id,
            account_id: acct,
            currency: "USD",
            chain_seq: 1,
            amount: Decimal::from_str("42.50").unwrap(),
            direction: "credit",
            value_date: d,
            booking_date: d,
        };
        let mac = compute_movement_mac(key, &input);
        assert!(verify_movement_mac(key, &input, &mac));

        // Wrong prev_mac fails verification.
        let chained = MovementMacInput {
            prev_mac: Some(&mac),
            ..input
        };
        assert!(!verify_movement_mac(key, &chained, &mac));

        // Tampered amount fails verification.
        let tampered = MovementMacInput {
            amount: Decimal::from_str("42.51").unwrap(),
            prev_mac: None,
            ..input
        };
        assert!(!verify_movement_mac(key, &tampered, &mac));
    }

    #[test]
    fn mac_keyring_resolves_active_and_retired_keys() {
        let mut ring = MacKeyRing::single(2, b"new-key-0123456789abcdef01234567".to_vec());
        ring.add_retired_key(1, b"old-key-0123456789abcdef01234567".to_vec());
        assert_eq!(ring.active_key_id, 2);
        assert_eq!(ring.active_key(), b"new-key-0123456789abcdef01234567");
        assert_eq!(
            ring.get(1),
            Some(b"old-key-0123456789abcdef01234567".as_slice())
        );
        assert_eq!(ring.get(99), None);
    }

    #[test]
    fn parse_retired_keys_json_validates_lengths_and_ids() {
        let parsed = parse_retired_keys_json(
            r#"{"1":"0123456789abcdef0123456789abcdef","2":"fedcba9876543210fedcba9876543210"}"#,
            false,
        )
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, 1);
        assert_eq!(parsed[1].0, 2);

        assert!(parse_retired_keys_json(r#"{"1":"short"}"#, false).is_err());
        assert!(
            parse_retired_keys_json(r#"{"0":"0123456789abcdef0123456789abcdef"}"#, false).is_err()
        );
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn verify_mac_keyring_rotation_preserves_active_and_isolates_unknown() {
        let active_id: i16 = kani::any();
        let retired_id: i16 = kani::any();
        let query_id: i16 = kani::any();
        kani::assume(active_id >= 1 && active_id <= 10);
        kani::assume(retired_id >= 1 && retired_id <= 10);
        kani::assume(retired_id != active_id);

        let active_key = vec![0xAAu8; 4];
        let retired_key = vec![0xBBu8; 4];
        let mut ring = MacKeyRing::single(active_id, active_key.clone());
        ring.add_retired_key(retired_id, retired_key.clone());

        assert_eq!(ring.active_key(), active_key.as_slice());
        assert_eq!(ring.get(active_id), Some(active_key.as_slice()));
        assert_eq!(ring.get(retired_id), Some(retired_key.as_slice()));
        if query_id != active_id && query_id != retired_id {
            assert_eq!(ring.get(query_id), None);
        }
    }
}
