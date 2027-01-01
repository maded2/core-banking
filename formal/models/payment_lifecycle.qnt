// -*- mode: Bluespec; -*-
// Phase 2 Formal Model: Outbound Payment Lifecycle & Funding Gate
// (DR-18, DR-19, FR-402a, DOM-01, TR-22, US-205)
//
// Models:
//   - Exactly three customer-facing states: Pending, Completed, Failed (DR-19).
//   - Separate immutable event log (Submitted, SchemePending, Settled, Returned,
//     Recalled, FundingFailed) so FR-402a preserves event history independently
//     of state.
//   - Fail-closed funding-route gating (DR-18, DOM-01): when require_funding_route
//     is true, submission is refused unless a route exists and position covers amount.
//   - Per-item payment batch resume (US-205): each batch item submits at most once.

module payment_lifecycle {
  type CustomerState =
    | Pending
    | Completed
    | Failed

  type PaymentEventKind =
    | EvSubmitted
    | EvSchemeAck
    | EvCompleted
    | EvFailed
    | EvReturned
    | EvRecalled

  type Payment = {
    id: int,
    amount: int,
    state: CustomerState,
    reserved: bool,      // TR-22 held debit reservation active while Pending
    returned: bool,
    recalled: bool,
  }

  type PaymentEvent = {
    payment_id: int,
    kind: PaymentEventKind,
  }

  pure val MAX_PAYMENTS: int = 8

  var require_funding_route: bool
  var has_funding_route: bool
  var funding_position: int
  var next_payment_id: int
  var payments: int -> Payment
  var events: List[PaymentEvent]
  // US-205: tracks batch item indices already submitted so resume never duplicates.
  var submitted_batch_items: Set[int]

  action init = all {
    require_funding_route' = true,
    has_funding_route' = true,
    funding_position' = 500,
    next_payment_id' = 1,
    payments' = Map(),
    events' = List(),
    submitted_batch_items' = Set(),
  }

  // Submit a payment (optionally belonging to a batch item index >= 0).
  action submit_payment(batch_item: int, amt: int): bool = all {
    amt > 0,
    next_payment_id <= MAX_PAYMENTS,
    // Fail-closed funding gate (DR-18, DOM-01).
    not(require_funding_route) or has_funding_route,
    funding_position >= amt,
    // Batch resume guard: never submit the same batch item twice (US-205).
    batch_item < 0 or not(submitted_batch_items.contains(batch_item)),
    val pid = next_payment_id
    val p: Payment = {
      id: pid,
      amount: amt,
      state: Pending,
      reserved: true,
      returned: false,
      recalled: false,
    }
    all {
      payments' = payments.put(pid, p),
      events' = events.append({ payment_id: pid, kind: EvSubmitted }),
      funding_position' = funding_position - amt,
      next_payment_id' = pid + 1,
      submitted_batch_items' =
        if (batch_item >= 0) submitted_batch_items.union(Set(batch_item))
        else submitted_batch_items,
      require_funding_route' = require_funding_route,
      has_funding_route' = has_funding_route,
    }
  }

  // Scheme transitions Pending -> Completed (consumes reservation).
  action settle_completed(pid: int): bool = all {
    payments.keys().contains(pid),
    val p = payments.get(pid)
    all {
      p.state == Pending,
      payments' = payments.set(pid, { ...p, state: Completed, reserved: false }),
      events' = events.append({ payment_id: pid, kind: EvCompleted }),
      funding_position' = funding_position,
      next_payment_id' = next_payment_id,
      submitted_batch_items' = submitted_batch_items,
      require_funding_route' = require_funding_route,
      has_funding_route' = has_funding_route,
    }
  }

  // Scheme transitions Pending -> Failed (releases reservation & restores funding).
  action settle_failed(pid: int): bool = all {
    payments.keys().contains(pid),
    val p = payments.get(pid)
    all {
      p.state == Pending,
      payments' = payments.set(pid, { ...p, state: Failed, reserved: false }),
      events' = events.append({ payment_id: pid, kind: EvFailed }),
      funding_position' =
        if (p.reserved) funding_position + p.amount else funding_position,
      next_payment_id' = next_payment_id,
      submitted_batch_items' = submitted_batch_items,
      require_funding_route' = require_funding_route,
      has_funding_route' = has_funding_route,
    }
  }

  // Return event recorded separately from customer state (FR-402a, DR-19).
  action record_return(pid: int): bool = all {
    payments.keys().contains(pid),
    val p = payments.get(pid)
    all {
      p.state == Completed,
      not(p.returned),
      payments' = payments.set(pid, { ...p, returned: true }),
      events' = events.append({ payment_id: pid, kind: EvReturned }),
      funding_position' = funding_position + p.amount,
      next_payment_id' = next_payment_id,
      submitted_batch_items' = submitted_batch_items,
      require_funding_route' = require_funding_route,
      has_funding_route' = has_funding_route,
    }
  }

  // Recall event recorded separately from customer state (FR-402a).
  action record_recall(pid: int): bool = all {
    payments.keys().contains(pid),
    val p = payments.get(pid)
    all {
      p.state == Pending or p.state == Completed,
      not(p.recalled),
      payments' = payments.set(pid, { ...p, recalled: true }),
      events' = events.append({ payment_id: pid, kind: EvRecalled }),
      funding_position' = funding_position,
      next_payment_id' = next_payment_id,
      submitted_batch_items' = submitted_batch_items,
      require_funding_route' = require_funding_route,
      has_funding_route' = has_funding_route,
    }
  }

  action step = any {
    nondet batch_idx = (-1).to(3).oneOf()
    nondet amt = Set(25, 50, 100).oneOf()
    submit_payment(batch_idx, amt),

    nondet pid = 1.to(MAX_PAYMENTS).oneOf()
    settle_completed(pid),

    nondet pid = 1.to(MAX_PAYMENTS).oneOf()
    settle_failed(pid),

    nondet pid = 1.to(MAX_PAYMENTS).oneOf()
    record_return(pid),

    nondet pid = 1.to(MAX_PAYMENTS).oneOf()
    record_recall(pid),
  }

  // ---- Safety Invariants ----

  // Funding position never goes negative.
  val inv_funding_non_negative =
    funding_position >= 0

  // Reservations are active if and only if the payment is still Pending.
  val inv_reservation_matches_state =
    payments.keys().forall(pid =>
      val p = payments.get(pid)
      p.reserved == (p.state == Pending)
    )

  // Every returned payment has already reached Completed (FR-402a).
  val inv_return_requires_completed =
    payments.keys().forall(pid =>
      val p = payments.get(pid)
      not(p.returned) or p.state == Completed
    )

  // Every payment ID has a strictly corresponding Submitted event.
  val inv_submitted_event_exists =
    payments.keys().forall(pid =>
      events.indices().exists(i =>
        events[i].payment_id == pid and events[i].kind == EvSubmitted
      )
    )

  val inv_all = and {
    inv_funding_non_negative,
    inv_reservation_matches_state,
    inv_return_requires_completed,
    inv_submitted_event_exists,
  }

  run submit_fail_releases_reservation_Test =
    init
      .then(submit_payment(0, 100))
      .then(settle_failed(1))
      .then(all {
        assert(funding_position == 500),
        assert(payments.get(1).state == Failed),
        assert(not(payments.get(1).reserved)),
        assert(inv_all),
        require_funding_route' = require_funding_route,
        has_funding_route' = has_funding_route,
        funding_position' = funding_position,
        next_payment_id' = next_payment_id,
        payments' = payments,
        events' = events,
        submitted_batch_items' = submitted_batch_items,
      })

  run return_preserves_completed_state_Test =
    init
      .then(submit_payment(-1, 50))
      .then(settle_completed(1))
      .then(record_return(1))
      .then(all {
        assert(payments.get(1).state == Completed),
        assert(payments.get(1).returned),
        assert(funding_position == 500),
        assert(inv_all),
        require_funding_route' = require_funding_route,
        has_funding_route' = has_funding_route,
        funding_position' = funding_position,
        next_payment_id' = next_payment_id,
        payments' = payments,
        events' = events,
        submitted_batch_items' = submitted_batch_items,
      })
}
