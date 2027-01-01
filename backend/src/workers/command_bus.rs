use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::NaiveDate;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use sqlx::PgPool;
use tokio::sync::{Mutex, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::{Currency, Money};
use crate::service::{
    accounts::{self, OpenAccountRequest},
    conversion::{self, ExecuteRequest},
    deposits::{self, DepositRequest},
    fraud::{self, FreezeRequest},
    lifecycle::{self, CloseAccountRequest},
    payments::{self, SubmitPaymentRequest},
    tenancy,
    transfers::{self, TransferRequest},
};
use crate::workers::outbox_relay::{
    admin_to_ws_base, build_pulsar_ws_request, decode_base64, encode_base64,
};

type HmacSha256 = Hmac<Sha256>;

/// Default Pulsar topic prefix for per-shard command topics (`DR-21`, `TR-19`).
pub const DEFAULT_COMMAND_TOPIC_PREFIX: &str = "public/default/ledger-commands";

/// Minimum length in bytes for `COMMAND_BUS_HMAC_SECRET` (C-5).
pub const MIN_COMMAND_BUS_SECRET_LEN: usize = 32;

/// TR-24: default maximum transient redelivery attempts before a command is
/// moved into `command_dead_letters` and the Pulsar DLQ topic.
pub const DEFAULT_COMMAND_MAX_RETRIES: u32 = 5;

const MAX_TRACKED_RETRY_IDS: usize = 10_000;

/// TR-24: resolve the configured transient retry ceiling from
/// `COMMAND_BUS_MAX_RETRIES` (clamped to `>= 1`, defaulting to `5`).
pub fn command_max_retries() -> u32 {
    std::env::var("COMMAND_BUS_MAX_RETRIES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_COMMAND_MAX_RETRIES)
}

/// C-5: compute hex HMAC-SHA256 signature over serialized `CommandEnvelope` bytes.
pub fn sign_command_bytes(secret: &[u8], payload: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(payload);
    let bytes = mac.finalize().into_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// C-5: verify hex HMAC-SHA256 signature over serialized `CommandEnvelope` bytes.
pub fn verify_command_bytes(secret: &[u8], payload: &[u8], sig_hex: &str) -> bool {
    if !sig_hex.is_ascii() || !sig_hex.len().is_multiple_of(2) {
        return false;
    }
    let Some(sig_bytes) = (0..sig_hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&sig_hex[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()
    else {
        return false;
    };
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(payload);
    mac.verify_slice(&sig_bytes).is_ok()
}

/// C-5 / H-3: require a strong `COMMAND_BUS_HMAC_SECRET` (>= 32 bytes) when the
/// command bus is enabled unless `ALLOW_INSECURE_DEV_AUTH=true`.
pub fn require_command_bus_secret_or_dev(secret: Option<&[u8]>) -> std::result::Result<(), String> {
    let allow_dev = crate::db::allow_insecure_dev_auth();
    if let Some(s) = secret {
        if s.len() >= MIN_COMMAND_BUS_SECRET_LEN {
            return Ok(());
        }
        return Err(format!(
            "COMMAND_BUS_HMAC_SECRET must be at least {MIN_COMMAND_BUS_SECRET_LEN} bytes (got {})",
            s.len()
        ));
    }
    if allow_dev {
        return Ok(());
    }
    Err(format!(
        "COMMAND_BUS_HMAC_SECRET must be set (>= {MIN_COMMAND_BUS_SECRET_LEN} bytes) when ENABLE_COMMAND_BUS=true \
         (or set ALLOW_INSECURE_DEV_AUTH=true for local development only)"
    ))
}

/// C-5: require `wss://` (https) for Pulsar URLs unless `ALLOW_INSECURE_DEV_AUTH=true`.
pub fn require_secure_pulsar_url_or_dev(admin_url: &str) -> std::result::Result<(), String> {
    let allow_dev = crate::db::allow_insecure_dev_auth();
    let lower = admin_url.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("wss://") || allow_dev {
        return Ok(());
    }
    Err(format!(
        "refusing insecure Pulsar URL '{admin_url}': use https:// or wss:// \
         (or set ALLOW_INSECURE_DEV_AUTH=true for local development only)"
    ))
}

const MAX_RETIRED_COMMAND_KEYS: usize = 8;
const MAX_COMMAND_KEY_ID_LEN: usize = 64;

fn validate_command_key_id(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("command bus key_id must not be empty".to_string());
    }
    if trimmed.len() > MAX_COMMAND_KEY_ID_LEN {
        return Err(format!(
            "command bus key_id exceeds maximum length of {MAX_COMMAND_KEY_ID_LEN} bytes"
        ));
    }
    if trimmed
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || b == b'|')
    {
        return Err(
            "command bus key_id must contain printable ASCII without spaces or '|'".to_string(),
        );
    }
    Ok(trimmed.to_string())
}

/// Key ring supporting zero-downtime `COMMAND_BUS_HMAC_SECRET` rotation across
/// Pulsar command producers and shard consumers.
#[derive(Debug, Clone)]
pub struct CommandKeyRing {
    active_key_id: String,
    active_key: Vec<u8>,
    retired_keys: BTreeMap<String, Vec<u8>>,
}

impl CommandKeyRing {
    pub fn single(key_id: impl Into<String>, secret: Vec<u8>) -> Self {
        Self {
            active_key_id: key_id.into(),
            active_key: secret,
            retired_keys: BTreeMap::new(),
        }
    }

    pub fn with_retired(
        active_key_id: impl Into<String>,
        active_key: Vec<u8>,
        retired: BTreeMap<String, Vec<u8>>,
    ) -> std::result::Result<Self, String> {
        let active_id = validate_command_key_id(&active_key_id.into())?;
        let mut cleaned = BTreeMap::new();
        for (k, v) in retired {
            let kid = validate_command_key_id(&k)?;
            if kid != active_id {
                cleaned.insert(kid, v);
            }
        }
        if cleaned.len() > MAX_RETIRED_COMMAND_KEYS {
            return Err(format!(
                "COMMAND_BUS_HMAC_RETIRED_KEYS contains {} keys; maximum allowed is {MAX_RETIRED_COMMAND_KEYS}",
                cleaned.len()
            ));
        }
        Ok(Self {
            active_key_id: active_id,
            active_key,
            retired_keys: cleaned,
        })
    }

    pub fn active_key_id(&self) -> &str {
        &self.active_key_id
    }

    pub fn active_key(&self) -> &[u8] {
        &self.active_key
    }

    pub fn verify(&self, key_id_hint: Option<&str>, payload: &[u8], sig_hex: &str) -> bool {
        if let Some(kid) = key_id_hint {
            if kid == self.active_key_id {
                return verify_command_bytes(&self.active_key, payload, sig_hex);
            }
            return self
                .retired_keys
                .get(kid)
                .is_some_and(|secret| verify_command_bytes(secret, payload, sig_hex));
        }
        if verify_command_bytes(&self.active_key, payload, sig_hex) {
            return true;
        }
        self.retired_keys
            .values()
            .any(|secret| verify_command_bytes(secret, payload, sig_hex))
    }
}

/// Resolve [`CommandKeyRing`] from `COMMAND_BUS_HMAC_SECRET`, optional
/// `COMMAND_BUS_HMAC_KEY_ID` (default `"1"`), and optional
/// `COMMAND_BUS_HMAC_RETIRED_KEYS` JSON map.
pub fn command_keyring_from_env(
    enable_command_bus: bool,
) -> std::result::Result<Option<CommandKeyRing>, String> {
    let allow_dev = crate::db::allow_insecure_dev_auth();
    let secret = std::env::var("COMMAND_BUS_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(String::into_bytes);
    let key_id = std::env::var("COMMAND_BUS_HMAC_KEY_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let retired_json = std::env::var("COMMAND_BUS_HMAC_RETIRED_KEYS")
        .ok()
        .filter(|s| !s.trim().is_empty());
    build_command_keyring(
        enable_command_bus,
        secret,
        key_id.as_deref(),
        retired_json.as_deref(),
        allow_dev,
    )
}

pub fn build_command_keyring(
    enable_command_bus: bool,
    secret: Option<Vec<u8>>,
    key_id: Option<&str>,
    retired_json: Option<&str>,
    allow_dev: bool,
) -> std::result::Result<Option<CommandKeyRing>, String> {
    if enable_command_bus {
        if let Some(ref s) = secret {
            if !allow_dev && s.len() < MIN_COMMAND_BUS_SECRET_LEN {
                return Err(format!(
                    "COMMAND_BUS_HMAC_SECRET must be at least {MIN_COMMAND_BUS_SECRET_LEN} bytes (got {})",
                    s.len()
                ));
            }
        } else if !allow_dev {
            return Err(format!(
                "COMMAND_BUS_HMAC_SECRET must be set (>= {MIN_COMMAND_BUS_SECRET_LEN} bytes) when ENABLE_COMMAND_BUS=true \
                 (or set ALLOW_INSECURE_DEV_AUTH=true for local development only)"
            ));
        }
    }
    let Some(active_secret) = secret.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let active_id = validate_command_key_id(key_id.unwrap_or("1"))?;
    let mut retired = BTreeMap::new();
    if let Some(raw) = retired_json {
        let parsed: BTreeMap<String, String> = serde_json::from_str(raw)
            .map_err(|e| format!("invalid COMMAND_BUS_HMAC_RETIRED_KEYS JSON: {e}"))?;
        for (k, v) in parsed {
            let kid = validate_command_key_id(&k)?;
            if v.is_empty() {
                return Err(format!(
                    "retired command key '{kid}' in COMMAND_BUS_HMAC_RETIRED_KEYS must not be empty"
                ));
            }
            if !allow_dev && v.len() < MIN_COMMAND_BUS_SECRET_LEN {
                return Err(format!(
                    "retired command key '{kid}' is too short ({} bytes); minimum required is {MIN_COMMAND_BUS_SECRET_LEN} bytes",
                    v.len()
                ));
            }
            retired.insert(kid, v.into_bytes());
        }
    }
    CommandKeyRing::with_retired(active_id, active_secret, retired).map(Some)
}

/// Build the per-shard Pulsar command topic name: `{prefix}-{shard_id}`.
pub fn shard_command_topic(prefix: &str, shard_id: &str) -> String {
    let trimmed = prefix.trim_end_matches('/');
    format!("{trimmed}-{shard_id}")
}

/// Command envelope routed via a per-shard Pulsar topic (`DR-21`, `TR-19`, `TR-20`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandEnvelope {
    pub command_id: Uuid,
    pub tenant_key: String,
    pub idempotency_key: String,
    pub actor: String,
    pub account_id: Option<Uuid>,
    pub command: LedgerCommand,
}

impl CommandEnvelope {
    /// Partition key `{tenant_key}:{account_id}` (or `{tenant_key}`) for
    /// per-account ordering inside the shard's command topic.
    pub fn partition_key(&self) -> String {
        match self.account_id {
            Some(id) => format!("{}:{}", self.tenant_key, id),
            None => self.tenant_key.clone(),
        }
    }
}

/// Money-moving and lifecycle commands accepted at the REST edge and processed
/// asynchronously by each shard's event-driven consumer (`DR-21`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LedgerCommand {
    RegisterTenant {
        tenant_key: String,
        name: String,
    },
    OpenAccount {
        product_code: String,
        legal_owner: Uuid,
        beneficial_owners: Vec<Uuid>,
        initial_amount: Option<Decimal>,
        initial_currency: Option<String>,
        opened_on: NaiveDate,
    },
    RecordDeposit {
        account_id: Uuid,
        amount: Decimal,
        currency: String,
        channel: String,
        counterparty: Option<String>,
        value_date: NaiveDate,
        booking_date: NaiveDate,
        source_of_funds: Option<String>,
    },
    ExecuteTransfer {
        from_account: Uuid,
        to_account: Uuid,
        amount: Decimal,
        currency: String,
        reference: Option<String>,
        value_date: NaiveDate,
    },
    SubmitPayment {
        account_id: Uuid,
        beneficiary_id: Uuid,
        currency: String,
        amount: Decimal,
        reference: Option<String>,
        instant_requested: bool,
        accept_post_funding: bool,
    },
    CloseAccount {
        account_id: Uuid,
        residual_account: Option<Uuid>,
        on_date: NaiveDate,
    },
    FreezeAccount {
        account_id: Uuid,
        reason: String,
        scope: String,
        duration_hours: i64,
    },
    ReleaseHold {
        account_id: Uuid,
        hold_id: Uuid,
    },
    /// TR-22: FX conversion execution routed via the shard command bus.
    ExecuteConversion {
        quote_id: Uuid,
    },
}

impl LedgerCommand {
    /// Stable snake_case command type identifier for `command_dead_letters` (TR-24).
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::RegisterTenant { .. } => "register_tenant",
            Self::OpenAccount { .. } => "open_account",
            Self::RecordDeposit { .. } => "record_deposit",
            Self::ExecuteTransfer { .. } => "execute_transfer",
            Self::SubmitPayment { .. } => "submit_payment",
            Self::CloseAccount { .. } => "close_account",
            Self::FreezeAccount { .. } => "freeze_account",
            Self::ReleaseHold { .. } => "release_hold",
            Self::ExecuteConversion { .. } => "execute_conversion",
        }
    }
}

/// TR-24: persist a failed command into the PostgreSQL `command_dead_letters`
/// queue (scoped to the command's tenant) and record an audit log entry so
/// operators can inspect queue depth, age, ownership, and resolution status.
pub async fn record_dead_letter(
    pool: &PgPool,
    env: &CommandEnvelope,
    topic: &str,
    error_reason: &str,
    retry_count: i32,
) -> Result<Uuid> {
    let id = Uuid::now_v7();
    let payload = serde_json::to_value(env)
        .map_err(|e| Error::validation(format!("serialize dead letter payload: {e}")))?;
    let mut tx = crate::db::begin_tenant_tx(pool, &env.tenant_key).await?;
    sqlx::query(
        "INSERT INTO command_dead_letters \
             (id, tenant_key, topic, command_id, idempotency_key, command_type, \
              account_id, payload, error_reason, retry_count, status) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'open') \
         ON CONFLICT (tenant_key, command_id) DO UPDATE SET \
             error_reason = EXCLUDED.error_reason, \
             retry_count = GREATEST(command_dead_letters.retry_count, EXCLUDED.retry_count), \
             updated_at = now()",
    )
    .bind(id)
    .bind(&env.tenant_key)
    .bind(topic)
    .bind(env.command_id)
    .bind(&env.idempotency_key)
    .bind(env.command.kind_name())
    .bind(env.account_id)
    .bind(payload)
    .bind(error_reason)
    .bind(retry_count)
    .execute(&mut *tx)
    .await?;

    let persisted_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM command_dead_letters WHERE tenant_key = $1 AND command_id = $2",
    )
    .bind(&env.tenant_key)
    .bind(env.command_id)
    .fetch_one(&mut *tx)
    .await?;

    crate::service::audit::record(
        &mut *tx,
        "command-bus-worker",
        "command_dead_lettered",
        "command_dead_letter",
        &persisted_id.to_string(),
        env.account_id,
        Some(&env.tenant_key),
        json!({
            "command_id": env.command_id.to_string(),
            "command_type": env.command.kind_name(),
            "topic": topic,
            "retry_count": retry_count,
            "error_reason": error_reason,
        }),
        Some(error_reason),
    )
    .await?;

    tx.commit().await?;
    Ok(persisted_id)
}

/// Async command bus contract used by the REST edge to route commands to
/// per-shard Pulsar topics (`DR-21`, `TR-19`).
pub trait AsyncCommandPublisher: Send + Sync {
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        partition_key: &'a str,
        envelope: &'a CommandEnvelope,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Pulsar WebSocket producer publishing commands to per-shard topics.
pub struct PulsarCommandPublisher {
    ws_base: String,
    keyring: Option<CommandKeyRing>,
    jwt_token: Option<String>,
    streams: Mutex<HashMap<String, WsStream>>,
}

impl PulsarCommandPublisher {
    pub fn from_admin_url(
        admin_url: &str,
        hmac_secret: Option<Vec<u8>>,
        jwt_token: Option<String>,
    ) -> Self {
        let keyring = hmac_secret
            .filter(|s| !s.is_empty())
            .map(|s| CommandKeyRing::single("1", s));
        Self::from_admin_url_with_keyring(admin_url, keyring, jwt_token)
    }

    pub fn from_admin_url_with_keyring(
        admin_url: &str,
        keyring: Option<CommandKeyRing>,
        jwt_token: Option<String>,
    ) -> Self {
        Self {
            ws_base: admin_to_ws_base(admin_url),
            keyring,
            jwt_token,
            streams: Mutex::new(HashMap::new()),
        }
    }
}

impl AsyncCommandPublisher for PulsarCommandPublisher {
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        partition_key: &'a str,
        envelope: &'a CommandEnvelope,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let payload_bytes = serde_json::to_vec(envelope)
                .map_err(|e| Error::validation(format!("command serialize failed: {e}")))?;
            let mut properties = json!({
                "command_id": envelope.command_id.to_string(),
                "tenant_key": envelope.tenant_key,
                "idempotency_key": envelope.idempotency_key,
            });
            if let Some(ref ring) = self.keyring {
                properties["key_id"] = json!(ring.active_key_id());
                properties["signature"] = json!(sign_command_bytes(ring.active_key(), &payload_bytes));
            }
            let frame = json!({
                "payload": encode_base64(&payload_bytes),
                "key": partition_key,
                "properties": properties
            })
            .to_string();

            let mut streams = self.streams.lock().await;
            if !streams.contains_key(topic) {
                let ws_url = format!("{}/ws/v2/producer/persistent/{topic}", self.ws_base);
                let req = build_pulsar_ws_request(&ws_url, self.jwt_token.as_deref())?;
                let (ws, _) = connect_async(req).await.map_err(|e| {
                    Error::refused(format!("pulsar command producer connect failed: {e}"))
                })?;
                streams.insert(topic.to_string(), ws);
            }

            let ws = streams.get_mut(topic).expect("inserted above");
            if let Err(e) = ws.send(Message::Text(frame.into())).await {
                streams.remove(topic);
                return Err(Error::refused(format!("pulsar command send failed: {e}")));
            }
            match ws.next().await {
                Some(Ok(Message::Text(ack))) => {
                    let v: serde_json::Value = serde_json::from_str(&ack).unwrap_or_default();
                    if v.get("result").and_then(|r| r.as_str()) == Some("ok") {
                        Ok(())
                    } else {
                        streams.remove(topic);
                        Err(Error::refused(format!("pulsar command nack: {ack}")))
                    }
                }
                other => {
                    streams.remove(topic);
                    Err(Error::refused(format!(
                        "pulsar command ack failed: {other:?}"
                    )))
                }
            }
        })
    }
}

/// In-memory per-topic command bus for deterministic tests without a live broker.
#[derive(Default)]
pub struct InMemoryCommandBus {
    topics: Mutex<HashMap<String, VecDeque<(String, CommandEnvelope)>>>,
}

impl InMemoryCommandBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drain all queued commands for `topic` and execute them against `pool`.
    pub async fn drain_topic(&self, topic: &str, pool: &PgPool) -> Result<usize> {
        let mut items = Vec::new();
        {
            let mut guard = self.topics.lock().await;
            if let Some(q) = guard.get_mut(topic) {
                while let Some(item) = q.pop_front() {
                    items.push(item);
                }
            }
        }
        let count = items.len();
        for (_key, env) in items {
            execute_command(pool, &env).await?;
        }
        Ok(count)
    }

    /// Return the number of queued commands currently waiting on `topic`.
    pub async fn topic_len(&self, topic: &str) -> usize {
        let guard = self.topics.lock().await;
        guard.get(topic).map_or(0, VecDeque::len)
    }
}

impl AsyncCommandPublisher for InMemoryCommandBus {
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        partition_key: &'a str,
        envelope: &'a CommandEnvelope,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let mut guard = self.topics.lock().await;
            guard
                .entry(topic.to_string())
                .or_default()
                .push_back((partition_key.to_string(), envelope.clone()));
            Ok(())
        })
    }
}

async fn verify_envelope_account_tenant(
    pool: &PgPool,
    tenant_key: &str,
    account_id: Uuid,
) -> Result<()> {
    let owner = tenancy::tenant_of_account(pool, account_id).await?;
    if owner != tenant_key {
        return Err(Error::NotFound(format!("account {account_id}")));
    }
    Ok(())
}

/// Execute one [`CommandEnvelope`] against the owning shard's `PgPool`.
///
/// Every money-moving command carries `(tenant_key, idempotency_key)` so
/// at-least-once Pulsar redelivery is absorbed without double effect (`TR-21`).
/// C-5: re-verifies tenant ownership on every account-scoped command.
pub async fn execute_command(pool: &PgPool, env: &CommandEnvelope) -> Result<serde_json::Value> {
    crate::db::with_tenant_scope(
        env.tenant_key.clone(),
        execute_command_inner(pool, env),
    )
    .await
}

async fn execute_command_inner(pool: &PgPool, env: &CommandEnvelope) -> Result<serde_json::Value> {
    match &env.command {
        LedgerCommand::RegisterTenant { tenant_key, name } => {
            if tenant_key != &env.tenant_key {
                return Err(Error::refused(
                    "command envelope tenant_key does not match RegisterTenant target",
                ));
            }
            tenancy::register_tenant(pool, tenant_key, name, &env.actor).await?;
            Ok(json!({ "tenant_key": tenant_key, "status": "active" }))
        }
        LedgerCommand::OpenAccount {
            product_code,
            legal_owner,
            beneficial_owners,
            initial_amount,
            initial_currency,
            opened_on,
        } => {
            let initial_funding = match (initial_amount, initial_currency) {
                (Some(amt), Some(ccy)) => Some(Money::new(*amt, Currency::parse(ccy)?)?),
                _ => None,
            };
            let opened = accounts::open_account_in_tenant(
                pool,
                &env.tenant_key,
                OpenAccountRequest {
                    product_code: product_code.clone(),
                    legal_owner: *legal_owner,
                    beneficial_owners: beneficial_owners.clone(),
                    initial_funding,
                    opened_on: *opened_on,
                    actor: env.actor.clone(),
                },
            )
            .await?;
            Ok(json!({
                "account_id": opened.account.id,
                "identifier": opened.identifier,
            }))
        }
        LedgerCommand::RecordDeposit {
            account_id,
            amount,
            currency,
            channel,
            counterparty,
            value_date,
            booking_date,
            source_of_funds,
        } => {
            verify_envelope_account_tenant(pool, &env.tenant_key, *account_id).await?;
            let money = Money::new(*amount, Currency::parse(currency)?)?;
            let mv = deposits::deposit(
                pool,
                DepositRequest {
                    account_id: *account_id,
                    money,
                    channel: channel.clone(),
                    counterparty: counterparty.clone(),
                    value_date: *value_date,
                    booking_date: *booking_date,
                    source_of_funds: source_of_funds.clone(),
                    idempotency_key: env.idempotency_key.clone(),
                    actor: env.actor.clone(),
                },
            )
            .await?;
            Ok(json!({ "movement_id": mv.id }))
        }
        LedgerCommand::ExecuteTransfer {
            from_account,
            to_account,
            amount,
            currency,
            reference,
            value_date,
        } => {
            verify_envelope_account_tenant(pool, &env.tenant_key, *from_account).await?;
            verify_envelope_account_tenant(pool, &env.tenant_key, *to_account).await?;
            let money = Money::new(*amount, Currency::parse(currency)?)?;
            let res = transfers::transfer(
                pool,
                TransferRequest {
                    from_account: *from_account,
                    to_account: *to_account,
                    money,
                    reference: reference.clone(),
                    idempotency_key: env.idempotency_key.clone(),
                    value_date: *value_date,
                    actor: env.actor.clone(),
                },
            )
            .await?;
            Ok(json!({
                "debit_movement_id": res.debit_movement_id,
                "credit_movement_id": res.credit_movement_id,
                "duplicated": res.duplicated,
            }))
        }
        LedgerCommand::SubmitPayment {
            account_id,
            beneficiary_id,
            currency,
            amount,
            reference,
            instant_requested,
            accept_post_funding,
        } => {
            verify_envelope_account_tenant(pool, &env.tenant_key, *account_id).await?;
            let res = payments::submit_payment(
                pool,
                SubmitPaymentRequest {
                    account_id: *account_id,
                    beneficiary_id: *beneficiary_id,
                    currency: currency.clone(),
                    amount: *amount,
                    reference: reference.clone(),
                    instant_requested: *instant_requested,
                    accept_post_funding: *accept_post_funding,
                    idempotency_key: env.idempotency_key.clone(),
                    actor: env.actor.clone(),
                },
            )
            .await?;
            Ok(json!({
                "payment_id": res.payment_id,
                "status": res.status,
                "duplicated": res.duplicated,
            }))
        }
        LedgerCommand::CloseAccount {
            account_id,
            residual_account,
            on_date,
        } => {
            verify_envelope_account_tenant(pool, &env.tenant_key, *account_id).await?;
            if let Some(residual) = residual_account {
                verify_envelope_account_tenant(pool, &env.tenant_key, *residual).await?;
            }
            let res = lifecycle::close_account(
                pool,
                CloseAccountRequest {
                    account_id: *account_id,
                    residual_account: *residual_account,
                    actor: env.actor.clone(),
                    on_date: *on_date,
                },
            )
            .await?;
            Ok(json!({
                "account_id": res.account_id,
                "holds_released": res.holds_released,
                "pending_payments_failed": res.pending_payments_failed,
                "schedules_cancelled": res.schedules_cancelled,
            }))
        }
        LedgerCommand::FreezeAccount {
            account_id,
            reason,
            scope,
            duration_hours,
        } => {
            verify_envelope_account_tenant(pool, &env.tenant_key, *account_id).await?;
            let id = fraud::freeze_account(
                pool,
                FreezeRequest {
                    account_id: *account_id,
                    reason: reason.clone(),
                    scope: scope.clone(),
                    duration_hours: *duration_hours,
                    actor: env.actor.clone(),
                },
            )
            .await?;
            Ok(json!({ "freeze_id": id }))
        }
        LedgerCommand::ReleaseHold {
            account_id,
            hold_id,
        } => {
            verify_envelope_account_tenant(pool, &env.tenant_key, *account_id).await?;
            fraud::release_hold_for_account(pool, *account_id, *hold_id, &env.actor).await?;
            Ok(json!({ "hold_id": hold_id, "released": true }))
        }
        LedgerCommand::ExecuteConversion { quote_id } => {
            let mut qtx = crate::db::begin_tenant_tx(pool, &env.tenant_key).await?;
            let quote_account: Option<Uuid> =
                sqlx::query_scalar("SELECT account_id FROM fx_quotes WHERE id = $1")
                    .bind(*quote_id)
                    .fetch_optional(&mut *qtx)
                    .await?;
            drop(qtx);
            if let Some(acct_id) = quote_account {
                verify_envelope_account_tenant(pool, &env.tenant_key, acct_id).await?;
            }
            let res = conversion::execute_conversion(
                pool,
                ExecuteRequest {
                    quote_id: *quote_id,
                    idempotency_key: env.idempotency_key.clone(),
                    actor: env.actor.clone(),
                },
            )
            .await?;
            Ok(json!({
                "debit_movement_id": res.debit_movement_id,
                "credit_movement_id": res.credit_movement_id,
                "amount_from": res.amount_from,
                "amount_to": res.amount_to,
                "duplicated": res.duplicated,
            }))
        }
    }
}

/// Per-shard Pulsar WebSocket consumer loop (`DR-21`, `TR-19`).
///
/// Subscribes to `topic` with `Key_Shared` so messages sharing `{tenant_key}:{account_id}`
/// remain ordered per account while executing exclusively against this shard's `PgPool`.
pub async fn run_command_consumer(
    pool: PgPool,
    admin_url: String,
    topic: String,
    subscription: String,
    hmac_secret: Option<Vec<u8>>,
    jwt_token: Option<String>,
    shutdown: watch::Receiver<bool>,
) {
    let keyring = hmac_secret
        .filter(|s| !s.is_empty())
        .map(|s| CommandKeyRing::single("1", s));
    run_command_consumer_with_keyring(
        pool,
        admin_url,
        topic,
        subscription,
        keyring,
        jwt_token,
        shutdown,
    )
    .await;
}

/// Key-ring-aware variant of [`run_command_consumer`] supporting zero-downtime
/// `COMMAND_BUS_HMAC_SECRET` rotation.
pub async fn run_command_consumer_with_keyring(
    pool: PgPool,
    admin_url: String,
    topic: String,
    subscription: String,
    keyring: Option<CommandKeyRing>,
    jwt_token: Option<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    let ws_base = admin_to_ws_base(&admin_url);
    let ws_url = format!(
        "{ws_base}/ws/v2/consumer/persistent/{topic}/{subscription}?subscriptionType=Key_Shared"
    );

    loop {
        if *shutdown.borrow() {
            break;
        }
        let req = match build_pulsar_ws_request(&ws_url, jwt_token.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(topic = %topic, error = %e, "invalid pulsar consumer request");
                return;
            }
        };
        match connect_async(req).await {
            Ok((mut ws, _)) => {
                tracing::info!(topic = %topic, subscription = %subscription, "connected shard command consumer");
                let dlq_topic = format!("{topic}-dlq");
                let max_retries = command_max_retries();
                let mut retry_counts: HashMap<String, u32> = HashMap::new();
                let mut dlq_ws: Option<WsStream> = None;
                loop {
                    tokio::select! {
                        msg = ws.next() => {
                            match msg {
                                Some(Ok(Message::Text(txt))) => {
                                    if let Err(e) = handle_pulsar_message(
                                        &pool,
                                        &mut ws,
                                        &mut dlq_ws,
                                        &txt,
                                        &ws_base,
                                        &topic,
                                        &dlq_topic,
                                        max_retries,
                                        &mut retry_counts,
                                        keyring.as_ref(),
                                        jwt_token.as_deref(),
                                    )
                                    .await
                                    {
                                        tracing::warn!(topic = %topic, error = %e, "command consumer message error");
                                    }
                                }
                                Some(Ok(_)) => {}
                                Some(Err(e)) => {
                                    tracing::warn!(topic = %topic, error = %e, "command consumer websocket error");
                                    break;
                                }
                                None => break,
                            }
                        }
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                return;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(topic = %topic, error = %e, "command consumer connect failed; retrying");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

fn verify_frame_signature(
    frame: &serde_json::Value,
    payload_bytes: &[u8],
    keyring: Option<&CommandKeyRing>,
) -> Result<()> {
    if let Some(ring) = keyring {
        let props = frame.get("properties");
        let sig = props
            .and_then(|p| p.get("signature"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::refused("pulsar command frame missing HMAC signature"))?;
        let key_id_hint = props.and_then(|p| p.get("key_id")).and_then(|v| v.as_str());
        if !ring.verify(key_id_hint, payload_bytes, sig) {
            return Err(Error::refused("invalid pulsar command HMAC signature"));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn publish_to_dlq(
    dlq_ws_slot: &mut Option<WsStream>,
    ws_base: &str,
    dlq_topic: &str,
    payload_b64: &str,
    payload_bytes: &[u8],
    env: &CommandEnvelope,
    err: &Error,
    keyring: Option<&CommandKeyRing>,
    jwt_token: Option<&str>,
) -> Result<()> {
    if dlq_ws_slot.is_none() {
        let ws_url = format!("{ws_base}/ws/v2/producer/persistent/{dlq_topic}");
        let req = build_pulsar_ws_request(&ws_url, jwt_token)?;
        let (ws, _) = connect_async(req)
            .await
            .map_err(|e| Error::refused(format!("pulsar DLQ producer connect failed: {e}")))?;
        *dlq_ws_slot = Some(ws);
    }

    let mut properties = json!({
        "command_id": env.command_id.to_string(),
        "tenant_key": env.tenant_key,
        "idempotency_key": env.idempotency_key,
        "error": err.to_string(),
    });
    if let Some(ring) = keyring {
        properties["key_id"] = json!(ring.active_key_id());
        properties["signature"] = json!(sign_command_bytes(ring.active_key(), payload_bytes));
    }

    let frame = json!({
        "payload": payload_b64,
        "key": env.partition_key(),
        "properties": properties,
    })
    .to_string();

    let dlq_ws = dlq_ws_slot.as_mut().expect("connected above");
    if let Err(e) = dlq_ws.send(Message::Text(frame.into())).await {
        *dlq_ws_slot = None;
        return Err(Error::refused(format!("pulsar DLQ send failed: {e}")));
    }
    match dlq_ws.next().await {
        Some(Ok(Message::Text(ack))) => {
            let v: serde_json::Value = serde_json::from_str(&ack).unwrap_or_default();
            if v.get("result").and_then(|r| r.as_str()) == Some("ok") {
                Ok(())
            } else {
                *dlq_ws_slot = None;
                Err(Error::refused(format!("pulsar DLQ nack: {ack}")))
            }
        }
        other => {
            *dlq_ws_slot = None;
            Err(Error::refused(format!("pulsar DLQ ack failed: {other:?}")))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_pulsar_message(
    pool: &PgPool,
    ws: &mut WsStream,
    dlq_ws_slot: &mut Option<WsStream>,
    raw: &str,
    ws_base: &str,
    source_topic: &str,
    dlq_topic: &str,
    max_retries: u32,
    retry_counts: &mut HashMap<String, u32>,
    keyring: Option<&CommandKeyRing>,
    jwt_token: Option<&str>,
) -> Result<()> {
    let frame: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| Error::validation(format!("invalid pulsar consumer frame: {e}")))?;
    let msg_id = frame
        .get("messageId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::validation("pulsar frame missing messageId"))?;
    let payload_b64 = frame
        .get("payload")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::validation("pulsar frame missing payload"))?;

    let bytes = decode_base64(payload_b64)?;
    if let Err(e) = verify_frame_signature(&frame, &bytes, keyring) {
        tracing::error!(error = %e, "rejected unsigned or tampered pulsar command frame");
        let ack = json!({ "messageId": msg_id }).to_string();
        let _ = ws.send(Message::Text(ack.into())).await;
        return Err(e);
    }
    let env: CommandEnvelope = serde_json::from_slice(&bytes)
        .map_err(|e| Error::validation(format!("invalid command envelope: {e}")))?;

    match execute_command(pool, &env).await {
        Ok(_) => {
            retry_counts.remove(msg_id);
            let ack = json!({ "messageId": msg_id }).to_string();
            ws.send(Message::Text(ack.into()))
                .await
                .map_err(|e| Error::refused(format!("pulsar ack failed: {e}")))?;
            Ok(())
        }
        Err(e @ (Error::Db(_) | Error::Migration(_))) => {
            if retry_counts.len() >= MAX_TRACKED_RETRY_IDS {
                retry_counts.clear();
            }
            let attempts = {
                let entry = retry_counts.entry(msg_id.to_string()).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            if attempts < max_retries {
                // Transient infrastructure error within retry budget: NACK for redelivery.
                let nack =
                    json!({ "type": "negativeAcknowledge", "messageId": msg_id }).to_string();
                let _ = ws.send(Message::Text(nack.into())).await;
                return Err(e);
            }
            // TR-24: retry ceiling reached — dead-letter to DB + Pulsar DLQ and ACK.
            retry_counts.remove(msg_id);
            tracing::error!(
                command_id = %env.command_id,
                tenant_key = %env.tenant_key,
                attempts = attempts,
                dlq_topic = %dlq_topic,
                error = %e,
                "transient command exceeded retry limit; forwarding to DLQ"
            );
            if let Err(db_err) =
                record_dead_letter(pool, &env, source_topic, &e.to_string(), attempts as i32).await
            {
                tracing::warn!(command_id = %env.command_id, error = %db_err, "failed to record dead letter in DB");
            }
            if let Err(dlq_err) = publish_to_dlq(
                dlq_ws_slot,
                ws_base,
                dlq_topic,
                payload_b64,
                &bytes,
                &env,
                &e,
                keyring,
                jwt_token,
            )
            .await
            {
                let nack =
                    json!({ "type": "negativeAcknowledge", "messageId": msg_id }).to_string();
                let _ = ws.send(Message::Text(nack.into())).await;
                return Err(dlq_err);
            }
            let ack = json!({ "messageId": msg_id }).to_string();
            let _ = ws.send(Message::Text(ack.into())).await;
            Err(e)
        }
        Err(e) => {
            // C-5 / L-4 / M-3 / TR-24: permanent domain error — persist into
            // `command_dead_letters`, forward to Pulsar DLQ, verify ACK, then ACK source.
            retry_counts.remove(msg_id);
            tracing::error!(
                command_id = %env.command_id,
                tenant_key = %env.tenant_key,
                dlq_topic = %dlq_topic,
                error = %e,
                "permanent command failure; forwarding to DLQ"
            );
            if let Err(db_err) =
                record_dead_letter(pool, &env, source_topic, &e.to_string(), 0).await
            {
                tracing::warn!(command_id = %env.command_id, error = %db_err, "failed to record dead letter in DB");
            }
            if let Err(dlq_err) = publish_to_dlq(
                dlq_ws_slot,
                ws_base,
                dlq_topic,
                payload_b64,
                &bytes,
                &env,
                &e,
                keyring,
                jwt_token,
            )
            .await
            {
                tracing::error!(
                    command_id = %env.command_id,
                    dlq_topic = %dlq_topic,
                    error = %dlq_err,
                    "DLQ publish failed; negative-acknowledging source command for retry"
                );
                let nack =
                    json!({ "type": "negativeAcknowledge", "messageId": msg_id }).to_string();
                let _ = ws.send(Message::Text(nack.into())).await;
                return Err(dlq_err);
            }
            let ack = json!({ "messageId": msg_id }).to_string();
            let _ = ws.send(Message::Text(ack.into())).await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_hmac_sign_and_verify_detects_tampering_and_bad_hex() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let payload = br#"{"command":"ping"}"#;
        let sig = sign_command_bytes(secret, payload);
        assert!(verify_command_bytes(secret, payload, &sig));
        assert!(!verify_command_bytes(secret, b"tampered", &sig));
        assert!(!verify_command_bytes(secret, payload, "abc")); // odd hex length
        assert!(!verify_command_bytes(secret, payload, "zzzz")); // invalid hex
    }

    #[test]
    fn shard_command_topic_trims_trailing_slash() {
        assert_eq!(
            shard_command_topic("public/default/ledger-commands/", "shard-0"),
            "public/default/ledger-commands-shard-0"
        );
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn verify_command_key_id_validation_rejects_empty_and_delimiters() {
        assert!(validate_command_key_id("").is_err());
        assert!(validate_command_key_id("   ").is_err());
        assert!(validate_command_key_id("k1|k2").is_err());
        assert!(validate_command_key_id("k1\n").is_err());
        assert!(validate_command_key_id("k1 k2").is_err());
        assert!(validate_command_key_id("k-2027-01").is_ok());
    }
}
