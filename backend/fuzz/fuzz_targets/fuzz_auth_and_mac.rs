#![no_main]

use arbitrary::Arbitrary;
use chrono::NaiveDate;
use corebank_backend::api::auth::{ReplayCache, Role, compute_auth_signature_for};
use corebank_backend::service::integrity::{
    MovementMacInput, compute_movement_mac, verify_movement_mac,
};
use corebank_backend::workers::command_bus::{sign_command_bytes, verify_command_bytes};
use libfuzzer_sys::fuzz_target;
use rust_decimal::Decimal;
use uuid::Uuid;

#[derive(Debug, Arbitrary)]
struct AuthMacInput {
    secret: Vec<u8>,
    principal: String,
    tenant: String,
    role: String,
    step_up: bool,
    ts: i64,
    nonce: String,
    method: String,
    path: String,
    idem: String,
    body: Vec<u8>,
    fuzzed_sig: String,
    id: [u8; 16],
    acct: [u8; 16],
    seq: i64,
    mantissa: i64,
}

fuzz_target!(|inp: AuthMacInput| {
    let _ = Role::parse(&inp.role);
    let cache = ReplayCache::new();
    let _ = cache.check_and_insert(&inp.nonce, inp.ts.saturating_abs(), 60);

    let key = if inp.secret.is_empty() {
        &b"fallback-fuzz-key"[..]
    } else {
        inp.secret.as_slice()
    };
    let sig = compute_auth_signature_for(
        key,
        &inp.principal,
        &inp.tenant,
        &inp.role,
        inp.step_up,
        inp.ts,
        &inp.nonce,
        &inp.method,
        &inp.path,
        &inp.idem,
        &inp.body,
    );
    assert_eq!(sig.len(), 64);

    let cmd_sig = sign_command_bytes(key, &inp.body);
    assert!(verify_command_bytes(key, &inp.body, &cmd_sig));
    let _ = verify_command_bytes(key, &inp.body, &inp.fuzzed_sig);

    let date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mac_in = MovementMacInput {
        prev_mac: None,
        id: Uuid::from_bytes(inp.id),
        account_id: Uuid::from_bytes(inp.acct),
        currency: "USD",
        chain_seq: inp.seq,
        amount: Decimal::new(inp.mantissa, 2),
        direction: "credit",
        value_date: date,
        booking_date: date,
    };
    let tag = compute_movement_mac(key, &mac_in);
    assert!(verify_movement_mac(key, &mac_in, &tag));
});
