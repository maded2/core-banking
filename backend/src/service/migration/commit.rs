use super::staging::{payload_currency, payload_decimal, payload_i64, payload_str};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::service::accounts::{self, OpenAccountRequest};
use crate::service::outbox;
use crate::service::payments::{self, AddBeneficiaryRequest};

#[derive(Debug)]
pub struct CommitResult {
    pub batch_id: Uuid,
    pub accounts_created: usize,
    pub openings_committed: usize,
    pub open_items_committed: usize,
    pub history_committed: usize,
    pub documents_committed: usize,
}

struct OpeningRow {
    id: Uuid,
    product_code: String,
    legal_owner: Uuid,
    currency: String,
    balance: Decimal,
}

pub async fn commit_batch(pool: &PgPool, batch_id: Uuid, actor: &str) -> Result<CommitResult> {
    // S2: start the transaction early and lock the batch row to serialise
    // concurrent commits — the loser blocks on the lock, then sees the
    // winner's committed status and refuses cleanly without doing wasted work.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let batch = sqlx::query(
        "SELECT tenant, source_name, cutover_date, mapping_version, status \
         FROM migration_batches WHERE id = $1 FOR UPDATE",
    )
    .bind(batch_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("migration batch {batch_id}")))?;
    let tenant: String = batch.try_get("tenant")?;
    crate::db::set_tenant_context(&mut tx, &tenant).await?;
    let source_name: String = batch.try_get("source_name")?;
    let cutover: NaiveDate = batch.try_get("cutover_date")?;
    let mapping_version: String = batch.try_get("mapping_version")?;
    let status: String = batch.try_get("status")?;
    if status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {status} — committing is once (FR-1101)"
        )));
    }

    let opening_rows = sqlx::query(
        "SELECT id, source_account_id, product_code, legal_owner, currency, opening_balance \
         FROM migration_openings WHERE batch_id = $1 \
         ORDER BY source_account_id, currency",
    )
    .bind(batch_id)
    .fetch_all(&mut *tx)
    .await?;
    if opening_rows.is_empty() {
        return Err(Error::refused(
            "a book with no openings does not commit (FR-1101)",
        ));
    }

    // FR-1111/FR-1107/R-08: the parity gate — a book with control totals
    // commits only when it reconciles, or every difference beyond
    // tolerance is explained on the record. The gate runs before any
    // mutation: a refused commit moves nothing. A-14: a declared
    // exception bounds the reconciliation; no totals and no exception is
    // refused — parity or an explicit A-14 exception scopes the cut-over
    // (WS 2.5 item 5).
    let exception_declared: bool = sqlx::query_scalar(
        "SELECT count(*) > 0 FROM migration_exceptions \
         WHERE batch_id = $1 AND kind = 'declared_exception' AND scope = 'control_totals'",
    )
    .bind(batch_id)
    .fetch_one(&mut *tx)
    .await?;
    let totals_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM migration_control_totals WHERE batch_id = $1")
            .bind(batch_id)
            .fetch_one(&mut *tx)
            .await?;
    // FR-1111 (WS 2.5 item 5): parity or an explicit A-14 exception
    // scopes the cut-over — a book carrying neither is refused before
    // anything moves.
    if totals_count == 0 && !exception_declared {
        return Err(Error::refused(
            "the book carries no control totals and no declared exception — \
             stage control totals, or declare the A-14 exception, to scope \
             the cut-over (FR-1111)",
        ));
    }
    // FR-1111: a declared exception scopes a book that has NO totals; it
    // never waives reconciliation of totals that were staged.
    if totals_count > 0 {
        // Every staged currency must be covered by a control total —
        // a partially covered book would commit unreconciled money.
        let uncovered: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT o.currency FROM migration_openings o \
             WHERE o.batch_id = $1 AND NOT EXISTS ( \
               SELECT 1 FROM migration_control_totals t \
               WHERE t.batch_id = o.batch_id AND t.currency = o.currency) \
             ORDER BY o.currency",
        )
        .bind(batch_id)
        .fetch_all(&mut *tx)
        .await?;
        if !uncovered.is_empty() {
            return Err(Error::refused(format!(
                "control totals are staged but do not cover {} — every staged \
                 currency must reconcile (FR-1111)",
                uncovered.join(", ")
            )));
        }
    }
    let report = if totals_count > 0 {
        Some(super::parity::run_reconciliation(pool, batch_id).await?)
    } else {
        None
    };
    if let Some(report) = &report
        && report.blocking > 0
    {
        let keys: Vec<&str> = report
            .diffs
            .iter()
            .filter(|dd| dd.beyond_tolerance && !dd.explained)
            .map(|dd| dd.key.as_str())
            .collect();
        return Err(Error::refused(format!(
            "{} difference(s) beyond tolerance are unexplained (FR-1107) — \
             run the dry run and explain each, or correct the book, before \
             committing: {}",
            report.blocking,
            keys.join(", ")
        )));
    }

    // Group by source account: one source account is one account of ours.
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<OpeningRow>> =
        std::collections::HashMap::new();
    for orow in opening_rows {
        let source: String = orow.try_get("source_account_id")?;
        if !groups.contains_key(&source) {
            order.push(source.clone());
        }
        groups.entry(source).or_default().push(OpeningRow {
            id: orow.try_get("id")?,
            product_code: orow.try_get("product_code")?,
            legal_owner: orow.try_get("legal_owner")?,
            currency: orow.try_get("currency")?,
            balance: orow.try_get("opening_balance")?,
        });
    }

    // WS 2.5 / TR-14: the cut-over is one transaction — a mid-book failure
    // rolls back every account, movement, linkage and item; the book stays
    // staged, correctable and retryable.
    // (Transaction started earlier at line 35 to lock the batch row.)

    let mut accounts_created = 0usize;
    let mut openings_committed = 0usize;
    let mut account_map: std::collections::HashMap<String, Uuid> = std::collections::HashMap::new();
    for source in &order {
        let rows = &groups[source];
        // FR-1110 / DR-08: the ledger's own model — opened as any account.
        let opened = accounts::open_account_as(
            &mut tx,
            &tenant,
            OpenAccountRequest {
                product_code: rows[0].product_code.clone(),
                legal_owner: rows[0].legal_owner,
                beneficial_owners: vec![],
                initial_funding: None,
                opened_on: cutover,
                actor: actor.to_string(),
            },
        )
        .await?;
        let account_id = opened.account.id;
        account_map.insert(source.clone(), account_id);
        accounts_created += 1;

        for row in rows {
            // FR-1102 / FR-1105: the balance carried separately, on the
            // exact imported date, in the ledger's own movements.
            // DR-14: a zero opening carries no movement — the balance row
            // opened at account opening IS the zero, matching open_account;
            // a negative opening is a debit of the absolute figure, so the
            // debt stays representable.
            if !row.balance.is_zero() {
                let (direction, amount) = if row.balance < Decimal::ZERO {
                    ("debit", row.balance.abs())
                } else {
                    ("credit", row.balance)
                };
                let movement_id = Uuid::now_v7();
                let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
                    &mut tx,
                    movement_id,
                    account_id,
                    &row.currency,
                    amount,
                    direction,
                    cutover,
                    cutover,
                )
                .await?;
                sqlx::query(
                    "INSERT INTO movements (id, account_id, currency, amount, direction, \
                     value_date, booking_date, status, channel, reason, reference, initiated_by, \
                     chain_seq, row_mac) \
                     VALUES ($1, $2, $3, $4, $5, $6, $6, 'cleared', 'migration-opening', \
                             $7, $8, $9, $10, $11)",
                )
                .bind(movement_id)
                .bind(account_id)
                .bind(&row.currency)
                .bind(amount)
                .bind(direction)
                .bind(cutover)
                .bind(format!(
                    "opening balance carried from {source_name} (cutover {cutover})"
                ))
                .bind(format!(
                    "migration book {batch_id} source {source} {}",
                    row.currency
                ))
                .bind(actor)
                .bind(chain_seq)
                .bind(row_mac)
                .execute(&mut *tx)
                .await?;
                // WS 2.6 (TR-08): the carried opening rides the stream —
                // its provenance goes with it.
                outbox::record(
                    &mut *tx,
                    movement_id,
                    "migration-opening",
                    serde_json::json!({
                        "source_account_id": source,
                        "batch_id": batch_id.to_string(),
                    }),
                )
                .await?;
            }
            sqlx::query("UPDATE migration_openings SET account_id = $2 WHERE id = $1")
                .bind(row.id)
                .bind(account_id)
                .execute(&mut *tx)
                .await?;
            openings_committed += 1;
        }
    }

    // FR-1103: open items continue across the seam — beneficiaries, then
    // schedules, holds, shadows, in staging order.
    let items = sqlx::query(
        "SELECT kind, source_account_id, payload FROM migration_open_items \
         WHERE batch_id = $1 ORDER BY created_at, id",
    )
    .bind(batch_id)
    .fetch_all(&mut *tx)
    .await?;

    // FR-1112 (WS 2.5 item 4): keyed by (source account, source-side id) —
    // two sources may carry the same source-side beneficiary id, and a
    // schedule resolves against its own source's beneficiary.
    let mut beneficiary_map: std::collections::HashMap<(String, String), Uuid> =
        std::collections::HashMap::new();
    let mut open_items_committed = 0usize;
    for irow in &items {
        let kind: String = irow.try_get("kind")?;
        let source: String = irow.try_get("source_account_id")?;
        let payload: serde_json::Value = irow.try_get("payload")?;
        let Some(account_id) = account_map.get(&source).copied() else {
            return Err(Error::refused(format!(
                "the '{kind}' item names source account '{source}' — the book did \
                 not carry it (FR-1103)"
            )));
        };
        match kind.as_str() {
            "beneficiary" => {
                let sb_id = payload_str(&payload, "source_beneficiary_id")?;
                let name = payload_str(&payload, "name")?;
                let ccy = payload_currency(&payload, "currency")?;
                let details = payload
                    .get("scheme_details")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                let view = payments::add_beneficiary_as(
                    &mut tx,
                    AddBeneficiaryRequest {
                        account_id,
                        name,
                        currency: ccy.code().to_string(),
                        scheme_details: details,
                        actor: actor.to_string(),
                    },
                )
                .await?;
                beneficiary_map.insert((source.clone(), sb_id), view.id);
            }
            "schedule" => {
                let schedule_kind = payload_str(&payload, "schedule_kind")?;
                let ccy = payload_currency(&payload, "currency")?;
                let amount = payload_decimal(&payload, "amount", true)?;
                let frequency = payload_str(&payload, "frequency")?;
                let next_run =
                    NaiveDate::parse_from_str(&payload_str(&payload, "next_run_date")?, "%Y-%m-%d")
                        .map_err(|_| {
                            Error::validation("the schedule's run date must be a date (FR-1105)")
                        })?;
                let reference = payload
                    .get("reference")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let (beneficiary_id, to_account) = if schedule_kind == "payment" {
                    let sb_ref = payload_str(&payload, "beneficiary_ref")?;
                    let key = (source.clone(), sb_ref.clone());
                    let Some(bid) = beneficiary_map.get(&key).copied() else {
                        return Err(Error::refused(format!(
                            "the schedule references beneficiary '{sb_ref}' — not \
                             carried by the book (FR-1112)"
                        )));
                    };
                    (Some(bid), None)
                } else if schedule_kind == "transfer" {
                    let to_ref = payload_str(&payload, "to_account_ref")?;
                    let Some(tid) = account_map.get(&to_ref).copied() else {
                        return Err(Error::refused(format!(
                            "the schedule transfers to source account '{to_ref}' — \
                             the book did not carry it (FR-1112)"
                        )));
                    };
                    (None, Some(tid))
                } else {
                    return Err(Error::validation(format!(
                        "schedule kind '{schedule_kind}' is not payment or transfer (FR-1103)"
                    )));
                };
                sqlx::query(
                    "INSERT INTO payment_schedules (id, account_id, kind, beneficiary_id, \
                     to_account, currency, amount, frequency, reference, next_run_date, \
                     status, created_by) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'active', $11)",
                )
                .bind(Uuid::now_v7())
                .bind(account_id)
                .bind(&schedule_kind)
                .bind(beneficiary_id)
                .bind(to_account)
                .bind(ccy.code())
                .bind(amount)
                .bind(&frequency)
                .bind(&reference)
                .bind(next_run)
                .bind(actor)
                .execute(&mut *tx)
                .await?;
            }
            "hold" => {
                let ccy = payload_currency(&payload, "currency")?;
                let amount = payload_decimal(&payload, "amount", true)?;
                let reason = payload_str(&payload, "reason")?;
                let expiry_days = payload_i64(&payload, "expiry_days")?;
                if expiry_days <= 0 {
                    return Err(Error::validation(
                        "the hold's expiry must be a positive number of days (FR-304)",
                    ));
                }
                // FR-1105: the expiry is exact — cutover + expiry_days.
                let expiry = cutover + chrono::Duration::days(expiry_days);
                // FR-704: the hold is visible in the amount it reduces
                // availability — a held debit in the ledger's own
                // reservation semantics (TR-22): the carried balance stays
                // booked, availability drops by exactly the hold.
                let carried: Option<Decimal> = sqlx::query_scalar(
                    "SELECT amount FROM movements \
                     WHERE account_id = $1 AND currency = $2 \
                       AND channel = 'migration-opening'",
                )
                .bind(account_id)
                .bind(ccy.code())
                .fetch_optional(&mut *tx)
                .await?;
                let carried = carried.ok_or_else(|| {
                    Error::refused(format!(
                        "the hold names {ccy} — a currency the book did not carry \
                         for this account (FR-1103)"
                    ))
                })?;
                if amount > carried {
                    return Err(Error::refused(format!(
                        "the hold of {amount} {ccy} exceeds the carried balance \
                         {carried} (FR-1103)"
                    )));
                }
                let movement_id = Uuid::now_v7();
                let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
                    &mut tx,
                    movement_id,
                    account_id,
                    ccy.code(),
                    amount,
                    "debit",
                    cutover,
                    cutover,
                )
                .await?;
                sqlx::query(
                    "INSERT INTO movements (id, account_id, currency, amount, direction, \
                     value_date, booking_date, status, channel, reason, reference, \
                     initiated_by, chain_seq, row_mac) \
                     VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'held', 'migration-hold', \
                             $6, $7, $8, $9, $10)",
                )
                .bind(movement_id)
                .bind(account_id)
                .bind(ccy.code())
                .bind(amount)
                .bind(cutover)
                .bind(format!("migration hold carried from source: {reason}"))
                .bind(format!(
                    "migration book {batch_id} source {source} {ccy} hold"
                ))
                .bind(actor)
                .bind(chain_seq)
                .bind(row_mac)
                .execute(&mut *tx)
                .await?;
                // WS 2.6 (TR-08): the carried hold rides the stream.
                outbox::record(
                    &mut *tx,
                    movement_id,
                    "migration-hold",
                    serde_json::json!({
                        "source_account_id": source,
                        "batch_id": batch_id.to_string(),
                    }),
                )
                .await?;
                sqlx::query(
                    "INSERT INTO hold_details (id, movement_id, account_id, kind, reason, \
                     amount, currency, expires_at, authorising_party) \
                     VALUES ($1, $2, $3, 'migration_hold', $4, $5, $6, $7, $8)",
                )
                .bind(Uuid::now_v7())
                .bind(movement_id)
                .bind(account_id)
                .bind(&reason)
                .bind(amount)
                .bind(ccy.code())
                .bind(expiry.and_time(chrono::NaiveTime::MIN).and_utc())
                .bind(actor)
                .execute(&mut *tx)
                .await?;
            }
            "inflight_payment" => {
                let source_ref = payload_str(&payload, "source_payment_ref")?;
                let ccy = payload_currency(&payload, "currency")?;
                let amount = payload_decimal(&payload, "amount", true)?;
                let at = payload_str(&payload, "in_flight_at")?;
                if !matches!(at.as_str(), "scheme" | "correspondent") {
                    return Err(Error::validation(
                        "an in-flight item is at a 'scheme' or a 'correspondent' (FR-1106)",
                    ));
                }
                // FR-1106/DR-17: shadowed — never a payment of ours, never
                // re-sent; settled once, reconciled in the audit.
                sqlx::query(
                    "INSERT INTO migration_shadows (id, batch_id, account_id, \
                     source_payment_ref, currency, amount, in_flight_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(Uuid::now_v7())
                .bind(batch_id)
                .bind(account_id)
                .bind(&source_ref)
                .bind(ccy.code())
                .bind(amount)
                .bind(&at)
                .execute(&mut *tx)
                .await?;
            }
            other => {
                return Err(Error::refused(format!(
                    "unknown open item kind '{other}' (FR-1103)"
                )));
            }
        }
        open_items_committed += 1;
    }

    // FR-1104: history and documents carry over as issued — bound to the
    // committed openings, they become retrievable through the mapped
    // accounts. They are never re-posted as movements: the ledger's own
    // model carries the balances forward (FR-1110).
    let history_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM migration_history WHERE batch_id = $1")
            .bind(batch_id)
            .fetch_one(&mut *tx)
            .await?;
    let history_committed = history_rows as usize;
    let document_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_documents \
         WHERE batch_id = $1 AND doc_type <> 'seam_disclosure'",
    )
    .bind(batch_id)
    .fetch_one(&mut *tx)
    .await?;
    let documents_committed = document_rows as usize;

    // FR-1108: the seam is disclosed — generated at commit, retained as
    // a document, and retrievable through the same surface.
    let opening_rows = sqlx::query(
        "SELECT currency, opening_balance, opening_accrued, accrued_disclosure \
         FROM migration_openings WHERE batch_id = $1 \
         ORDER BY currency, source_account_id",
    )
    .bind(batch_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut per_currency = Vec::new();
    for orow in opening_rows {
        let currency: String = orow.try_get("currency")?;
        let opening_balance: Decimal = orow.try_get("opening_balance")?;
        let opening_accrued: Decimal = orow.try_get("opening_accrued")?;
        let disclosure: Option<String> = orow.try_get("accrued_disclosure")?;
        let accrued_basis = match disclosure {
            Some(text) => format!("{opening_accrued} — {text}"),
            None if opening_accrued == Decimal::ZERO => {
                "zero — the source supplied no accrued interest (FR-1114, A-15)".to_string()
            }
            None => format!("{opening_accrued}"),
        };
        per_currency.push(serde_json::json!({
            "currency": currency,
            "opening_balance": opening_balance.to_string(),
            "opening_accrued": opening_accrued.to_string(),
            "accrued_basis": accrued_basis,
        }));
    }
    let (min_d, max_d, hist_count): (Option<NaiveDate>, Option<NaiveDate>, i64) = sqlx::query_as(
        "SELECT min(value_date), max(value_date), count(*) FROM migration_history \
             WHERE batch_id = $1",
    )
    .bind(batch_id)
    .fetch_one(&mut *tx)
    .await?;
    let history_depth = match (min_d, max_d) {
        (Some(from), Some(to)) => Some(serde_json::json!({
            "from": from.to_string(),
            "to": to.to_string(),
            "count": hist_count,
        })),
        _ => None,
    };
    // The FR-1111 gate refuses a book with no totals and no exception, so a
    // None report here always carries the declared scoping.
    let control_totals_disclosure = match (&report, exception_declared) {
        (Some(r), _) => serde_json::json!({
            "provided": true,
            "reconciled": true,
            "diffs": r.diffs.len(),
            "within_tolerance": r.within_tolerance,
            "explained": r.explained,
            "blocking": r.blocking,
        }),
        (None, _) => serde_json::json!({
            "provided": totals_count > 0,
            "reconciled": false,
            "declared_exception": true,
            "note": "the source declared a control-totals exception — the \
                     migration is bounded accordingly (A-14), not silently absorbed",
        }),
    };
    let disclosure_content = serde_json::json!({
        "cutover_date": cutover.to_string(),
        "source_name": source_name,
        "mapping_version": mapping_version,
        "per_currency": per_currency,
        "history_depth": history_depth,
        "documents_carried": documents_committed,
        "control_totals": control_totals_disclosure,
        "what_openings_include": format!(
            "opening balances are the declared balances at cutover {cutover}; \
             pre-migration interest is the declared opening figure, never \
             recomputed under the new convention (FR-1102)"
        ),
    });
    sqlx::query(
        "INSERT INTO migration_documents (id, batch_id, source_account_id, doc_type, \
         title, issued_on, content) \
         VALUES ($1, $2, NULL, 'seam_disclosure', $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(batch_id)
    .bind(format!("seam disclosure — {source_name} cutover {cutover}"))
    .bind(cutover)
    .bind(&disclosure_content)
    .execute(&mut *tx)
    .await?;

    let flipped = sqlx::query(
        "UPDATE migration_batches SET status = 'committed', committed_at = now() \
         WHERE id = $1 AND status = 'staged'",
    )
    .bind(batch_id)
    .execute(&mut *tx)
    .await?;
    if flipped.rows_affected() == 0 {
        return Err(Error::refused(
            "the book was committed by a concurrent commit — nothing moved (TR-14)",
        ));
    }
    super::audit(
        &mut *tx,
        actor,
        "migration_book_committed",
        "migration_batch",
        &batch_id.to_string(),
        serde_json::json!({
            "tenant": tenant,
            "source_name": source_name,
            "cutover_date": cutover.to_string(),
            "accounts_created": accounts_created,
            "openings_committed": openings_committed,
            "open_items_committed": open_items_committed,
            "history_committed": history_committed,
            "documents_committed": documents_committed,
        }),
    )
    .await?;
    tx.commit().await?;

    Ok(CommitResult {
        batch_id,
        accounts_created,
        openings_committed,
        open_items_committed,
        history_committed,
        documents_committed,
    })
}

// ---------------------------------------------------------------------------
// FR-1101 / FR-1109: the tenant-scoped batch view
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------

pub async fn record_shadow_settlement(
    pool: &PgPool,
    shadow_id: Uuid,
    outcome: &str,
    detail: Option<&str>,
    actor: &str,
) -> Result<()> {
    if !matches!(outcome, "completed" | "failed") {
        return Err(Error::validation(
            "a settlement outcome is 'completed' or 'failed' (FR-1106)",
        ));
    }
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let row = sqlx::query(
        "SELECT state, source_payment_ref, currency, amount \
         FROM migration_shadows WHERE id = $1 FOR UPDATE",
    )
    .bind(shadow_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("shadow {shadow_id}")))?;
    let state: String = row.try_get("state")?;
    let source_ref: String = row.try_get("source_payment_ref")?;
    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount")?;
    if state != "shadowed" {
        return Err(Error::refused(format!(
            "the shadow is already {state} — reconciliation happens once (FR-1106)"
        )));
    }
    let upd = sqlx::query(
        "UPDATE migration_shadows SET state = $2, settled_at = now(), settlement_detail = $3 \
         WHERE id = $1 AND state = 'shadowed'",
    )
    .bind(shadow_id)
    .bind(if outcome == "completed" {
        "settled_completed"
    } else {
        "settled_failed"
    })
    .bind(detail)
    .execute(&mut *tx)
    .await?;
    if upd.rows_affected() != 1 {
        return Err(Error::refused(
            "the shadow was settled concurrently — reconciliation happens once (FR-1106)",
        ));
    }
    super::audit(
        &mut *tx,
        actor,
        "migration_shadow_settled",
        "migration_shadow",
        &shadow_id.to_string(),
        serde_json::json!({
            "outcome": outcome,
            "detail": detail,
            "source_payment_ref": source_ref,
            "currency": currency,
            "amount": amount.to_string(),
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-1104: history and documents — carried as issued, retained
// append-only, bound to the committed openings
// ---------------------------------------------------------------------------
