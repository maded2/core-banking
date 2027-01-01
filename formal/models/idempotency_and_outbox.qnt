// -*- mode: Bluespec; -*-
// Phase 2 Formal Model: Idempotency, Pulsar Command Bus & Transactional Outbox
// (TR-09, TR-14, TR-24, DR-21, DR-22)
//
// Models:
//   - Tenant-scoped idempotency keys `(tenant_key, idempotency_key)` (TR-14).
//   - At-least-once Pulsar command delivery with transient retries & DLQ ceiling (TR-24).
//   - Atomic commit of ledger movement and `event_outbox` record (DR-22).
//   - Per-`(tenant_key, account_id)` sequence-ordered outbox publishing (TR-09).

module idempotency_and_outbox {
  type CommandKey = {
    tenant: str,
    idem_key: str,
  }

  type Command = {
    key: CommandKey,
    account: int,
    amount: int,
    retries: int,
  }

  type OutboxEvent = {
    seq: int,
    tenant: str,
    account: int,
    idem_key: str,
    published: bool,
  }

  pure val MAX_RETRIES: int = 5
  pure val TENANTS: Set[str] = Set("t1", "t2")
  pure val IDEM_KEYS: Set[str] = Set("k1", "k2", "k3")
  pure val ACCOUNTS: Set[int] = Set(1, 2)

  // In-flight Pulsar command queue (may contain duplicates due to at-least-once delivery).
  var cmd_queue: List[Command]
  // Committed idempotency records: one ledger effect per (tenant, idem_key).
  var committed_keys: Set[CommandKey]
  // Ledger effects written (1:1 with outbox events).
  var ledger_effects: List[CommandKey]
  // Transactional outbox rows (1:1 with committed movements, DR-22).
  var outbox: List[OutboxEvent]
  var next_seq: int
  // Dead-lettered commands that exhausted transient retry ceiling (TR-24).
  var dlq: List[Command]

  action init = all {
    cmd_queue' = List(),
    committed_keys' = Set(),
    ledger_effects' = List(),
    outbox' = List(),
    next_seq' = 1,
    dlq' = List(),
  }

  // Enqueue a command onto the Pulsar bus (allows duplicate redeliveries).
  action enqueue_command(tenant: str, idem_key: str, account: int, amt: int): bool = all {
    amt > 0,
    cmd_queue.length() < 12,
    val cmd: Command = {
      key: { tenant: tenant, idem_key: idem_key },
      account: account,
      amount: amt,
      retries: 0,
    }
    all {
      cmd_queue' = cmd_queue.append(cmd),
      committed_keys' = committed_keys,
      ledger_effects' = ledger_effects,
      outbox' = outbox,
      next_seq' = next_seq,
      dlq' = dlq,
    }
  }

  // Consumer processes head command atomically:
  //   - If already committed -> idempotent replay (no duplicate movement/outbox).
  //   - Else -> commit movement AND outbox event in one atomic step (DR-22).
  action process_head_commit: bool = all {
    cmd_queue.length() > 0,
    val cmd = cmd_queue.head()
    val rest = cmd_queue.tail()
    if (committed_keys.contains(cmd.key)) all {
      // Idempotent absorption (TR-14).
      cmd_queue' = rest,
      committed_keys' = committed_keys,
      ledger_effects' = ledger_effects,
      outbox' = outbox,
      next_seq' = next_seq,
      dlq' = dlq,
    } else {
      // Atomic ledger + outbox write (DR-22).
      val ev: OutboxEvent = {
        seq: next_seq,
        tenant: cmd.key.tenant,
        account: cmd.account,
        idem_key: cmd.key.idem_key,
        published: false,
      }
      all {
        cmd_queue' = rest,
        committed_keys' = committed_keys.union(Set(cmd.key)),
        ledger_effects' = ledger_effects.append(cmd.key),
        outbox' = outbox.append(ev),
        next_seq' = next_seq + 1,
        dlq' = dlq,
      }
    }
  }

  // Transient consumer failure: NACK and retry while below ceiling; else DLQ (TR-24).
  action process_head_transient_error: bool = all {
    cmd_queue.length() > 0,
    val cmd = cmd_queue.head()
    val rest = cmd_queue.tail()
    if (cmd.retries + 1 < MAX_RETRIES) all {
      cmd_queue' = rest.append({ ...cmd, retries: cmd.retries + 1 }),
      dlq' = dlq,
      committed_keys' = committed_keys,
      ledger_effects' = ledger_effects,
      outbox' = outbox,
      next_seq' = next_seq,
    } else all {
      cmd_queue' = rest,
      dlq' = dlq.append({ ...cmd, retries: cmd.retries + 1 }),
      committed_keys' = committed_keys,
      ledger_effects' = ledger_effects,
      outbox' = outbox,
      next_seq' = next_seq,
    }
  }

  // Outbox relay publishes the earliest unpublished event in sequence order (TR-09).
  action publish_next_outbox: bool = {
    val unpub_indices = outbox.indices().filter(i => not(outbox[i].published))
    all {
      unpub_indices.size() > 0,
      val idx = unpub_indices.fold(next_seq, (m, i) => if (i < m) i else m)
      val ev = outbox[idx]
      all {
        outbox' = outbox.replaceAt(idx, { ...ev, published: true }),
        cmd_queue' = cmd_queue,
        committed_keys' = committed_keys,
        ledger_effects' = ledger_effects,
        next_seq' = next_seq,
        dlq' = dlq,
      }
    }
  }

  action step = any {
    nondet t = TENANTS.oneOf()
    nondet k = IDEM_KEYS.oneOf()
    nondet a = ACCOUNTS.oneOf()
    enqueue_command(t, k, a, 100),

    process_head_commit,
    process_head_transient_error,
    publish_next_outbox,
  }

  // ---- Safety Invariants ----

  // Zero divergence: every committed ledger effect has exactly one outbox event (DR-22).
  val inv_zero_outbox_divergence =
    ledger_effects.length() == outbox.length()

  // Exactly-once effect: committed_keys cardinality matches ledger_effects length (TR-14).
  val inv_exactly_once_effect =
    committed_keys.size() == ledger_effects.length()

  // Monotonic strictly ordered sequence publishing: no published event sits after
  // an unpublished event (TR-09 global seq order).
  val inv_ordered_publish =
    outbox.indices().forall(i =>
      outbox.indices().forall(j =>
        if (i < j and outbox[j].published) outbox[i].published else true
      )
    )

  // Every dead-lettered command reached MAX_RETRIES (TR-24).
  val inv_dlq_respects_retry_ceiling =
    dlq.indices().forall(i => dlq[i].retries >= MAX_RETRIES)

  val inv_all = and {
    inv_zero_outbox_divergence,
    inv_exactly_once_effect,
    inv_ordered_publish,
    inv_dlq_respects_retry_ceiling,
  }

  run duplicate_delivery_has_single_effect_Test =
    init
      .then(enqueue_command("t1", "k1", 1, 100))
      .then(enqueue_command("t1", "k1", 1, 100))
      .then(process_head_commit)
      .then(process_head_commit)
      .then(publish_next_outbox)
      .then(all {
        assert(ledger_effects.length() == 1),
        assert(outbox.length() == 1),
        assert(outbox[0].published),
        assert(inv_all),
        cmd_queue' = cmd_queue,
        committed_keys' = committed_keys,
        ledger_effects' = ledger_effects,
        outbox' = outbox,
        next_seq' = next_seq,
        dlq' = dlq,
      })
}
