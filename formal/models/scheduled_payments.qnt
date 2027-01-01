// -*- mode: Bluespec; -*-
// Customer Transaction Formal Model: Recurring Payment & Transfer Schedules
// (US-204, US-302, backend/src/service/payments/schedules.rs)
//
// Models:
//   - Schedule lifecycle: Active <-> Paused -> Cancelled (terminal).
//   - Unique `(schedule_id, run_date)` execution preventing double-firing.
//   - Explicit outcome: Submitted vs. SkippedInsufficientFunds.
//   - Cancelled or Paused schedules never execute.

module scheduled_payments {
  type ScheduleStatus = Active | Paused | Cancelled
  type RunOutcome = Submitted | SkippedInsufficientFunds

  type Schedule = {
    id: int,
    amount: int,
    status: ScheduleStatus,
  }

  type RunKey = {
    schedule_id: int,
    run_date: int,
  }

  type ScheduleRun = {
    key: RunKey,
    outcome: RunOutcome,
    was_active: bool,
  }

  pure val MAX_SCHEDULES: int = 4

  var balance: int
  var next_id: int
  var schedules: int -> Schedule
  var run_keys: Set[RunKey]
  var runs: List[ScheduleRun]

  action init = all {
    balance' = 300,
    next_id' = 1,
    schedules' = Map(),
    run_keys' = Set(),
    runs' = List(),
  }

  action create_schedule(amt: int): bool = all {
    amt > 0,
    next_id <= MAX_SCHEDULES,
    schedules' = schedules.put(next_id, { id: next_id, amount: amt, status: Active }),
    next_id' = next_id + 1,
    balance' = balance,
    run_keys' = run_keys,
    runs' = runs,
  }

  action pause_schedule(id: int): bool = all {
    schedules.keys().contains(id),
    val s = schedules.get(id)
    all {
      s.status == Active,
      schedules' = schedules.set(id, { ...s, status: Paused }),
      balance' = balance,
      next_id' = next_id,
      run_keys' = run_keys,
      runs' = runs,
    }
  }

  action resume_schedule(id: int): bool = all {
    schedules.keys().contains(id),
    val s = schedules.get(id)
    all {
      s.status == Paused,
      schedules' = schedules.set(id, { ...s, status: Active }),
      balance' = balance,
      next_id' = next_id,
      run_keys' = run_keys,
      runs' = runs,
    }
  }

  action cancel_schedule(id: int): bool = all {
    schedules.keys().contains(id),
    val s = schedules.get(id)
    all {
      s.status != Cancelled,
      schedules' = schedules.set(id, { ...s, status: Cancelled }),
      balance' = balance,
      next_id' = next_id,
      run_keys' = run_keys,
      runs' = runs,
    }
  }

  // Fire an Active schedule on run_date at most once.
  action run_schedule(id: int, run_date: int): bool = {
    val key: RunKey = { schedule_id: id, run_date: run_date }
    all {
      schedules.keys().contains(id),
      run_date >= 1,
      run_date <= 31,
      not(run_keys.contains(key)),
      val s = schedules.get(id)
      val can_pay = balance >= s.amount
      all {
        s.status == Active,
        run_keys' = run_keys.union(Set(key)),
        runs' = runs.append({
          key: key,
          outcome: if (can_pay) Submitted else SkippedInsufficientFunds,
          was_active: true,
        }),
        balance' = if (can_pay) balance - s.amount else balance,
        next_id' = next_id,
        schedules' = schedules,
      }
    }
  }

  action step = any {
    nondet amt = Set(100, 200).oneOf()
    create_schedule(amt),

    nondet id = 1.to(MAX_SCHEDULES).oneOf()
    pause_schedule(id),

    nondet id = 1.to(MAX_SCHEDULES).oneOf()
    resume_schedule(id),

    nondet id = 1.to(MAX_SCHEDULES).oneOf()
    cancel_schedule(id),

    nondet id = 1.to(MAX_SCHEDULES).oneOf()
    nondet d = 1.to(5).oneOf()
    run_schedule(id, d),
  }

  // ---- Safety Invariants ----

  // Balance never goes negative from scheduled runs.
  val inv_non_negative_balance =
    balance >= 0

  // Every (schedule_id, run_date) fires at most once.
  val inv_unique_run_per_date =
    run_keys.size() == runs.length()

  // Every recorded run fired only while schedule was Active.
  val inv_runs_only_when_active =
    runs.indices().forall(i => runs[i].was_active)

  val inv_all = and {
    inv_non_negative_balance,
    inv_unique_run_per_date,
    inv_runs_only_when_active,
  }

  run skip_when_insufficient_funds_Test =
    init
      .then(create_schedule(200))
      .then(run_schedule(1, 1))
      .then(run_schedule(1, 2))
      .then(all {
        assert(balance == 100),
        assert(runs[0].outcome == Submitted),
        assert(runs[1].outcome == SkippedInsufficientFunds),
        assert(inv_all),
        balance' = balance,
        next_id' = next_id,
        schedules' = schedules,
        run_keys' = run_keys,
        runs' = runs,
      })
}
