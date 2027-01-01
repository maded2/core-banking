// -*- mode: Bluespec; -*-
// Phase 2 Formal Model: Atomic Internal Transfers & Joint-Account Approval
// (DR-02, TR-17, FR-106, FR-802)
//
// Models:
//   - Atomic debit + credit transfer legs preserving total money conservation.
//   - Strict tenant boundary enforcement (TR-17): cross-tenant transfers refused.
//   - Ownership-evidence classification (DR-02): third-party transfers fail closed
//     without explicit evidence.
//   - Joint-account operating instructions (FR-106): 'any' executes directly;
//     'all' executes ONLY through the approval rail with approver != initiator
//     (structural segregation of duties, FR-802).

module internal_transfers {
  type OpMode = Any | All

  type Account = {
    id: int,
    tenant: str,
    owner: str,
    op_mode: OpMode,
    balance: int,
  }

  type ExecutedTransfer = {
    from_id: int,
    to_id: int,
    amount: int,
    initiator: str,
    approver: str,        // "" if executed directly under OpMode=Any
    has_evidence: bool,
  }

  pure val ACCT_IDS: Set[int] = Set(1, 2, 3)
  pure val PRINCIPALS: Set[str] = Set("alice", "bob", "carol")
  pure val INITIAL_TOTAL: int = 1200

  var accounts: int -> Account
  var executed: List[ExecutedTransfer]

  pure def total_balance(accts: int -> Account): int =
    ACCT_IDS.fold(0, (acc, id) => acc + accts.get(id).balance)

  pure def same_tenant(a: Account, b: Account): bool =
    a.tenant == b.tenant

  pure def is_third_party(a: Account, b: Account): bool =
    a.owner != b.owner

  action init = all {
    accounts' = Map(
      1 -> { id: 1, tenant: "t1", owner: "alice", op_mode: Any, balance: 500 },
      2 -> { id: 2, tenant: "t1", owner: "bob",   op_mode: All, balance: 400 },
      3 -> { id: 3, tenant: "t2", owner: "alice", op_mode: Any, balance: 300 },
    ),
    executed' = List(),
  }

  // Execute an atomic internal transfer.
  action transfer(
    from_id: int,
    to_id: int,
    amt: int,
    initiator: str,
    approver: str,
    has_evidence: bool
  ): bool = all {
    from_id != to_id,
    amt > 0,
    accounts.keys().contains(from_id),
    accounts.keys().contains(to_id),
    val src = accounts.get(from_id)
    val dst = accounts.get(to_id)
    all {
      // TR-17: never cross tenant boundaries.
      same_tenant(src, dst),
      // Sufficient funds (DR-14).
      src.balance >= amt,
      // DR-02: third-party transfers fail closed without ownership evidence.
      not(is_third_party(src, dst)) or has_evidence,
      // FR-106 / FR-802: joint 'all' accounts require distinct approver != initiator.
      src.op_mode == Any or (approver != "" and approver != initiator),
      val updated_src = { ...src, balance: src.balance - amt }
      val updated_dst = { ...dst, balance: dst.balance + amt }
      all {
        accounts' = accounts.set(from_id, updated_src).set(to_id, updated_dst),
        executed' = executed.append({
          from_id: from_id,
          to_id: to_id,
          amount: amt,
          initiator: initiator,
          approver: approver,
          has_evidence: has_evidence,
        }),
      }
    }
  }

  action step = {
    nondet src = ACCT_IDS.oneOf()
    nondet dst = ACCT_IDS.oneOf()
    nondet amt = Set(10, 50, 100).oneOf()
    nondet init_p = PRINCIPALS.oneOf()
    nondet appr_p = Set("", "alice", "bob", "carol").oneOf()
    nondet ev = Set(false, true).oneOf()
    transfer(src, dst, amt, init_p, appr_p, ev)
  }

  // ---- Safety Invariants ----

  // Total money across all accounts is strictly conserved.
  val inv_conservation =
    total_balance(accounts) == INITIAL_TOTAL

  // No balance is ever negative.
  val inv_non_negative_balances =
    ACCT_IDS.forall(id => accounts.get(id).balance >= 0)

  // Every executed transfer stayed strictly inside one tenant (TR-17).
  val inv_no_cross_tenant =
    executed.indices().forall(i =>
      val tx = executed[i]
      accounts.get(tx.from_id).tenant == accounts.get(tx.to_id).tenant
    )

  // Every executed third-party transfer carried ownership evidence (DR-02).
  val inv_third_party_has_evidence =
    executed.indices().forall(i =>
      val tx = executed[i]
      val same_owner = accounts.get(tx.from_id).owner == accounts.get(tx.to_id).owner
      same_owner or tx.has_evidence
    )

  // Every transfer from an OpMode=All account had a distinct approver (FR-106, FR-802).
  val inv_joint_all_segregation =
    executed.indices().forall(i =>
      val tx = executed[i]
      accounts.get(tx.from_id).op_mode == Any or
        (tx.approver != "" and tx.approver != tx.initiator)
    )

  val inv_all = and {
    inv_conservation,
    inv_non_negative_balances,
    inv_no_cross_tenant,
    inv_third_party_has_evidence,
    inv_joint_all_segregation,
  }

  run joint_all_transfer_with_distinct_approver_Test =
    init
      .then(transfer(2, 1, 100, "bob", "alice", true))
      .then(all {
        assert(accounts.get(2).balance == 300),
        assert(accounts.get(1).balance == 600),
        assert(inv_all),
        accounts' = accounts,
        executed' = executed,
      })
}
