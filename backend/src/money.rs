use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::error::{Error, Result};

/// The eight launch currencies (DR-05/06). CNY is offshore renminbi
/// (CNH) displayed as CNY (DR-11, FR-214) — the marker lands in Epic 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Currency {
    Gbp,
    Eur,
    Usd,
    Hkd,
    Sgd,
    Jpy,
    Aud,
    Cny,
}

impl Currency {
    /// Minor-unit exponent per currency. JPY has no minor unit (FR-206).
    pub fn exponent(self) -> u32 {
        match self {
            Currency::Jpy => 0,
            _ => 2,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Currency::Gbp => "GBP",
            Currency::Eur => "EUR",
            Currency::Usd => "USD",
            Currency::Hkd => "HKD",
            Currency::Sgd => "SGD",
            Currency::Jpy => "JPY",
            Currency::Aud => "AUD",
            Currency::Cny => "CNY",
        }
    }

    pub fn parse(code: &str) -> Result<Self> {
        match code.to_ascii_uppercase().as_str() {
            "GBP" => Ok(Currency::Gbp),
            "EUR" => Ok(Currency::Eur),
            "USD" => Ok(Currency::Usd),
            "HKD" => Ok(Currency::Hkd),
            "SGD" => Ok(Currency::Sgd),
            "JPY" => Ok(Currency::Jpy),
            "AUD" => Ok(Currency::Aud),
            "CNY" => Ok(Currency::Cny),
            other => Err(Error::validation(format!("unsupported currency '{other}'"))),
        }
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// An amount in exactly one currency (FR-202): ambiguity is rejected,
/// never defaulted (FR-201a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Money {
    pub amount: Decimal,
    pub currency: Currency,
}

impl Money {
    pub fn new(amount: Decimal, currency: Currency) -> Result<Self> {
        if amount < Decimal::ZERO {
            return Err(Error::validation(format!(
                "{currency} amount must be positive, got {amount}"
            )));
        }
        // Precision check against the currency's minor unit (BR-01, FR-206).
        // Daily figures are computed unrounded and rounded for display;
        // stored amounts must already respect the minor unit.
        let scale = amount.scale() as i64;
        if scale > currency.exponent() as i64 {
            return Err(Error::validation(format!(
                "{currency} amounts allow at most {} decimal places, got {amount}",
                currency.exponent()
            )));
        }
        Ok(Money { amount, currency })
    }

    pub fn zero(currency: Currency) -> Self {
        Money {
            amount: Decimal::ZERO,
            currency,
        }
    }

    /// Rounding to the currency minor unit happens once, at month-end
    /// capitalisation (DR-16) — this is the display-side rounding used
    /// nowhere else until then.
    pub fn rounded_for_display(self) -> Decimal {
        self.amount.round_dp(self.currency.exponent())
    }
}

impl FromStr for Currency {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Currency::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpy_has_no_minor_unit() {
        assert_eq!(Currency::Jpy.exponent(), 0);
        assert_eq!(Currency::Gbp.exponent(), 2);
    }

    #[test]
    fn cny_displays_as_cny() {
        // DR-11: offshore renminbi displayed as CNY.
        assert_eq!(Currency::Cny.to_string(), "CNY");
        assert_eq!(Currency::parse("cny").unwrap(), Currency::Cny);
    }

    #[test]
    fn over_precision_is_rejected() {
        assert!(Money::new(Decimal::from_str("10.555").unwrap(), Currency::Gbp).is_err());
        assert!(Money::new(Decimal::from_str("10.55").unwrap(), Currency::Gbp).is_ok());
        assert!(Money::new(Decimal::from_str("1000").unwrap(), Currency::Jpy).is_ok());
        assert!(Money::new(Decimal::from_str("1000.5").unwrap(), Currency::Jpy).is_err());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    fn any_currency() -> Currency {
        match kani::any::<u8>() % 8 {
            0 => Currency::Gbp,
            1 => Currency::Eur,
            2 => Currency::Usd,
            3 => Currency::Hkd,
            4 => Currency::Sgd,
            5 => Currency::Jpy,
            6 => Currency::Aud,
            _ => Currency::Cny,
        }
    }

    #[kani::proof]
    fn verify_currency_code_round_trip_and_exponent() {
        let ccy = any_currency();
        let parsed = Currency::parse(ccy.code());
        assert_eq!(parsed.ok(), Some(ccy));
        if ccy == Currency::Jpy {
            assert_eq!(ccy.exponent(), 0);
        } else {
            assert_eq!(ccy.exponent(), 2);
        }
    }

    #[kani::proof]
    fn verify_money_new_enforces_non_negative_and_minor_unit_precision() {
        let ccy = any_currency();
        let mantissa: i64 = kani::any();
        let scale: u32 = kani::any();
        kani::assume(scale <= 6);
        let amount = Decimal::new(mantissa, scale);
        let res = Money::new(amount, ccy);
        if mantissa < 0 || scale > ccy.exponent() {
            assert!(res.is_err());
        } else {
            let money = res.expect("non-negative amount within currency scale must succeed");
            assert_eq!(money.currency, ccy);
            assert!(money.amount >= Decimal::ZERO);
            assert!(money.rounded_for_display() >= Decimal::ZERO);
        }
    }
}
