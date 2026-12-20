use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::service::tenancy;

// ---------------------------------------------------------------------------

pub(crate) struct PaymentConfig {
    pub(crate) vendor_cut_off: NaiveTime,
    pub(crate) scheme_cut_off: NaiveTime,
    pub(crate) funding_cut_off: NaiveTime,
    pub(crate) instant_available: bool,
    pub(crate) value_date_lag_days: i32,
    pub(crate) fee_vendor: Decimal,
    pub(crate) fee_correspondent: Decimal,
    pub(crate) fee_scheme: Decimal,
}

pub(crate) async fn load_config(
    pool: &PgPool,
    tenant_key: &str,
    currency: &str,
) -> Result<PaymentConfig> {
    let row = sqlx::query(
        "SELECT vendor_cut_off, scheme_cut_off, funding_cut_off, instant_available, \
         value_date_lag_days, fee_vendor, fee_correspondent, fee_scheme \
         FROM payment_configs WHERE tenant_key = $1 AND currency = $2",
    )
    .bind(tenant_key)
    .bind(currency)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        Error::refused(format!(
            "payments in {currency} are not offered: no payment configuration exists for this currency"
        ))
    })?;

    Ok(PaymentConfig {
        vendor_cut_off: row.try_get("vendor_cut_off")?,
        scheme_cut_off: row.try_get("scheme_cut_off")?,
        funding_cut_off: row.try_get("funding_cut_off")?,
        instant_available: row.try_get("instant_available")?,
        value_date_lag_days: row.try_get("value_date_lag_days")?,
        fee_vendor: row.try_get("fee_vendor")?,
        fee_correspondent: row.try_get("fee_correspondent")?,
        fee_scheme: row.try_get("fee_scheme")?,
    })
}

/// FR-419 / DR-17: the three layers collapse into one customer-visible
/// price. The breakdown is disclosed alongside it.
pub(crate) fn fee_total(cfg: &PaymentConfig) -> Decimal {
    cfg.fee_vendor + cfg.fee_correspondent + cfg.fee_scheme
}

/// FR-421 / T-3: the effective cut-off is the **earliest binding
/// constraint** across vendor, scheme and funding partner — and once the
/// current time has passed it, it rolls to the next day. Only operations
/// knows by how much earlier the funding partner is; the customer is told
/// the earlier one.
pub(crate) fn effective_cut_off(
    cfg: &PaymentConfig,
    now: DateTime<Utc>,
) -> (DateTime<Utc>, NaiveDate) {
    let earliest = cfg
        .vendor_cut_off
        .min(cfg.scheme_cut_off)
        .min(cfg.funding_cut_off);
    let today = now.date_naive();
    let today_cut = today.and_time(earliest).and_utc();
    if now <= today_cut {
        (today_cut, today)
    } else {
        let tomorrow = today + Duration::days(1);
        (tomorrow.and_time(earliest).and_utc(), tomorrow)
    }
}

pub struct QuotePaymentRequest {
    pub account_id: Uuid,
    pub beneficiary_id: Uuid,
    pub currency: String,
    pub amount: Decimal,
    pub instant_requested: bool,
    pub actor: String,
}

/// The three fee layers that collapse into one customer-visible price
/// (FR-419, DR-17).
#[derive(Debug)]
pub struct FeeBreakdown {
    pub vendor: Decimal,
    pub correspondent: Decimal,
    pub scheme: Decimal,
}

#[derive(Debug)]
pub struct PaymentQuote {
    /// One customer-visible price (FR-419).
    pub fee_total: Decimal,
    pub fees: FeeBreakdown,
    /// The earliest binding constraint across vendor, scheme and funding
    /// partner — not the published scheme cut-off (FR-421, T-3).
    pub effective_cut_off: DateTime<Utc>,
    /// Told before submission (FR-403).
    pub expected_value_date: NaiveDate,
    /// "Instant" promised only where the route exists (FR-420).
    pub instant: bool,
    /// When instant is not available, the model says so without
    /// appearing broken (FR-420).
    pub instant_note: Option<String>,
}

pub async fn quote_payment(pool: &PgPool, req: QuotePaymentRequest) -> Result<PaymentQuote> {
    let tenant = tenancy::require_active_account_tenant(pool, req.account_id).await?;
    super::submission::require_account_open(pool, req.account_id).await?;
    super::submission::require_beneficiary(pool, req.beneficiary_id, req.account_id, &req.currency)
        .await?;
    let cfg = load_config(pool, &tenant, &req.currency).await?;

    let (cut_off, cut_day) = effective_cut_off(&cfg, Utc::now());

    // FR-420: instant only where the route exists; where it does not, the
    // model states "no instant route" plainly — whether or not it was asked
    // for, so the absence never looks broken.
    let instant = req.instant_requested && cfg.instant_available;
    let instant_note = if cfg.instant_available {
        None
    } else {
        Some(format!(
            "no instant route is available for {}; the payment will use the standard route",
            req.currency
        ))
    };

    Ok(PaymentQuote {
        fee_total: fee_total(&cfg),
        fees: FeeBreakdown {
            vendor: cfg.fee_vendor,
            correspondent: cfg.fee_correspondent,
            scheme: cfg.fee_scheme,
        },
        effective_cut_off: cut_off,
        expected_value_date: cut_day + Duration::days(cfg.value_date_lag_days as i64),
        instant,
        instant_note,
    })
}

// ---------------------------------------------------------------------------
// Submission (TR-19, TR-22, FR-418)
