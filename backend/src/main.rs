use std::env;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use corebank_backend::api;
use corebank_backend::db::{self, DatabaseConfig};
use corebank_backend::workers::outbox_relay::{self, PulsarEventPublisher};
use corebank_backend::workers::scheduler;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://corebank:corebank_dev@localhost:5432/corebank".into());
    let pulsar_admin =
        env::var("PULSAR_ADMIN_URL").unwrap_or_else(|_| "http://localhost:8080".into());
    let listen_addr: SocketAddr = env::var("LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:3000".into())
        .parse()?;

    // R5: fail closed — a non-loopback listener without a signing secret
    // would accept spoofed principals and tenants.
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

    let db_cfg = DatabaseConfig::from_env()?;
    let pool = db::connect_with_config(&database_url, db_cfg).await?;
    if db::run_migrations_enabled() {
        db::apply_schema_pool(&pool).await?;
    }

    tracing::info!(
        database = %db::redact_url(&database_url),
        pulsar_admin = %db::redact_url(&pulsar_admin),
        listen = %listen_addr,
        "starting corebank-backend server"
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let sched_handle = tokio::spawn(scheduler::run_scheduler_loop(
        pool.clone(),
        Duration::from_secs(60),
        shutdown_rx.clone(),
    ));

    let relay_handle = if env::var("ENABLE_OUTBOX_RELAY").as_deref() == Ok("true") {
        let topic = env::var("PULSAR_OUTBOX_TOPIC")
            .unwrap_or_else(|_| "public/default/ledger-events".into());
        let publisher = PulsarEventPublisher::from_admin_url(&pulsar_admin, &topic);
        Some(tokio::spawn(outbox_relay::run_outbox_relay(
            pool.clone(),
            publisher,
            Duration::from_secs(1),
            shutdown_rx,
        )))
    } else {
        None
    };

    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    // S12: reuse the secret already read for the guard — no second env read.
    let api_cfg = api::ApiConfig {
        auth_hmac_secret: auth_secret,
    };
    let app = api::router_with_config(pool, api_cfg);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_tx))
        .await?;

    let _ = sched_handle.await;
    if let Some(h) = relay_handle {
        let _ = h.await;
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
