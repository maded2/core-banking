// -*- mode: Bluespec; -*-
// Customer Transaction Formal Model: Directional FX Conversion
// (DR-03, DR-05, DR-24, US-103, FR-504)
//
// Models:
//   - Quote -> Execute lifecycle (`Open -> Executed | Expired`).
//   - Missing FX rate fails closed (cannot quote without an active directional rate).
//   - Tenant FX pricing bounds (DR-24): spread must lie within [MIN_SPREAD, MAX_SPREAD].
//   - At-most-once quote execution (re-executing an Executed/Expired quote is refused).
//   - Atomic debit-from / credit-to conversion legs with sufficient available balance.

module fx_conversion {
  type QuoteStatus = Open | Executed | Expired

  type Quote = {
    id: int,
    amount_from: int,   // minor units in source currency
    rate_bps: int,      // rate scaled by 100 (e.g. 125 == 1.25x)
    spread_bps: int,    // spread within tenant pricing bounds (DR-24)
    amount_to: int,     // floor(amount_from * effective_rate / 100)
    status: QuoteStatus,
  }

  pure val MAX_QUOTES: int = 8
  pure val MIN_SPREAD_BPS: int = 0
  pure val MAX_SPREAD_BPS: int = 500 // 5.00% tenant cap (DR-24)
  pure val RATE_SCALE: int = 100

  var has_rate: bool
  var from_balance: int
  var to_balance: int
  var next_quote_id: int
  var quotes: int -> Quote
  var executed_quote_ids: Set[int]

  action init = all {
    has_rate' = true,
    from_balance' = 1000,
    to_balance' = 0,
    next_quote_id' = 1,
    quotes' = Map(),
    executed_quote_ids' = Set(),
  }

  // Create a directional FX quote (fails closed if rate missing or spread out of bounds).
  action quote_conversion(amount_from: int, rate_bps: int, spread_bps: int): bool = all {
    has_rate,
    next_quote_id <= MAX_QUOTES,
    amount_from > 0,
    rate_bps > 0,
    spread_bps >= MIN_SPREAD_BPS,
    spread_bps <= MAX_SPREAD_BPS,
    val eff_rate = (rate_bps * (10000 - spread_bps)) / 10000
    val amount_to = (amount_from * eff_rate) / RATE_SCALE
    all {
      amount_to > 0,
      quotes' = quotes.put(next_quote_id, {
        id: next_quote_id,
        amount_from: amount_from,
        rate_bps: rate_bps,
        spread_bps: spread_bps,
        amount_to: amount_to,
        status: Open,
      }),
      next_quote_id' = next_quote_id + 1,
      has_rate' = has_rate,
      from_balance' = from_balance,
      to_balance' = to_balance,
      executed_quote_ids' = executed_quote_ids,
    }
  }

  // Execute an Open quote atomically at most once.
  action execute_conversion(qid: int): bool = all {
    quotes.keys().contains(qid),
    val q = quotes.get(qid)
    all {
      q.status == Open,
      not(executed_quote_ids.contains(qid)),
      from_balance >= q.amount_from,
      quotes' = quotes.set(qid, { ...q, status: Executed }),
      executed_quote_ids' = executed_quote_ids.union(Set(qid)),
      from_balance' = from_balance - q.amount_from,
      to_balance' = to_balance + q.amount_to,
      has_rate' = has_rate,
      next_quote_id' = next_quote_id,
    }
  }

  // Expire an Open quote (cannot be executed afterwards).
  action expire_quote(qid: int): bool = all {
    quotes.keys().contains(qid),
    val q = quotes.get(qid)
    all {
      q.status == Open,
      quotes' = quotes.set(qid, { ...q, status: Expired }),
      has_rate' = has_rate,
      from_balance' = from_balance,
      to_balance' = to_balance,
      next_quote_id' = next_quote_id,
      executed_quote_ids' = executed_quote_ids,
    }
  }

  action step = any {
    nondet amt = Set(100, 250, 500).oneOf()
    nondet rate = Set(125, 150).oneOf()
    nondet spread = Set(0, 50, 200).oneOf()
    quote_conversion(amt, rate, spread),

    nondet qid = 1.to(MAX_QUOTES).oneOf()
    execute_conversion(qid),

    nondet qid = 1.to(MAX_QUOTES).oneOf()
    expire_quote(qid),
  }

  // ---- Safety Invariants ----

  // Source and destination balances never go negative.
  val inv_non_negative_balances =
    from_balance >= 0 and to_balance >= 0

  // Every quote respects tenant FX pricing spread bounds (DR-24).
  val inv_spread_bounds =
    quotes.keys().forall(id =>
      val q = quotes.get(id)
      q.spread_bps >= MIN_SPREAD_BPS and q.spread_bps <= MAX_SPREAD_BPS
    )

  // Executed set matches Executed quotes exactly (at-most-once execution).
  val inv_execute_at_most_once =
    quotes.keys().forall(id =>
      (quotes.get(id).status == Executed) == executed_quote_ids.contains(id)
    )

  val inv_all = and {
    inv_non_negative_balances,
    inv_spread_bounds,
    inv_execute_at_most_once,
  }

  run quote_execute_once_Test =
    init
      .then(quote_conversion(200, 125, 0))
      .then(execute_conversion(1))
      .then(all {
        assert(from_balance == 800),
        assert(to_balance == 250),
        assert(quotes.get(1).status == Executed),
        assert(inv_all),
        has_rate' = has_rate,
        from_balance' = from_balance,
        to_balance' = to_balance,
        next_quote_id' = next_quote_id,
        quotes' = quotes,
        executed_quote_ids' = executed_quote_ids,
      })
}
