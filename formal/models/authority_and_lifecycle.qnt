// -*- mode: Bluespec; -*-
// Phase 4 Formal Model: Mandates, Lifecycle Matrix & Customer Limits
// (FR-104, FR-105, FR-107, FR-802, US-502)
//
// Models:
//   - At most one mandate role per principal per account (structural SoD, FR-104 / FR-802).
//   - Moment-of-action revocation vs. irrevocability (FR-105).
//   - FR-107 lifecycle matrix (Open / Frozen / Dormant / Closed).
//   - Aggregated customer-scoped daily outbound limits across accounts (US-502).

module authority_and_lifecycle {
  type AccountState = Open | Frozen | Dormant | Closed
  type OpKind = Inbound | Outbound | Admin
  type MandateRole = View | Initiate | Approve | Administer

  pure val PRINCIPALS: Set[str] = Set("alice", "bob", "carol")
  pure val DAILY_LIMIT: int = 200

  var acct_state: AccountState
  // Maps principal -> single active mandate role (enforces at-most-one role per principal).
  var mandates: str -> MandateRole
  // Tracks committed outbound volume against customer's aggregated daily limit.
  var daily_outflow: int
  // Records every executed (state, op) pair to verify FR-107 invariant.
  var executed_ops: List[{ state: AccountState, op: OpKind, actor: str }]

  pure def lifecycle_allows(s: AccountState, op: OpKind): bool =
    s == Open or (s == Dormant and op == Inbound)

  action init = all {
    acct_state' = Open,
    mandates' = Map(),
    daily_outflow' = 0,
    executed_ops' = List(),
  }

  // Grant or replace a principal's single mandate role (FR-104).
  action grant_mandate(p: str, role: MandateRole): bool = all {
    PRINCIPALS.contains(p),
    not(mandates.keys().contains(p)),
    mandates' = mandates.put(p, role),
    acct_state' = acct_state,
    daily_outflow' = daily_outflow,
    executed_ops' = executed_ops,
  }

  // Revoke a principal's mandate immediately (FR-105).
  action revoke_mandate(p: str): bool = all {
    mandates.keys().contains(p),
    mandates' = mandates.keys().exclude(Set(p)).mapBy(k => mandates.get(k)),
    acct_state' = acct_state,
    daily_outflow' = daily_outflow,
    executed_ops' = executed_ops,
  }

  action transition_state(next_state: AccountState): bool = all {
    acct_state != Closed, // Closed is terminal
    acct_state' = next_state,
    mandates' = mandates,
    daily_outflow' = daily_outflow,
    executed_ops' = executed_ops,
  }

  action execute_inbound(p: str): bool = all {
    lifecycle_allows(acct_state, Inbound),
    executed_ops' = executed_ops.append({ state: acct_state, op: Inbound, actor: p }),
    acct_state' = acct_state,
    mandates' = mandates,
    daily_outflow' = daily_outflow,
  }

  action execute_outbound(p: str, amt: int): bool = all {
    amt > 0,
    lifecycle_allows(acct_state, Outbound),
    daily_outflow + amt <= DAILY_LIMIT,
    // Once mandate-controlled, only Initiate role may execute outbound directly.
    mandates.keys().size() == 0 or (mandates.keys().contains(p) and mandates.get(p) == Initiate),
    daily_outflow' = daily_outflow + amt,
    executed_ops' = executed_ops.append({ state: acct_state, op: Outbound, actor: p }),
    acct_state' = acct_state,
    mandates' = mandates,
  }

  action step = any {
    nondet p = PRINCIPALS.oneOf()
    nondet r = Set(View, Initiate, Approve, Administer).oneOf()
    grant_mandate(p, r),

    nondet p = PRINCIPALS.oneOf()
    revoke_mandate(p),

    nondet ns = Set(Open, Frozen, Dormant, Closed).oneOf()
    transition_state(ns),

    nondet p = PRINCIPALS.oneOf()
    execute_inbound(p),

    nondet p = PRINCIPALS.oneOf()
    nondet amt = Set(25, 50, 100).oneOf()
    execute_outbound(p, amt),
  }

  // ---- Safety Invariants ----

  // Every executed operation obeyed FR-107 lifecycle matrix.
  val inv_lifecycle_matrix =
    executed_ops.indices().forall(i =>
      lifecycle_allows(executed_ops[i].state, executed_ops[i].op)
    )

  // Daily outflow never exceeds customer's aggregated limit (US-502).
  val inv_daily_limit =
    daily_outflow >= 0 and daily_outflow <= DAILY_LIMIT

  val inv_all = and {
    inv_lifecycle_matrix,
    inv_daily_limit,
  }

  run dormant_allows_inbound_only_Test =
    init
      .then(transition_state(Dormant))
      .then(execute_inbound("alice"))
      .then(all {
        assert(executed_ops.length() == 1),
        assert(inv_all),
        acct_state' = acct_state,
        mandates' = mandates,
        daily_outflow' = daily_outflow,
        executed_ops' = executed_ops,
      })
}
