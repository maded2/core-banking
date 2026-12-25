use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::watch;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::error::{Error, Result};
use crate::service::outbox::OutboxEvent;

/// Async publisher contract for the outbox relay (TR-06, TR-09).
pub trait AsyncEventPublisher: Send {
    fn publish<'a>(
        &'a mut self,
        event: &'a OutboxEvent,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

/// Pulsar WebSocket producer relay (`TR-06`, `TR-09`).
///
/// Keyed by `{tenant_key}:{account_id}` so per-account ordering survives
/// partitioned topics, with `event_id` attached for GL consumer deduplication.
pub struct PulsarEventPublisher {
    ws_url: String,
    jwt_token: Option<String>,
    stream: Option<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
}

impl PulsarEventPublisher {
    /// Build from `PULSAR_ADMIN_URL` (e.g. `http://localhost:8080`), topic
    /// (e.g. `public/default/ledger-events`), and optional pre-validated JWT.
    pub fn from_admin_url(admin_url: &str, topic: &str, jwt_token: Option<String>) -> Self {
        let ws_base = admin_to_ws_base(admin_url);
        Self {
            ws_url: format!("{ws_base}/ws/v2/producer/persistent/{topic}"),
            jwt_token,
            stream: None,
        }
    }

    async fn ensure_connected(&mut self) -> Result<()> {
        if self.stream.is_none() {
            let req = build_pulsar_ws_request(&self.ws_url, self.jwt_token.as_deref())?;
            let (ws, _) = connect_async(req)
                .await
                .map_err(|e| Error::refused(format!("pulsar websocket connect failed: {e}")))?;
            self.stream = Some(ws);
        }
        Ok(())
    }
}

impl AsyncEventPublisher for PulsarEventPublisher {
    fn publish<'a>(
        &'a mut self,
        event: &'a OutboxEvent,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.ensure_connected().await?;
            let payload_bytes = serde_json::to_vec(&json!({
                "event_id": event.event_id,
                "tenant_key": event.tenant_key,
                "account_id": event.account_id,
                "currency": event.currency,
                "event_type": event.event_type,
                "schema_version": event.schema_version,
                "payload": event.payload,
            }))
            .map_err(|e| Error::validation(format!("outbox serialize failed: {e}")))?;

            let partition_key = format!("{}:{}", event.tenant_key, event.account_id);
            let frame = json!({
                "payload": encode_base64(&payload_bytes),
                "key": partition_key,
                "sequenceId": event.seq,
                "properties": {
                    "event_id": event.event_id.to_string(),
                    "event_type": event.event_type,
                    "schema_version": event.schema_version.to_string(),
                }
            });

            let ws = self.stream.as_mut().expect("connected above");
            if let Err(e) = ws.send(Message::Text(frame.to_string().into())).await {
                self.stream = None;
                return Err(Error::refused(format!("pulsar send failed: {e}")));
            }
            match ws.next().await {
                Some(Ok(Message::Text(ack))) => {
                    let v: serde_json::Value = serde_json::from_str(&ack).unwrap_or_default();
                    if v.get("result").and_then(|r| r.as_str()) == Some("ok") {
                        Ok(())
                    } else {
                        self.stream = None;
                        Err(Error::refused(format!("pulsar nack: {ack}")))
                    }
                }
                other => {
                    self.stream = None;
                    Err(Error::refused(format!("pulsar ack failed: {other:?}")))
                }
            }
        })
    }
}

type OutboxRow = (
    i64,
    uuid::Uuid,
    String,
    uuid::Uuid,
    Option<String>,
    String,
    i32,
    String,
);

/// Drain up to `limit` unpublished outbox rows in `seq` order.
pub async fn drain_outbox_once<P: AsyncEventPublisher>(
    pool: &PgPool,
    publisher: &mut P,
    limit: i64,
) -> Result<usize> {
    let mut tx = pool.begin().await?;
    let rows: Vec<OutboxRow> = sqlx::query_as(
        "SELECT seq, event_id, tenant_key, account_id, currency, event_type, \
         schema_version, payload::text \
         FROM event_outbox WHERE published_at IS NULL ORDER BY seq LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;

    let mut seqs = Vec::with_capacity(rows.len());
    for (
        seq,
        event_id,
        tenant_key,
        account_id,
        currency,
        event_type,
        schema_version,
        payload_text,
    ) in rows
    {
        let payload: serde_json::Value = serde_json::from_str(&payload_text)
            .map_err(|e| Error::validation(format!("corrupt outbox payload seq {seq}: {e}")))?;
        let event = OutboxEvent {
            seq,
            event_id,
            tenant_key,
            account_id,
            currency,
            event_type,
            schema_version,
            payload,
        };
        if let Err(e) = publisher.publish(&event).await {
            // R2: rows published before this failure must not be offered
            // again — flush the prefix so the next pass resumes at the
            // failed row, preserving per-account seq order (TR-09).
            if !seqs.is_empty() {
                let flush =
                    sqlx::query("UPDATE event_outbox SET published_at = now() WHERE seq = ANY($1)")
                        .bind(&seqs)
                        .execute(&mut *tx)
                        .await;
                if let Err(flush_err) = flush {
                    tracing::warn!(
                        error = %flush_err,
                        prefix = seqs.len(),
                        "outbox prefix flush failed; rows will be re-offered"
                    );
                    return Err(e);
                }
                if let Err(commit_err) = tx.commit().await {
                    tracing::warn!(
                        error = %commit_err,
                        "outbox prefix commit failed; rows will be re-offered"
                    );
                    return Err(e);
                }
            }
            return Err(e);
        }
        seqs.push(event.seq);
    }
    if !seqs.is_empty() {
        sqlx::query("UPDATE event_outbox SET published_at = now() WHERE seq = ANY($1)")
            .bind(&seqs)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(seqs.len())
}

/// Continuously drain `event_outbox` until `shutdown` signals `true`.
///
/// P2-1: adds deterministic small jitter derived from the process id when idle
/// so multiple pods polling the same shard do not thundering-herd the head of
/// `event_outbox` on the exact same tick.
pub async fn run_outbox_relay<P: AsyncEventPublisher>(
    pool: PgPool,
    mut publisher: P,
    poll_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let jitter_ms = u64::from(std::process::id() % 200);
    let mut consecutive_errors: u32 = 0;
    loop {
        if *shutdown.borrow() {
            break;
        }
        match drain_outbox_once(&pool, &mut publisher, 100).await {
            Ok(n) if n > 0 => {
                consecutive_errors = 0;
                tracing::info!(published = n, "outbox relay drained events");
                continue;
            }
            Ok(_) => {
                consecutive_errors = 0;
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                tracing::warn!(error = %e, consecutive_errors, "outbox relay cycle failed");
            }
        }
        let backoff_mult = 1u32 << consecutive_errors.min(4);
        let sleep_dur =
            poll_interval.saturating_mul(backoff_mult) + Duration::from_millis(jitter_ms);
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

/// M-6: validate an optional `PULSAR_JWT_TOKEN` once at startup so invalid
/// header values fail fast rather than on every WebSocket reconnect.
pub fn validate_pulsar_jwt_token(raw: Option<String>) -> Result<Option<String>> {
    let Some(token) = raw.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let header_val = format!("Bearer {token}");
    let _ = header_val
        .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
        .map_err(|e| Error::validation(format!("invalid PULSAR_JWT_TOKEN header: {e}")))?;
    Ok(Some(token))
}

/// C-5 / M-6: build a Pulsar WebSocket handshake request, attaching
/// `Authorization: Bearer <jwt_token>` when configured.
pub(crate) fn build_pulsar_ws_request(
    ws_url: &str,
    jwt_token: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| Error::validation(format!("invalid pulsar websocket url: {e}")))?;
    if let Some(token) = jwt_token.map(str::trim).filter(|t| !t.is_empty()) {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|e| Error::validation(format!("invalid PULSAR_JWT_TOKEN header: {e}")))?;
        req.headers_mut().insert("authorization", value);
    }
    Ok(req)
}

pub(crate) fn admin_to_ws_base(admin_url: &str) -> String {
    let base = admin_url.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    }
}

pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> std::result::Result<u32, Error> {
        match b {
            b'A'..=b'Z' => Ok(u32::from(b - b'A')),
            b'a'..=b'z' => Ok(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Ok(u32::from(b - b'0') + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(Error::validation("invalid base64 character")),
        }
    }
    let bytes = input.trim().as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(Error::validation("invalid base64 length"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_pulsar_jwt_token_handles_empty_valid_and_control_chars() {
        assert_eq!(validate_pulsar_jwt_token(None).unwrap(), None);
        assert_eq!(validate_pulsar_jwt_token(Some("   ".into())).unwrap(), None);
        assert_eq!(
            validate_pulsar_jwt_token(Some(" eyJhbGciOiJIUzI1NiJ9.abc.def ".into())).unwrap(),
            Some("eyJhbGciOiJIUzI1NiJ9.abc.def".into())
        );
        assert!(validate_pulsar_jwt_token(Some("bad\ntoken".into())).is_err());
    }

    #[test]
    fn admin_to_ws_base_converts_schemes_and_trims_slash() {
        assert_eq!(
            admin_to_ws_base("https://pulsar.internal:8443/"),
            "wss://pulsar.internal:8443"
        );
        assert_eq!(
            admin_to_ws_base("http://localhost:8080"),
            "ws://localhost:8080"
        );
        assert_eq!(admin_to_ws_base("wss://broker:6651/"), "wss://broker:6651");
    }

    #[test]
    fn base64_round_trips_binary_and_text_payloads() {
        for sample in [&b""[..], b"a", b"ab", b"abc", b"core-banking-ledger"] {
            let encoded = encode_base64(sample);
            let decoded = decode_base64(&encoded).unwrap();
            assert_eq!(decoded, sample);
        }
        assert!(decode_base64("abc").is_err());
        assert!(decode_base64("ab$d").is_err());
    }
}
