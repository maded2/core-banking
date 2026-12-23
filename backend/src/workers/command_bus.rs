use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::NaiveDate;
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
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
use crate::workers::outbox_relay::{admin_to_ws_base, decode_base64, encode_base64};

/// Default Pulsar topic prefix for per-shard command topics (`DR-21`, `TR-19`).
pub const DEFAULT_COMMAND_TOPIC_PREFIX: &str = "public/default/ledger-commands";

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
    streams: Mutex<HashMap<String, WsStream>>,
}

impl PulsarCommandPublisher {
    pub fn from_admin_url(admin_url: &str) -> Self {
        Self {
            ws_base: admin_to_ws_base(admin_url),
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
            let frame = json!({
                "payload": encode_base64(&payload_bytes),
                "key": partition_key,
                "properties": {
                    "command_id": envelope.command_id.to_string(),
                    "tenant_key": envelope.tenant_key,
                    "idempotency_key": envelope.idempotency_key,
                }
            })
            .to_string();

            let mut streams = self.streams.lock().await;
            if !streams.contains_key(topic) {
                let ws_url = format!("{}/ws/v2/producer/persistent/{topic}", self.ws_base);
                let (ws, _) = connect_async(&ws_url).await.map_err(|e| {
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

/// Execute one [`CommandEnvelope`] against the owning shard's `PgPool`.
///
/// Every money-moving command carries `(tenant_key, idempotency_key)` so
/// at-least-once Pulsar redelivery is absorbed without double effect (`TR-21`).
pub async fn execute_command(pool: &PgPool, env: &CommandEnvelope) -> Result<serde_json::Value> {
    match &env.command {
        LedgerCommand::RegisterTenant { tenant_key, name } => {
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
        LedgerCommand::ReleaseHold { hold_id } => {
            fraud::release_hold(pool, *hold_id, &env.actor).await?;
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
        match connect_async(&ws_url).await {
            Ok((mut ws, _)) => {
                tracing::info!(topic = %topic, subscription = %subscription, "connected shard command consumer");
                loop {
                    tokio::select! {
                        msg = ws.next() => {
                            match msg {
                                Some(Ok(Message::Text(txt))) => {
                                    if let Err(e) = handle_pulsar_message(&pool, &mut ws, &txt).await {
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

async fn handle_pulsar_message(pool: &PgPool, ws: &mut WsStream, raw: &str) -> Result<()> {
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
        Err(e) => {
            let nack = json!({ "type": "negativeAcknowledge", "messageId": msg_id }).to_string();
            let _ = ws.send(Message::Text(nack.into())).await;
            Err(e)
        }
    }
}
