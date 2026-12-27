#![no_main]

use arbitrary::Arbitrary;
use corebank_backend::db;
use corebank_backend::model::{AccountStatus, Direction, MovementStatus};
use corebank_backend::money::{Currency, Money};
use corebank_backend::workers::outbox_relay::{
    admin_to_ws_base, decode_base64, encode_base64, validate_pulsar_jwt_token,
};
use libfuzzer_sys::fuzz_target;
use rust_decimal::Decimal;

#[derive(Debug, Arbitrary)]
struct CodecInput {
    raw_text: String,
    raw_bytes: Vec<u8>,
    mantissa: i64,
    scale: u8,
}

fuzz_target!(|input: CodecInput| {
    let _ = Currency::parse(&input.raw_text);
    let _ = AccountStatus::parse(&input.raw_text);
    let _ = Direction::parse(&input.raw_text);
    let _ = MovementStatus::parse(&input.raw_text);
    let _ = db::redact_url(&input.raw_text);
    let _ = admin_to_ws_base(&input.raw_text);
    let _ = validate_pulsar_jwt_token(Some(input.raw_text.clone()));
    let _ = decode_base64(&input.raw_text);

    let encoded = encode_base64(&input.raw_bytes);
    assert_eq!(decode_base64(&encoded).unwrap(), input.raw_bytes);

    let dec = Decimal::new(input.mantissa, u32::from(input.scale % 28));
    for ccy in [
        Currency::Gbp,
        Currency::Eur,
        Currency::Usd,
        Currency::Hkd,
        Currency::Sgd,
        Currency::Jpy,
        Currency::Aud,
        Currency::Cny,
    ] {
        if let Ok(m) = Money::new(dec, ccy) {
            assert!(m.amount >= Decimal::ZERO);
            assert!(m.amount.scale() <= ccy.exponent());
        }
    }
});
