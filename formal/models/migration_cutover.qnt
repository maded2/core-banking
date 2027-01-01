// -*- mode: Bluespec; -*-
// Phase 5 Formal Model: Migration Intake, Parity Gate & Atomic Cut-Over
// (DR-07, DR-08, FR-1101, A-14, US-801..US-804)
//
// Models:
//   - Source-agnostic staged batch lifecycle: Staged -> Committed | Rejected.
//   - Staged opening balances and carried open items (carried hold reduces
//     availability without changing booked balance).
//   - Control totals parity gate: commit is allowed ONLY when all control
//     totals reconcile OR carry an explicit A-14 exception.
//   - Atomic single-step cut-over (no partial live state on failure/rollback).
//   - At-most-once commit (committing a Committed batch is refused).

module migration_cutover {
  type BatchStatus = Staged | Committed | Rejected

  var status: BatchStatus
  var control_total: int
  var staged_sum: int
  var carried_hold: int
  var a14_exception_declared: bool
  // Live ledger state visible to customers after atomic cut-over.
  var live_booked: int
  var live_available: int
  var commit_count: int

  pure def parity_ok(ct: int, ss: int, exc: bool): bool =
    (ct == ss) or exc

  action init = all {
    status' = Staged,
    control_total' = 1000,
    staged_sum' = 0,
    carried_hold' = 0,
    a14_exception_declared' = false,
    live_booked' = 0,
    live_available' = 0,
    commit_count' = 0,
  }

  // Stage an opening balance while batch is Staged.
  action stage_opening(amt: int): bool = all {
    status == Staged,
    amt > 0,
    staged_sum + amt <= 1500,
    staged_sum' = staged_sum + amt,
    status' = status,
    control_total' = control_total,
    carried_hold' = carried_hold,
    a14_exception_declared' = a14_exception_declared,
    live_booked' = live_booked,
    live_available' = live_available,
    commit_count' = commit_count,
  }

  // Carry an open hold across the seam: reduces availability, never booked.
  action carry_hold(amt: int): bool = all {
    status == Staged,
    amt > 0,
    carried_hold + amt <= staged_sum,
    carried_hold' = carried_hold + amt,
    status' = status,
    control_total' = control_total,
    staged_sum' = staged_sum,
    a14_exception_declared' = a14_exception_declared,
    live_booked' = live_booked,
    live_available' = live_available,
    commit_count' = commit_count,
  }

  // Declare an explicit A-14 parity exception.
  action declare_a14_exception: bool = all {
    status == Staged,
    not(a14_exception_declared),
    a14_exception_declared' = true,
    status' = status,
    control_total' = control_total,
    staged_sum' = staged_sum,
    carried_hold' = carried_hold,
    live_booked' = live_booked,
    live_available' = live_available,
    commit_count' = commit_count,
  }

  // Atomic cut-over: transitions Staged -> Committed in one step (FR-1101).
  action commit_batch: bool = all {
    status == Staged,
    parity_ok(control_total, staged_sum, a14_exception_declared),
    status' = Committed,
    live_booked' = staged_sum,
    live_available' = staged_sum - carried_hold,
    commit_count' = commit_count + 1,
    control_total' = control_total,
    staged_sum' = staged_sum,
    carried_hold' = carried_hold,
    a14_exception_declared' = a14_exception_declared,
  }

  // Reject a staged batch (leaves live ledger completely untouched).
  action reject_batch: bool = all {
    status == Staged,
    status' = Rejected,
    control_total' = control_total,
    staged_sum' = staged_sum,
    carried_hold' = carried_hold,
    a14_exception_declared' = a14_exception_declared,
    live_booked' = live_booked,
    live_available' = live_available,
    commit_count' = commit_count,
  }

  action step = any {
    nondet amt = Set(200, 300, 500).oneOf()
    stage_opening(amt),

    nondet h = Set(50, 100).oneOf()
    carry_hold(h),

    declare_a14_exception,
    commit_batch,
    reject_batch,
  }

  // ---- Safety Invariants ----

  // Batch commits at most once (FR-1101).
  val inv_commit_at_most_once =
    commit_count <= 1 and (commit_count == 1) == (status == Committed)

  // Committed batch satisfies parity OR carries an explicit A-14 exception.
  val inv_parity_gate =
    status != Committed or parity_ok(control_total, staged_sum, a14_exception_declared)

  // No partial migration state visible on live ledger before commit or after reject.
  val inv_atomicity =
    if (status == Committed)
      live_booked == staged_sum and live_available == staged_sum - carried_hold
    else
      live_booked == 0 and live_available == 0

  // Carried hold reduces availability without changing booked.
  val inv_hold_semantics =
    live_available <= live_booked

  val inv_all = and {
    inv_commit_at_most_once,
    inv_parity_gate,
    inv_atomicity,
    inv_hold_semantics,
  }

  run reconcile_and_commit_with_carried_hold_Test =
    init
      .then(stage_opening(500))
      .then(stage_opening(500))
      .then(carry_hold(100))
      .then(commit_batch)
      .then(all {
        assert(status == Committed),
        assert(live_booked == 1000),
        assert(live_available == 900),
        assert(inv_all),
        status' = status,
        control_total' = control_total,
        staged_sum' = staged_sum,
        carried_hold' = carried_hold,
        a14_exception_declared' = a14_exception_declared,
        live_booked' = live_booked,
        live_available' = live_available,
        commit_count' = commit_count,
      })
}
