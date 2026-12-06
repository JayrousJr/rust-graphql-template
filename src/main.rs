use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rust_graphql_template::config::Config;
use rust_graphql_template::i18n::I18n;
use rust_graphql_template::mail::worker::MailWorker;
use rust_graphql_template::mail::{RedisMailQueue, transport};
use rust_graphql_template::{AppState, db, jobs, router, storage};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

const MAIL_QUEUE_PREFIX: &str = "mail";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = Config::from_env()?;
    let i18n = I18n::load(&config.locales_dir)?;
    let db = db::connect(&config.database_url).await?;
    db::migrate(&db).await?;

    let queue = RedisMailQueue::connect(&config.redis.url(), MAIL_QUEUE_PREFIX)
        .await
        .map_err(|e| {
            format!(
                "cannot reach Redis at {}:{}: {e}",
                config.redis.host, config.redis.port
            )
        })?;
    let storage = storage::driver::from_config(&config.storage)?;
    let mailer = transport::from_config(&config.mail, reqwest::Client::new())?;

    let port = config.port;
    let prefix = config.prefix_path();
    let state = AppState::new(config, db, i18n, Arc::new(queue.clone()), storage);

    let shutdown = CancellationToken::new();
    let worker = MailWorker {
        config: state.config.clone(),
        i18n: state.i18n.clone(),
        db: state.db.clone(),
        mailer,
    };
    let worker = tokio::spawn(worker.run(queue, shutdown.clone()));
    let mut scheduled = jobs::spawn(state.clone(), &shutdown);

    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    tracing::info!("API running at http://localhost:{port}{prefix}");
    tracing::info!("GraphQL available at http://localhost:{port}{prefix}/graphql");

    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let stop = shutdown.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            stop.cancel();
        })
        .await?;

    shutdown.cancel();
    let drained = async {
        worker.await.ok();
        while scheduled.join_next().await.is_some() {}
    };
    if tokio::time::timeout(Duration::from_secs(10), drained)
        .await
        .is_err()
    {
        tracing::warn!("background work did not stop within 10s; exiting anyway");
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
