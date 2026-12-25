use std::env;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use corebank_backend::api;
use corebank_backend::db::{self, DatabaseConfig, ShardRouter};
use corebank_backend::workers::command_bus::{
    self, DEFAULT_COMMAND_TOPIC_PREFIX, PulsarCommandPublisher, shard_command_topic,
};
use corebank_backend::workers::outbox_relay::{self, PulsarEventPublisher};
use corebank_backend::workers::scheduler;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    let allow_insecure_dev = db::allow_insecure_dev_auth();
    let database_url = match env::var("DATABASE_URL").ok().filter(|s| !s.is_empty()) {
        Some(url) => url,
        None if allow_insecure_dev => {
            "postgres://corebank:corebank_dev@localhost:5432/corebank".into()
        }
        None => {
            return Err(
                "DATABASE_URL must be set (or set ALLOW_INSECURE_DEV_AUTH=true for local development)".into(),
            );
        }
    };
    let pulsar_admin =
        env::var("PULSAR_ADMIN_URL").unwrap_or_else(|_| "http://localhost:8080".into());
    let listen_addr: SocketAddr = env::var("LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:3000".into())
        .parse()?;

    // R5 / C-1: fail closed — require a strong AUTH_HMAC_SECRET (>= 32 bytes)
    // unless ALLOW_INSECURE_DEV_AUTH=true on loopback.
    let auth_secret = env::var("AUTH_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.into_bytes());
    if let Err(msg) = corebank_backend::api::auth::require_secure_listen_or_secret(
        listen_addr,
        auth_secret.as_deref(),
    ) {
        return Err(msg.into());
    }
    // H-1 / H-3: fail closed — require a strong LEDGER_HMAC_SECRET (>= 32 bytes)
    // unless ALLOW_INSECURE_DEV_AUTH=true, then cache it once for runtime use.
    if let Err(msg) = corebank_backend::service::integrity::require_ledger_signing_key_or_dev() {
        return Err(msg.into());
    }
    corebank_backend::service::integrity::init_signing_key(
        corebank_backend::service::integrity::signing_key_from_env(),
    );

    let db_cfg = DatabaseConfig::from_env()?;
    let shards = ShardRouter::from_env(&database_url, db_cfg).await?;
    if db::run_migrations_enabled() {
        shards.apply_schema_all().await?;
    }

    tracing::info!(
        database = %db::redact_url(&database_url),
        pulsar_admin = %db::redact_url(&pulsar_admin),
        listen = %listen_addr,
        shards = shards.shard_count(),
        "starting corebank-backend server"
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let pulsar_jwt_token =
        outbox_relay::validate_pulsar_jwt_token(env::var("PULSAR_JWT_TOKEN").ok())?;
    let enable_relay = env::var("ENABLE_OUTBOX_RELAY").as_deref() == Ok("true");
    let topic =
        env::var("PULSAR_OUTBOX_TOPIC").unwrap_or_else(|_| "public/default/ledger-events".into());
    let enable_command_bus = env::var("ENABLE_COMMAND_BUS").as_deref() == Ok("true");
    if (enable_relay || enable_command_bus)
        && let Err(msg) = command_bus::require_secure_pulsar_url_or_dev(&pulsar_admin)
    {
        return Err(msg.into());
    }
    let command_bus_secret = env::var("COMMAND_BUS_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.into_bytes());
    if enable_command_bus
        && let Err(msg) =
            command_bus::require_command_bus_secret_or_dev(command_bus_secret.as_deref())
    {
        return Err(msg.into());
    }
    let cmd_topic_prefix = env::var("PULSAR_COMMAND_TOPIC_PREFIX")
        .unwrap_or_else(|_| DEFAULT_COMMAND_TOPIC_PREFIX.to_string());
    let cmd_subscription = env::var("PULSAR_COMMAND_SUBSCRIPTION")
        .unwrap_or_else(|_| "corebank-shard-worker".to_string());

    let mut worker_handles = Vec::new();
    for (shard_id, shard_pool) in shards.all_shards() {
        tracing::info!(shard = shard_id, "spawning per-shard periodic workers");
        worker_handles.push(tokio::spawn(scheduler::run_scheduler_loop(
            shard_pool.clone(),
            Duration::from_secs(60),
            shutdown_rx.clone(),
        )));

        if enable_relay {
            let publisher = PulsarEventPublisher::from_admin_url(
                &pulsar_admin,
                &topic,
                pulsar_jwt_token.clone(),
            );
            worker_handles.push(tokio::spawn(outbox_relay::run_outbox_relay(
                shard_pool.clone(),
                publisher,
                Duration::from_secs(1),
                shutdown_rx.clone(),
            )));
        }

        if enable_command_bus {
            let cmd_topic = shard_command_topic(&cmd_topic_prefix, shard_id);
            tracing::info!(shard = shard_id, topic = %cmd_topic, "spawning per-shard pulsar command consumer");
            worker_handles.push(tokio::spawn(command_bus::run_command_consumer(
                shard_pool.clone(),
                pulsar_admin.clone(),
                cmd_topic,
                cmd_subscription.clone(),
                command_bus_secret.clone(),
                pulsar_jwt_token.clone(),
                shutdown_rx.clone(),
            )));
        }
    }

    // M-4 / L-2: optional dedicated internal listener for /healthz, /readyz, /metrics.
    let mut has_internal_listener = false;
    if let Ok(internal_addr_str) = env::var("INTERNAL_LISTEN_ADDR")
        && !internal_addr_str.trim().is_empty()
    {
        let internal_addr: SocketAddr = internal_addr_str.trim().parse()?;
        let internal_listener = tokio::net::TcpListener::bind(internal_addr).await?;
        let internal_app = api::internal_router(shards.clone());
        let mut internal_shutdown = shutdown_rx.clone();
        has_internal_listener = true;
        tracing::info!(listen = %internal_addr, "starting internal ops listener");
        worker_handles.push(tokio::spawn(async move {
            let _ = axum::serve(internal_listener, internal_app)
                .with_graceful_shutdown(async move {
                    let _ = internal_shutdown.changed().await;
                })
                .await;
        }));
    }

    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    // S12: reuse the secret already read for the guard — no second env read.
    let api_cfg = api::ApiConfig {
        auth_hmac_secret: auth_secret,
    };
    let app = if enable_command_bus {
        let cmd_publisher = Arc::new(PulsarCommandPublisher::from_admin_url(
            &pulsar_admin,
            command_bus_secret.clone(),
            pulsar_jwt_token,
        ));
        if has_internal_listener {
            api::public_router_with_shards(shards, api_cfg, Some(cmd_publisher), cmd_topic_prefix)
        } else {
            api::router_with_shards_and_commands(shards, api_cfg, cmd_publisher, cmd_topic_prefix)
        }
    } else if has_internal_listener {
        api::public_router_with_shards(shards, api_cfg, None, cmd_topic_prefix)
    } else {
        api::router_with_shards(shards, api_cfg)
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_tx))
        .await?;

    for handle in worker_handles {
        let _ = handle.await;
    }
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("corebank_backend=info,tower_http=info"));
    if env::var("LOG_FORMAT").as_deref() == Ok("json") {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
    let _ = shutdown_tx.send(true);
}
