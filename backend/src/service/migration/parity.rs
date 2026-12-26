use std::collections::HashMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlTotalScope {
    Account,
    Currency,
    Accrued,
}

impl ControlTotalScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Currency => "currency",
            Self::Accrued => "accrued",
        }
    }
}

#[derive(Debug)]
pub struct StageControlTotalRequest {
    pub batch_id: Uuid,
    pub scope: ControlTotalScope,
    pub source_account_id: Option<String>,
    pub currency: String,
    pub amount: Decimal,
    pub actor: String,
}

pub async fn stage_control_total(pool: &PgPool, req: StageControlTotalRequest) -> Result<()> {
    let batch_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
            .bind(req.batch_id)
            .fetch_optional(pool)
            .await?;
    let Some(batch_status) = batch_status else {
        return Err(Error::NotFound(format!("migration batch {}", req.batch_id)));
    };
    if batch_status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {batch_status}; control totals are staged only \
             while staged (FR-1111)"
        )));
    }
    let ccy = Currency::parse(&req.currency).map_err(|_| {
        Error::validation(format!(
            "unknown currency '{}' in control totals (FR-1112)",
            req.currency
        ))
    })?;
    // DR-14: an overdrawn or empty source balance reconciles to a negative
    // or zero control total. The source system may carry finer precision
    // than the minor unit — that is exactly what the tolerance absorbs.
    let source = req
        .source_account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if req.scope == ControlTotalScope::Account {
        let Some(s) = source else {
            return Err(Error::validation(
                "an account control total names its source account (FR-1111)",
            ));
        };
        // FR-1112: a total for an account the book does not carry fails.
        let carried: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM migration_openings WHERE batch_id = $1 AND source_account_id = $2",
        )
        .bind(req.batch_id)
        .bind(s)
        .fetch_one(pool)
        .await?;
        if carried == 0 {
            return Err(Error::refused(format!(
                "the control total names source account '{s}' — the book does not \
                 carry it (FR-1112)"
            )));
        }
    }
    sqlx::query(
        "INSERT INTO migration_control_totals (id, batch_id, scope, source_account_id, \
         currency, amount, created_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(Uuid::now_v7())
    .bind(req.batch_id)
    .bind(req.scope.as_str())
    .bind(source)
    .bind(ccy.code())
    .bind(req.amount)
    .bind(&req.actor)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_reconciliation_tolerance(
    pool: &PgPool,
    kind: &str,
    amount: Decimal,
    actor: &str,
) -> Result<()> {
    set_reconciliation_tolerance_in_tenant(pool, "platform", kind, amount, actor).await
}

pub async fn set_reconciliation_tolerance_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    kind: &str,
    amount: Decimal,
    actor: &str,
) -> Result<()> {
    if !matches!(kind, "balance" | "accrual" | "fee") {
        return Err(Error::validation(
            "tolerances exist for 'balance', 'accrual' and 'fee' (FR-1107)",
        ));
    }
    if amount < Decimal::ZERO {
        return Err(Error::validation("a tolerance is not negative (FR-1107)"));
    }
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    crate::service::tenancy::require_active_tenant(&mut *tx, tenant_key).await?;
    sqlx::query(
        "INSERT INTO migration_tolerance_settings (tenant_key, kind, amount, updated_at, actor) \
         VALUES ($1, $2, $3, now(), $4) \
         ON CONFLICT (tenant_key, kind) DO UPDATE \
         SET amount = $3, updated_at = now(), actor = $4",
    )
    .bind(tenant_key)
    .bind(kind)
    .bind(amount)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, tenant_key) \
         VALUES ($1, 'migration_tolerance_set', 'migration_tolerance', $2, $3, $4)",
    )
    .bind(actor)
    .bind(kind)
    .bind(serde_json::json!({
        "tenant_key": tenant_key,
        "kind": kind,
        "amount": amount.to_string(),
    }))
    .bind(tenant_key)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn get_tolerance(pool: &PgPool, tenant: &str, kind: &str) -> Result<Decimal> {
    let value: Option<Decimal> = sqlx::query_scalar(
        "SELECT amount FROM migration_tolerance_settings WHERE tenant_key = $1 AND kind = $2",
    )
    .bind(tenant)
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(value.unwrap_or(Decimal::ZERO))
}

pub async fn declare_migration_exception(
    pool: &PgPool,
    batch_id: Uuid,
    scope: &str,
    reason: &str,
    actor: &str,
) -> Result<()> {
    let batch_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
            .bind(batch_id)
            .fetch_optional(pool)
            .await?;
    let Some(batch_status) = batch_status else {
        return Err(Error::NotFound(format!("migration batch {batch_id}")));
    };
    if batch_status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {batch_status}; exceptions are declared while \
             staged (A-14)"
        )));
    }
    if !matches!(scope, "control_totals" | "fees") {
        return Err(Error::validation(
            "a declared exception scopes 'control_totals' or 'fees' (A-14)",
        ));
    }
    if reason.trim().is_empty() {
        return Err(Error::validation(
            "a declared exception carries its reason (A-14)",
        ));
    }
    sqlx::query(
        "INSERT INTO migration_exceptions (id, batch_id, kind, scope, reason, actor) \
         VALUES ($1, $2, 'declared_exception', $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(batch_id)
    .bind(scope)
    .bind(reason.trim())
    .bind(actor)
    .execute(pool)
    .await?;
    super::audit(
        pool,
        actor,
        "migration_exception_declared",
        "migration_batch",
        &batch_id.to_string(),
        serde_json::json!({ "scope": scope, "reason": reason.trim() }),
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The difference report — FR-1115 dry runs, FR-1111 reconciliation,
// FR-1107 tolerances and explanations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DiffEntry {
    /// Stable identity: 'account:SRC:GBP', 'currency:GBP', 'accrued:EUR',
    /// 'undeclared:SRC:GBP'.
    pub key: String,
    /// 'balance' | 'accrual' | 'coverage'
    pub class: String,
    pub detail: String,
    pub declared: Option<Decimal>,
    pub imported: Option<Decimal>,
    pub beyond_tolerance: bool,
    pub explained: bool,
}

#[derive(Debug)]
pub struct DiffReport {
    pub batch_id: Uuid,
    pub tenant: String,
    pub source_name: String,
    pub mapping_version: String,
    pub cutover_date: NaiveDate,
    pub control_totals_provided: bool,
    pub note: Option<String>,
    pub diffs: Vec<DiffEntry>,
    pub within_tolerance: usize,
    pub explained: usize,
    pub blocking: usize,
    pub commit_ready: bool,
}

struct TotalRow {
    scope: String,
    source: Option<String>,
    currency: String,
    amount: Decimal,
}

struct ReconOpeningRow {
    source: String,
    currency: String,
    balance: Decimal,
    accrued: Decimal,
}

pub(crate) async fn run_reconciliation(pool: &PgPool, batch_id: Uuid) -> Result<DiffReport> {
    let batch = sqlx::query(
        "SELECT tenant, source_name, mapping_version, cutover_date \
         FROM migration_batches WHERE id = $1",
    )
    .bind(batch_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("migration batch {batch_id}")))?;
    let tenant: String = batch.try_get("tenant")?;
    let source_name: String = batch.try_get("source_name")?;
    let mapping_version: String = batch.try_get("mapping_version")?;
    let cutover: NaiveDate = batch.try_get("cutover_date")?;

    let bal_tol = get_tolerance(pool, &tenant, "balance").await?;
    let acc_tol = get_tolerance(pool, &tenant, "accrual").await?;

    let total_rows_raw = sqlx::query(
        "SELECT scope, source_account_id, currency, amount FROM migration_control_totals \
         WHERE batch_id = $1 ORDER BY scope, source_account_id NULLS FIRST, currency",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    let total_rows: Vec<TotalRow> = total_rows_raw
        .iter()
        .map(|row| {
            Ok(TotalRow {
                scope: row.try_get("scope")?,
                source: row.try_get("source_account_id")?,
                currency: row.try_get("currency")?,
                amount: row.try_get("amount")?,
            })
        })
        .collect::<Result<Vec<TotalRow>>>()?;

    let opening_rows_raw = sqlx::query(
        "SELECT source_account_id, currency, opening_balance, opening_accrued \
         FROM migration_openings WHERE batch_id = $1 \
         ORDER BY source_account_id, currency",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    let opening_rows: Vec<ReconOpeningRow> = opening_rows_raw
        .iter()
        .map(|row| {
            Ok(ReconOpeningRow {
                source: row.try_get("source_account_id")?,
                currency: row.try_get("currency")?,
                balance: row.try_get("opening_balance")?,
                accrued: row.try_get("opening_accrued")?,
            })
        })
        .collect::<Result<Vec<ReconOpeningRow>>>()?;

    let explained_keys: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT diff_key FROM migration_exceptions \
         WHERE batch_id = $1 AND kind = 'difference_explanation'",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();

    let mut diffs: Vec<DiffEntry> = Vec::new();

    // Index openings and declared account totals once so reconciliation scales O(N + M).
    let mut opening_by_acct_ccy: HashMap<(&str, &str), &ReconOpeningRow> =
        HashMap::with_capacity(opening_rows.len());
    let mut sum_bal_by_ccy: HashMap<&str, Decimal> = HashMap::new();
    let mut sum_acc_by_ccy: HashMap<&str, Decimal> = HashMap::new();
    for o in &opening_rows {
        opening_by_acct_ccy.insert((o.source.as_str(), o.currency.as_str()), o);
        *sum_bal_by_ccy
            .entry(o.currency.as_str())
            .or_insert(Decimal::ZERO) += o.balance;
        *sum_acc_by_ccy
            .entry(o.currency.as_str())
            .or_insert(Decimal::ZERO) += o.accrued;
    }

    let mut declared_acct_totals: std::collections::HashSet<(&str, &str)> =
        std::collections::HashSet::new();

    // Per-account balances.
    for t in &total_rows {
        if t.scope != "account" {
            continue;
        }
        let source = t.source.as_deref().unwrap_or("");
        declared_acct_totals.insert((source, t.currency.as_str()));
        let key = format!("account:{source}:{}", t.currency);
        let imported = opening_by_acct_ccy
            .get(&(source, t.currency.as_str()))
            .map(|o| o.balance);
        let delta = (t.amount - imported.unwrap_or(Decimal::ZERO)).abs();
        let explained = explained_keys.contains(&key);
        diffs.push(DiffEntry {
            key,
            class: "balance".into(),
            detail: match imported {
                Some(b) => format!("declared {} vs carried {}", t.amount, b),
                None => format!(
                    "declared {} but {} {} is not carried",
                    t.amount, source, t.currency
                ),
            },
            declared: Some(t.amount),
            imported,
            beyond_tolerance: delta > bal_tol,
            explained,
        });
    }

    // Coverage: a carried balance with no declared account total — only
    // bites when the source declared account-level totals at all.
    let has_account_totals = !declared_acct_totals.is_empty();
    if has_account_totals {
        for o in &opening_rows {
            if declared_acct_totals.contains(&(o.source.as_str(), o.currency.as_str())) {
                continue;
            }
            let key = format!("undeclared:{}:{}", o.source, o.currency);
            let explained = explained_keys.contains(&key);
            diffs.push(DiffEntry {
                key,
                class: "coverage".into(),
                detail: format!(
                    "carried {} {} but the source declared no account total for it",
                    o.source, o.currency
                ),
                declared: None,
                imported: Some(o.balance),
                beyond_tolerance: true,
                explained,
            });
        }
    }

    // Per-currency balances.
    for t in &total_rows {
        if t.scope != "currency" {
            continue;
        }
        let key = format!("currency:{}", t.currency);
        let imported = sum_bal_by_ccy
            .get(t.currency.as_str())
            .copied()
            .unwrap_or(Decimal::ZERO);
        let delta = (t.amount - imported).abs();
        let explained = explained_keys.contains(&key);
        diffs.push(DiffEntry {
            key,
            class: "balance".into(),
            detail: format!(
                "declared {} vs carried sum {} {}",
                t.amount, imported, t.currency
            ),
            declared: Some(t.amount),
            imported: Some(imported),
            beyond_tolerance: delta > bal_tol,
            explained,
        });
    }

    // Per-currency accrued interest.
    for t in &total_rows {
        if t.scope != "accrued" {
            continue;
        }
        let key = format!("accrued:{}", t.currency);
        let imported = sum_acc_by_ccy
            .get(t.currency.as_str())
            .copied()
            .unwrap_or(Decimal::ZERO);
        let delta = (t.amount - imported).abs();
        let explained = explained_keys.contains(&key);
        diffs.push(DiffEntry {
            key,
            class: "accrual".into(),
            detail: format!(
                "declared accrued {} vs carried sum {} {}",
                t.amount, imported, t.currency
            ),
            declared: Some(t.amount),
            imported: Some(imported),
            beyond_tolerance: delta > acc_tol,
            explained,
        });
    }

    let blocking = diffs
        .iter()
        .filter(|dd| dd.beyond_tolerance && !dd.explained)
        .count();
    let within = diffs.iter().filter(|dd| !dd.beyond_tolerance).count();
    let explained = diffs
        .iter()
        .filter(|dd| dd.beyond_tolerance && dd.explained)
        .count();
    let provided = !total_rows.is_empty();
    // FR-1111 (WS 2.5 item 5): the A-14 declaration is read up front —
    // it scopes the note AND the commit-readiness the preview promises.
    let declared: bool = if provided {
        false
    } else {
        sqlx::query_scalar(
            "SELECT count(*) > 0 FROM migration_exceptions \
             WHERE batch_id = $1 AND kind = 'declared_exception' AND scope = 'control_totals'",
        )
        .bind(batch_id)
        .fetch_one(pool)
        .await?
    };
    let note = if provided {
        None
    } else {
        Some(if declared {
            "the source declared a control-totals exception — reconciliation is \
             bounded (A-14) and the seam discloses it"
                .to_string()
        } else {
            "no control totals were supplied — reconciliation is scoped (A-14); \
             declare an exception to make the scoping explicit"
                .to_string()
        })
    };

    Ok(DiffReport {
        batch_id,
        tenant,
        source_name,
        mapping_version,
        cutover_date: cutover,
        control_totals_provided: provided,
        note,
        diffs,
        within_tolerance: within,
        explained,
        blocking,
        // FR-1111 (WS 2.5 item 5): the preview tells the truth about the
        // gate — parity or an explicit A-14 exception scopes the cut-over;
        // a book carrying neither is not commit-ready.
        commit_ready: blocking == 0 && (provided || declared),
    })
}

/// FR-1115: the dry run — the difference report precedes commitment.
pub async fn dry_run(pool: &PgPool, batch_id: Uuid) -> Result<DiffReport> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
            .bind(batch_id)
            .fetch_optional(pool)
            .await?;
    let Some(status) = status else {
        return Err(Error::NotFound(format!("migration batch {batch_id}")));
    };
    if status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {status}; a dry run precedes commitment (FR-1115)"
        )));
    }
    run_reconciliation(pool, batch_id).await
}

/// FR-1107: a difference beyond tolerance is explained on the record —
/// once, with its reason, before cut-over is complete.
pub async fn explain_difference(
    pool: &PgPool,
    batch_id: Uuid,
    diff_key: &str,
    explanation: &str,
    actor: &str,
) -> Result<()> {
    let batch_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
            .bind(batch_id)
            .fetch_optional(pool)
            .await?;
    let Some(batch_status) = batch_status else {
        return Err(Error::NotFound(format!("migration batch {batch_id}")));
    };
    if batch_status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {batch_status}; differences are explained while \
             staged (FR-1107)"
        )));
    }
    if diff_key.trim().is_empty() {
        return Err(Error::validation(
            "the explanation names the difference it explains (FR-1107)",
        ));
    }
    if explanation.trim().is_empty() {
        return Err(Error::validation(
            "an explanation carries its reason (FR-1107)",
        ));
    }
    let report = run_reconciliation(pool, batch_id).await?;
    let diff = report
        .diffs
        .iter()
        .find(|dd| dd.key == diff_key)
        .ok_or_else(|| {
            Error::refused(format!(
                "no current difference with key '{diff_key}' — explain a difference \
                 the dry run reports (FR-1107)"
            ))
        })?;
    if diff.explained {
        return Err(Error::refused(
            "this difference is already explained — explanations happen once (FR-1107)",
        ));
    }
    sqlx::query(
        "INSERT INTO migration_exceptions (id, batch_id, kind, diff_key, reason, actor) \
         VALUES ($1, $2, 'difference_explanation', $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(batch_id)
    .bind(diff_key.trim())
    .bind(explanation.trim())
    .bind(actor)
    .execute(pool)
    .await?;
    super::audit(
        pool,
        actor,
        "migration_difference_explained",
        "migration_batch",
        &batch_id.to_string(),
        serde_json::json!({
            "diff_key": diff_key.trim(),
            "explanation": explanation.trim(),
        }),
    )
    .await?;
    Ok(())
}
