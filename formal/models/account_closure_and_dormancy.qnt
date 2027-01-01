// -*- mode: Bluespec; -*-
// Customer Transaction Formal Model: Account Closure & Dormancy
// (US-701, US-702, FR-107, FR-1004, backend/src/service/lifecycle.rs)
//
// Models:
//   - Dormancy lifecycle: Open -> Dormant -> Open (reactivation).
//   - Closure guard (fail closed): refuses closure if held > 0, pending_payments > 0,
//     open_suspense > 0, booked < 0, or booked > 0 without residual destination.
//   - Residual payout on closure empties the closing account to 0 before marking Closed.
//   - Closed is terminal (no reactivation, no further transitions).

module account_closure_and_dormancy {
  type AccountStatus = Open | Dormant | Closed

  var status: AccountStatus
  var booked: int
  var held: int
  var pending_payments: int
  var open_suspense: int
  var residual_paid: int

  pure def can_close_without_residual(b: int, h: int, pp: int, os: int): bool =
    b == 0 and h == 0 and pp == 0 and os == 0

  pure def can_close_with_residual(b: int, h: int, pp: int, os: int): bool =
    b > 0 and h == 0 and pp == 0 and os == 0

  action init = all {
    status' = Open,
    booked' = 200,
    held' = 0,
    pending_payments' = 0,
    open_suspense' = 0,
    residual_paid' = 0,
  }

  action mark_dormant: bool = all {
    status == Open,
    status' = Dormant,
    booked' = booked,
    held' = held,
    pending_payments' = pending_payments,
    open_suspense' = open_suspense,
    residual_paid' = residual_paid,
  }

  action reactivate: bool = all {
    status == Dormant,
    status' = Open,
    booked' = booked,
    held' = held,
    pending_payments' = pending_payments,
    open_suspense' = open_suspense,
    residual_paid' = residual_paid,
  }

  action add_hold(amt: int): bool = all {
    status != Closed,
    amt > 0,
    held + amt <= booked,
    held' = held + amt,
    status' = status,
    booked' = booked,
    pending_payments' = pending_payments,
    open_suspense' = open_suspense,
    residual_paid' = residual_paid,
  }

  action release_all_holds: bool = all {
    status != Closed,
    held > 0,
    held' = 0,
    status' = status,
    booked' = booked,
    pending_payments' = pending_payments,
    open_suspense' = open_suspense,
    residual_paid' = residual_paid,
  }

  action add_suspense: bool = all {
    status != Closed,
    open_suspense' = open_suspense + 1,
    status' = status,
    booked' = booked,
    held' = held,
    pending_payments' = pending_payments,
    residual_paid' = residual_paid,
  }

  action clear_suspense: bool = all {
    status != Closed,
    open_suspense > 0,
    open_suspense' = open_suspense - 1,
    status' = status,
    booked' = booked,
    held' = held,
    pending_payments' = pending_payments,
    residual_paid' = residual_paid,
  }

  // Close with optional residual payout to a receiving account (FR-1004).
  action close_account(with_residual: bool): bool = all {
    status != Closed,
    if (with_residual) all {
      can_close_with_residual(booked, held, pending_payments, open_suspense),
      residual_paid' = residual_paid + booked,
      booked' = 0,
      status' = Closed,
      held' = held,
      pending_payments' = pending_payments,
      open_suspense' = open_suspense,
    } else all {
      can_close_without_residual(booked, held, pending_payments, open_suspense),
      residual_paid' = residual_paid,
      booked' = booked,
      status' = Closed,
      held' = held,
      pending_payments' = pending_payments,
      open_suspense' = open_suspense,
    }
  }

  action step = any {
    mark_dormant,
    reactivate,
    add_hold(50),
    release_all_holds,
    add_suspense,
    clear_suspense,
    close_account(true),
    close_account(false),
  }

  // ---- Safety Invariants ----

  // A closed account never strands booked money, holds, pending payments, or suspense.
  val inv_closed_account_is_clean =
    status != Closed or (
      booked == 0 and held == 0 and pending_payments == 0 and open_suspense == 0
    )

  // Conservation across closing account and residual payout.
  val inv_conservation =
    booked + residual_paid == 200

  val inv_all = and {
    inv_closed_account_is_clean,
    inv_conservation,
  }

  run close_with_residual_payout_Test =
    init
      .then(mark_dormant)
      .then(reactivate)
      .then(add_hold(50))
      .then(release_all_holds)
      .then(close_account(true))
      .then(all {
        assert(status == Closed),
        assert(booked == 0),
        assert(residual_paid == 200),
        assert(inv_all),
        status' = status,
        booked' = booked,
        held' = held,
        pending_payments' = pending_payments,
        open_suspense' = open_suspense,
        residual_paid' = residual_paid,
      })
}
