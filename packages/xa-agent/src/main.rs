#[cfg(any(target_os = "linux", test))]
mod audio_probe;
mod audio_profile;
mod config;
mod executor;
mod hook_bridge;
mod platform;
mod platforms;
mod suppress;
mod transport;
mod udp;
mod watcher;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;

use tokio::sync::{broadcast, watch};
use tracing::info;
use tracing_subscriber::EnvFilter;
use xa_agent_protocol::AgentMessage;

use crate::config::AgentConfig;
use crate::hook_bridge::SharedDialogDedup;
use crate::platform::{InputRouter, InputSink};
use crate::transport::{AgentRuntime, StandbyController};

#[derive(Debug, Parser)]
#[command(name = "xa-agent", about = "Lightweight speaker daemon for xa-buddy")]
struct Cli {
    /// Path to agent TOML configuration file
    #[arg(short, long)]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let config = Arc::new(AgentConfig::load_from_file(&cli.config)?);
    let platform = platforms::detect_platform(&config);
    platform.initialize(config.device_id.as_deref()).await?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (event_tx, _) = broadcast::channel::<AgentMessage>(128);
    let (audio_uplink_tx, _) = broadcast::channel::<Vec<u8>>(64);
    let sink = InputSink {
        event_tx: event_tx.clone(),
        audio_uplink_tx: audio_uplink_tx.clone(),
        dedup: SharedDialogDedup::new(),
    };
    let inputs = InputRouter::new(Arc::clone(&platform), sink);
    let standby = StandbyController::new(
        Arc::clone(&platform),
        inputs.clone(),
        event_tx.clone(),
        Duration::from_millis(config.playback.status_poll_interval_ms.max(250)),
    );

    // Ensure no stale bind mounts, hook files, or loopback overrides remain
    // from a previous crash on boot; xa-agent starts in zero-footprint standby
    // and runs audio capability probing only when Activate arrives.
    if let Err(err) = standby.enter_standby("initial startup standby").await {
        tracing::warn!(error = %err, "initial standby cleanup failed");
    }

    let device_info = platform.device_info(config.device_id.as_deref()).await;
    info!(
        device_id = %device_info.device_id,
        vendor = %device_info.vendor,
        model = %device_info.model,
        hostname = %device_info.hostname,
        "starting xa-agent"
    );

    let runtime = AgentRuntime {
        config: Arc::clone(&config),
        device_info: device_info.clone(),
        platform: Arc::clone(&platform),
        inputs: inputs.clone(),
        standby: Arc::clone(&standby),
        event_tx: event_tx.clone(),
        audio_uplink_tx,
        shutdown_tx: shutdown_tx.clone(),
        shutdown: shutdown_rx.clone(),
    };

    let task = transport::spawn_connector(config.server.clone(), runtime);
    wait_for_shutdown_signal(shutdown_rx.clone()).await;
    info!("received shutdown signal, disconnecting and cleaning up");

    let _ = shutdown_tx.send(true);
    if let Err(err) = standby.enter_standby("agent shutdown").await {
        tracing::warn!(error = %err, "agent shutdown cleanup failed");
    }

    let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    info!("xa-agent exited cleanly");
    Ok(())
}

async fn wait_for_shutdown_signal(mut shutdown_rx: watch::Receiver<bool>) {
    let internal_shutdown = async {
        while !*shutdown_rx.borrow() {
            if shutdown_rx.changed().await.is_err() {
                break;
            }
        }
    };

    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = internal_shutdown => {}
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = internal_shutdown => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}
