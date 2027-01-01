// -*- mode: Bluespec; -*-
// Phase 4 Formal Model: Change Authority, Step-Up MFA & Tenant RLS Isolation
// (DR-20, DR-25, docs/security.md, docs/back-office-spec.md)
//
// Models:
//   - Four governance policies: Passthrough, SingleApprover, MakerChecker, CommitteeQuorum.
//   - Structural segregation of duties: maker != approver under MakerChecker & CommitteeQuorum.
//   - Step-up MFA requirement for privileged approvals (DR-25).
//   - Fail-closed tenant isolation under corebank_app RLS (unset tenant sees 0 rows).

module change_authority_and_rbac {
  type Policy = Passthrough | SingleApprover | MakerChecker | CommitteeQuorum

  type ChangeRequest = {
    id: int,
    tenant: str,
    policy: Policy,
    maker: str,
    approvers: Set[str],
    applied: bool,
  }

  pure val QUORUM: int = 2
  pure val ACTORS: Set[str] = Set("m1", "a1", "a2", "a3")
  pure val TENANTS: Set[str] = Set("t1", "t2")

  var next_id: int
  var requests: int -> ChangeRequest
  // Simulated RLS visibility check: rows stored tagged by tenant_key.
  var rows_by_tenant: Set[{ row_id: int, tenant: str }]

  pure def visible_rows(context_tenant: str, rows: Set[{ row_id: int, tenant: str }]): Set[{ row_id: int, tenant: str }] =
    if (context_tenant == "") Set() // fail closed when app.tenant_key is unset
    else rows.filter(r => r.tenant == context_tenant)

  action init = all {
    next_id' = 1,
    requests' = Map(),
    rows_by_tenant' = Set(
      { row_id: 1, tenant: "t1" },
      { row_id: 2, tenant: "t2" },
    ),
  }

  action submit_request(tenant: str, policy: Policy, maker: str): bool = {
    val id = next_id
    val auto_apply = policy == Passthrough
    all {
      next_id <= 6,
      requests' = requests.put(id, {
        id: id,
        tenant: tenant,
        policy: policy,
        maker: maker,
        approvers: Set(),
        applied: auto_apply,
      }),
      next_id' = id + 1,
      rows_by_tenant' = rows_by_tenant,
    }
  }

  // Approve a change request with step-up MFA verified (DR-25).
  action approve_request(id: int, approver: str, step_up: bool): bool = all {
    requests.keys().contains(id),
    step_up,
    val r = requests.get(id)
    val needs_sod = r.policy == MakerChecker or r.policy == CommitteeQuorum
    val next_approvers = r.approvers.union(Set(approver))
    val becomes_applied = match r.policy {
      | Passthrough => true
      | SingleApprover => next_approvers.size() >= 1
      | MakerChecker => next_approvers.size() >= 1
      | CommitteeQuorum => next_approvers.size() >= QUORUM
    }
    all {
      not(r.applied),
      not(r.approvers.contains(approver)),
      not(needs_sod) or approver != r.maker,
      requests' = requests.set(id, {
        ...r,
        approvers: next_approvers,
        applied: becomes_applied,
      }),
      next_id' = next_id,
      rows_by_tenant' = rows_by_tenant,
    }
  }

  action step = any {
    nondet t = TENANTS.oneOf()
    nondet p = Set(Passthrough, SingleApprover, MakerChecker, CommitteeQuorum).oneOf()
    nondet m = ACTORS.oneOf()
    submit_request(t, p, m),

    nondet id = 1.to(6).oneOf()
    nondet a = ACTORS.oneOf()
    nondet su = Set(true, false).oneOf()
    approve_request(id, a, su),
  }

  // ---- Safety Invariants ----

  // Under MakerChecker and CommitteeQuorum, the maker is never in approvers.
  val inv_maker_checker_sod =
    requests.keys().forall(id =>
      val r = requests.get(id)
      (r.policy != MakerChecker and r.policy != CommitteeQuorum) or
        not(r.approvers.contains(r.maker))
    )

  // Applied CommitteeQuorum requests have at least QUORUM distinct approvers.
  val inv_quorum_met =
    requests.keys().forall(id =>
      val r = requests.get(id)
      not(r.applied) or r.policy != CommitteeQuorum or r.approvers.size() >= QUORUM
    )

  // Fail-closed RLS: unset tenant sees zero rows; active tenant sees only its own rows.
  val inv_rls_fail_closed = and {
    visible_rows("", rows_by_tenant).size() == 0,
    TENANTS.forall(t =>
      visible_rows(t, rows_by_tenant).forall(r => r.tenant == t)
    ),
  }

  val inv_all = and {
    inv_maker_checker_sod,
    inv_quorum_met,
    inv_rls_fail_closed,
  }

  run committee_quorum_requires_two_distinct_approvers_Test =
    init
      .then(submit_request("t1", CommitteeQuorum, "m1"))
      .then(approve_request(1, "a1", true))
      .then(all {
        assert(not(requests.get(1).applied)),
        assert(inv_all),
        next_id' = next_id,
        requests' = requests,
        rows_by_tenant' = rows_by_tenant,
      })
      .then(approve_request(1, "a2", true))
      .then(all {
        assert(requests.get(1).applied),
        assert(inv_all),
        next_id' = next_id,
        requests' = requests,
        rows_by_tenant' = rows_by_tenant,
      })
}
