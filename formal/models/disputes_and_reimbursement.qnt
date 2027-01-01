// -*- mode: Bluespec; -*-
// Phase 4 Formal Model: Disputes & Reimbursement Claims (US-602, US-603, FR-802)
//
// Models:
//   - At most one active/paid reimbursement claim per completed push payment.
//   - Structural segregation of duties: claim decider != claim filer (FR-802).
//   - Claim amount bounded by original payment amount.

module disputes_and_reimbursement {
  type ClaimStatus = Filed | Upheld | Refused | Paid

  type Claim = {
    id: int,
    payment_id: int,
    payment_amount: int,
    claimed_amount: int,
    raised_by: str,
    decided_by: str,
    status: ClaimStatus,
  }

  pure val ACTORS: Set[str] = Set("cust", "agent1", "approver1")

  var next_id: int
  var claims: int -> Claim
  var claimed_payments: Set[int]

  action init = all {
    next_id' = 1,
    claims' = Map(),
    claimed_payments' = Set(),
  }

  action file_claim(payment_id: int, pay_amt: int, claim_amt: int, raised_by: str): bool = all {
    next_id <= 6,
    pay_amt > 0,
    claim_amt > 0,
    claim_amt <= pay_amt,
    // At most one claim per completed push payment.
    not(claimed_payments.contains(payment_id)),
    val id = next_id
    all {
      claims' = claims.put(id, {
        id: id,
        payment_id: payment_id,
        payment_amount: pay_amt,
        claimed_amount: claim_amt,
        raised_by: raised_by,
        decided_by: "",
        status: Filed,
      }),
      claimed_payments' = claimed_payments.union(Set(payment_id)),
      next_id' = id + 1,
    }
  }

  // Decide claim with segregation of duties (decided_by != raised_by, FR-802).
  action decide_claim(id: int, decider: str, uphold: bool): bool = all {
    claims.keys().contains(id),
    val c = claims.get(id)
    all {
      c.status == Filed,
      decider != c.raised_by,
      claims' = claims.set(id, {
        ...c,
        decided_by: decider,
        status: if (uphold) Upheld else Refused,
      }),
      claimed_payments' = claimed_payments,
      next_id' = next_id,
    }
  }

  // Pay an upheld claim once.
  action pay_claim(id: int): bool = all {
    claims.keys().contains(id),
    val c = claims.get(id)
    all {
      c.status == Upheld,
      claims' = claims.set(id, { ...c, status: Paid }),
      claimed_payments' = claimed_payments,
      next_id' = next_id,
    }
  }

  action step = any {
    nondet pid = 1.to(4).oneOf()
    nondet pamt = Set(100, 250).oneOf()
    nondet camt = Set(50, 100, 200).oneOf()
    nondet r = ACTORS.oneOf()
    file_claim(pid, pamt, camt, r),

    nondet id = 1.to(6).oneOf()
    nondet d = ACTORS.oneOf()
    nondet u = Set(true, false).oneOf()
    decide_claim(id, d, u),

    nondet id = 1.to(6).oneOf()
    pay_claim(id),
  }

  // ---- Safety Invariants ----

  // Claim amount never exceeds original payment amount.
  val inv_bounded_amount =
    claims.keys().forall(id =>
      val c = claims.get(id)
      c.claimed_amount > 0 and c.claimed_amount <= c.payment_amount
    )

  // Decided/paid claims satisfy segregation of duties (decided_by != raised_by).
  val inv_sod =
    claims.keys().forall(id =>
      val c = claims.get(id)
      c.status == Filed or (c.decided_by != "" and c.decided_by != c.raised_by)
    )

  // Unique claim per payment.
  val inv_one_claim_per_payment =
    claimed_payments.size() == claims.keys().size()

  val inv_all = and {
    inv_bounded_amount,
    inv_sod,
    inv_one_claim_per_payment,
  }

  run claim_sod_and_payout_Test =
    init
      .then(file_claim(10, 200, 150, "cust"))
      .then(decide_claim(1, "approver1", true))
      .then(pay_claim(1))
      .then(all {
        assert(claims.get(1).status == Paid),
        assert(inv_all),
        next_id' = next_id,
        claims' = claims,
        claimed_payments' = claimed_payments,
      })
}
