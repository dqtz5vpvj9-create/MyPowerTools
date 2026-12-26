use std::sync::Arc;

use anyhow::Result;
use mpt_transfer_mcp::config::ServerConfig;
use mpt_transfer_mcp::http::{bind_loopback, serve_listener};
use mpt_transfer_mcp::invoker::{CancelSignal, TransferAccess};

#[tokio::main]
async fn main() -> Result<()> {
    let config = ServerConfig::from_env()?;
    let listener = bind_loopback(config.port).await?;
    let access = Arc::new(TransferAccess::from_env());
    let shutdown = CancelSignal::new();

    let shutdown_trigger = shutdown.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown_trigger.cancel();
        }
    });

    serve_listener(listener, config.secret, access, shutdown).await
}
