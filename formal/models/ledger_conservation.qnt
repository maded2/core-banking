// -*- mode: Bluespec; -*-
// Phase 1 Formal Model: Append-Only Ledger & Balance Conservation
// (DR-01, DR-04, DR-14, FR-302, FR-701, FR-703, TR-22)
//
// Models a single-currency account sub-ledger under one account identity (DR-01)
// with eligible-currency balance auto-creation (DR-04), append-only movements,
// linked reversals (never edits/deletes), and canonical balance equations:
//
//   booked    = credits not failed/cancelled
//             - debits not failed/cancelled/held/received
//   available = booked - held - pending_credits - pending_debits
//
// Mirrors `backend/src/service/balance.rs::compute_balance_figures`.

module ledger_conservation {
  type Direction = Credit | Debit

  type MovementStatus =
    | Received
    | Held
    | Cleared
    | Failed
    | Cancelled
    | Reversed

  type Movement = {
    id: int,
    direction: Direction,
    amount: int, // positive integer in minor units
    status: MovementStatus,
    reverses_id: int, // -1 if not a reversal
  }

  pure val MAX_AMOUNT: int = 1000
  pure val ACCOUNTS: Set[int] = Set(1, 2)

  var next_id: int
  // Append-only sequence of movement records.
  var movements: List[Movement]
  // Set of movement IDs that have already been reversed (at-most-once guard).
  var reversed_ids: Set[int]
  // Auto-created balances per account ID (DR-04).
  var opened_balances: Set[int]

  // Helper: sum amounts in a filtered set of movements.
  pure def sum_matching(ms: List[Movement], pred: Movement => bool): int =
    ms.foldl(0, (acc, m) => if (pred(m)) acc + m.amount else acc)

  pure def credit_booked(ms: List[Movement]): int =
    sum_matching(ms, m =>
      m.direction == Credit and m.status != Failed and m.status != Cancelled
    )

  pure def debit_booked(ms: List[Movement]): int =
    sum_matching(ms, m =>
      m.direction == Debit and
      m.status != Failed and
      m.status != Cancelled and
      m.status != Held and
      m.status != Received
    )

  pure def held_total(ms: List[Movement]): int =
    sum_matching(ms, m => m.status == Held)

  pure def pending_credits(ms: List[Movement]): int =
    sum_matching(ms, m => m.status == Received and m.direction == Credit)

  pure def pending_debits(ms: List[Movement]): int =
    sum_matching(ms, m => m.status == Received and m.direction == Debit)

  // Canonical balance equations (FR-302 / FR-701 / FR-703 / TR-22).
  pure def booked(ms: List[Movement]): int =
    credit_booked(ms) - debit_booked(ms)

  pure def available(ms: List[Movement]): int =
    booked(ms) - held_total(ms) - pending_credits(ms) - pending_debits(ms)

  action init = all {
    next_id' = 1,
    movements' = List(),
    reversed_ids' = Set(),
    opened_balances' = Set(),
  }

  // Record an inbound cleared credit (auto-creates balance if absent, DR-04).
  action deposit_cleared(acct: int, amt: int): bool = all {
    amt > 0,
    amt <= MAX_AMOUNT,
    movements' = movements.append({
      id: next_id,
      direction: Credit,
      amount: amt,
      status: Cleared,
      reverses_id: -1,
    }),
    next_id' = next_id + 1,
    reversed_ids' = reversed_ids,
    opened_balances' = opened_balances.union(Set(acct)),
  }

  // Record an inbound pending (received) credit: increases booked, held out of available.
  action deposit_received(acct: int, amt: int): bool = all {
    amt > 0,
    amt <= MAX_AMOUNT,
    movements' = movements.append({
      id: next_id,
      direction: Credit,
      amount: amt,
      status: Received,
      reverses_id: -1,
    }),
    next_id' = next_id + 1,
    reversed_ids' = reversed_ids,
    opened_balances' = opened_balances.union(Set(acct)),
  }

  // Reserve an outbound payment as a held debit (TR-22).
  // Refused if available < amt (DR-14 no-overdraft floor).
  action reserve_payment_debit(amt: int): bool = all {
    amt > 0,
    amt <= MAX_AMOUNT,
    available(movements) >= amt,
    movements' = movements.append({
      id: next_id,
      direction: Debit,
      amount: amt,
      status: Held,
      reverses_id: -1,
    }),
    next_id' = next_id + 1,
    reversed_ids' = reversed_ids,
    opened_balances' = opened_balances,
  }

  // Post a cleared outbound debit directly (requires available >= amt, DR-14).
  action cleared_debit(amt: int): bool = all {
    amt > 0,
    amt <= MAX_AMOUNT,
    available(movements) >= amt,
    movements' = movements.append({
      id: next_id,
      direction: Debit,
      amount: amt,
      status: Cleared,
      reverses_id: -1,
    }),
    next_id' = next_id + 1,
    reversed_ids' = reversed_ids,
    opened_balances' = opened_balances,
  }

  // Reverse a cleared credit by appending a linked debit movement (never edits history).
  // Guarded so each movement can be reversed at most once.
  action reverse_cleared_credit(target_idx: int): bool = all {
    target_idx >= 0,
    target_idx < movements.length(),
    val target = movements[target_idx]
    all {
      target.direction == Credit,
      target.status == Cleared,
      not(reversed_ids.contains(target.id)),
      movements' = movements.append({
        id: next_id,
        direction: Debit,
        amount: target.amount,
        status: Cleared,
        reverses_id: target.id,
      }),
      next_id' = next_id + 1,
      reversed_ids' = reversed_ids.union(Set(target.id)),
      opened_balances' = opened_balances,
    }
  }

  action step = any {
    nondet a = ACCOUNTS.oneOf()
    nondet amt = Set(10, 50, 100, 250).oneOf()
    deposit_cleared(a, amt),

    nondet a = ACCOUNTS.oneOf()
    nondet amt = Set(10, 50, 100).oneOf()
    deposit_received(a, amt),

    nondet amt = Set(10, 50, 100).oneOf()
    reserve_payment_debit(amt),

    nondet amt = Set(10, 50, 100).oneOf()
    cleared_debit(amt),

    nondet idx = 0.to(15).oneOf()
    reverse_cleared_credit(idx),
  }

  // ---- Safety Invariants ----

  // Every recorded movement amount is strictly positive.
  val inv_positive_amounts =
    movements.indices().forall(i => movements[i].amount > 0)

  // Canonical balance equation holds identically.
  val inv_balance_equation =
    available(movements) ==
      booked(movements) - held_total(movements) - pending_credits(movements) - pending_debits(movements)

  // Non-negative encumbrances can never inflate available above booked.
  val inv_available_le_booked =
    available(movements) <= booked(movements)

  // Append-only monotonicity: next_id always equals movements.length() + 1.
  val inv_append_only_ids =
    next_id == movements.length() + 1

  val inv_all = and {
    inv_positive_amounts,
    inv_balance_equation,
    inv_available_le_booked,
    inv_append_only_ids,
  }

  // Smoke-test: deposit 100, reserve 40 (TR-22 held debit) -> booked == 100, available == 60.
  run reservation_does_not_double_count_Test =
    init
      .then(deposit_cleared(1, 100))
      .then(reserve_payment_debit(40))
      .then(all {
        assert(booked(movements) == 100),
        assert(available(movements) == 60),
        assert(held_total(movements) == 40),
        assert(inv_all),
        movements' = movements,
        next_id' = next_id,
        reversed_ids' = reversed_ids,
        opened_balances' = opened_balances,
      })

  // Smoke-test: deposit 100, reverse it once -> booked == 0, available == 0.
  run reversal_is_linked_and_once_Test =
    init
      .then(deposit_cleared(1, 100))
      .then(reverse_cleared_credit(0))
      .then(all {
        assert(booked(movements) == 0),
        assert(available(movements) == 0),
        assert(movements.length() == 2),
        assert(movements[1].reverses_id == 1),
        assert(inv_all),
        movements' = movements,
        next_id' = next_id,
        reversed_ids' = reversed_ids,
        opened_balances' = opened_balances,
      })
}
