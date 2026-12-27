//! Comprehensive integration coverage for `workers/*`, `db::ShardRouter`,
//! `clock`, and `service::integrity` key rotation.

mod common;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use common::TestDb;
use corebank_backend::clock::{Clock, FixedClock, SystemClock};
use corebank_backend::db::{self, DatabaseConfig, ShardRouter};
use corebank_backend::error::{Error, Result};
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::conversion::{self, QuoteRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::integrity::{self, MacKeyRing};
use corebank_backend::service::outbox::OutboxEvent;
use corebank_backend::service::payments::{self, AddBeneficiaryRequest};
use corebank_backend::workers::command_bus::{
    AsyncCommandPublisher, CommandEnvelope, InMemoryCommandBus, LedgerCommand,
    PulsarCommandPublisher, command_max_retries, record_dead_letter,
    require_command_bus_secret_or_dev, require_secure_pulsar_url_or_dev, run_command_consumer,
    sign_command_bytes,
};
use corebank_backend::workers::outbox_relay::{
    AsyncEventPublisher, PulsarEventPublisher, drain_outbox_once, encode_base64, run_outbox_relay,
};
use corebank_backend::workers::scheduler::{JobWatermarks, run_scheduler_loop};
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc, watch};
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{
    Request as HsRequest, Response as HsResponse,
};
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

#[tokio::test]
async fn command_bus_execute_all_variants_and_dead_letter_upsert() {
    assert!(command_max_retries() >= 1);
    assert!(require_command_bus_secret_or_dev(Some(&[0x42; 32])).is_ok());
    assert!(require_command_bus_secret_or_dev(Some(&[0x42; 8])).is_err());
    assert!(require_secure_pulsar_url_or_dev("https://pulsar.internal:8443").is_ok());
    assert!(require_secure_pulsar_url_or_dev("wss://pulsar.internal:8443").is_ok());
    let _ = require_secure_pulsar_url_or_dev("http://localhost:8080");
    let _ = require_command_bus_secret_or_dev(None);

    let db = TestDb::new().await;
    let bus = InMemoryCommandBus::new();
    assert_eq!(bus.drain_topic("empty-topic", &db.pool).await.unwrap(), 0);
    assert_eq!(bus.topic_len("empty-topic").await, 0);

    let topic = "public/default/ledger-commands-default";

    // 1. RegisterTenant (mismatch refused; matching succeeds).
    let mismatch_env = CommandEnvelope {
        command_id: Uuid::now_v7(),
        tenant_key: "platform".into(),
        idempotency_key: "reg-mismatch".into(),
        actor: "admin".into(),
        account_id: None,
        command: LedgerCommand::RegisterTenant {
            tenant_key: "other-t".into(),
            name: "Other".into(),
        },
    };
    assert!(
        corebank_backend::workers::command_bus::execute_command(&db.pool, &mismatch_env)
            .await
            .is_err()
    );

    let reg_env = CommandEnvelope {
        command_id: Uuid::now_v7(),
        tenant_key: "bus-t".into(),
        idempotency_key: "reg-bus-t".into(),
        actor: "admin".into(),
        account_id: None,
        command: LedgerCommand::RegisterTenant {
            tenant_key: "bus-t".into(),
            name: "Bus Tenant".into(),
        },
    };
    bus.publish(topic, &reg_env.partition_key(), &reg_env)
        .await
        .unwrap();
    assert_eq!(bus.topic_len(topic).await, 1);
    assert_eq!(bus.drain_topic(topic, &db.pool).await.unwrap(), 1);

    db.seed_tenant_product("bus-t", "MULTI", &["GBP", "USD"], false)
        .await;
    sqlx::query(
        "INSERT INTO payment_configs (tenant_key, currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('bus-t', 'GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO fx_rates (tenant_key, from_ccy, to_ccy, rate) \
         VALUES ('bus-t', 'GBP', 'USD', 1.25)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. OpenAccount (funded & unfunded) via execute_command.
    let shared_owner = Uuid::now_v7();
    let open1_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "open-1".into(),
            actor: "ops".into(),
            account_id: None,
            command: LedgerCommand::OpenAccount {
                product_code: "MULTI".into(),
                legal_owner: shared_owner,
                beneficial_owners: vec![],
                initial_amount: Some(d("500.00")),
                initial_currency: Some("GBP".into()),
                opened_on: date("2026-02-01"),
            },
        },
    )
    .await
    .unwrap();
    let acct1: Uuid = open1_res["account_id"].as_str().unwrap().parse().unwrap();

    let open2_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "open-2".into(),
            actor: "ops".into(),
            account_id: None,
            command: LedgerCommand::OpenAccount {
                product_code: "MULTI".into(),
                legal_owner: shared_owner,
                beneficial_owners: vec![],
                initial_amount: None,
                initial_currency: None,
                opened_on: date("2026-02-01"),
            },
        },
    )
    .await
    .unwrap();
    let acct2: Uuid = open2_res["account_id"].as_str().unwrap().parse().unwrap();

    // 3. RecordDeposit (cross-tenant rejection + valid deposit).
    let cross_dep = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "platform".into(),
            idempotency_key: "cross-dep".into(),
            actor: "ops".into(),
            account_id: Some(acct1),
            command: LedgerCommand::RecordDeposit {
                account_id: acct1,
                amount: d("25.00"),
                currency: "GBP".into(),
                channel: "wire".into(),
                counterparty: Some("ACME".into()),
                value_date: date("2026-02-02"),
                booking_date: date("2026-02-02"),
                source_of_funds: Some("invoice".into()),
            },
        },
    )
    .await;
    assert!(matches!(cross_dep, Err(Error::NotFound(_))));

    let dep_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "valid-dep".into(),
            actor: "ops".into(),
            account_id: Some(acct1),
            command: LedgerCommand::RecordDeposit {
                account_id: acct1,
                amount: d("75.00"),
                currency: "GBP".into(),
                channel: "wire".into(),
                counterparty: Some("ACME".into()),
                value_date: date("2026-02-02"),
                booking_date: date("2026-02-02"),
                source_of_funds: Some("invoice".into()),
            },
        },
    )
    .await
    .unwrap();
    let dep_id: Uuid = dep_res["movement_id"].as_str().unwrap().parse().unwrap();
    deposits::hold_deposit(&db.pool, dep_id, "review", "ops")
        .await
        .unwrap();
    let hold_id: Uuid = sqlx::query_scalar("SELECT id FROM hold_details WHERE movement_id = $1")
        .bind(dep_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();

    // 4. ReleaseHold command.
    let rel_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "rel-hold-1".into(),
            actor: "ops-approver".into(),
            account_id: Some(acct1),
            command: LedgerCommand::ReleaseHold {
                account_id: acct1,
                hold_id,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(rel_res["released"], true);

    // 5. ExecuteTransfer command.
    let xfer_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "xfer-1".into(),
            actor: "ops".into(),
            account_id: Some(acct1),
            command: LedgerCommand::ExecuteTransfer {
                from_account: acct1,
                to_account: acct2,
                amount: d("50.00"),
                currency: "GBP".into(),
                reference: Some("sweep".into()),
                value_date: date("2026-02-03"),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(xfer_res["duplicated"], false);

    // 6. SubmitPayment command.
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct1,
            name: "Supplier".into(),
            currency: "GBP".into(),
            scheme_details: json!({}),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();
    let pay_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "pay-1".into(),
            actor: "ops".into(),
            account_id: Some(acct1),
            command: LedgerCommand::SubmitPayment {
                account_id: acct1,
                beneficiary_id: benef.id,
                currency: "GBP".into(),
                amount: d("30.00"),
                reference: Some("inv-1".into()),
                instant_requested: false,
                accept_post_funding: true,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(pay_res["status"], "pending");

    // 7. ExecuteConversion command.
    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct1,
            from_currency: Currency::Gbp,
            to_currency: Currency::Usd,
            amount_from: d("40.00"),
            ttl_seconds: 120,
            spread: Decimal::ZERO,
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();
    let conv_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "conv-1".into(),
            actor: "ops".into(),
            account_id: Some(acct1),
            command: LedgerCommand::ExecuteConversion { quote_id: quote.id },
        },
    )
    .await
    .unwrap();
    assert_eq!(conv_res["duplicated"], false);

    // 8. CloseAccount command (sweep acct2's 50.00 GBP residual back to acct1).
    let close_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "close-acct2".into(),
            actor: "ops".into(),
            account_id: Some(acct2),
            command: LedgerCommand::CloseAccount {
                account_id: acct2,
                residual_account: Some(acct1),
                on_date: date("2026-02-10"),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(close_res["account_id"], acct2.to_string());

    // 9. FreezeAccount command on acct1.
    let freeze_res = corebank_backend::workers::command_bus::execute_command(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "bus-t".into(),
            idempotency_key: "freeze-acct1".into(),
            actor: "aml".into(),
            account_id: Some(acct1),
            command: LedgerCommand::FreezeAccount {
                account_id: acct1,
                reason: "routine check".into(),
                scope: "full".into(),
                duration_hours: 12,
            },
        },
    )
    .await
    .unwrap();
    assert!(freeze_res["freeze_id"].is_string());

    // 10. record_dead_letter upsert preserves original id and takes GREATEST(retry_count).
    let dlq_env = CommandEnvelope {
        command_id: Uuid::now_v7(),
        tenant_key: "bus-t".into(),
        idempotency_key: "dlq-idem".into(),
        actor: "ops".into(),
        account_id: Some(acct1),
        command: LedgerCommand::FreezeAccount {
            account_id: acct1,
            reason: "already frozen".into(),
            scope: "full".into(),
            duration_hours: 12,
        },
    };
    let id1 = record_dead_letter(&db.pool, &dlq_env, topic, "first error", 2)
        .await
        .unwrap();
    let id2 = record_dead_letter(&db.pool, &dlq_env, topic, "updated error", 5)
        .await
        .unwrap();
    assert_eq!(id1, id2);
    let (reason, retries): (String, i32) =
        sqlx::query_as("SELECT error_reason, retry_count FROM command_dead_letters WHERE id = $1")
            .bind(id1)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(reason, "updated error");
    assert_eq!(retries, 5);
}

#[tokio::test]
async fn pulsar_command_publisher_and_consumer_end_to_end_with_dlq() {
    let db = TestDb::new().await;
    let secret = b"0123456789abcdef0123456789abcdef".to_vec();
    let jwt = "eyJhbGciOiJIUzI1NiJ9.test.sig".to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let admin_url = format!("http://{addr}");

    let published_frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let dlq_frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let consumer_acks: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let (ack_notify_tx, mut ack_notify_rx) = mpsc::unbounded_channel::<Value>();

    let pub_frames_clone = published_frames.clone();
    let dlq_frames_clone = dlq_frames.clone();
    let consumer_acks_clone = consumer_acks.clone();
    let secret_for_srv = secret.clone();

    let server_task = tokio::spawn(async move {
        let producer_msg_counter = Arc::new(AtomicUsize::new(0));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut path = String::new();
            let mut auth_hdr = String::new();
            let ws = accept_hdr_async(stream, |req: &HsRequest, resp: HsResponse| {
                path = req.uri().path().to_string();
                if let Some(h) = req.headers().get("authorization") {
                    auth_hdr = h.to_str().unwrap_or_default().to_string();
                }
                Ok(resp)
            })
            .await
            .unwrap();

            assert_eq!(auth_hdr, "Bearer eyJhbGciOiJIUzI1NiJ9.test.sig");

            if path.contains("/ws/v2/producer/") && path.ends_with("-dlq") {
                let dlq_store = dlq_frames_clone.clone();
                tokio::spawn(async move {
                    let (mut sink, mut source) = ws.split();
                    let mut count = 0usize;
                    while let Some(Ok(Message::Text(txt))) = source.next().await {
                        count += 1;
                        let v: Value = serde_json::from_str(&txt).unwrap();
                        dlq_store.lock().await.push(v);
                        // First DLQ frame succeeds; second DLQ frame tests DLQ NACK fallback!
                        if count == 1 {
                            let _ = sink
                                .send(Message::Text(
                                    json!({"result": "ok", "messageId": "dlq-1"})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        } else {
                            let _ = sink
                                .send(Message::Text(
                                    json!({"result": "send-error", "errorMsg": "dlq full"})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        }
                    }
                });
            } else if path.contains("/ws/v2/producer/") {
                let pub_store = pub_frames_clone.clone();
                let counter = producer_msg_counter.clone();
                tokio::spawn(async move {
                    let (mut sink, mut source) = ws.split();
                    while let Some(Ok(Message::Text(txt))) = source.next().await {
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        let v: Value = serde_json::from_str(&txt).unwrap();
                        pub_store.lock().await.push(v);
                        if n < 2 {
                            let _ = sink
                                .send(Message::Text(
                                    json!({"result": "ok", "messageId": format!("m-{n}")})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        } else {
                            let _ = sink
                                .send(Message::Text(
                                    json!({"result": "send-error"}).to_string().into(),
                                ))
                                .await;
                        }
                    }
                });
            } else if path.contains("/ws/v2/consumer/") {
                let acks_store = consumer_acks_clone.clone();
                let notify = ack_notify_tx.clone();
                let sec = secret_for_srv.clone();
                tokio::spawn(async move {
                    let (mut sink, mut source) = ws.split();

                    // Frame 1: valid signed RegisterTenant command -> should execute & ACK.
                    let valid_env = CommandEnvelope {
                        command_id: Uuid::now_v7(),
                        tenant_key: "ws-tenant".into(),
                        idempotency_key: "ws-reg-1".into(),
                        actor: "ws-admin".into(),
                        account_id: None,
                        command: LedgerCommand::RegisterTenant {
                            tenant_key: "ws-tenant".into(),
                            name: "WS Tenant".into(),
                        },
                    };
                    let b1 = serde_json::to_vec(&valid_env).unwrap();
                    let sig1 = sign_command_bytes(&sec, &b1);
                    sink.send(Message::Text(
                        json!({
                            "messageId": "msg-valid-1",
                            "payload": encode_base64(&b1),
                            "properties": { "signature": sig1 }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();

                    // Frame 2: tampered signature -> rejected & ACKed immediately.
                    sink.send(Message::Text(
                        json!({
                            "messageId": "msg-badsig-2",
                            "payload": encode_base64(&b1),
                            "properties": { "signature": "00".repeat(32) }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();

                    // Frame 3: permanent domain error (mismatched tenant_key on RegisterTenant)
                    // -> persisted to command_dead_letters, forwarded to DLQ (ok), and ACKed.
                    let perm_fail_env = CommandEnvelope {
                        command_id: Uuid::now_v7(),
                        tenant_key: "platform".into(),
                        idempotency_key: "ws-perm-fail".into(),
                        actor: "ws-admin".into(),
                        account_id: None,
                        command: LedgerCommand::RegisterTenant {
                            tenant_key: "mismatch-tenant".into(),
                            name: "Mismatch".into(),
                        },
                    };
                    let b3 = serde_json::to_vec(&perm_fail_env).unwrap();
                    let sig3 = sign_command_bytes(&sec, &b3);
                    sink.send(Message::Text(
                        json!({
                            "messageId": "msg-permfail-3",
                            "payload": encode_base64(&b3),
                            "properties": { "signature": sig3 }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();

                    // Frame 4: second permanent domain error where DLQ returns NACK -> source NACKed!
                    let perm_fail_env2 = CommandEnvelope {
                        command_id: Uuid::now_v7(),
                        tenant_key: "platform".into(),
                        idempotency_key: "ws-perm-fail-2".into(),
                        actor: "ws-admin".into(),
                        account_id: None,
                        command: LedgerCommand::RegisterTenant {
                            tenant_key: "mismatch-tenant-2".into(),
                            name: "Mismatch 2".into(),
                        },
                    };
                    let b4 = serde_json::to_vec(&perm_fail_env2).unwrap();
                    let sig4 = sign_command_bytes(&sec, &b4);
                    sink.send(Message::Text(
                        json!({
                            "messageId": "msg-dlqnack-4",
                            "payload": encode_base64(&b4),
                            "properties": { "signature": sig4 }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();

                    while let Some(Ok(Message::Text(ack_txt))) = source.next().await {
                        let v: Value = serde_json::from_str(&ack_txt).unwrap();
                        acks_store.lock().await.push(v.clone());
                        let _ = notify.send(v);
                    }
                });
            }
        }
    });

    // 1. Exercise PulsarCommandPublisher (connect, stream reuse, and NACK error).
    let publisher =
        PulsarCommandPublisher::from_admin_url(&admin_url, Some(secret.clone()), Some(jwt.clone()));
    let pub_env = CommandEnvelope {
        command_id: Uuid::now_v7(),
        tenant_key: "platform".into(),
        idempotency_key: "pub-1".into(),
        actor: "tester".into(),
        account_id: None,
        command: LedgerCommand::RegisterTenant {
            tenant_key: "platform".into(),
            name: "Platform".into(),
        },
    };
    let pub_topic = "public/default/cmd-pub-test";
    publisher
        .publish(pub_topic, "platform", &pub_env)
        .await
        .unwrap();
    // Second publish reuses cached WebSocket stream.
    publisher
        .publish(pub_topic, "platform", &pub_env)
        .await
        .unwrap();
    // Third publish receives simulated NACK -> returns Err(Refused).
    assert!(
        publisher
            .publish(pub_topic, "platform", &pub_env)
            .await
            .is_err()
    );
    assert_eq!(published_frames.lock().await.len(), 3);

    // 2. Exercise run_command_consumer across all 4 frames, then shut down cleanly.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let consumer_handle = tokio::spawn(run_command_consumer(
        db.pool.clone(),
        admin_url.clone(),
        "public/default/cmd-cons-test".to_string(),
        "sub-1".to_string(),
        Some(secret.clone()),
        Some(jwt.clone()),
        shutdown_rx,
    ));

    let mut received = Vec::new();
    for _ in 0..4 {
        let ack = tokio::time::timeout(Duration::from_secs(5), ack_notify_rx.recv())
            .await
            .expect("consumer ack timeout")
            .expect("consumer ack value");
        received.push(ack);
    }

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), consumer_handle).await;
    server_task.abort();

    assert_eq!(received[0]["messageId"], "msg-valid-1");
    assert_eq!(received[1]["messageId"], "msg-badsig-2");
    assert_eq!(received[2]["messageId"], "msg-permfail-3");
    assert_eq!(received[3]["messageId"], "msg-dlqnack-4");
    assert_eq!(received[3]["type"], "negativeAcknowledge");

    // Verify Frame 1 registered 'ws-tenant' in PostgreSQL.
    let tenant_exists: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tenants WHERE tenant_key = 'ws-tenant'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(tenant_exists, 1);

    // Verify Frame 3 & 4 recorded dead letters in PostgreSQL and forwarded to DLQ WS.
    let dlq_count: i64 = sqlx::query_scalar("SELECT count(*) FROM command_dead_letters")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(dlq_count, 2);
    assert_eq!(dlq_frames.lock().await.len(), 2);
}

struct FailOnNthPublisher {
    published: Vec<i64>,
    fail_on_call: usize,
    calls: usize,
}

impl AsyncEventPublisher for FailOnNthPublisher {
    fn publish<'a>(
        &'a mut self,
        event: &'a OutboxEvent,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.calls += 1;
            if self.calls == self.fail_on_call {
                return Err(Error::refused("simulated broker disconnect"));
            }
            self.published.push(event.seq);
            Ok(())
        })
    }
}

#[tokio::test]
async fn pulsar_outbox_publisher_prefix_flush_and_relay_loop() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    // Generate 3 outbox events via deposits.
    for i in 0..3 {
        deposits::deposit(
            &db.pool,
            DepositRequest {
                account_id: acct,
                money: Money::new(d("10.00"), Currency::Gbp).unwrap(),
                channel: "wire".into(),
                counterparty: None,
                value_date: date("2026-03-01"),
                booking_date: date("2026-03-01"),
                source_of_funds: None,
                idempotency_key: format!("outbox-dep-{i}"),
                actor: "ops".into(),
            },
        )
        .await
        .unwrap();
    }

    let total_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM event_outbox WHERE published_at IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(total_before >= 3);

    // 1. Partial failure on 3rd event flushes the 2-event prefix (R2).
    let mut partial_pub = FailOnNthPublisher {
        published: Vec::new(),
        fail_on_call: 3,
        calls: 0,
    };
    let err = drain_outbox_once(&db.pool, &mut partial_pub, 10).await;
    assert!(err.is_err());
    assert_eq!(partial_pub.published.len(), 2);

    let remaining_after_prefix: i64 =
        sqlx::query_scalar("SELECT count(*) FROM event_outbox WHERE published_at IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(remaining_after_prefix, total_before - 2);

    // 2. Spin up local mock Pulsar WebSocket server for PulsarEventPublisher + run_outbox_relay.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let admin_url = format!("http://{addr}");
    let received_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recv_clone = received_events.clone();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<usize>();

    let target_remaining = remaining_after_prefix as usize;
    let ws_srv = tokio::spawn(async move {
        let msg_num = Arc::new(AtomicUsize::new(0));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let store = recv_clone.clone();
            let counter = msg_num.clone();
            let done = done_tx.clone();
            tokio::spawn(async move {
                let (mut sink, mut source) = ws.split();
                while let Some(Ok(Message::Text(txt))) = source.next().await {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First publish returns NACK to exercise reconnect & backoff path!
                        let _ = sink
                            .send(Message::Text(
                                json!({"result": "send-error"}).to_string().into(),
                            ))
                            .await;
                        continue;
                    }
                    let v: Value = serde_json::from_str(&txt).unwrap();
                    let mut guard = store.lock().await;
                    guard.push(v);
                    let total_ok = guard.len();
                    drop(guard);
                    let _ = sink
                        .send(Message::Text(json!({"result": "ok"}).to_string().into()))
                        .await;
                    if total_ok >= target_remaining {
                        let _ = done.send(total_ok);
                    }
                }
            });
        }
    });

    let ws_publisher = PulsarEventPublisher::from_admin_url(
        &admin_url,
        "public/default/ledger-events",
        Some("test-token".into()),
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let relay_handle = tokio::spawn(run_outbox_relay(
        db.pool.clone(),
        ws_publisher,
        Duration::from_millis(10),
        shutdown_rx,
    ));

    let drained_count = tokio::time::timeout(Duration::from_secs(5), done_rx.recv())
        .await
        .expect("outbox relay drain timeout")
        .unwrap();
    assert_eq!(drained_count, target_remaining);

    // Give drain_outbox_once a brief moment to commit `published_at` before signaling shutdown.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), relay_handle).await;
    ws_srv.abort();

    let final_unpublished: i64 =
        sqlx::query_scalar("SELECT count(*) FROM event_outbox WHERE published_at IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(final_unpublished, 0);
}

#[tokio::test]
async fn scheduler_loop_watermarks_and_multi_shard_db_router() {
    // 1. Clock implementations.
    let fixed_dt = Utc.with_ymd_and_hms(2026, 6, 30, 14, 30, 0).unwrap();
    let fc = FixedClock::at(fixed_dt);
    assert_eq!(fc.now(), fixed_dt);
    assert_eq!(fc.today(), date("2026-06-30"));
    let sc = SystemClock;
    assert!(sc.now().timestamp() > 1_700_000_000);
    assert!(sc.today() >= date("2025-01-01"));

    // 2. JobWatermarks cadence gating + run_scheduler_loop graceful shutdown.
    let mut wm = JobWatermarks::default();
    assert!(wm.should_run("fee_sweep", Duration::from_secs(60)));
    wm.mark_run("fee_sweep");
    assert!(!wm.should_run("fee_sweep", Duration::from_secs(60)));
    assert!(wm.should_run("fee_sweep", Duration::ZERO));

    let db1 = TestDb::new().await;
    let db2 = TestDb::new().await;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let sched_pool = db1.pool.clone();
    let sched_handle = tokio::spawn(async move {
        run_scheduler_loop(sched_pool, Duration::from_millis(30), shutdown_rx).await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(3), sched_handle)
        .await
        .expect("scheduler loop exited")
        .unwrap();

    // 3. DatabaseConfig & ShardRouter multi-shard routing, overrides, account cache, and errors.
    let default_cfg = DatabaseConfig::default();
    assert_eq!(default_cfg.max_connections, 20);
    let _ = db::allow_insecure_dev_auth();
    let _ = db::run_migrations_enabled();

    assert!(ShardRouter::from_shards(BTreeMap::new(), "s0", BTreeMap::new()).is_err());

    let mut shards = BTreeMap::new();
    shards.insert("shard-a".to_string(), db1.pool.clone());
    shards.insert("shard-b".to_string(), db2.pool.clone());

    assert!(ShardRouter::from_shards(shards.clone(), "missing", BTreeMap::new()).is_err());

    let mut bad_overrides = BTreeMap::new();
    bad_overrides.insert("vip".to_string(), "unknown-shard".to_string());
    assert!(ShardRouter::from_shards(shards.clone(), "shard-a", bad_overrides).is_err());

    let mut overrides = BTreeMap::new();
    overrides.insert("pinned-b".to_string(), "shard-b".to_string());
    let router = ShardRouter::from_shards(shards, "shard-a", overrides).unwrap();
    assert_eq!(router.shard_count(), 2);
    assert_eq!(router.shard_id_for_tenant("pinned-b"), "shard-b");
    assert!(matches!(
        router.shard_id_for_tenant("hashed-tenant"),
        "shard-a" | "shard-b"
    ));

    // Seed account on shard-b and probe via `pool_for_account` (miss -> probe -> cache hit).
    db2.seed_product("CURRENT", &["GBP"], false).await;
    let acct_on_b = db2.open_account("CURRENT").await;

    let resolved_pool = router.pool_for_account(acct_on_b).await.unwrap();
    let found_id: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE id = $1")
        .bind(acct_on_b)
        .fetch_one(resolved_pool)
        .await
        .unwrap();
    assert_eq!(found_id, acct_on_b);
    // Second lookup hits in-memory `account_cache`.
    let cached_pool = router.pool_for_account(acct_on_b).await.unwrap();
    let found_again: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE id = $1")
        .bind(acct_on_b)
        .fetch_one(cached_pool)
        .await
        .unwrap();
    assert_eq!(found_again, acct_on_b);

    // Unknown account across all shards returns Error::NotFound.
    assert!(matches!(
        router.pool_for_account(Uuid::now_v7()).await,
        Err(Error::NotFound(_))
    ));

    // 4. MacKeyRing key rotation & unknown key_id violation reporting.
    db1.seed_product("CURRENT", &["GBP"], false).await;
    let acct_on_a = db1.open_account("CURRENT").await;
    db1.fund_cleared(acct_on_a, Currency::Gbp, "50.00").await;

    let wrong_ring = MacKeyRing::single(99, b"0123456789abcdef0123456789abcdef".to_vec());
    let report =
        integrity::verify_account_chain_with_keyring(&db1.pool, acct_on_a, "GBP", &wrong_ring)
            .await
            .unwrap();
    assert!(!report.violations.is_empty());
}

#[tokio::test]
async fn command_consumer_transient_db_retries_nack_then_forward_to_dlq() {
    let db = TestDb::new().await;
    // Close the pool immediately so `execute_command` returns transient `Error::Db(PoolClosed)`.
    db.pool.close().await;

    let secret = b"0123456789abcdef0123456789abcdef".to_vec();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let admin_url = format!("http://{addr}");

    let max_retries = command_max_retries() as usize;
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Vec<Value>>();
    let secret_srv = secret.clone();

    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut path = String::new();
            let ws = accept_hdr_async(stream, |req: &HsRequest, resp: HsResponse| {
                path = req.uri().path().to_string();
                Ok(resp)
            })
            .await
            .unwrap();

            if path.ends_with("-dlq") {
                tokio::spawn(async move {
                    let (mut sink, mut source) = ws.split();
                    while let Some(Ok(Message::Text(_))) = source.next().await {
                        let _ = sink
                            .send(Message::Text(json!({"result": "ok"}).to_string().into()))
                            .await;
                    }
                });
            } else if path.contains("/ws/v2/consumer/") {
                let sec = secret_srv.clone();
                let notify = done_tx.clone();
                tokio::spawn(async move {
                    let (mut sink, mut source) = ws.split();
                    let env = CommandEnvelope {
                        command_id: Uuid::now_v7(),
                        tenant_key: "t-retry".into(),
                        idempotency_key: "retry-1".into(),
                        actor: "ops".into(),
                        account_id: None,
                        command: LedgerCommand::RegisterTenant {
                            tenant_key: "t-retry".into(),
                            name: "Retry Tenant".into(),
                        },
                    };
                    let payload = serde_json::to_vec(&env).unwrap();
                    let sig = sign_command_bytes(&sec, &payload);
                    let frame = json!({
                        "messageId": "msg-transient-1",
                        "payload": encode_base64(&payload),
                        "properties": { "signature": sig }
                    })
                    .to_string();

                    let mut replies = Vec::new();
                    for _ in 0..max_retries {
                        sink.send(Message::Text(frame.clone().into()))
                            .await
                            .unwrap();
                        if let Some(Ok(Message::Text(txt))) = source.next().await {
                            replies.push(serde_json::from_str::<Value>(&txt).unwrap());
                        }
                    }
                    let _ = notify.send(replies);
                });
            }
        }
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cons = tokio::spawn(run_command_consumer(
        db.pool.clone(),
        admin_url,
        "public/default/cmd-retry-test".to_string(),
        "sub-retry".to_string(),
        Some(secret),
        None,
        shutdown_rx,
    ));

    let replies = tokio::time::timeout(Duration::from_secs(5), done_rx.recv())
        .await
        .expect("transient retry replies")
        .unwrap();
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), cons).await;
    srv.abort();

    assert_eq!(replies.len(), max_retries);
    // Attempts 1..(max_retries - 1) must NACK; final attempt dead-letters and ACKs!
    for r in &replies[..max_retries - 1] {
        assert_eq!(r["type"], "negativeAcknowledge");
    }
    assert!(replies.last().unwrap().get("type").is_none());
    assert_eq!(replies.last().unwrap()["messageId"], "msg-transient-1");
}
