use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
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

use crate::api::auth::{
    AuthContext, AuthKeyRing, IdempotencyKey, RateLimiter, ReplayCache, ReplayStore, Role,
    resolve_idempotency_key, verify_account_access, verify_account_tenant,
};
use crate::api::error::ApiError;
use crate::db::ShardRouter;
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
    migration::{
        self, ControlTotalScope, ReceiveBookRequest, StageControlTotalRequest, StageOpeningRequest,
    },
    payments::{
        self, AddBeneficiaryRequest, CreateScheduleRequest, RecordReturnRequest,
        RecordSchemeStatusRequest, SubmitPaymentRequest,
    },
    reimbursement::{self, DecideClaimRequest, Decision, FileClaimRequest},
    statements::{self, StatementRequest},
    tenancy,
    transfers::{self, TransferRequest},
};
use crate::workers::command_bus::{
    AsyncCommandPublisher, CommandEnvelope, DEFAULT_COMMAND_TOPIC_PREFIX, LedgerCommand,
    shard_command_topic,
};

#[derive(Debug, Clone, Default)]
pub struct ApiConfig {
    pub auth_hmac_secret: Option<Vec<u8>>,
}

/// Extended runtime security configuration supporting `AUTH_HMAC_SECRET` key
/// rotation (`AuthKeyRing`), distributed multi-replica replay protection
/// (`ReplayStore`), and per-principal HTTP rate limiting (`RateLimiter`).
#[derive(Clone, Default)]
pub struct SecurityOptions {
    pub auth_keyring: Option<AuthKeyRing>,
    pub replay_store: Option<Arc<dyn ReplayStore>>,
    pub rate_limiter: Option<RateLimiter>,
}

impl From<ApiConfig> for SecurityOptions {
    fn from(cfg: ApiConfig) -> Self {
        Self {
            auth_keyring: cfg
                .auth_hmac_secret
                .filter(|s| !s.is_empty())
                .map(|s| AuthKeyRing::single("1", s)),
            replay_store: None,
            rate_limiter: None,
        }
    }
}

// T4: `ApiConfig::from_env` was removed — the HMAC secret is read from the
// environment exactly once, at startup (`main.rs`), and passed explicitly.
// Construct `ApiConfig { auth_hmac_secret }` directly; there is no second
// env-read path to drift out of sync.

#[derive(Default)]
pub struct ApiMetrics {
    pub requests_total: AtomicU64,
    pub errors_total: AtomicU64,
}

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub shards: ShardRouter,
    pub auth_hmac_secret: Option<Vec<u8>>,
    pub auth_keyring: Option<AuthKeyRing>,
    pub replay_store: Arc<dyn ReplayStore>,
    pub rate_limiter: Option<RateLimiter>,
    pub command_bus: Option<Arc<dyn AsyncCommandPublisher>>,
    pub command_topic_prefix: String,
    pub metrics: Arc<ApiMetrics>,
}

impl AppState {
    /// Resolve the shard `PgPool` for `tenant_key`.
    pub fn pool_for(&self, tenant_key: &str) -> &PgPool {
        self.shards.pool_for_tenant(tenant_key)
    }

    async fn publish_command(
        &self,
        bus: &dyn AsyncCommandPublisher,
        tenant_key: &str,
        idempotency_key: String,
        actor: String,
        account_id: Option<Uuid>,
        command: LedgerCommand,
    ) -> Result<Response, ApiError> {
        let shard_id = self.shards.shard_id_for_tenant(tenant_key);
        let topic = shard_command_topic(&self.command_topic_prefix, shard_id);
        let command_id = Uuid::now_v7();
        let envelope = CommandEnvelope {
            command_id,
            tenant_key: tenant_key.to_string(),
            idempotency_key: idempotency_key.clone(),
            actor,
            account_id,
            command,
        };
        let key = envelope.partition_key();
        bus.publish(&topic, &key, &envelope).await?;
        Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "accepted",
                "command_id": command_id,
                "shard": shard_id,
                "topic": topic,
                "idempotency_key": idempotency_key,
            })),
        )
            .into_response())
    }
}

/// M-4: dedicated internal ops router (`/healthz`, `/readyz`, `/metrics`)
/// for binding on `INTERNAL_LISTEN_ADDR` separate from public `/v1/**` traffic.
pub fn internal_router(shards: ShardRouter) -> Router {
    internal_router_with_metrics(shards, Arc::new(ApiMetrics::default()))
}

fn internal_router_with_metrics(shards: ShardRouter, api_metrics: Arc<ApiMetrics>) -> Router {
    let pool = shards.default_pool().clone();
    let state = AppState {
        pool,
        shards,
        auth_hmac_secret: None,
        auth_keyring: None,
        replay_store: Arc::new(ReplayCache::new()),
        rate_limiter: None,
        command_bus: None,
        command_topic_prefix: DEFAULT_COMMAND_TOPIC_PREFIX.to_string(),
        metrics: api_metrics,
    };
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .layer(middleware::from_fn(set_security_headers))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ))
        .with_state(state)
}

/// OPS-01: Build both the public `/v1/**` router and the dedicated internal
/// ops router (`/healthz`, `/readyz`, `/metrics`) sharing one [`ApiMetrics`]
/// counter instance so Prometheus scrapes on `INTERNAL_LISTEN_ADDR` report live
/// public HTTP traffic counters.
pub fn split_routers_with_shards(
    shards: ShardRouter,
    cfg: ApiConfig,
    command_bus: Option<Arc<dyn AsyncCommandPublisher>>,
    command_topic_prefix: String,
) -> (Router, Router) {
    split_routers_with_security(
        shards,
        SecurityOptions::from(cfg),
        command_bus,
        command_topic_prefix,
    )
}

/// Build both the public `/v1/**` router and dedicated internal ops router
/// with full [`SecurityOptions`] (`AuthKeyRing`, distributed `ReplayStore`,
/// and `RateLimiter`).
pub fn split_routers_with_security(
    shards: ShardRouter,
    sec: SecurityOptions,
    command_bus: Option<Arc<dyn AsyncCommandPublisher>>,
    command_topic_prefix: String,
) -> (Router, Router) {
    let shared_metrics = Arc::new(ApiMetrics::default());
    let internal = internal_router_with_metrics(shards.clone(), shared_metrics.clone());
    let public = build_router_with_security(
        shards,
        sec,
        command_bus,
        command_topic_prefix,
        false,
        shared_metrics,
    );
    (public, internal)
}

/// Build the versioned HTTP router with default configuration.
pub fn router(pool: PgPool) -> Router {
    router_with_config(pool, ApiConfig::default())
}

/// Build the versioned HTTP router (`/healthz`, `/readyz`, `/metrics`, `/v1/**`)
/// backed by a single `PgPool`.
pub fn router_with_config(pool: PgPool, cfg: ApiConfig) -> Router {
    router_with_shards(ShardRouter::single(pool), cfg)
}

/// Build the versioned HTTP router (`/healthz`, `/readyz`, `/metrics`, `/v1/**`)
/// backed by a multi-shard [`ShardRouter`].
pub fn router_with_shards(shards: ShardRouter, cfg: ApiConfig) -> Router {
    build_router(
        shards,
        cfg,
        None,
        DEFAULT_COMMAND_TOPIC_PREFIX.to_string(),
        true,
        Arc::new(ApiMetrics::default()),
    )
}

/// Build the versioned HTTP router backed by a multi-shard [`ShardRouter`] and
/// an event-driven per-shard Pulsar command bus (`DR-21`, `TR-19`).
pub fn router_with_shards_and_commands(
    shards: ShardRouter,
    cfg: ApiConfig,
    command_bus: Arc<dyn AsyncCommandPublisher>,
    command_topic_prefix: String,
) -> Router {
    build_router(
        shards,
        cfg,
        Some(command_bus),
        command_topic_prefix,
        true,
        Arc::new(ApiMetrics::default()),
    )
}

/// L-2: Build the public `/v1/**` router without `/healthz`, `/readyz`, or
/// `/metrics` when those routes are served on a dedicated `INTERNAL_LISTEN_ADDR`.
pub fn public_router_with_shards(
    shards: ShardRouter,
    cfg: ApiConfig,
    command_bus: Option<Arc<dyn AsyncCommandPublisher>>,
    command_topic_prefix: String,
) -> Router {
    build_router(
        shards,
        cfg,
        command_bus,
        command_topic_prefix,
        false,
        Arc::new(ApiMetrics::default()),
    )
}

/// Build a router with explicit [`SecurityOptions`] and `include_ops` control.
pub fn router_with_security(
    shards: ShardRouter,
    sec: SecurityOptions,
    command_bus: Option<Arc<dyn AsyncCommandPublisher>>,
    command_topic_prefix: String,
    include_ops: bool,
) -> Router {
    build_router_with_security(
        shards,
        sec,
        command_bus,
        command_topic_prefix,
        include_ops,
        Arc::new(ApiMetrics::default()),
    )
}

fn build_router(
    shards: ShardRouter,
    cfg: ApiConfig,
    command_bus: Option<Arc<dyn AsyncCommandPublisher>>,
    command_topic_prefix: String,
    include_ops: bool,
    api_metrics: Arc<ApiMetrics>,
) -> Router {
    build_router_with_security(
        shards,
        SecurityOptions::from(cfg),
        command_bus,
        command_topic_prefix,
        include_ops,
        api_metrics,
    )
}

fn build_router_with_security(
    shards: ShardRouter,
    sec: SecurityOptions,
    command_bus: Option<Arc<dyn AsyncCommandPublisher>>,
    command_topic_prefix: String,
    include_ops: bool,
    api_metrics: Arc<ApiMetrics>,
) -> Router {
    let pool = shards.default_pool().clone();
    let auth_hmac_secret = sec.auth_keyring.as_ref().map(|r| r.active_key().to_vec());
    let replay_store = sec
        .replay_store
        .unwrap_or_else(|| Arc::new(ReplayCache::new()));
    let state = AppState {
        pool,
        shards,
        auth_hmac_secret,
        auth_keyring: sec.auth_keyring,
        replay_store,
        rate_limiter: sec.rate_limiter,
        command_bus,
        command_topic_prefix,
        metrics: api_metrics,
    };
    let router = if include_ops {
        Router::new()
            .route("/healthz", get(healthz))
            .route("/readyz", get(readyz))
            .route("/metrics", get(metrics))
    } else {
        Router::new()
    };
    router
        .route("/v1/tenants", post(register_tenant))
        .route(
            "/v1/accounts",
            get(crate::api::backoffice::list_accounts).post(open_account),
        )
        .route(
            "/v1/accounts/{id}",
            get(crate::api::backoffice::get_account_detail),
        )
        .route(
            "/v1/accounts/{id}/movements",
            get(crate::api::backoffice::list_account_movements),
        )
        .route(
            "/v1/accounts/{id}/holds",
            get(crate::api::backoffice::list_account_holds),
        )
        .route(
            "/v1/accounts/{id}/freezes",
            get(crate::api::backoffice::list_account_freezes),
        )
        .route(
            "/v1/accounts/{id}/unfreeze",
            post(crate::api::backoffice::unfreeze_account),
        )
        .route("/v1/accounts/{id}/balances/{currency}", get(get_balance))
        .route("/v1/accounts/{id}/audit-trail", get(get_audit_trail))
        .route(
            "/v1/audit-trail",
            get(crate::api::backoffice::search_audit_trail),
        )
        .route(
            "/v1/audit-trail/export",
            get(crate::api::backoffice::export_audit_trail),
        )
        .route(
            "/v1/accounts/{id}/integrity/verify",
            post(crate::api::backoffice::verify_account_integrity),
        )
        .route("/v1/accounts/{id}/statements", get(get_statement))
        .route("/v1/accounts/{id}/deposits", post(record_deposit))
        .route("/v1/accounts/{id}/beneficiaries", post(add_beneficiary))
        .route("/v1/accounts/{id}/payments", post(submit_payment))
        .route("/v1/payments", get(crate::api::backoffice::list_payments))
        .route(
            "/v1/reconciliation/breaks",
            get(crate::api::backoffice::list_reconciliation_breaks),
        )
        .route(
            "/v1/ops/dead-letters",
            get(crate::api::backoffice::list_dead_letters),
        )
        .route(
            "/v1/ops/dead-letters/{id}/resolve",
            post(crate::api::backoffice::resolve_dead_letter),
        )
        .route(
            "/v1/funding/positions",
            get(crate::api::backoffice::list_funding_positions),
        )
        .route(
            "/v1/accounts/{id}/batches",
            get(crate::api::backoffice::list_account_batches).post(submit_batch),
        )
        .route(
            "/v1/batches/{id}",
            get(crate::api::backoffice::get_batch_detail),
        )
        .route("/v1/accounts/{id}/beneficiaries", get(list_beneficiaries))
        .route(
            "/v1/accounts/{id}/schedules",
            get(crate::api::backoffice::list_account_schedules).post(create_schedule),
        )
        .route(
            "/v1/schedules/{id}",
            axum::routing::patch(crate::api::backoffice::update_schedule),
        )
        .route("/v1/payments/{id}", get(get_payment_status))
        .route(
            "/v1/payments/{id}/recall",
            post(crate::api::backoffice::recall_payment),
        )
        .route(
            "/v1/payments/{id}/scheme-status",
            post(record_scheme_status),
        )
        .route("/v1/payments/{id}/return", post(record_payment_return))
        .route("/v1/accounts/{id}/freeze", post(freeze_account))
        .route(
            "/v1/accounts/{id}/holds/{hold_id}/release",
            post(release_hold),
        )
        .route(
            "/v1/aml/screening-decisions",
            get(crate::api::backoffice::list_screening_decisions),
        )
        .route(
            "/v1/aml/screening-decisions/{id}/override",
            post(crate::api::backoffice::override_screening_block),
        )
        .route(
            "/v1/fraud/holds",
            get(crate::api::backoffice::list_fraud_holds),
        )
        .route(
            "/v1/fraud/freezes",
            get(crate::api::backoffice::list_fraud_freezes),
        )
        .route(
            "/v1/fraud/settings",
            get(crate::api::backoffice::get_fraud_settings),
        )
        .route(
            "/v1/fraud/settings/{setting}",
            axum::routing::put(crate::api::backoffice::update_fraud_setting),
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
        .route(
            "/v1/change-authority/requests",
            get(crate::api::backoffice::list_change_requests).post(submit_change_request),
        )
        .route(
            "/v1/change-authority/requests/{id}/approve",
            post(approve_change_request),
        )
        .route(
            "/v1/disputes",
            get(crate::api::backoffice::list_disputes).post(raise_dispute),
        )
        .route(
            "/v1/reimbursement/claims",
            get(crate::api::backoffice::list_reimbursement_claims).post(file_reimbursement_claim),
        )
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
        .route(
            "/v1/migration/batches/{id}/openings",
            post(stage_migration_opening),
        )
        .route(
            "/v1/migration/batches/{id}/control-totals",
            post(stage_migration_control_total),
        )
        .route(
            "/v1/migration/batches/{id}/exceptions",
            post(declare_migration_exception),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::auth::verify_signed_request,
        ))
        .layer(middleware::from_fn(set_security_headers))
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

async fn set_security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        axum::http::header::PRAGMA,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    res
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
    for (shard_id, pool) in state.shards.all_shards() {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(pool)
            .await
            .map_err(|_| {
                ApiError::service_unavailable(format!("shard '{shard_id}' database is not ready"))
            })?;
        // S9: verify migrations are applied — check that the movements table exists.
        let migrated: Option<String> = sqlx::query_scalar("SELECT to_regclass('movements')::text")
            .fetch_one(pool)
            .await
            .map_err(|_| {
                ApiError::service_unavailable(format!("shard '{shard_id}' database is not ready"))
            })?;
        if migrated.is_none() {
            return Err(ApiError::service_unavailable(format!(
                "migrations not applied on shard '{shard_id}'"
            )));
        }
    }
    Ok(Json(serde_json::json!({
        "status": "ready",
        "shards": state.shards.shard_count(),
    })))
}

async fn metrics(
    State(state): State<AppState>,
) -> Result<([(axum::http::header::HeaderName, &'static str); 1], String), ApiError> {
    let reqs = state.metrics.requests_total.load(Ordering::Relaxed);
    let errs = state.metrics.errors_total.load(Ordering::Relaxed);
    // R9: never fabricate a gauge — a DB failure is a 503, not a zero.
    let mut unpublished_total: i64 = 0;
    let mut oldest_age_seconds: i64 = 0;
    for (_shard_id, pool) in state.shards.all_shards() {
        let (unpublished, age): (i64, i64) = sqlx::query_as(
            "SELECT count(*)::bigint, \
                    coalesce(extract(epoch FROM (now() - min(created_at)))::bigint, 0) \
             FROM event_outbox WHERE published_at IS NULL",
        )
        .fetch_one(pool)
        .await
        .map_err(|_| ApiError::service_unavailable("database is not ready"))?;
        unpublished_total += unpublished;
        oldest_age_seconds = oldest_age_seconds.max(age);
    }
    let shard_count = state.shards.shard_count();
    let body = format!(
        "# TYPE corebank_http_requests_total counter\n\
         corebank_http_requests_total {reqs}\n\
         # TYPE corebank_http_errors_total counter\n\
         corebank_http_errors_total {errs}\n\
         # TYPE corebank_shards_total gauge\n\
         corebank_shards_total {shard_count}\n\
         # TYPE corebank_outbox_unpublished_events gauge\n\
         corebank_outbox_unpublished_events {unpublished_total}\n\
         # TYPE corebank_outbox_oldest_unpublished_age_seconds gauge\n\
         corebank_outbox_oldest_unpublished_age_seconds {oldest_age_seconds}\n"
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

/// L-3: bound free-text payload fields to prevent oversized DB rows / log floods.
const MAX_SHORT_TEXT_LEN: usize = 512;
const MAX_LONG_TEXT_LEN: usize = 4096;

fn check_max_len(field: &str, value: &str, max: usize) -> Result<(), ApiError> {
    if value.len() > max {
        return Err(ApiError::bad_request(format!(
            "{field} exceeds maximum length of {max} bytes"
        )));
    }
    Ok(())
}

async fn register_tenant(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Json(body): Json<RegisterTenantPayload>,
) -> Result<Response, ApiError> {
    auth.require_role(&[Role::PlatformAdmin], "tenant registration")?;
    // M-3: only platform-tenant PlatformAdmin callers may register new tenants.
    if auth.tenant_key != "platform" {
        return Err(ApiError::forbidden(
            "tenant registration requires x-tenant-key: platform",
        ));
    }
    check_max_len("tenant_key", &body.tenant_key, MAX_SHORT_TEXT_LEN)?;
    check_max_len("name", &body.name, MAX_SHORT_TEXT_LEN)?;
    if let Some(bus) = &state.command_bus {
        let idem = if header_key.0.is_empty() {
            Uuid::now_v7().to_string()
        } else {
            header_key.0
        };
        return state
            .publish_command(
                bus.as_ref(),
                &body.tenant_key,
                idem,
                auth.principal,
                None,
                LedgerCommand::RegisterTenant {
                    tenant_key: body.tenant_key.clone(),
                    name: body.name,
                },
            )
            .await;
    }
    let pool = state.pool_for(&body.tenant_key);
    tenancy::register_tenant(pool, &body.tenant_key, &body.name, &auth.principal).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "tenant_key": body.tenant_key,
            "shard": state.shards.shard_id_for_tenant(&body.tenant_key),
            "status": "active",
        })),
    )
        .into_response())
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

/// SEC-02: roles permitted to initiate customer/ops account & money mutations.
/// Read-only / specialist roles (`auditor`, `aml_analyst`, `fraud_analyst`,
/// `reconciliation_analyst`, `compliance_officer`, `migration_admin`,
/// `scheme_webhook`) are explicitly excluded.
const MONEY_OPS_ROLES: &[Role] = &[
    Role::Customer,
    Role::OpsAgent,
    Role::OpsApprover,
    Role::PlatformAdmin,
];

/// SEC-02: roles permitted to read per-account audit trails (customer on own
/// account, plus the audit/compliance/ops-approver back-office roles).
const ACCOUNT_AUDIT_ROLES: &[Role] = &[
    Role::Customer,
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::FraudAnalyst,
    Role::ComplianceOfficer,
    Role::Auditor,
    Role::PlatformAdmin,
];

async fn open_account(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Json(body): Json<OpenAccountPayload>,
) -> Result<Response, ApiError> {
    // H-1 / SEC-02: only privileged ops/admin roles may supply initial funding
    // at opening; unfunded account opening is restricted to customer/ops roles.
    if body.initial_funding.is_some() {
        auth.require_role(
            &[Role::OpsAgent, Role::OpsApprover, Role::PlatformAdmin],
            "initial funding on account opening",
        )?;
    } else {
        auth.require_role(MONEY_OPS_ROLES, "account opening")?;
    }
    let initial_funding = match body.initial_funding {
        Some(m) => {
            let ccy = Currency::parse(&m.currency)?;
            Some(Money::new(m.amount, ccy)?)
        }
        None => None,
    };
    if let Some(bus) = &state.command_bus {
        let (initial_amount, initial_currency) = match initial_funding {
            Some(m) => (Some(m.amount), Some(m.currency.code().to_string())),
            None => (None, None),
        };
        let idem = if header_key.0.is_empty() {
            Uuid::now_v7().to_string()
        } else {
            header_key.0
        };
        return state
            .publish_command(
                bus.as_ref(),
                &auth.tenant_key,
                idem,
                auth.principal,
                None,
                LedgerCommand::OpenAccount {
                    product_code: body.product_code,
                    legal_owner: body.legal_owner,
                    beneficial_owners: body.beneficial_owners,
                    initial_amount,
                    initial_currency,
                    opened_on: body.opened_on,
                },
            )
            .await;
    }
    let opened = accounts::open_account_in_tenant(
        state.pool_for(&auth.tenant_key),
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
    )
        .into_response())
}

#[derive(Debug, Serialize)]
struct BalanceResponse {
    account_id: Uuid,
    currency: String,
    booked: Decimal,
    available: Decimal,
    held: Decimal,
    pending: Decimal,
    pending_debits: Decimal,
    debit_policy: String,
    negative_cause: Option<String>,
    negative_since: Option<DateTime<Utc>>,
    negative_debt: Option<String>,
}

async fn get_balance(
    State(state): State<AppState>,
    auth: AuthContext,
    Path((account_id, currency)): Path<(Uuid, String)>,
) -> Result<Json<BalanceResponse>, ApiError> {
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let ccy = Currency::parse(&currency)?;
    let view = deposits::balance_view(state.pool_for(&auth.tenant_key), account_id, ccy).await?;
    Ok(Json(BalanceResponse {
        account_id,
        currency: ccy.code().to_string(),
        booked: view.booked,
        available: view.available,
        held: view.held,
        pending: view.pending,
        pending_debits: view.pending_debits,
        debit_policy: view.debit_policy,
        negative_cause: view.negative_cause,
        negative_since: view.negative_since,
        negative_debt: view.negative_debt,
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
    auth.require_role(ACCOUNT_AUDIT_ROLES, "reading account audit trail")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let entries = audit::trail_in_tenant(
        state.pool_for(&auth.tenant_key),
        &auth.tenant_key,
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

fn check_json_limits(field: &str, value: &serde_json::Value) -> Result<(), ApiError> {
    const MAX_JSON_BYTES: usize = 64 * 1024;
    const MAX_JSON_DEPTH: usize = 8;
    fn depth(v: &serde_json::Value) -> usize {
        match v {
            serde_json::Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
            serde_json::Value::Object(m) => 1 + m.values().map(depth).max().unwrap_or(0),
            _ => 0,
        }
    }
    if depth(value) > MAX_JSON_DEPTH {
        return Err(ApiError::bad_request(format!(
            "{field} exceeds maximum nesting depth of {MAX_JSON_DEPTH}"
        )));
    }
    let size = serde_json::to_vec(value)
        .map(|b| b.len())
        .unwrap_or(usize::MAX);
    if size > MAX_JSON_BYTES {
        return Err(ApiError::bad_request(format!(
            "{field} exceeds maximum size of {MAX_JSON_BYTES} bytes"
        )));
    }
    Ok(())
}

async fn get_statement(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Query(q): Query<StatementQuery>,
) -> Result<Json<StatementResponse>, ApiError> {
    if (q.to - q.from).num_days() > 366 {
        return Err(ApiError::bad_request(
            "statement date range must not exceed 366 days",
        ));
    }
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let ccy = Currency::parse(&q.currency)?;
    let st = statements::statement(
        state.pool_for(&auth.tenant_key),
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
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn record_deposit(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Path(account_id): Path<Uuid>,
    Json(body): Json<DepositPayload>,
) -> Result<Response, ApiError> {
    auth.require_role(
        &[Role::OpsAgent, Role::OpsApprover, Role::PlatformAdmin],
        "deposit recording",
    )?;
    if let Some(ref cp) = body.counterparty {
        check_max_len("counterparty", cp, MAX_SHORT_TEXT_LEN)?;
    }
    if let Some(ref sof) = body.source_of_funds {
        check_max_len("source_of_funds", sof, MAX_SHORT_TEXT_LEN)?;
    }
    verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let idempotency_key = resolve_idempotency_key(&header_key, body.idempotency_key)?;
    let ccy = Currency::parse(&body.currency)?;
    let money = Money::new(body.amount, ccy)?;
    if let Some(bus) = &state.command_bus {
        return state
            .publish_command(
                bus.as_ref(),
                &auth.tenant_key,
                idempotency_key,
                auth.principal,
                Some(account_id),
                LedgerCommand::RecordDeposit {
                    account_id,
                    amount: money.amount,
                    currency: money.currency.code().to_string(),
                    channel: body.channel,
                    counterparty: body.counterparty,
                    value_date: body.value_date,
                    booking_date: body.booking_date,
                    source_of_funds: body.source_of_funds,
                },
            )
            .await;
    }
    let mv = deposits::deposit(
        state.pool_for(&auth.tenant_key),
        DepositRequest {
            account_id,
            money,
            channel: body.channel,
            counterparty: body.counterparty,
            value_date: body.value_date,
            booking_date: body.booking_date,
            source_of_funds: body.source_of_funds,
            idempotency_key,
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
    )
        .into_response())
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
    check_max_len("name", &body.name, MAX_SHORT_TEXT_LEN)?;
    check_json_limits("scheme_details", &body.scheme_details)?;
    auth.require_role(MONEY_OPS_ROLES, "beneficiary creation")?;
    auth.require_step_up("beneficiary creation")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let benef = payments::add_beneficiary(
        state.pool_for(&auth.tenant_key),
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
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn submit_payment(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Path(account_id): Path<Uuid>,
    Json(body): Json<SubmitPaymentPayload>,
) -> Result<Response, ApiError> {
    if let Some(ref r) = body.reference {
        check_max_len("reference", r, MAX_SHORT_TEXT_LEN)?;
    }
    auth.require_role(MONEY_OPS_ROLES, "payment submission")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let idempotency_key = resolve_idempotency_key(&header_key, body.idempotency_key)?;
    if let Some(bus) = &state.command_bus {
        // DOM-02 / TR-22: pre-acceptance balance and limit check before
        // returning 202 Accepted so under-funded or over-limit submissions
        // fail closed at the HTTP edge.
        let pool = state.pool_for(&auth.tenant_key);
        let ccy = Currency::parse(&body.currency)?;
        let money = Money::new(body.amount.normalize(), ccy)?;
        let view = deposits::balance_view(pool, account_id, ccy).await?;
        if view.available < money.amount {
            return Err(crate::error::Error::refused(format!(
                "insufficient available {} balance for payment: available {}, required {}",
                ccy, view.available, money.amount
            ))
            .into());
        }
        let today = Utc::now().date_naive();
        let owners = limits::legal_owners(pool, account_id).await?;
        for customer in owners {
            limits::check_outflow(pool, customer, ccy, money.amount, today, &auth.tenant_key)
                .await?;
        }
        return state
            .publish_command(
                bus.as_ref(),
                &auth.tenant_key,
                idempotency_key,
                auth.principal,
                Some(account_id),
                LedgerCommand::SubmitPayment {
                    account_id,
                    beneficiary_id: body.beneficiary_id,
                    currency: body.currency,
                    amount: body.amount,
                    reference: body.reference,
                    instant_requested: body.instant_requested,
                    accept_post_funding: body.accept_post_funding,
                },
            )
            .await;
    }
    let sub = payments::submit_payment(
        state.pool_for(&auth.tenant_key),
        SubmitPaymentRequest {
            account_id,
            beneficiary_id: body.beneficiary_id,
            currency: body.currency,
            amount: body.amount,
            reference: body.reference,
            instant_requested: body.instant_requested,
            accept_post_funding: body.accept_post_funding,
            idempotency_key,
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
    )
        .into_response())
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
    #[serde(default)]
    idempotency_key: Option<String>,
    items: Vec<BatchItemPayload>,
}

/// Maximum number of items accepted in a single synchronous batch submission (M-4).
const MAX_BATCH_ITEMS: usize = 100;

async fn submit_batch(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Path(account_id): Path<Uuid>,
    Json(body): Json<SubmitBatchPayload>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    if body.items.len() > MAX_BATCH_ITEMS {
        return Err(ApiError::bad_request(format!(
            "batch exceeds maximum synchronous size of {MAX_BATCH_ITEMS} items"
        )));
    }
    auth.require_role(MONEY_OPS_ROLES, "batch submission")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let idempotency_key = resolve_idempotency_key(&header_key, body.idempotency_key)?;
    let res = batches::submit_batch(
        state.pool_for(&auth.tenant_key),
        SubmitBatchRequest {
            account_id,
            currency: body.currency,
            idempotency_key,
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
    if let Some(ref r) = body.reference {
        check_max_len("reference", r, MAX_SHORT_TEXT_LEN)?;
    }
    auth.require_role(MONEY_OPS_ROLES, "schedule creation")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let sched = payments::create_schedule(
        state.pool_for(&auth.tenant_key),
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
    header_key: IdempotencyKey,
    Path(account_id): Path<Uuid>,
    Json(body): Json<FreezePayload>,
) -> Result<Response, ApiError> {
    auth.require_role(
        &[
            Role::OpsAgent,
            Role::OpsApprover,
            Role::AmlAnalyst,
            Role::FraudAnalyst,
            Role::ComplianceOfficer,
            Role::PlatformAdmin,
        ],
        "account freeze",
    )?;
    verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    if let Some(bus) = &state.command_bus {
        let idem = if header_key.0.is_empty() {
            Uuid::now_v7().to_string()
        } else {
            header_key.0
        };
        return state
            .publish_command(
                bus.as_ref(),
                &auth.tenant_key,
                idem,
                auth.principal,
                Some(account_id),
                LedgerCommand::FreezeAccount {
                    account_id,
                    reason: body.reason,
                    scope: body.scope,
                    duration_hours: body.duration_hours,
                },
            )
            .await;
    }
    let id = fraud::freeze_account(
        state.pool_for(&auth.tenant_key),
        FreezeRequest {
            account_id,
            reason: body.reason,
            scope: body.scope,
            duration_hours: body.duration_hours,
            actor: auth.principal,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({ "freeze_id": id })).into_response())
}

async fn release_hold(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Path((account_id, hold_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, ApiError> {
    auth.require_role(
        &[
            Role::OpsApprover,
            Role::AmlAnalyst,
            Role::FraudAnalyst,
            Role::PlatformAdmin,
        ],
        "fraud hold release",
    )?;
    auth.require_step_up("fraud hold release")?;
    verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    if let Some(bus) = &state.command_bus {
        let idem = if header_key.0.is_empty() {
            Uuid::now_v7().to_string()
        } else {
            header_key.0
        };
        return state
            .publish_command(
                bus.as_ref(),
                &auth.tenant_key,
                idem,
                auth.principal,
                Some(account_id),
                LedgerCommand::ReleaseHold {
                    account_id,
                    hold_id,
                },
            )
            .await;
    }
    fraud::release_hold_for_account(
        state.pool_for(&auth.tenant_key),
        account_id,
        hold_id,
        &auth.principal,
    )
    .await?;
    Ok(Json(serde_json::json!({
        "hold_id": hold_id,
        "released": true,
    }))
    .into_response())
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
    auth.require_role(
        &[Role::OpsAgent, Role::OpsApprover, Role::PlatformAdmin],
        "interest accrual",
    )?;
    verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let currency = Currency::parse(&body.currency)?;
    let acc = interest::accrue_day(
        state.pool_for(&auth.tenant_key),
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
    auth.require_role(
        &[Role::OpsAgent, Role::OpsApprover, Role::PlatformAdmin],
        "interest capitalisation",
    )?;
    verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let currency = Currency::parse(&body.currency)?;
    let posting = interest::capitalise_month(
        state.pool_for(&auth.tenant_key),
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
    header_key: IdempotencyKey,
    Path(account_id): Path<Uuid>,
    Json(body): Json<CloseAccountPayload>,
) -> Result<Response, ApiError> {
    auth.require_role(
        &[Role::OpsAgent, Role::OpsApprover, Role::PlatformAdmin],
        "account closure",
    )?;
    if body.residual_account.is_some() {
        auth.require_step_up("account closure with residual sweep")?;
    }
    verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    if let Some(residual) = body.residual_account {
        verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, residual).await?;
    }
    if let Some(bus) = &state.command_bus {
        let idem = if header_key.0.is_empty() {
            Uuid::now_v7().to_string()
        } else {
            header_key.0
        };
        return state
            .publish_command(
                bus.as_ref(),
                &auth.tenant_key,
                idem,
                auth.principal,
                Some(account_id),
                LedgerCommand::CloseAccount {
                    account_id,
                    residual_account: body.residual_account,
                    on_date: body.on_date,
                },
            )
            .await;
    }
    let res = lifecycle::close_account(
        state.pool_for(&auth.tenant_key),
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
    }))
    .into_response())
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
    auth.require_role(MONEY_OPS_ROLES, "FX conversion quote")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let from_currency = Currency::parse(&body.from_currency)?;
    let to_currency = Currency::parse(&body.to_currency)?;
    let quote = conversion::quote_conversion(
        state.pool_for(&auth.tenant_key),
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
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn execute_conversion(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Json(body): Json<ExecuteConversionPayload>,
) -> Result<Response, ApiError> {
    auth.require_role(MONEY_OPS_ROLES, "FX conversion execution")?;
    let idempotency_key = resolve_idempotency_key(&header_key, body.idempotency_key)?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut qtx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let quote_row: Option<(Uuid, String, Decimal)> =
        sqlx::query_as("SELECT account_id, from_ccy, amount_from FROM fx_quotes WHERE id = $1")
            .bind(body.quote_id)
            .fetch_optional(&mut *qtx)
            .await
            .map_err(crate::error::Error::from)?;
    drop(qtx);
    if let Some((acct_id, ref from_ccy_code, amount_from)) = quote_row {
        verify_account_access(pool, &auth, acct_id).await?;
        if let Some(bus) = &state.command_bus {
            // DOM-02 / TR-22: pre-acceptance available-balance check before 202.
            let from_ccy = Currency::parse(from_ccy_code)?;
            let view = deposits::balance_view(pool, acct_id, from_ccy).await?;
            if view.available < amount_from {
                return Err(crate::error::Error::refused(format!(
                    "insufficient available {} balance for conversion: available {}, required {}",
                    from_ccy, view.available, amount_from
                ))
                .into());
            }
            return state
                .publish_command(
                    bus.as_ref(),
                    &auth.tenant_key,
                    idempotency_key,
                    auth.principal,
                    Some(acct_id),
                    LedgerCommand::ExecuteConversion {
                        quote_id: body.quote_id,
                    },
                )
                .await;
        }
    }
    let res = conversion::execute_conversion(
        pool,
        ExecuteRequest {
            quote_id: body.quote_id,
            idempotency_key,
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
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
struct TransferPayload {
    from_account: Uuid,
    to_account: Uuid,
    amount: Decimal,
    currency: String,
    reference: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
    value_date: NaiveDate,
}

async fn execute_transfer(
    State(state): State<AppState>,
    auth: AuthContext,
    header_key: IdempotencyKey,
    Json(body): Json<TransferPayload>,
) -> Result<Response, ApiError> {
    if let Some(ref r) = body.reference {
        check_max_len("reference", r, MAX_SHORT_TEXT_LEN)?;
    }
    auth.require_role(MONEY_OPS_ROLES, "internal transfer")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, body.from_account).await?;
    verify_account_tenant(state.pool_for(&auth.tenant_key), &auth, body.to_account).await?;
    let idempotency_key = resolve_idempotency_key(&header_key, body.idempotency_key)?;
    let ccy = Currency::parse(&body.currency)?;
    let money = Money::new(body.amount, ccy)?;
    // C-3: derive effective value_date from the authoritative server clock on
    // the public HTTP edge so clients cannot bypass mandate revocations or
    // daily/per-transaction limits by backdating or forward-dating requests.
    let _ = body.value_date;
    let value_date = Utc::now().date_naive();
    if let Some(bus) = &state.command_bus {
        // DOM-02 / TR-22: pre-acceptance balance and limit check before
        // returning 202 Accepted so under-funded or over-limit transfers
        // fail closed at the HTTP edge.
        let pool = state.pool_for(&auth.tenant_key);
        let view = deposits::balance_view(pool, body.from_account, money.currency).await?;
        if view.available < money.amount {
            return Err(crate::error::Error::refused(format!(
                "insufficient available {} balance for transfer: available {}, required {}",
                money.currency, view.available, money.amount
            ))
            .into());
        }
        limits::check_transfer_outflow(
            pool,
            body.from_account,
            body.to_account,
            money.currency,
            money.amount,
            value_date,
        )
        .await?;
        return state
            .publish_command(
                bus.as_ref(),
                &auth.tenant_key,
                idempotency_key,
                auth.principal,
                Some(body.from_account),
                LedgerCommand::ExecuteTransfer {
                    from_account: body.from_account,
                    to_account: body.to_account,
                    amount: money.amount,
                    currency: money.currency.code().to_string(),
                    reference: body.reference,
                    value_date,
                },
            )
            .await;
    }
    let res = transfers::transfer(
        state.pool_for(&auth.tenant_key),
        TransferRequest {
            from_account: body.from_account,
            to_account: body.to_account,
            money,
            reference: body.reference,
            idempotency_key,
            value_date,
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
    )
        .into_response())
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
    auth.require_role(&[Role::OpsApprover, Role::PlatformAdmin], "limit change")?;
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
        state.pool_for(&auth.tenant_key),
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
    auth.require_role(
        &[Role::OpsApprover, Role::PlatformAdmin],
        "fee policy change",
    )?;
    check_max_len("disclosure_text", &body.disclosure_text, MAX_LONG_TEXT_LEN)?;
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
        state.pool_for(&auth.tenant_key),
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
    // H-1: customers must not submit governance change requests.
    auth.require_role(
        &[Role::OpsAgent, Role::OpsApprover, Role::PlatformAdmin],
        "governance change submission",
    )?;
    check_max_len("why", &body.why, MAX_LONG_TEXT_LEN)?;
    check_json_limits("payload", &body.payload)?;
    let id = change_authority::submit_change(
        state.pool_for(&auth.tenant_key),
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
    auth.require_role(
        &[
            Role::OpsApprover,
            Role::ComplianceOfficer,
            Role::PlatformAdmin,
        ],
        "governance approval",
    )?;
    auth.require_step_up("governance approval")?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut rtx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let req_tenant: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM tenant_change_requests WHERE id = $1")
            .bind(request_id)
            .fetch_optional(&mut *rtx)
            .await
            .map_err(crate::error::Error::from)?;
    drop(rtx);
    if let Some(t) = req_tenant
        && t != auth.tenant_key
    {
        // M-2: return 404 to avoid disclosing cross-tenant resource existence.
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "change request {request_id}"
        ))));
    }
    change_authority::approve_change(
        state.pool_for(&auth.tenant_key),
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
    check_max_len("reason", &body.reason, MAX_LONG_TEXT_LEN)?;
    auth.require_role(MONEY_OPS_ROLES, "raising a dispute")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, body.account_id).await?;
    // C-3: customer callers cannot backdate/forward-date dispute SLA clocks.
    let on_date = if auth.role == Role::Customer {
        Utc::now().date_naive()
    } else {
        body.on_date
    };
    let dispute_id = disputes::raise_dispute(
        state.pool_for(&auth.tenant_key),
        RaiseDisputeRequest {
            account_id: body.account_id,
            movement_id: body.movement_id,
            raised_by: auth.principal,
            reason: body.reason,
            on_date,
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
    auth.require_role(MONEY_OPS_ROLES, "filing a reimbursement claim")?;
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, body.account_id).await?;
    // C-3: customer callers cannot backdate/forward-date claim deadline clocks.
    let on_date = if auth.role == Role::Customer {
        Utc::now().date_naive()
    } else {
        body.on_date
    };
    let id = reimbursement::file_claim(
        state.pool_for(&auth.tenant_key),
        FileClaimRequest {
            market: body.market,
            account_id: body.account_id,
            payment_id: body.payment_id,
            amount_claimed: body.amount_claimed,
            vulnerability_indicators: body.vulnerability_indicators,
            raised_by: auth.principal,
            on_date,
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
    auth.require_role(
        &[Role::OpsApprover, Role::PlatformAdmin],
        "reimbursement decision",
    )?;
    auth.require_step_up("reimbursement decision")?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut ctx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let claim_tenant: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM reimbursement_claims WHERE id = $1")
            .bind(claim_id)
            .fetch_optional(&mut *ctx)
            .await
            .map_err(crate::error::Error::from)?;
    drop(ctx);
    if let Some(t) = claim_tenant
        && t != auth.tenant_key
    {
        // M-2: return 404 to avoid disclosing cross-tenant resource existence.
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "claim {claim_id}"
        ))));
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
        state.pool_for(&auth.tenant_key),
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
    auth.require_role(
        &[Role::MigrationAdmin, Role::PlatformAdmin],
        "migration book receipt",
    )?;
    let batch_id = migration::receive_book(
        state.pool_for(&auth.tenant_key),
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
    let mut btx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let batch_tenant: Option<String> =
        sqlx::query_scalar("SELECT tenant FROM migration_batches WHERE id = $1")
            .bind(batch_id)
            .fetch_optional(&mut *btx)
            .await
            .map_err(crate::error::Error::from)?;
    drop(btx);
    let Some(t) = batch_tenant else {
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "migration batch {batch_id}"
        ))));
    };
    if t != auth.tenant_key {
        // M-2: return 404 to avoid disclosing cross-tenant resource existence.
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "migration batch {batch_id}"
        ))));
    }
    Ok(())
}

async fn dry_run_migration_book(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(batch_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::MigrationAdmin, Role::PlatformAdmin],
        "migration dry run",
    )?;
    verify_batch_tenant(state.pool_for(&auth.tenant_key), &auth, batch_id).await?;
    let report = migration::dry_run(state.pool_for(&auth.tenant_key), batch_id).await?;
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
    auth.require_role(
        &[Role::MigrationAdmin, Role::PlatformAdmin],
        "migration commit",
    )?;
    auth.require_step_up("migration commit")?;
    verify_batch_tenant(state.pool_for(&auth.tenant_key), &auth, batch_id).await?;
    let res = migration::commit_batch(state.pool_for(&auth.tenant_key), batch_id, &auth.principal)
        .await?;
    Ok(Json(serde_json::json!({
        "batch_id": res.batch_id,
        "accounts_created": res.accounts_created,
        "openings_committed": res.openings_committed,
    })))
}

// ---------------------------------------------------------------------------
// R11: payment lifecycle & migration staging endpoints
// ---------------------------------------------------------------------------

async fn verify_payment_tenant(
    pool: &PgPool,
    auth: &AuthContext,
    payment_id: Uuid,
) -> Result<(), ApiError> {
    let mut ptx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let account_id: Option<Uuid> =
        sqlx::query_scalar("SELECT account_id FROM payments WHERE id = $1")
            .bind(payment_id)
            .fetch_optional(&mut *ptx)
            .await
            .map_err(crate::error::Error::from)?;
    drop(ptx);
    match account_id {
        Some(acct) => verify_account_tenant(pool, auth, acct).await,
        None => Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "payment {payment_id}"
        )))),
    }
}

#[derive(Debug, Deserialize)]
struct SchemeStatusPayload {
    scheme: String,
    scheme_code: String,
    occurred_at: DateTime<Utc>,
    reason: Option<String>,
}

async fn record_scheme_status(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(payment_id): Path<Uuid>,
    Json(body): Json<SchemeStatusPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::SchemeWebhook, Role::PlatformAdmin],
        "scheme status recording",
    )?;
    verify_payment_tenant(state.pool_for(&auth.tenant_key), &auth, payment_id).await?;
    let view = payments::record_scheme_status(
        state.pool_for(&auth.tenant_key),
        RecordSchemeStatusRequest {
            payment_id,
            scheme: body.scheme,
            scheme_code: body.scheme_code,
            occurred_at: body.occurred_at,
            reason: body.reason,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({
        "payment_id": view.payment_id,
        "state": view.state,
        "expected_by": view.expected_by,
        "completed_at": view.completed_at,
        "failed_at": view.failed_at,
        "failure_reason": view.failure_reason,
    })))
}

async fn get_payment_status(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(payment_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    // H-1: enforce customer account ownership/mandate access on payment reads.
    let pool = state.pool_for(&auth.tenant_key);
    let mut ptx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let account_id: Option<Uuid> =
        sqlx::query_scalar("SELECT account_id FROM payments WHERE id = $1")
            .bind(payment_id)
            .fetch_optional(&mut *ptx)
            .await
            .map_err(crate::error::Error::from)?;
    drop(ptx);
    match account_id {
        Some(acct) => verify_account_access(state.pool_for(&auth.tenant_key), &auth, acct).await?,
        None => {
            return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
                "payment {payment_id}"
            ))));
        }
    }
    let view = payments::payment_status(state.pool_for(&auth.tenant_key), payment_id).await?;
    Ok(Json(serde_json::json!({
        "payment_id": view.payment_id,
        "state": view.state,
        "expected_by": view.expected_by,
        "completed_at": view.completed_at,
        "failed_at": view.failed_at,
        "failure_reason": view.failure_reason,
    })))
}

#[derive(Debug, Deserialize)]
struct PaymentReturnPayload {
    reason: String,
    occurred_at: DateTime<Utc>,
}

async fn record_payment_return(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(payment_id): Path<Uuid>,
    Json(body): Json<PaymentReturnPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::SchemeWebhook, Role::PlatformAdmin],
        "payment return recording",
    )?;
    check_max_len("reason", &body.reason, MAX_LONG_TEXT_LEN)?;
    verify_payment_tenant(state.pool_for(&auth.tenant_key), &auth, payment_id).await?;
    let res = payments::record_payment_return(
        state.pool_for(&auth.tenant_key),
        RecordReturnRequest {
            payment_id,
            reason: body.reason,
            occurred_at: body.occurred_at,
            actor: auth.principal,
        },
    )
    .await?;
    Ok(Json(serde_json::json!({
        "credit_movement_id": res.credit_movement_id,
        "event_id": res.event_id,
        "amount_returned": res.amount_returned,
    })))
}

async fn list_beneficiaries(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    verify_account_access(state.pool_for(&auth.tenant_key), &auth, account_id).await?;
    let list = payments::list_beneficiaries(state.pool_for(&auth.tenant_key), account_id).await?;
    Ok(Json(
        list.into_iter()
            .map(|b| {
                serde_json::json!({
                    "id": b.id,
                    "name": b.name,
                    "currency": b.currency,
                    "first_time": b.first_time,
                })
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
struct StageOpeningPayload {
    source_account_id: String,
    product_code: String,
    legal_owner: Uuid,
    currency: String,
    opening_balance: Decimal,
    opening_accrued: Option<Decimal>,
    accrued_disclosure: Option<String>,
}

async fn stage_migration_opening(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(batch_id): Path<Uuid>,
    Json(body): Json<StageOpeningPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::MigrationAdmin, Role::PlatformAdmin],
        "migration opening staging",
    )?;
    if let Some(ref disc) = body.accrued_disclosure {
        check_max_len("accrued_disclosure", disc, MAX_LONG_TEXT_LEN)?;
    }
    verify_batch_tenant(state.pool_for(&auth.tenant_key), &auth, batch_id).await?;
    migration::stage_account_opening(
        state.pool_for(&auth.tenant_key),
        StageOpeningRequest {
            batch_id,
            source_account_id: body.source_account_id,
            product_code: body.product_code,
            legal_owner: body.legal_owner,
            currency: body.currency,
            opening_balance: body.opening_balance,
            opening_accrued: body.opening_accrued,
            accrued_disclosure: body.accrued_disclosure,
        },
    )
    .await?;
    Ok(Json(
        serde_json::json!({ "batch_id": batch_id, "staged": true }),
    ))
}

#[derive(Debug, Deserialize)]
struct StageControlTotalPayload {
    scope: String,
    source_account_id: Option<String>,
    currency: String,
    amount: Decimal,
}

async fn stage_migration_control_total(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(batch_id): Path<Uuid>,
    Json(body): Json<StageControlTotalPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::MigrationAdmin, Role::PlatformAdmin],
        "migration control total staging",
    )?;
    verify_batch_tenant(state.pool_for(&auth.tenant_key), &auth, batch_id).await?;
    let scope = match body.scope.as_str() {
        "account" => ControlTotalScope::Account,
        "currency" => ControlTotalScope::Currency,
        "accrued" => ControlTotalScope::Accrued,
        other => {
            return Err(crate::error::Error::validation(format!(
                "unknown control total scope '{other}'"
            ))
            .into());
        }
    };
    migration::stage_control_total(
        state.pool_for(&auth.tenant_key),
        StageControlTotalRequest {
            batch_id,
            scope,
            source_account_id: body.source_account_id,
            currency: body.currency,
            amount: body.amount,
            actor: auth.principal,
        },
    )
    .await?;
    Ok(Json(
        serde_json::json!({ "batch_id": batch_id, "staged": true }),
    ))
}

#[derive(Debug, Deserialize)]
struct DeclareExceptionPayload {
    scope: String,
    reason: String,
}

async fn declare_migration_exception(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(batch_id): Path<Uuid>,
    Json(body): Json<DeclareExceptionPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::MigrationAdmin, Role::PlatformAdmin],
        "migration exception declaration",
    )?;
    auth.require_step_up("migration exception declaration")?;
    verify_batch_tenant(state.pool_for(&auth.tenant_key), &auth, batch_id).await?;
    migration::declare_migration_exception(
        state.pool_for(&auth.tenant_key),
        batch_id,
        &body.scope,
        &body.reason,
        &auth.principal,
    )
    .await?;
    Ok(Json(
        serde_json::json!({ "batch_id": batch_id, "declared": true }),
    ))
}
