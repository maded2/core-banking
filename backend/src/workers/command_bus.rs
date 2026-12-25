use std::collections::{HashMap, VecDeque};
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
    if !sig_hex.len().is_multiple_of(2) {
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
    hmac_secret: Option<Vec<u8>>,
    jwt_token: Option<String>,
    streams: Mutex<HashMap<String, WsStream>>,
}

impl PulsarCommandPublisher {
    pub fn from_admin_url(
        admin_url: &str,
        hmac_secret: Option<Vec<u8>>,
        jwt_token: Option<String>,
    ) -> Self {
        Self {
            ws_base: admin_to_ws_base(admin_url),
            hmac_secret,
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
            if let Some(secret) = self.hmac_secret.as_deref()
                && !secret.is_empty()
            {
                properties["signature"] = json!(sign_command_bytes(secret, &payload_bytes));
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
                                        &dlq_topic,
                                        hmac_secret.as_deref(),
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
    hmac_secret: Option<&[u8]>,
) -> Result<()> {
    if let Some(secret) = hmac_secret
        && !secret.is_empty()
    {
        let sig = frame
            .get("properties")
            .and_then(|p| p.get("signature"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::refused("pulsar command frame missing HMAC signature"))?;
        if !verify_command_bytes(secret, payload_bytes, sig) {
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
    hmac_secret: Option<&[u8]>,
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
    if let Some(secret) = hmac_secret
        && !secret.is_empty()
    {
        properties["signature"] = json!(sign_command_bytes(secret, payload_bytes));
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
    dlq_topic: &str,
    hmac_secret: Option<&[u8]>,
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
    if let Err(e) = verify_frame_signature(&frame, &bytes, hmac_secret) {
        tracing::error!(error = %e, "rejected unsigned or tampered pulsar command frame");
        let ack = json!({ "messageId": msg_id }).to_string();
        let _ = ws.send(Message::Text(ack.into())).await;
        return Err(e);
    }
    let env: CommandEnvelope = serde_json::from_slice(&bytes)
        .map_err(|e| Error::validation(format!("invalid command envelope: {e}")))?;

    match execute_command(pool, &env).await {
        Ok(_) => {
            let ack = json!({ "messageId": msg_id }).to_string();
            ws.send(Message::Text(ack.into()))
                .await
                .map_err(|e| Error::refused(format!("pulsar ack failed: {e}")))?;
            Ok(())
        }
        Err(e @ (Error::Db(_) | Error::Migration(_))) => {
            // Transient infrastructure error: NACK for redelivery.
            let nack = json!({ "type": "negativeAcknowledge", "messageId": msg_id }).to_string();
            let _ = ws.send(Message::Text(nack.into())).await;
            Err(e)
        }
        Err(e) => {
            // C-5 / L-4 / M-3: permanent domain error — forward to DLQ on the
            // cached producer, verify its ACK, and only then ACK the original
            // frame so failed commands are never silently lost.
            tracing::error!(
                command_id = %env.command_id,
                tenant_key = %env.tenant_key,
                dlq_topic = %dlq_topic,
                error = %e,
                "permanent command failure; forwarding to DLQ"
            );
            if let Err(dlq_err) = publish_to_dlq(
                dlq_ws_slot,
                ws_base,
                dlq_topic,
                payload_b64,
                &bytes,
                &env,
                &e,
                hmac_secret,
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
