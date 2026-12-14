mod config;
mod executor;
mod hook_bridge;
mod platform;
mod platforms;
mod suppress;
mod transport;
mod watcher;
mod wol;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tracing::info;
use tracing_subscriber::EnvFilter;
use xa_protocol::AgentMessage;

use crate::config::AgentConfig;
use crate::hook_bridge::SharedDialogDedup;
use crate::platform::{InputRouter, InputSink};
use crate::transport::{AgentRuntime, StandbyController};

#[derive(Debug, Parser)]
#[command(name = "xa-agent", about = "Lightweight speaker daemon for xa-companion")]
struct Cli {
    /// Path to agent TOML configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let config_path = cli.config.clone();
    let cfg = match &config_path {
        Some(path) => AgentConfig::load_from_file(path)?,
        None => {
            let default_cfg = AgentConfig::default();
            default_cfg.validate()?;
            default_cfg
        }
    };
    let config = Arc::new(cfg);

    let (ws_listener, actual_ws_port) = if config.listen.enabled {
        let addr = config.listen.socket_addr()?;
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("failed to bind agent WebSocket listener on {addr}"))?;
        let bound_port = listener.local_addr()?.port();
        (Some(listener), bound_port)
    } else {
        (None, 0)
    };

    let platform = platforms::detect_platform(&config);
    let device_info = platform
        .device_info(actual_ws_port, config.device_id.as_deref())
        .await;
    info!(
        device_id = %device_info.device_id,
        vendor = %device_info.vendor,
        model = %device_info.model,
        hostname = %device_info.hostname,
        ws_port = device_info.ws_port,
        inputs = device_info.speaker_caps.inputs.len(),
        "starting xa-agent"
    );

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

    // Ensure no stale bind mounts or hook files remain from a previous crash on boot;
    // xa-agent starts in zero-footprint standby and wakes automatically when xa-server connects.
    standby.enter_standby("initial startup standby").await;

    let runtime = AgentRuntime {
        config: Arc::clone(&config),
        config_path,
        remote_targets: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        device_info: device_info.clone(),
        platform: Arc::clone(&platform),
        inputs: inputs.clone(),
        standby: Arc::clone(&standby),
        event_tx: event_tx.clone(),
        audio_uplink_tx,
        shutdown_tx: shutdown_tx.clone(),
        shutdown: shutdown_rx.clone(),
    };

    let mut tasks = Vec::new();

    // 1. Optional LAN WebSocket server (Listen mode)
    if let Some(listener) = ws_listener {
        tasks.push(transport::spawn_ws_listener(listener, runtime.clone()));
    }

    // 2. Optional outbound reverse-connect WebSocket sessions (1 speaker -> N servers)
    for remote in &config.remote_servers {
        tasks.push(transport::spawn_reverse_connector(
            remote.clone(),
            runtime.clone(),
        ));
    }

    wait_for_shutdown_signal(shutdown_rx.clone()).await;
    info!("received shutdown signal, stopping listeners and cleaning up");

    let _ = shutdown_tx.send(true);
    standby.enter_standby("agent shutdown").await;

    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        for handle in tasks {
            let _ = handle.await;
        }
    })
    .await;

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
        use tokio::signal::unix::{SignalKind, signal};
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
