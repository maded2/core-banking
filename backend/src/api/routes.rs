use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

use crate::api::auth::{AuthContext, verify_account_tenant};
use crate::api::error::ApiError;
use crate::money::{Currency, Money};
use crate::service::{
    accounts::{self, OpenAccountRequest},
    audit::{self, TrailRequest},
    batches::{self, BatchItemRequest, SubmitBatchRequest},
    change_authority::{self, ApproveChangeRequest, SubmitChangeRequest},
    conversion::{self, ExecuteRequest, QuoteRequest},
    deposits::{self, DepositRequest},
    disputes::{self, RaiseDisputeRequest},
    fees::{self, FeeKind, SetFeePolicyRequest},
    fraud::{self, FreezeRequest},
    interest::{self, AccrualRequest, CapitaliseRequest},
    lifecycle::{self, CloseAccountRequest},
    limits::{self, LimitScope, SetLimitRequest},
    migration::{self, ReceiveBookRequest},
    payments::{self, AddBeneficiaryRequest, CreateScheduleRequest, SubmitPaymentRequest},
    reimbursement::{self, DecideClaimRequest, Decision, FileClaimRequest},
    statements::{self, StatementRequest},
    tenancy,
    transfers::{self, TransferRequest},
};

#[derive(Debug, Clone, Default)]
pub struct ApiConfig {
    pub auth_hmac_secret: Option<Vec<u8>>,
}

impl ApiConfig {
    pub fn from_env() -> Self {
        let auth_hmac_secret = std::env::var("AUTH_HMAC_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.into_bytes());
        Self { auth_hmac_secret }
    }
}

#[derive(Default)]
pub struct ApiMetrics {
    pub requests_total: AtomicU64,
    pub errors_total: AtomicU64,
}

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub auth_hmac_secret: Option<Vec<u8>>,
    pub metrics: Arc<ApiMetrics>,
}

/// Build the versioned HTTP router with default configuration.
pub fn router(pool: PgPool) -> Router {
    router_with_config(pool, ApiConfig::default())
}

/// Build the versioned HTTP router (`/healthz`, `/readyz`, `/metrics`, `/v1/**`).
pub fn router_with_config(pool: PgPool, cfg: ApiConfig) -> Router {
    let state = AppState {
        pool,
        auth_hmac_secret: cfg.auth_hmac_secret,
        metrics: Arc::new(ApiMetrics::default()),
    };
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/v1/tenants", post(register_tenant))
        .route("/v1/accounts", post(open_account))
        .route("/v1/accounts/{id}/balances/{currency}", get(get_balance))
        .route("/v1/accounts/{id}/audit-trail", get(get_audit_trail))
        .route("/v1/accounts/{id}/statements", get(get_statement))
        .route("/v1/accounts/{id}/deposits", post(record_deposit))
        .route("/v1/accounts/{id}/beneficiaries", post(add_beneficiary))
        .route("/v1/accounts/{id}/payments", post(submit_payment))
        .route("/v1/accounts/{id}/batches", post(submit_batch))
        .route("/v1/accounts/{id}/schedules", post(create_schedule))
        .route("/v1/accounts/{id}/freeze", post(freeze_account))
        .route(
            "/v1/accounts/{id}/holds/{movement_id}/release",
            post(release_hold),
        )
        .route("/v1/accounts/{id}/interest/accrue", post(accrue_interest))
        .route(
            "/v1/accounts/{id}/interest/capitalise",
            post(capitalise_interest),
        )
        .route("/v1/accounts/{id}/close", post(close_account))
        .route(
            "/v1/accounts/{id}/conversions/quote",
            post(quote_conversion),
        )
        .route("/v1/conversions/execute", post(execute_conversion))
        .route("/v1/transfers", post(execute_transfer))
        .route("/v1/limits", post(set_limit))
        .route("/v1/fees/policies", post(set_fee_policy))
        .route("/v1/change-authority/requests", post(submit_change_request))
        .route(
            "/v1/change-authority/requests/{id}/approve",
            post(approve_change_request),
        )
        .route("/v1/disputes", post(raise_dispute))
        .route("/v1/reimbursement/claims", post(file_reimbursement_claim))
        .route(
            "/v1/reimbursement/claims/{id}/decide",
            post(decide_reimbursement_claim),
        )
        .route("/v1/migration/batches", post(receive_migration_book))
        .route(
            "/v1/migration/batches/{id}/dry-run",
            post(dry_run_migration_book),
        )
        .route(
            "/v1/migration/batches/{id}/commit",
            post(commit_migration_book),
        )
        .layer(middleware::from_fn_with_state(state.clone(), track_metrics))
        .layer(RequestBodyLimitLayer::new(1024 * 1024))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn track_metrics(State(state): State<AppState>, req: Request, next: Next) -> Response {
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    let res = next.run(req).await;
    if res.status().is_client_error() || res.status().is_server_error() {
        state.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
    }
    res
}

async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn readyz(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&state.pool)
        .await
        .map_err(|_| ApiError::service_unavailable("database is not ready"))?;
    Ok(Json(serde_json::json!({ "status": "ready" })))
}

async fn metrics(
    State(state): State<AppState>,
) -> Result<([(axum::http::header::HeaderName, &'static str); 1], String), ApiError> {
    let reqs = state.metrics.requests_total.load(Ordering::Relaxed);
    let errs = state.metrics.errors_total.load(Ordering::Relaxed);
    let unpublished: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM event_outbox WHERE published_at IS NULL")
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);
    let body = format!(
        "# TYPE corebank_http_requests_total counter\n\
         corebank_http_requests_total {reqs}\n\
         # TYPE corebank_http_errors_total counter\n\
         corebank_http_errors_total {errs}\n\
         # TYPE corebank_outbox_unpublished_events gauge\n\
         corebank_outbox_unpublished_events {unpublished}\n"
    );
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    ))
}

#[derive(Debug, Deserialize)]
struct RegisterTenantPayload {
    tenant_key: String,
    name: String,
}

async fn register_tenant(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<RegisterTenantPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    tenancy::register_tenant(&state.pool, &body.tenant_key, &body.name, &auth.principal).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "tenant_key": body.tenant_key, "status": "active" })),
    ))
}

#[derive(Debug, Deserialize)]
struct OpenAccountPayload {
    product_code: String,
    legal_owner: Uuid,
    #[serde(default)]
    beneficial_owners: Vec<Uuid>,
    initial_funding: Option<MoneyPayload>,
    opened_on: NaiveDate,
}

#[derive(Debug, Deserialize)]
struct MoneyPayload {
    amount: Decimal,
    currency: String,
}

#[derive(Debug, Serialize)]
struct OpenAccountResponse {
    account_id: Uuid,
    identifier: String,
    status: String,
}

async fn open_account(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<OpenAccountPayload>,
) -> Result<(StatusCode, Json<OpenAccountResponse>), ApiError> {
    let initial_funding = match body.initial_funding {
        Some(m) => {
            let ccy = Currency::parse(&m.currency)?;
            Some(Money::new(m.amount, ccy)?)
        }
        None => None,
    };
    let opened = accounts::open_account_in_tenant(
        &state.pool,
        &auth.tenant_key,
        OpenAccountRequest {
            product_code: body.product_code,
            legal_owner: body.legal_owner,
            beneficial_owners: body.beneficial_owners,
            initial_funding,
            opened_on: body.opened_on,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(OpenAccountResponse {
            account_id: opened.account.id,
            identifier: opened.identifier,
            status: "open".to_string(),
        }),
    ))
}

#[derive(Debug, Serialize)]
struct BalanceResponse {
    account_id: Uuid,
    currency: String,
    booked: Decimal,
    available: Decimal,
    held: Decimal,
}

async fn get_balance(
    State(state): State<AppState>,
    auth: AuthContext,
    Path((account_id, currency)): Path<(Uuid, String)>,
) -> Result<Json<BalanceResponse>, ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let ccy = Currency::parse(&currency)?;
    let view = deposits::balance_view(&state.pool, account_id, ccy).await?;
    Ok(Json(BalanceResponse {
        account_id,
        currency: ccy.code().to_string(),
        booked: view.booked,
        available: view.available,
        held: view.held,
    }))
}

#[derive(Debug, Deserialize)]
struct DateRangeQuery {
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
}

#[derive(Debug, Serialize)]
struct AuditEntryResponse {
    occurred_at: DateTime<Utc>,
    actor: String,
    action: String,
    entity_type: String,
    entity_id: String,
    detail: serde_json::Value,
    reason: Option<String>,
}

async fn get_audit_trail(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Query(q): Query<DateRangeQuery>,
) -> Result<Json<Vec<AuditEntryResponse>>, ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let entries = audit::trail(
        &state.pool,
        TrailRequest {
            account_id,
            from: q.from,
            to: q.to,
        },
    )
    .await?;
    Ok(Json(
        entries
            .into_iter()
            .map(|e| AuditEntryResponse {
                occurred_at: e.occurred_at,
                actor: e.actor,
                action: e.action,
                entity_type: e.entity_type,
                entity_id: e.entity_id,
                detail: e.detail,
                reason: e.reason,
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
struct StatementQuery {
    currency: String,
    from: NaiveDate,
    to: NaiveDate,
}

#[derive(Debug, Serialize)]
struct StatementResponse {
    account_id: Uuid,
    currency: String,
    from: NaiveDate,
    to: NaiveDate,
    opening_booked: Decimal,
    closing_booked: Decimal,
    fees: Decimal,
    tax_withheld: Decimal,
    line_count: usize,
}

async fn get_statement(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Query(q): Query<StatementQuery>,
) -> Result<Json<StatementResponse>, ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let ccy = Currency::parse(&q.currency)?;
    let st = statements::statement(
        &state.pool,
        StatementRequest {
            account_id,
            currency: ccy,
            from: q.from,
            to: q.to,
        },
    )
    .await?;
    Ok(Json(StatementResponse {
        account_id: st.account_id,
        currency: st.currency.code().to_string(),
        from: st.from,
        to: st.to,
        opening_booked: st.opening.booked,
        closing_booked: st.closing.booked,
        fees: st.fees,
        tax_withheld: st.tax_withheld,
        line_count: st.lines.len(),
    }))
}

#[derive(Debug, Deserialize)]
struct DepositPayload {
    amount: Decimal,
    currency: String,
    channel: String,
    counterparty: Option<String>,
    value_date: NaiveDate,
    booking_date: NaiveDate,
    source_of_funds: Option<String>,
    idempotency_key: String,
}

async fn record_deposit(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<DepositPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let ccy = Currency::parse(&body.currency)?;
    let money = Money::new(body.amount, ccy)?;
    let mv = deposits::deposit(
        &state.pool,
        DepositRequest {
            account_id,
            money,
            channel: body.channel,
            counterparty: body.counterparty,
            value_date: body.value_date,
            booking_date: body.booking_date,
            source_of_funds: body.source_of_funds,
            idempotency_key: body.idempotency_key,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "movement_id": mv.id,
            "account_id": mv.account_id,
            "currency": mv.currency.code(),
            "amount": mv.amount,
            "status": format!("{:?}", mv.status).to_lowercase(),
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct AddBeneficiaryPayload {
    name: String,
    currency: String,
    #[serde(default)]
    scheme_details: serde_json::Value,
}

async fn add_beneficiary(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<AddBeneficiaryPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    auth.require_step_up("beneficiary creation")?;
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let benef = payments::add_beneficiary(
        &state.pool,
        AddBeneficiaryRequest {
            account_id,
            name: body.name,
            currency: body.currency,
            scheme_details: body.scheme_details,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "beneficiary_id": benef.id, "name": benef.name })),
    ))
}

#[derive(Debug, Deserialize)]
struct SubmitPaymentPayload {
    beneficiary_id: Uuid,
    currency: String,
    amount: Decimal,
    reference: Option<String>,
    #[serde(default)]
    instant_requested: bool,
    #[serde(default)]
    accept_post_funding: bool,
    idempotency_key: String,
}

async fn submit_payment(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<SubmitPaymentPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let sub = payments::submit_payment(
        &state.pool,
        SubmitPaymentRequest {
            account_id,
            beneficiary_id: body.beneficiary_id,
            currency: body.currency,
            amount: body.amount,
            reference: body.reference,
            instant_requested: body.instant_requested,
            accept_post_funding: body.accept_post_funding,
            idempotency_key: body.idempotency_key,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "payment_id": sub.payment_id,
            "status": sub.status,
            "fee_total": sub.fee_total,
            "reservation_movement_id": sub.reservation_movement_id,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct BatchItemPayload {
    beneficiary_id: Uuid,
    amount: Decimal,
    reference: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SubmitBatchPayload {
    currency: String,
    idempotency_key: String,
    items: Vec<BatchItemPayload>,
}

async fn submit_batch(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<SubmitBatchPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let res = batches::submit_batch(
        &state.pool,
        SubmitBatchRequest {
            account_id,
            currency: body.currency,
            idempotency_key: body.idempotency_key,
            items: body
                .items
                .into_iter()
                .map(|i| BatchItemRequest {
                    beneficiary_id: i.beneficiary_id,
                    amount: i.amount,
                    reference: i.reference,
                })
                .collect(),
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "batch_id": res.batch_id,
            "duplicated": res.duplicated,
            "submitted_count": res.submitted_count,
            "rejected_count": res.rejected_count,
            "total_amount": res.total_amount,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct CreateSchedulePayload {
    beneficiary_id: Uuid,
    currency: String,
    amount: Decimal,
    frequency: String,
    next_run_date: NaiveDate,
    reference: Option<String>,
}

async fn create_schedule(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<CreateSchedulePayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let sched = payments::create_schedule(
        &state.pool,
        CreateScheduleRequest {
            account_id,
            beneficiary_id: body.beneficiary_id,
            currency: body.currency,
            amount: body.amount,
            frequency: body.frequency,
            next_run_date: body.next_run_date,
            reference: body.reference,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "schedule_id": sched.id, "status": sched.status })),
    ))
}

#[derive(Debug, Deserialize)]
struct FreezePayload {
    reason: String,
    scope: String,
    duration_hours: i64,
}

async fn freeze_account(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<FreezePayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let id = fraud::freeze_account(
        &state.pool,
        FreezeRequest {
            account_id,
            reason: body.reason,
            scope: body.scope,
            duration_hours: body.duration_hours,
            actor: auth.principal,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({ "freeze_id": id })))
}

async fn release_hold(
    State(state): State<AppState>,
    auth: AuthContext,
    Path((account_id, hold_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_step_up("fraud hold release")?;
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    fraud::release_hold(&state.pool, hold_id, &auth.principal).await?;
    Ok(Json(serde_json::json!({
        "hold_id": hold_id,
        "released": true,
    })))
}

#[derive(Debug, Deserialize)]
struct AccrueInterestPayload {
    currency: String,
    on_date: NaiveDate,
}

async fn accrue_interest(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<AccrueInterestPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let currency = Currency::parse(&body.currency)?;
    let acc = interest::accrue_day(
        &state.pool,
        AccrualRequest {
            account_id,
            currency,
            on_date: body.on_date,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({
        "accrual_id": acc.id,
        "amount": acc.accrued_amount,
        "on_date": acc.accrual_date,
    })))
}

#[derive(Debug, Deserialize)]
struct CapitaliseInterestPayload {
    currency: String,
    period_end: NaiveDate,
}

async fn capitalise_interest(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<CapitaliseInterestPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let currency = Currency::parse(&body.currency)?;
    let posting = interest::capitalise_month(
        &state.pool,
        CapitaliseRequest {
            account_id,
            currency,
            period_end: body.period_end,
            actor: auth.principal,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({
        "posting": posting.map(|p| serde_json::json!({
            "posting_id": p.id,
            "gross": p.gross,
            "withholding": p.withholding,
            "net": p.net,
        }))
    })))
}

#[derive(Debug, Deserialize)]
struct CloseAccountPayload {
    residual_account: Option<Uuid>,
    on_date: NaiveDate,
}

async fn close_account(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<CloseAccountPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    if let Some(residual) = body.residual_account {
        verify_account_tenant(&state.pool, &auth, residual).await?;
    }
    let res = lifecycle::close_account(
        &state.pool,
        CloseAccountRequest {
            account_id,
            residual_account: body.residual_account,
            actor: auth.principal,
            on_date: body.on_date,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({
        "account_id": res.account_id,
        "holds_released": res.holds_released,
        "pending_payments_failed": res.pending_payments_failed,
        "schedules_cancelled": res.schedules_cancelled,
    })))
}

#[derive(Debug, Deserialize)]
struct QuoteConversionPayload {
    from_currency: String,
    to_currency: String,
    amount_from: Decimal,
    ttl_seconds: i64,
    #[serde(default)]
    spread: Decimal,
}

async fn quote_conversion(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<QuoteConversionPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, account_id).await?;
    let from_currency = Currency::parse(&body.from_currency)?;
    let to_currency = Currency::parse(&body.to_currency)?;
    let quote = conversion::quote_conversion(
        &state.pool,
        QuoteRequest {
            account_id,
            from_currency,
            to_currency,
            amount_from: body.amount_from,
            ttl_seconds: body.ttl_seconds,
            spread: body.spread,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "quote_id": quote.id,
            "rate": quote.rate,
            "amount_from": quote.amount_from,
            "amount_to": quote.amount_to,
            "expires_at": quote.expires_at,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct ExecuteConversionPayload {
    quote_id: Uuid,
    idempotency_key: String,
}

async fn execute_conversion(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<ExecuteConversionPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let quote_account: Option<Uuid> =
        sqlx::query_scalar("SELECT account_id FROM fx_quotes WHERE id = $1")
            .bind(body.quote_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(crate::error::Error::from)?;
    if let Some(acct_id) = quote_account {
        verify_account_tenant(&state.pool, &auth, acct_id).await?;
    }
    let res = conversion::execute_conversion(
        &state.pool,
        ExecuteRequest {
            quote_id: body.quote_id,
            idempotency_key: body.idempotency_key,
            actor: auth.principal,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({
        "debit_movement_id": res.debit_movement_id,
        "credit_movement_id": res.credit_movement_id,
        "amount_from": res.amount_from,
        "amount_to": res.amount_to,
        "duplicated": res.duplicated,
    })))
}

#[derive(Debug, Deserialize)]
struct TransferPayload {
    from_account: Uuid,
    to_account: Uuid,
    amount: Decimal,
    currency: String,
    reference: Option<String>,
    idempotency_key: String,
    value_date: NaiveDate,
}

async fn execute_transfer(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<TransferPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, body.from_account).await?;
    verify_account_tenant(&state.pool, &auth, body.to_account).await?;
    let ccy = Currency::parse(&body.currency)?;
    let money = Money::new(body.amount, ccy)?;
    let res = transfers::transfer(
        &state.pool,
        TransferRequest {
            from_account: body.from_account,
            to_account: body.to_account,
            money,
            reference: body.reference,
            idempotency_key: body.idempotency_key,
            value_date: body.value_date,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "debit_movement_id": res.debit_movement_id,
            "credit_movement_id": res.credit_movement_id,
            "duplicated": res.duplicated,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct SetLimitPayload {
    customer_id: Uuid,
    scope: String,
    reference_currency: String,
    limit_amount: Decimal,
    effective_from: NaiveDate,
    effective_to: Option<NaiveDate>,
}

async fn set_limit(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<SetLimitPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    auth.require_step_up("limit change")?;
    let scope = match body.scope.as_str() {
        "per_transaction" => LimitScope::PerTransaction,
        "daily_out" => LimitScope::DailyOut,
        other => {
            return Err(
                crate::error::Error::validation(format!("unknown limit scope '{other}'")).into(),
            );
        }
    };
    let reference_currency = Currency::parse(&body.reference_currency)?;
    let id = limits::set_limit(
        &state.pool,
        SetLimitRequest {
            tenant_key: auth.tenant_key,
            customer_id: body.customer_id,
            scope,
            reference_currency,
            limit_amount: body.limit_amount,
            effective_from: body.effective_from,
            effective_to: body.effective_to,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "limit_id": id })),
    ))
}

#[derive(Debug, Deserialize)]
struct SetFeePolicyPayload {
    product_code: String,
    currency: String,
    settlement_currency: String,
    kind: String,
    amount: Decimal,
    event_name: Option<String>,
    condition_below: Option<Decimal>,
    disclosure_text: String,
    effective_from: NaiveDate,
    effective_to: Option<NaiveDate>,
}

async fn set_fee_policy(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<SetFeePolicyPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    auth.require_step_up("fee policy change")?;
    let kind = match body.kind.as_str() {
        "periodic" => FeeKind::Periodic,
        "event" => FeeKind::Event,
        "conditional" => FeeKind::Conditional,
        other => {
            return Err(
                crate::error::Error::validation(format!("unknown fee kind '{other}'")).into(),
            );
        }
    };
    let id = fees::set_fee_policy(
        &state.pool,
        SetFeePolicyRequest {
            tenant_key: auth.tenant_key,
            product_code: body.product_code,
            currency: body.currency,
            settlement_currency: body.settlement_currency,
            kind,
            amount: body.amount,
            event_name: body.event_name,
            condition_below: body.condition_below,
            disclosure_text: body.disclosure_text,
            effective_from: body.effective_from,
            effective_to: body.effective_to,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "policy_id": id })),
    ))
}

#[derive(Debug, Deserialize)]
struct SubmitChangePayload {
    change_class: String,
    payload: serde_json::Value,
    why: String,
}

async fn submit_change_request(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<SubmitChangePayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let id = change_authority::submit_change(
        &state.pool,
        &SubmitChangeRequest {
            tenant_key: auth.tenant_key,
            change_class: body.change_class,
            payload: body.payload,
            maker: auth.principal,
            why: body.why,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "request_id": id })),
    ))
}

async fn approve_change_request(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(request_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_step_up("governance approval")?;
    let req_tenant: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM tenant_change_requests WHERE id = $1")
            .bind(request_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(crate::error::Error::from)?;
    if let Some(t) = req_tenant
        && t != auth.tenant_key
    {
        return Err(ApiError::forbidden(format!(
            "change request {request_id} does not belong to tenant '{}'",
            auth.tenant_key
        )));
    }
    change_authority::approve_change(
        &state.pool,
        &ApproveChangeRequest {
            request_id,
            approver: auth.principal,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({ "status": "approved" })))
}

#[derive(Debug, Deserialize)]
struct RaiseDisputePayload {
    account_id: Uuid,
    movement_id: Uuid,
    reason: String,
    on_date: NaiveDate,
}

async fn raise_dispute(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<RaiseDisputePayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, body.account_id).await?;
    let dispute_id = disputes::raise_dispute(
        &state.pool,
        RaiseDisputeRequest {
            account_id: body.account_id,
            movement_id: body.movement_id,
            raised_by: auth.principal,
            reason: body.reason,
            on_date: body.on_date,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "dispute_id": dispute_id })),
    ))
}

#[derive(Debug, Deserialize)]
struct FileClaimPayload {
    market: String,
    account_id: Uuid,
    payment_id: Uuid,
    amount_claimed: Decimal,
    #[serde(default)]
    vulnerability_indicators: Vec<String>,
    on_date: NaiveDate,
}

async fn file_reimbursement_claim(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<FileClaimPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    verify_account_tenant(&state.pool, &auth, body.account_id).await?;
    let id = reimbursement::file_claim(
        &state.pool,
        FileClaimRequest {
            market: body.market,
            account_id: body.account_id,
            payment_id: body.payment_id,
            amount_claimed: body.amount_claimed,
            vulnerability_indicators: body.vulnerability_indicators,
            raised_by: auth.principal,
            on_date: body.on_date,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "claim_id": id })),
    ))
}

#[derive(Debug, Deserialize)]
struct DecideClaimPayload {
    outcome: String,
    decision_basis: Option<String>,
}

async fn decide_reimbursement_claim(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(claim_id): Path<Uuid>,
    Json(body): Json<DecideClaimPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_step_up("reimbursement decision")?;
    let claim_tenant: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM reimbursement_claims WHERE id = $1")
            .bind(claim_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(crate::error::Error::from)?;
    if let Some(t) = claim_tenant
        && t != auth.tenant_key
    {
        return Err(ApiError::forbidden(format!(
            "claim {claim_id} does not belong to tenant '{}'",
            auth.tenant_key
        )));
    }
    let outcome = match body.outcome.as_str() {
        "upheld" => Decision::Upheld,
        "refused" => Decision::Refused,
        other => {
            return Err(crate::error::Error::validation(format!(
                "unknown claim decision '{other}'"
            ))
            .into());
        }
    };
    reimbursement::decide_claim(
        &state.pool,
        DecideClaimRequest {
            claim_id,
            outcome,
            decision_basis: body.decision_basis,
            actor: auth.principal,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({ "status": "decided" })))
}

#[derive(Debug, Deserialize)]
struct ReceiveBookPayload {
    source_name: String,
    cutover_date: NaiveDate,
    mapping_version: String,
}

async fn receive_migration_book(
    State(state): State<AppState>,
    auth: AuthContext,
    Json(body): Json<ReceiveBookPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let batch_id = migration::receive_book(
        &state.pool,
        ReceiveBookRequest {
            tenant: auth.tenant_key,
            source_name: body.source_name,
            cutover_date: body.cutover_date,
            mapping_version: body.mapping_version,
            actor: auth.principal,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "batch_id": batch_id })),
    ))
}

async fn verify_batch_tenant(
    pool: &PgPool,
    auth: &AuthContext,
    batch_id: Uuid,
) -> Result<(), ApiError> {
    let batch_tenant: Option<String> =
        sqlx::query_scalar("SELECT tenant FROM migration_batches WHERE id = $1")
            .bind(batch_id)
            .fetch_optional(pool)
            .await
            .map_err(crate::error::Error::from)?;
    if let Some(t) = batch_tenant
        && t != auth.tenant_key
    {
        return Err(ApiError::forbidden(format!(
            "migration batch {batch_id} does not belong to tenant '{}'",
            auth.tenant_key
        )));
    }
    Ok(())
}

async fn dry_run_migration_book(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(batch_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_batch_tenant(&state.pool, &auth, batch_id).await?;
    let report = migration::dry_run(&state.pool, batch_id).await?;
    Ok(Json(serde_json::json!({
        "batch_id": report.batch_id,
        "commit_ready": report.commit_ready,
        "blocking": report.blocking,
        "within_tolerance": report.within_tolerance,
        "explained": report.explained,
    })))
}

async fn commit_migration_book(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(batch_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_step_up("migration commit")?;
    verify_batch_tenant(&state.pool, &auth, batch_id).await?;
    let res = migration::commit_batch(&state.pool, batch_id, &auth.principal).await?;
    Ok(Json(serde_json::json!({
        "batch_id": res.batch_id,
        "accounts_created": res.accounts_created,
        "openings_committed": res.openings_committed,
    })))
}
