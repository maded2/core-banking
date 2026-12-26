use rust_decimal::Decimal;

use crate::error::{Error, Result};
use crate::money::Currency;

pub(crate) fn check_minor_units(amount: Decimal, ccy: Currency) -> Result<()> {
    if amount.normalize().scale() > ccy.exponent() {
        return Err(Error::validation(format!(
            "{amount} has more decimal places than {ccy} allows (FR-206)"
        )));
    }
    Ok(())
}

pub(crate) async fn audit<'e, E>(
    exec: E,
    actor: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: serde_json::Value,
) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(detail)
    .execute(exec)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-1101: receiving a book — the repeatable, per-tenant operation
// ---------------------------------------------------------------------------

pub mod commit;
pub mod parity;
pub mod queries;
pub mod staging;

pub use commit::{CommitResult, commit_batch, record_shadow_settlement};
pub use parity::{
    ControlTotalScope, DiffEntry, DiffReport, StageControlTotalRequest,
    declare_migration_exception, dry_run, explain_difference, set_reconciliation_tolerance,
    set_reconciliation_tolerance_in_tenant, stage_control_total,
};
pub use queries::{
    BatchView, DocumentRecord, HistoryRecord, documents_for, list_batches, migration_history_for,
    seam_disclosure,
};
pub use staging::{
    OpenItemKind, ReceiveBookRequest, StageDocumentRequest, StageHistoryRequest,
    StageOpenItemRequest, StageOpeningRequest, receive_book, stage_account_opening, stage_document,
    stage_history, stage_open_item,
};
