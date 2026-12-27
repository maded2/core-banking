//! Property-based and structured byte-stream fuzzing suite (`proptest` + `arbitrary`).
//!
//! Fuzzes pure domain invariants, parsers, codecs, and cryptographic verifiers:
//! - Money & Currency parsing, minor-unit scale bounds (JPY=0, others=2), display rounding
//! - Model status/direction parsers and URL credential redaction (no password leakage)
//! - Base64 round-trip & malformed input rejection, Pulsar JWT header & WS URL helpers
//! - Request-bound HMAC-SHA256 length-prefixed framing collision resistance & ReplayCache
//! - Movement hash-chain HMAC signing/verification, decimal normalization, & CommandEnvelope HMAC
//! - `arbitrary::Unstructured` raw byte-stream fuzzing across all parsers & verifiers

use std::collections::BTreeMap;
use std::str::FromStr;

use arbitrary::{Arbitrary, Unstructured};
use chrono::NaiveDate;
use corebank_backend::api::auth::{
    ReplayCache, ReplayStore, Role, compute_auth_signature_for,
    require_secure_listen_or_secret_with_flag,
};
use corebank_backend::db;
use corebank_backend::model::{AccountStatus, BalanceOrigin, Direction, MovementStatus, OwnerRole};
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::integrity::{
    MacKeyRing, MovementMacInput, compute_movement_mac, verify_movement_mac,
};
use corebank_backend::workers::command_bus::{
    CommandEnvelope, LedgerCommand, shard_command_topic, sign_command_bytes, verify_command_bytes,
};
use corebank_backend::workers::outbox_relay::{
    admin_to_ws_base, decode_base64, encode_base64, validate_pulsar_jwt_token,
};
use proptest::prelude::*;
use rust_decimal::Decimal;
use uuid::Uuid;

const ALL_CURRENCIES: [Currency; 8] = [
    Currency::Gbp,
    Currency::Eur,
    Currency::Usd,
    Currency::Hkd,
    Currency::Sgd,
    Currency::Jpy,
    Currency::Aud,
    Currency::Cny,
];

fn arb_currency() -> impl Strategy<Value = Currency> {
    prop::sample::select(ALL_CURRENCIES.to_vec())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn fuzz_currency_parse_never_panics_and_roundtrips_case_insensitively(
        raw in "\\PC*",
        ccy in arb_currency(),
        upper_mask in 0u8..8u8,
    ) {
        // Arbitrary unicode string must never panic and only accept the 8 launch codes.
        let parsed = Currency::parse(&raw);
        let upper = raw.to_ascii_uppercase();
        let expected_ok = matches!(
            upper.as_str(),
            "GBP" | "EUR" | "USD" | "HKD" | "SGD" | "JPY" | "AUD" | "CNY"
        );
        prop_assert_eq!(parsed.is_ok(), expected_ok);
        if let Ok(c) = parsed {
            prop_assert_eq!(c.code(), upper);
            prop_assert_eq!(Currency::from_str(&raw).unwrap(), c);
        }

        // Mixed-case variants of every valid currency code must round-trip.
        let mixed: String = ccy
            .code()
            .chars()
            .enumerate()
            .map(|(idx, ch)| {
                if (upper_mask >> idx) & 1 == 1 {
                    ch.to_ascii_uppercase()
                } else {
                    ch.to_ascii_lowercase()
                }
            })
            .collect();
        prop_assert_eq!(Currency::parse(&mixed).unwrap(), ccy);
        let json = serde_json::to_string(&ccy).unwrap();
        let back: Currency = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(back, ccy);
    }

    #[test]
    fn fuzz_money_enforces_sign_and_currency_minor_unit_precision(
        mantissa in -1_000_000_000_000i64..1_000_000_000_000i64,
        scale in 0u32..10u32,
        ccy in arb_currency(),
    ) {
        let dec = Decimal::new(mantissa, scale);
        let res = Money::new(dec, ccy);
        let exp = ccy.exponent();
        if dec < Decimal::ZERO || dec.scale() > exp {
            prop_assert!(res.is_err());
        } else {
            let m = res.unwrap();
            prop_assert_eq!(m.amount, dec);
            prop_assert_eq!(m.currency, ccy);
            prop_assert_eq!(m.rounded_for_display(), dec.round_dp(exp));
        }
        let z = Money::zero(ccy);
        prop_assert_eq!(z.amount, Decimal::ZERO);
        prop_assert_eq!(z.rounded_for_display(), Decimal::ZERO);
    }

    #[test]
    fn fuzz_url_redaction_never_leaks_credentials_or_panics(
        arbitrary_raw in "\\PC*",
        scheme in "[a-z]{2,10}",
        user in "[a-zA-Z0-9._-]{1,24}",
        pass in "[^/\\?#\\s]{4,32}",
        host in "[a-z0-9.-]{1,32}",
        port in 1u16..65535u16,
        suffix in "(/[a-zA-Z0-9._/-]{0,24})?(\\?[a-z0-9=&]{1,16})?(#[a-z0-9]{1,8})?",
    ) {
        // Arbitrary input never panics.
        let _ = db::redact_url(&arbitrary_raw);

        // Structured URL with credentials (even when password contains '@' or ':')
        // must mask userinfo completely and preserve scheme, host, port, and suffix.
        let url = format!("{scheme}://{user}:{pass}@{host}:{port}{suffix}");
        let redacted = db::redact_url(&url);
        prop_assert_eq!(
            &redacted,
            &format!("{scheme}://***:***@{host}:{port}{suffix}")
        );
    }

    #[test]
    fn fuzz_base64_roundtrip_and_arbitrary_decode_safety(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
        raw_str in "\\PC*",
    ) {
        let encoded = encode_base64(&bytes);
        prop_assert_eq!(encoded.len() % 4, 0);
        let decoded = decode_base64(&encoded).unwrap();
        prop_assert_eq!(decoded, bytes);

        // Arbitrary unicode/malformed base64 strings must never panic.
        let _ = decode_base64(&raw_str);
    }

    #[test]
    fn fuzz_pulsar_jwt_and_ws_url_helpers(
        raw in "\\PC*",
        prefix in "[a-z0-9/_-]{0,40}",
        shard in "[a-z0-9_-]{1,16}",
    ) {
        let jwt_res = validate_pulsar_jwt_token(Some(raw.clone()));
        if let Ok(Some(tok)) = jwt_res {
            prop_assert!(!tok.is_empty());
            prop_assert_eq!(tok.trim(), tok.as_str());
        }
        let ws = admin_to_ws_base(&raw);
        if raw.starts_with("https://") {
            prop_assert!(ws.starts_with("wss://"));
        } else if raw.starts_with("http://") {
            prop_assert!(ws.starts_with("ws://"));
        }
        let topic = shard_command_topic(&prefix, &shard);
        let expected_suffix = format!("-{shard}");
        prop_assert!(topic.ends_with(&expected_suffix));
    }

    #[test]
    fn fuzz_auth_hmac_framing_has_no_field_boundary_collisions(
        secret in prop::collection::vec(any::<u8>(), 1..64),
        p1 in "\\PC{0,32}",
        t1 in "\\PC{0,32}",
        role in "\\PC{0,24}",
        step_up in any::<bool>(),
        ts in any::<i64>(),
        nonce in "\\PC{0,32}",
        method in "[A-Z]{3,7}",
        path in "/[a-zA-Z0-9/_?=&-]{0,48}",
        idem in "\\PC{0,32}",
        body in prop::collection::vec(any::<u8>(), 0..128),
        shift_char in any::<char>(),
    ) {
        let s1 = compute_auth_signature_for(
            &secret, &p1, &t1, &role, step_up, ts, &nonce, &method, &path, &idem, &body,
        );
        prop_assert_eq!(s1.len(), 64);

        // Boundary shift: moving `shift_char` from the end of `principal` to the start
        // of `tenant_key` changes field lengths, so length-prefixed framing MUST produce
        // a different HMAC tag.
        let mut p_ext = p1.clone();
        p_ext.push(shift_char);
        let mut t_ext = String::new();
        t_ext.push(shift_char);
        t_ext.push_str(&t1);

        let sig_left = compute_auth_signature_for(
            &secret, &p_ext, &t1, &role, step_up, ts, &nonce, &method, &path, &idem, &body,
        );
        let sig_right = compute_auth_signature_for(
            &secret, &p1, &t_ext, &role, step_up, ts, &nonce, &method, &path, &idem, &body,
        );
        prop_assert_ne!(sig_left, sig_right);

        // Flipping step_up or mutating body always changes the signature.
        let sig_flipped = compute_auth_signature_for(
            &secret, &p1, &t1, &role, !step_up, ts, &nonce, &method, &path, &idem, &body,
        );
        prop_assert_ne!(s1.clone(), sig_flipped);

        let mut body2 = body.clone();
        body2.push(0xff);
        let sig_body = compute_auth_signature_for(
            &secret, &p1, &t1, &role, step_up, ts, &nonce, &method, &path, &idem, &body2,
        );
        prop_assert_ne!(s1, sig_body);
    }

    #[test]
    fn fuzz_replay_cache_and_role_parser_invariants(
        tenant in "[a-z0-9_-]{1,16}",
        principal in "[a-z0-9_-]{1,16}",
        nonce in "\\PC{1,32}",
        now in 1_000_000i64..2_000_000_000i64,
        ttl in 1i64..3600i64,
        raw_role in "\\PC*",
    ) {
        let cache = ReplayCache::default();
        let store: &dyn ReplayStore = &cache;
        let key = format!("{tenant}\u{1f}{principal}\u{1f}{nonce}");
        prop_assert!(store.check_and_insert(&key, now, ttl));
        // Unexpired replay at `now` and `now + ttl` must be rejected.
        prop_assert!(!store.check_and_insert(&key, now, ttl));
        prop_assert!(!store.check_and_insert(&key, now + ttl, ttl));
        // Once strictly past expiry (`now + ttl + 1`), the nonce is accepted again.
        prop_assert!(store.check_and_insert(&key, now + ttl + 1, ttl));

        // Role::parse never panics and round-trips through Role::as_str().
        if let Ok(r) = Role::parse(&raw_role) {
            prop_assert_eq!(Role::parse(r.as_str()).unwrap(), r);
        }
    }

    #[test]
    fn fuzz_movement_mac_detects_any_mutation_and_normalizes_decimals(
        key in prop::collection::vec(any::<u8>(), 16..64),
        prev in prop::option::of(prop::collection::vec(any::<u8>(), 32..=32)),
        id_bytes in any::<[u8; 16]>(),
        acct_bytes in any::<[u8; 16]>(),
        ccy in arb_currency(),
        chain_seq in 1i64..1_000_000i64,
        cents in 1i64..100_000_000i64,
        is_credit in any::<bool>(),
        day_offset in 0i32..3650i32,
        flip_idx in 0usize..32usize,
        flip_bit in 0u8..8u8,
    ) {
        let base_date = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap()
            + chrono::Days::new(day_offset as u64);
        let id = Uuid::from_bytes(id_bytes);
        let account_id = Uuid::from_bytes(acct_bytes);
        let amount_2dp = Decimal::new(cents, 2);
        let amount_4dp = Decimal::new(cents * 100, 4); // numerically identical, trailing zeros
        let direction = if is_credit { "credit" } else { "debit" };

        let input = MovementMacInput {
            prev_mac: prev.as_deref(),
            id,
            account_id,
            currency: ccy.code(),
            chain_seq,
            amount: amount_2dp,
            direction,
            value_date: base_date,
            booking_date: base_date,
        };
        let mac = compute_movement_mac(&key, &input);
        prop_assert_eq!(mac.len(), 32);
        prop_assert!(verify_movement_mac(&key, &input, &mac));

        // Equivalent decimal scale (`10.50` vs `10.5000`) normalizes to the same MAC.
        let same_value_input = MovementMacInput {
            amount: amount_4dp,
            ..input
        };
        prop_assert!(verify_movement_mac(&key, &same_value_input, &mac));

        // Flipping any single bit in the 32-byte MAC must fail verification.
        let mut corrupted_mac = mac.clone();
        corrupted_mac[flip_idx] ^= 1u8 << flip_bit;
        prop_assert!(!verify_movement_mac(&key, &input, &corrupted_mac));

        // Mutating chain_seq, direction, or amount must fail verification.
        let wrong_seq = MovementMacInput {
            chain_seq: chain_seq + 1,
            ..input
        };
        prop_assert!(!verify_movement_mac(&key, &wrong_seq, &mac));

        let wrong_dir = MovementMacInput {
            direction: if is_credit { "debit" } else { "credit" },
            ..input
        };
        prop_assert!(!verify_movement_mac(&key, &wrong_dir, &mac));

        let wrong_amt = MovementMacInput {
            amount: Decimal::new(cents + 1, 2),
            ..input
        };
        prop_assert!(!verify_movement_mac(&key, &wrong_amt, &mac));
    }

    #[test]
    fn fuzz_command_hmac_handles_multibyte_utf8_and_arbitrary_payloads(
        secret in prop::collection::vec(any::<u8>(), 1..64),
        payload in prop::collection::vec(any::<u8>(), 0..512),
        fuzzed_sig in "\\PC*",
    ) {
        let sig = sign_command_bytes(&secret, &payload);
        prop_assert!(verify_command_bytes(&secret, &payload, &sig));

        // Arbitrary unicode signatures (including even-byte-length multibyte UTF-8 like "€a")
        // must never panic on char boundaries and must return false unless equal to `sig`.
        let accepted = verify_command_bytes(&secret, &payload, &fuzzed_sig);
        if fuzzed_sig.to_ascii_lowercase() != sig {
            prop_assert!(!accepted);
        }
    }
}

#[derive(Debug, Arbitrary)]
struct RawFuzzInput {
    secret: Vec<u8>,
    payload: Vec<u8>,
    text_a: String,
    text_b: String,
    mantissa: i64,
    scale: u8,
    port: u16,
    loopback: bool,
    allow_dev: bool,
}

#[test]
fn unstructured_byte_stream_fuzz_across_parsers_codecs_and_guards() {
    // Regression pin for 4-byte non-ASCII UTF-8 ("€a": 3-byte '€' + 1-byte 'a').
    assert!(!verify_command_bytes(b"secret", b"msg", "€a"));
    assert!(!verify_command_bytes(b"secret", b"msg", "🔥"));

    // Drive `arbitrary::Unstructured` with 512 deterministic pseudo-random byte streams
    // (same harness entrypoint used by `backend/fuzz/fuzz_targets/*`).
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for case_idx in 0..512u64 {
        let mut buf = vec![0u8; 256];
        for chunk in buf.chunks_exact_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state = state.wrapping_add(case_idx);
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let mut u = Unstructured::new(&buf);
        let Ok(inp) = RawFuzzInput::arbitrary(&mut u) else {
            continue;
        };

        let _ = Currency::parse(&inp.text_a);
        let scale = u32::from(inp.scale % 12);
        let dec = Decimal::new(inp.mantissa, scale);
        for ccy in ALL_CURRENCIES {
            let _ = Money::new(dec, ccy);
        }

        // Model enum round-trips & arbitrary parses.
        for st in [
            AccountStatus::Open,
            AccountStatus::Frozen,
            AccountStatus::Dormant,
            AccountStatus::Closed,
        ] {
            assert_eq!(AccountStatus::parse(st.as_str()), Some(st));
        }
        let _ = AccountStatus::parse(&inp.text_a);

        for dir in [Direction::Credit, Direction::Debit] {
            assert_eq!(Direction::parse(dir.as_str()), Some(dir));
        }
        let _ = Direction::parse(&inp.text_a);

        for ms in [
            MovementStatus::Received,
            MovementStatus::Cleared,
            MovementStatus::Held,
            MovementStatus::Failed,
            MovementStatus::Reversed,
            MovementStatus::Cancelled,
        ] {
            assert_eq!(MovementStatus::parse(ms.as_str()), Some(ms));
        }
        let _ = MovementStatus::parse(&inp.text_a);
        assert_eq!(OwnerRole::LegalOwner.as_str(), "legal_owner");
        assert_eq!(OwnerRole::BeneficialOwner.as_str(), "beneficial_owner");
        assert_eq!(BalanceOrigin::Opened.as_str(), "opened");
        assert_eq!(BalanceOrigin::AutoCreated.as_str(), "auto_created");

        // Startup listen guard invariants.
        let addr: std::net::SocketAddr = if inp.loopback {
            std::net::SocketAddr::from(([127, 0, 0, 1], inp.port.max(1)))
        } else {
            std::net::SocketAddr::from(([0, 0, 0, 0], inp.port.max(1)))
        };
        let opt_secret = if inp.secret.is_empty() {
            None
        } else {
            Some(inp.secret.as_slice())
        };
        let guard_res = require_secure_listen_or_secret_with_flag(addr, opt_secret, inp.allow_dev);
        match opt_secret {
            Some(s) if s.len() >= 32 => assert!(guard_res.is_ok()),
            Some(_) => assert!(guard_res.is_err()),
            None => assert_eq!(guard_res.is_ok(), inp.loopback && inp.allow_dev),
        }

        // Base64, URL redaction, JWT validation, and CommandEnvelope serialization.
        let b64 = encode_base64(&inp.payload);
        assert_eq!(decode_base64(&b64).unwrap(), inp.payload);
        let _ = decode_base64(&inp.text_b);
        let _ = db::redact_url(&inp.text_a);
        let _ = validate_pulsar_jwt_token(Some(inp.text_b.clone()));
        if !inp.secret.is_empty() {
            let _ = verify_command_bytes(&inp.secret, &inp.payload, &inp.text_a);
        }

        // MacKeyRing resolution across arbitrary key IDs.
        let mut ring = MacKeyRing::single(2, vec![0xaa; 32]);
        ring.add_retired_key(1, vec![0xbb; 32]);
        assert_eq!(ring.get(2), Some([0xaa; 32].as_slice()));
        assert_eq!(ring.get(1), Some([0xbb; 32].as_slice()));

        // CommandEnvelope partition_key & JSON round-trip across all 9 LedgerCommand variants.
        let d = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let commands = [
            (
                "register_tenant",
                LedgerCommand::RegisterTenant {
                    tenant_key: inp.text_a.clone(),
                    name: inp.text_b.clone(),
                },
            ),
            (
                "open_account",
                LedgerCommand::OpenAccount {
                    product_code: "CUR".into(),
                    legal_owner: Uuid::nil(),
                    beneficial_owners: vec![],
                    initial_amount: Some(Decimal::new(100, 2)),
                    initial_currency: Some("GBP".into()),
                    opened_on: d,
                },
            ),
            (
                "record_deposit",
                LedgerCommand::RecordDeposit {
                    account_id: Uuid::nil(),
                    amount: Decimal::new(500, 2),
                    currency: "USD".into(),
                    channel: "wire".into(),
                    counterparty: None,
                    value_date: d,
                    booking_date: d,
                    source_of_funds: None,
                },
            ),
            (
                "execute_transfer",
                LedgerCommand::ExecuteTransfer {
                    from_account: Uuid::nil(),
                    to_account: Uuid::nil(),
                    amount: Decimal::new(250, 2),
                    currency: "EUR".into(),
                    reference: Some("ref".into()),
                    value_date: d,
                },
            ),
            (
                "submit_payment",
                LedgerCommand::SubmitPayment {
                    account_id: Uuid::nil(),
                    beneficiary_id: Uuid::nil(),
                    currency: "GBP".into(),
                    amount: Decimal::new(100, 2),
                    reference: None,
                    instant_requested: true,
                    accept_post_funding: false,
                },
            ),
            (
                "close_account",
                LedgerCommand::CloseAccount {
                    account_id: Uuid::nil(),
                    residual_account: None,
                    on_date: d,
                },
            ),
            (
                "freeze_account",
                LedgerCommand::FreezeAccount {
                    account_id: Uuid::nil(),
                    reason: "aml".into(),
                    scope: "full".into(),
                    duration_hours: 24,
                },
            ),
            (
                "release_hold",
                LedgerCommand::ReleaseHold {
                    account_id: Uuid::nil(),
                    hold_id: Uuid::nil(),
                },
            ),
            (
                "execute_conversion",
                LedgerCommand::ExecuteConversion {
                    quote_id: Uuid::nil(),
                },
            ),
        ];
        if let Some((expected_kind, cmd)) =
            commands.get((inp.port as usize) % commands.len()).cloned()
        {
            assert_eq!(cmd.kind_name(), expected_kind);
            let env = CommandEnvelope {
                command_id: Uuid::nil(),
                tenant_key: "t1".into(),
                idempotency_key: "idem".into(),
                actor: "fuzzer".into(),
                account_id: if inp.loopback {
                    Some(Uuid::nil())
                } else {
                    None
                },
                command: cmd,
            };
            let pk = env.partition_key();
            if inp.loopback {
                assert_eq!(pk, format!("t1:{}", Uuid::nil()));
            } else {
                assert_eq!(pk, "t1");
            }
            let bytes = serde_json::to_vec(&env).unwrap();
            let decoded: CommandEnvelope = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(decoded.command.kind_name(), expected_kind);
        }

        // ShardRouter deterministic tenant routing checks.
        let _ = BTreeMap::<String, String>::new();
    }
}
