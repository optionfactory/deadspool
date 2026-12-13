use anyhow::{Context, Result};
use clap::Parser;
use deadspool::config::Config;
use deadspool::messages::MessageStore;
use deadspool::smtp;
use deadspool::web::{self, WebState};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::watch;

/// Minimalistic SMTP sink and web viewer with optional OIDC login.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Path to a JSON configuration file.
    #[arg(short, long, env = "DEADSPOOL_CONFIG")]
    config: Option<PathBuf>,
    /// Override the SMTP listen address (for example 127.0.0.1:1025).
    #[arg(long, env = "DEADSPOOL_SMTP")]
    smtp: Option<String>,
    /// Override the HTTP listen address (for example 127.0.0.1:8025).
    #[arg(long, env = "DEADSPOOL_HTTP")]
    http: Option<String>,
    /// Override the directory where `.eml` and `.json` files are stored.
    #[arg(long, env = "DEADSPOOL_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Override the maximum number of retained messages.
    #[arg(long, env = "DEADSPOOL_MAX_MESSAGES")]
    max_messages: Option<usize>,
    /// Serve frontend assets from `./src/web/` on disk instead of the embedded files.
    #[arg(long)]
    dev: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let mut config = match &cli.config {
        Some(path) => Config::load(path)?,
        None => Config::default(),
    };
    if let Some(addr) = cli.smtp {
        config.smtp.address = addr;
    }
    if let Some(addr) = cli.http {
        config.http.address = addr;
    }
    if let Some(dir) = cli.data_dir {
        config.storage.data_dir = Some(dir);
    }
    if let Some(max) = cli.max_messages {
        config.storage.max_messages = max;
    }
    config.validate()?;

    let has_api_token = config.api_token.is_some();
    let auth = web::build_auth(config.login, config.api_token.clone()).context("Failed to initialize OIDC login")?;
    let tls_acceptor = match &config.smtp.tls {
        Some(tls) => Some(smtp::load_tls_acceptor(tls)?),
        None => None,
    };

    let store = Arc::new(MessageStore::open(
        config.storage.data_dir.clone(),
        config.storage.max_messages,
    )?);

    let smtp_listener = TcpListener::bind(&config.smtp.address)
        .await
        .with_context(|| format!("Failed to bind SMTP listener on {}", config.smtp.address))?;
    let http_listener = TcpListener::bind(&config.http.address)
        .await
        .with_context(|| format!("Failed to bind HTTP listener on {}", config.http.address))?;

    let smtp_addr = smtp_listener.local_addr()?.to_string();
    let http_addr = http_listener.local_addr()?.to_string();

    eprintln!(
        "[Start] SMTP listening on {smtp_addr} (STARTTLS: {}, auth required: {})",
        if tls_acceptor.is_some() { "yes" } else { "no" },
        if config.smtp.credentials.is_empty() {
            "no"
        } else {
            "yes"
        },
    );
    eprintln!(
        "[Start] HTTP listening on http://{http_addr} (OIDC login: {}, API token: {}, storage: {})",
        if auth.is_enabled() { "yes" } else { "no" },
        if has_api_token { "yes" } else { "no" },
        match &config.storage.data_dir {
            Some(dir) => dir.display().to_string(),
            None => "in-memory".to_string(),
        }
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let smtp_task = tokio::spawn(smtp::serve(
        smtp_listener,
        Arc::new(config.smtp),
        Arc::clone(&store),
        tls_acceptor,
        shutdown_rx.clone(),
    ));

    let router = web::create_router(
        Arc::new(WebState {
            store,
            auth_enabled: auth.is_enabled(),
            smtp_address: smtp_addr,
            max_messages: config.storage.max_messages,
            dev: cli.dev,
        }),
        &auth,
        config.api_token,
    );

    let mut http_shutdown = shutdown_rx.clone();
    let http_server = axum::serve(http_listener, router).with_graceful_shutdown(async move {
        let _ = http_shutdown.changed().await;
    });

    tokio::select! {
        res = http_server => {
            res.context("HTTP server failed")?;
        }
        _ = wait_for_signal() => {
            eprintln!("[Shutdown] Signal received, stopping servers...");
            let _ = shutdown_tx.send(true);
        }
    }

    let _ = shutdown_tx.send(true);
    let _ = smtp_task.await;
    Ok(())
}

async fn wait_for_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
