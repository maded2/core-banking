// -*- mode: Bluespec; -*-
// Phase 3 Formal Model: Interest Accrual, Capitalisation & Adjustments
// (DR-12, DR-13, DR-15, DR-16, FR-605, FR-606, FR-612, DOM-04, US-403)
//
// Models scaled integer arithmetic (micro-units / scaled by 1000) to avoid floats:
//   - Value-dated daily accrual on closing booked balance (DR-12).
//   - At-most-once accrual per (account, currency, day) unique key.
//   - Non-positive balance accrues nothing (FR-612); min-balance suppresses accrual (FR-606).
//   - Single rounding at month-end capitalisation with explicit rounding_residue (DR-16, DOM-04).
//   - At-most-once capitalisation per (account, currency, period_end).
//   - Migrated opening accrual paid at most once.

module interest_engine {
  type AccrualKey = {
    account: int,
    day: int,
  }

  type PeriodKey = {
    account: int,
    period_end: int,
  }

  type Posting = {
    key: PeriodKey,
    accrued_total_scaled: int,
    paid_rounded: int,
    rounding_residue: int,
    reversed: bool,
  }

  pure val ACCOUNTS: Set[int] = Set(1, 2)
  pure val MIN_BALANCE: int = 100
  // 1 minor unit == 1000 micro-units in this abstract model.
  pure val SCALE: int = 1000

  var accrued_keys: Set[AccrualKey]
  var accrued_unrounded: int -> int        // account -> accumulated unrounded scaled interest
  var opening_accrual_unpaid: int -> int   // migrated opening accrual pending first capitalisation
  var posted_periods: Set[PeriodKey]
  var postings: List[Posting]
  var principal_paid: int -> int

  action init = all {
    accrued_keys' = Set(),
    accrued_unrounded' = Map(1 -> 0, 2 -> 0),
    opening_accrual_unpaid' = Map(1 -> 2500, 2 -> 0), // account 1 migrated with 2.500 units
    posted_periods' = Set(),
    postings' = List(),
    principal_paid' = Map(1 -> 0, 2 -> 0),
  }

  // Daily accrual (DR-12, DR-15, FR-606, FR-612).
  // `daily_scaled` is computed unrounded as floor(booked * annual_rate / 365).
  action accrue_day(acct: int, day: int, booked: int, rate_scaled: int): bool = {
    val key: AccrualKey = { account: acct, day: day }
    val raw = if (booked <= 0 or booked < MIN_BALANCE) 0 else (booked * rate_scaled) / 365
    all {
      ACCOUNTS.contains(acct),
      day >= 1,
      day <= 31,
      rate_scaled >= 0,
      not(accrued_keys.contains(key)),
      accrued_keys' = accrued_keys.union(Set(key)),
      accrued_unrounded' = accrued_unrounded.set(acct, accrued_unrounded.get(acct) + raw),
      opening_accrual_unpaid' = opening_accrual_unpaid,
      posted_periods' = posted_periods,
      postings' = postings,
      principal_paid' = principal_paid,
    }
  }

  // Monthly capitalisation: rounds ONCE, records residue (DR-16, DOM-04),
  // and consumes migrated opening accrual exactly once.
  action capitalise_period(acct: int, period_end: int): bool = {
    val pkey: PeriodKey = { account: acct, period_end: period_end }
    val opening = opening_accrual_unpaid.get(acct)
    val total_scaled = accrued_unrounded.get(acct) + opening
    val paid = total_scaled / SCALE
    val residue = total_scaled - (paid * SCALE)
    all {
      ACCOUNTS.contains(acct),
      period_end >= 28,
      period_end <= 31,
      not(posted_periods.contains(pkey)),
      posted_periods' = posted_periods.union(Set(pkey)),
      accrued_unrounded' = accrued_unrounded.set(acct, 0),
      opening_accrual_unpaid' = opening_accrual_unpaid.set(acct, 0),
      principal_paid' = principal_paid.set(acct, principal_paid.get(acct) + paid),
      postings' = postings.append({
        key: pkey,
        accrued_total_scaled: total_scaled,
        paid_rounded: paid,
        rounding_residue: residue,
        reversed: false,
      }),
      accrued_keys' = accrued_keys,
    }
  }

  // Reverse a posted interest capitalisation at most once (US-403).
  action reverse_posting(idx: int): bool = all {
    idx >= 0,
    idx < postings.length(),
    val p = postings[idx]
    all {
      not(p.reversed),
      postings' = postings.replaceAt(idx, { ...p, reversed: true }),
      principal_paid' = principal_paid.set(p.key.account, principal_paid.get(p.key.account) - p.paid_rounded),
      accrued_keys' = accrued_keys,
      accrued_unrounded' = accrued_unrounded,
      opening_accrual_unpaid' = opening_accrual_unpaid,
      posted_periods' = posted_periods,
    }
  }

  action step = any {
    nondet a = ACCOUNTS.oneOf()
    nondet d = 1.to(3).oneOf()
    nondet bal = Set(-50, 0, 50, 500, 1000).oneOf()
    nondet rate = Set(0, 365, 730).oneOf()
    accrue_day(a, d, bal, rate),

    nondet a = ACCOUNTS.oneOf()
    nondet pe = Set(28, 30, 31).oneOf()
    capitalise_period(a, pe),

    nondet idx = 0.to(5).oneOf()
    reverse_posting(idx),
  }

  // ---- Safety Invariants ----

  // Unrounded accrued balances never go negative (FR-612).
  val inv_accrued_non_negative =
    ACCOUNTS.forall(a => accrued_unrounded.get(a) >= 0)

  // Every posting satisfies exact conservation: total == paid * SCALE + residue (DOM-04).
  val inv_rounding_conservation =
    postings.indices().forall(i =>
      val p = postings[i]
      p.accrued_total_scaled == (p.paid_rounded * SCALE) + p.rounding_residue and
      p.rounding_residue >= 0 and
      p.rounding_residue < SCALE
    )

  // At-most-once capitalisation per (account, period_end).
  val inv_unique_period_posting =
    posted_periods.size() == postings.length()

  // Migrated opening accrual is never negative (consumed at most once).
  val inv_opening_accrual_non_negative =
    ACCOUNTS.forall(a => opening_accrual_unpaid.get(a) >= 0)

  val inv_all = and {
    inv_accrued_non_negative,
    inv_rounding_conservation,
    inv_unique_period_posting,
    inv_opening_accrual_non_negative,
  }

  run opening_accrual_paid_once_Test =
    init
      .then(accrue_day(1, 1, 1000, 365))
      .then(capitalise_period(1, 30))
      .then(capitalise_period(1, 31))
      .then(all {
        // First capitalisation: 1000 (day 1) + 2500 (opening) = 3500 -> paid 3, residue 500.
        assert(postings[0].paid_rounded == 3),
        assert(postings[0].rounding_residue == 500),
        // Second capitalisation: opening already consumed -> paid 0, residue 0.
        assert(postings[1].paid_rounded == 0),
        assert(postings[1].rounding_residue == 0),
        assert(inv_all),
        accrued_keys' = accrued_keys,
        accrued_unrounded' = accrued_unrounded,
        opening_accrual_unpaid' = opening_accrual_unpaid,
        posted_periods' = posted_periods,
        postings' = postings,
        principal_paid' = principal_paid,
      })
}
