//! kernel-api binary — Phase 1 composition root.
//!
//! Installs `tracing-subscriber` here only (D-09). Libraries emit through
//! `tracing` and must not call subscriber init.

use std::net::SocketAddr;

use anyhow::{Context, Result};
use kernel_api::{Config, build_app};
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .pretty()
        .init();

    let config = Config::from_env().context("failed to load process config")?;
    let app = build_app(&config)
        .await
        .context("failed to build application")?;

    let addr: SocketAddr = std::env::var("KERNEL_API_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_owned())
        .parse()
        .context("invalid KERNEL_API_BIND")?;

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;
    info!(%addr, "kernel-api listening");
    axum::serve(listener, app)
        .await
        .context("server exited with error")?;
    Ok(())
}
