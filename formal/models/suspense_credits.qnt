// -*- mode: Bluespec; -*-
// Customer Transaction Formal Model: Suspense Credits & Single-Resolution Path
// (FR-107, DR-04, US-102, backend/src/service/credits.rs)
//
// Models:
//   - Inbound credits on non-open / dormant / ineligible accounts route to suspense.
//   - Single-resolution lifecycle: Held -> Resolved | Returned (terminal).
//   - Exact conservation: total_received == total_held + total_resolved + total_returned.

module suspense_credits {
  type SuspenseStatus = Held | Resolved | Returned

  type SuspenseItem = {
    id: int,
    amount: int,
    status: SuspenseStatus,
  }

  pure val MAX_ITEMS: int = 8

  var next_id: int
  var items: int -> SuspenseItem
  var total_received: int
  var total_resolved: int
  var total_returned: int

  pure def sum_held(m: int -> SuspenseItem): int =
    m.keys().fold(0, (acc, id) =>
      val it = m.get(id)
      if (it.status == Held) acc + it.amount else acc
    )

  action init = all {
    next_id' = 1,
    items' = Map(),
    total_received' = 0,
    total_resolved' = 0,
    total_returned' = 0,
  }

  // Route an inbound credit to suspense.
  action route_to_suspense(amt: int): bool = all {
    amt > 0,
    next_id <= MAX_ITEMS,
    items' = items.put(next_id, { id: next_id, amount: amt, status: Held }),
    total_received' = total_received + amt,
    next_id' = next_id + 1,
    total_resolved' = total_resolved,
    total_returned' = total_returned,
  }

  // Resolve a Held suspense item to the customer's account (once).
  action resolve_item(id: int): bool = all {
    items.keys().contains(id),
    val it = items.get(id)
    all {
      it.status == Held,
      items' = items.set(id, { ...it, status: Resolved }),
      total_resolved' = total_resolved + it.amount,
      next_id' = next_id,
      total_received' = total_received,
      total_returned' = total_returned,
    }
  }

  // Return a Held suspense item to the sender (once).
  action return_item(id: int): bool = all {
    items.keys().contains(id),
    val it = items.get(id)
    all {
      it.status == Held,
      items' = items.set(id, { ...it, status: Returned }),
      total_returned' = total_returned + it.amount,
      next_id' = next_id,
      total_received' = total_received,
      total_resolved' = total_resolved,
    }
  }

  action step = any {
    nondet amt = Set(25, 50, 100).oneOf()
    route_to_suspense(amt),

    nondet id = 1.to(MAX_ITEMS).oneOf()
    resolve_item(id),

    nondet id = 1.to(MAX_ITEMS).oneOf()
    return_item(id),
  }

  // ---- Safety Invariants ----

  // Exact conservation of suspense value (no stranded or double-released funds).
  val inv_conservation =
    total_received == sum_held(items) + total_resolved + total_returned

  val inv_non_negative =
    total_received >= 0 and total_resolved >= 0 and total_returned >= 0

  val inv_all = and {
    inv_conservation,
    inv_non_negative,
  }

  run single_resolution_Test =
    init
      .then(route_to_suspense(100))
      .then(resolve_item(1))
      .then(all {
        assert(items.get(1).status == Resolved),
        assert(sum_held(items) == 0),
        assert(total_resolved == 100),
        assert(inv_all),
        next_id' = next_id,
        items' = items,
        total_received' = total_received,
        total_resolved' = total_resolved,
        total_returned' = total_returned,
      })
}
