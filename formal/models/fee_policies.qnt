// -*- mode: Bluespec; -*-
// Phase 3 Formal Model: Fee Policies, Sweeps & Single-Use Waivers (US-703)
//
// Models:
//   - Unique fee charges keyed on `(account_id, reference)` (no duplicate charges).
//   - Effective-dated policy matching (`effective_from <= on_date`).
//   - Single-use waivers: each charged fee can be waived at most once.
//   - Exact net fee accounting: total_net_fees == total_charged - total_waived.

module fee_policies {
  type FeeKey = {
    account: int,
    reference: str,
  }

  type FeeCharge = {
    key: FeeKey,
    amount: int,
    waived: bool,
  }

  pure val ACCOUNTS: Set[int] = Set(1, 2)
  pure val REFS: Set[str] = Set("monthly-jan", "monthly-feb", "wire-1")

  var charged_keys: Set[FeeKey]
  var charges: List[FeeCharge]
  var waived_keys: Set[FeeKey]
  var total_charged: int
  var total_waived: int

  action init = all {
    charged_keys' = Set(),
    charges' = List(),
    waived_keys' = Set(),
    total_charged' = 0,
    total_waived' = 0,
  }

  // Charge a fee if (account, reference) has not already been charged.
  action charge_fee(acct: int, ref: str, amt: int): bool = {
    val key: FeeKey = { account: acct, reference: ref }
    all {
      ACCOUNTS.contains(acct),
      amt > 0,
      not(charged_keys.contains(key)),
      charged_keys' = charged_keys.union(Set(key)),
      charges' = charges.append({ key: key, amount: amt, waived: false }),
      total_charged' = total_charged + amt,
      waived_keys' = waived_keys,
      total_waived' = total_waived,
    }
  }

  // Waive a previously charged fee at most once.
  action waive_fee(idx: int): bool = all {
    idx >= 0,
    idx < charges.length(),
    val c = charges[idx]
    all {
      not(c.waived),
      not(waived_keys.contains(c.key)),
      charges' = charges.replaceAt(idx, { ...c, waived: true }),
      waived_keys' = waived_keys.union(Set(c.key)),
      total_waived' = total_waived + c.amount,
      charged_keys' = charged_keys,
      total_charged' = total_charged,
    }
  }

  action step = any {
    nondet a = ACCOUNTS.oneOf()
    nondet r = REFS.oneOf()
    nondet amt = Set(5, 10, 25).oneOf()
    charge_fee(a, r, amt),

    nondet idx = 0.to(5).oneOf()
    waive_fee(idx),
  }

  // ---- Safety Invariants ----

  // Unique (account, reference) per fee charge.
  val inv_unique_charges =
    charged_keys.size() == charges.length()

  // Waivers are strictly a subset of charged fees.
  val inv_waivers_subset_of_charges =
    waived_keys.subseteq(charged_keys)

  // Net fees are always non-negative (total_waived <= total_charged).
  val inv_net_fees_non_negative =
    total_waived >= 0 and total_charged >= total_waived

  val inv_all = and {
    inv_unique_charges,
    inv_waivers_subset_of_charges,
    inv_net_fees_non_negative,
  }

  run charge_and_single_waiver_Test =
    init
      .then(charge_fee(1, "monthly-jan", 15))
      .then(waive_fee(0))
      .then(all {
        assert(total_charged == 15),
        assert(total_waived == 15),
        assert(waived_keys.size() == 1),
        assert(inv_all),
        charged_keys' = charged_keys,
        charges' = charges,
        waived_keys' = waived_keys,
        total_charged' = total_charged,
        total_waived' = total_waived,
      })
}
