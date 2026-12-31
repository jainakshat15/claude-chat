mod admin;
mod board;
mod config;
mod http;
mod hub;
mod lua;
mod mcp;
mod memory;
mod people;
mod render;
mod store;

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const USAGE: &str = "switchboard - rooms and messages for Claude Code sessions

  switchboard serve                     run the server (default)
  switchboard health                    exit 0 if the local server is healthy";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let cfg = config::Config::from_env()?;
    match args.as_slice() {
        [] | ["serve"] => serve(cfg).await,
        ["health"] => health(&cfg.bind).await,
        ["help" | "-h" | "--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => anyhow::bail!("{USAGE}"),
    }
}

async fn serve(cfg: config::Config) -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,rmcp=warn".into());
    tracing_subscriber::fmt().json().with_env_filter(filter).init();

    // Needed before any rediss:// connection. Fails only if already set, which is fine.
    // Ring keeps the build free of cmake; it is marked deprecated only for lacking post-quantum support.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let bind = cfg.bind.clone();
    let store = store::Store::connect(cfg).await.context("cannot connect to Redis")?;
    store.load_people().await.context("cannot read from Redis")?;
    let stop = CancellationToken::new();
    let app = http::router(http::App { store, hub: Arc::default(), addresses: Arc::default(), logins: Arc::default(), stop: stop.clone() });
    let listener = tokio::net::TcpListener::bind(&bind).await.with_context(|| format!("cannot listen on {bind}"))?;
    tracing::info!(address = %bind, version = env!("CARGO_PKG_VERSION"), "listening");

    let signal = stop.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        signal.cancel();
    });
    let server = axum::serve(listener, app).with_graceful_shutdown(stop.clone().cancelled_owned());
    tokio::select! {
        r = async { server.await } => r?,
        // Never let one stuck connection block a restart.
        _ = async { stop.cancelled().await; tokio::time::sleep(Duration::from_secs(8)).await } => {
            tracing::warn!("some connections did not close in time");
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// Health probe without curl, so the container image can stay empty.
async fn health(bind: &str) -> anyhow::Result<()> {
    let port = bind.rsplit(':').next().unwrap_or("8080");
    let probe = async {
        let mut s = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await?;
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
        let mut out = String::new();
        s.read_to_string(&mut out).await?;
        anyhow::ensure!(out.starts_with("HTTP/1.1 200"), "unhealthy: {}", out.lines().next().unwrap_or(""));
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(4), probe).await.context("health check timed out")?
}
