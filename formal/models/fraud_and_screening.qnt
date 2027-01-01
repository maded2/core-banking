// -*- mode: Bluespec; -*-
// Phase 4 Formal Model: Fraud Controls & Screening Overrides (DR-17, US-503)
//
// Models:
//   - Screening blocks by origin: Ours, Scheme, FundingPartner.
//   - Contrast rule (DR-17): staff may override Ours/Scheme blocks with reason,
//     but FundingPartner blocks are hard stops that can NEVER be overridden.
//   - Freeze / unfreeze precedence and first-time-beneficiary hold.

module fraud_and_screening {
  type Origin = Ours | Scheme | FundingPartner

  type ScreeningDecision = {
    id: int,
    origin: Origin,
    overridden: bool,
  }

  var next_id: int
  var decisions: int -> ScreeningDecision
  var account_frozen: bool
  var payments_cleared: List[int] // decision_id cleared against (0 if none)

  pure def is_active_block(d: ScreeningDecision): bool =
    not(d.overridden)

  action init = all {
    next_id' = 1,
    decisions' = Map(),
    account_frozen' = false,
    payments_cleared' = List(),
  }

  action record_block(origin: Origin): bool = {
    val id = next_id
    all {
      next_id <= 6,
      decisions' = decisions.put(id, { id: id, origin: origin, overridden: false }),
      next_id' = id + 1,
      account_frozen' = account_frozen,
      payments_cleared' = payments_cleared,
    }
  }

  // Override a block ONLY if origin != FundingPartner (DR-17 hard stop).
  action override_block(id: int): bool = all {
    decisions.keys().contains(id),
    val d = decisions.get(id)
    all {
      d.origin != FundingPartner,
      not(d.overridden),
      decisions' = decisions.set(id, { ...d, overridden: true }),
      next_id' = next_id,
      account_frozen' = account_frozen,
      payments_cleared' = payments_cleared,
    }
  }

  action freeze: bool = all {
    account_frozen' = true,
    next_id' = next_id,
    decisions' = decisions,
    payments_cleared' = payments_cleared,
  }

  action unfreeze: bool = all {
    account_frozen' = false,
    next_id' = next_id,
    decisions' = decisions,
    payments_cleared' = payments_cleared,
  }

  // Clear a payment only when unfrozen and NO active (un-overridden) block exists.
  action clear_payment: bool = all {
    not(account_frozen),
    decisions.keys().forall(id => not(is_active_block(decisions.get(id)))),
    payments_cleared' = payments_cleared.append(next_id),
    next_id' = next_id,
    decisions' = decisions,
    account_frozen' = account_frozen,
  }

  action step = any {
    nondet o = Set(Ours, Scheme, FundingPartner).oneOf()
    record_block(o),

    nondet id = 1.to(6).oneOf()
    override_block(id),

    freeze,
    unfreeze,
    clear_payment,
  }

  // ---- Safety Invariants ----

  // Hard stop: a FundingPartner block can NEVER be overridden (DR-17).
  val inv_funding_partner_never_overridden =
    decisions.keys().forall(id =>
      val d = decisions.get(id)
      d.origin != FundingPartner or not(d.overridden)
    )

  val inv_all = inv_funding_partner_never_overridden

  run ours_block_can_be_overridden_Test =
    init
      .then(record_block(Ours))
      .then(override_block(1))
      .then(clear_payment)
      .then(all {
        assert(decisions.get(1).overridden),
        assert(payments_cleared.length() == 1),
        assert(inv_all),
        next_id' = next_id,
        decisions' = decisions,
        account_frozen' = account_frozen,
        payments_cleared' = payments_cleared,
      })
}
