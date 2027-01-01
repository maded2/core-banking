// -*- mode: Bluespec; -*-
// Phase 1 Formal Model: Currency & Money (DR-03, DR-05, DR-06, DR-11, BR-01, FR-201a, FR-202, FR-206)
//
// Models:
//   - The eight launch currencies (GBP, EUR, USD, HKD, SGD, JPY, AUD, CNY/offshore CNH).
//   - Currency-aware minor-unit exponents (JPY = 0; all others = 2).
//   - Exact integer minor-unit / scaled-decimal representation (no floating point).
//   - Rejection of negative amounts and over-precision scales.
//   - Strict single-currency arithmetic (mixing currencies is rejected).

module currency_and_money {
  // Eight launch currencies (DR-05, DR-06). Offshore CNH is represented/displayed as CNY (DR-11).
  type Currency =
    | GBP
    | EUR
    | USD
    | HKD
    | SGD
    | JPY
    | AUD
    | CNY

  // Exact monetary value: mantissa * 10^(-scale), no floats (BR-01).
  type RawAmount = {
    mantissa: int,
    scale: int,
    currency: Currency,
  }

  type Money = {
    // Amount normalized to the currency's minor unit (integer).
    minor_units: int,
    currency: Currency,
  }

  pure val ALL_CURRENCIES: Set[Currency] =
    Set(GBP, EUR, USD, HKD, SGD, JPY, AUD, CNY)

  // Minor-unit exponent per currency (FR-206).
  pure def exponent(c: Currency): int =
    if (c == JPY) 0 else 2

  // Display code (DR-11: CNH displays as CNY).
  pure def display_code(c: Currency): str =
    match c {
      | GBP => "GBP"
      | EUR => "EUR"
      | USD => "USD"
      | HKD => "HKD"
      | SGD => "SGD"
      | JPY => "JPY"
      | AUD => "AUD"
      | CNY => "CNY"
    }

  // Integer power of 10 for small non-negative exponents (0..=6).
  pure def pow10(e: int): int =
    if (e <= 0) 1
    else if (e == 1) 10
    else if (e == 2) 100
    else if (e == 3) 1000
    else if (e == 4) 10000
    else if (e == 5) 100000
    else 1000000

  // Validation rule mirroring Rust `Money::new(amount, currency)`.
  pure def is_valid_raw(raw: RawAmount): bool = and {
    raw.mantissa >= 0,
    raw.scale >= 0,
    raw.scale <= exponent(raw.currency),
  }

  // Convert a valid RawAmount into canonical minor units.
  pure def to_money(raw: RawAmount): Money = {
    minor_units: raw.mantissa * pow10(exponent(raw.currency) - raw.scale),
    currency: raw.currency,
  }

  // Single-currency addition guard (BR-01, FR-202).
  pure def can_add(a: Money, b: Money): bool =
    a.currency == b.currency

  pure def add_money(a: Money, b: Money): Money = {
    minor_units: a.minor_units + b.minor_units,
    currency: a.currency,
  }

  // State machine for checking currency/precision invariants over arbitrary inputs.
  var last_accepted: Set[Money]
  var last_rejected_count: int

  action init = all {
    last_accepted' = Set(),
    last_rejected_count' = 0,
  }

  action submit_raw = {
    nondet c = ALL_CURRENCIES.oneOf()
    nondet m = (-5).to(1000).oneOf()
    nondet s = 0.to(4).oneOf()
    val raw: RawAmount = { mantissa: m, scale: s, currency: c }
    if (is_valid_raw(raw)) all {
      last_accepted' = last_accepted.union(Set(to_money(raw))),
      last_rejected_count' = last_rejected_count,
    } else all {
      last_accepted' = last_accepted,
      last_rejected_count' = last_rejected_count + 1,
    }
  }

  action step = submit_raw

  // Invariant: all accepted Money values have non-negative minor units.
  val inv_non_negative =
    last_accepted.forall(m => m.minor_units >= 0)

  // Invariant: every launch currency has exponent 0 (JPY) or 2 (all others).
  val inv_exponents =
    ALL_CURRENCIES.forall(c =>
      if (c == JPY) exponent(c) == 0 else exponent(c) == 2
    )

  val inv_all = and {
    inv_non_negative,
    inv_exponents,
  }

  // Unit tests verifying core rules.
  run jpy_rejects_fractional_Test = {
    val bad: RawAmount = { mantissa: 1005, scale: 1, currency: JPY }
    val ok: RawAmount = { mantissa: 1000, scale: 0, currency: JPY }
    all {
      assert(not(is_valid_raw(bad))),
      assert(is_valid_raw(ok)),
      assert(to_money(ok).minor_units == 1000),
      assert(display_code(CNY) == "CNY"),
      assert(not(can_add(to_money(ok), to_money({ mantissa: 100, scale: 2, currency: GBP })))),
      init,
    }
  }
}
