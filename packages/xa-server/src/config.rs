use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use serde::{Deserialize, Serialize};
use xa_protocol::InterruptMode;

#[derive(Debug, Parser)]
#[command(name = "xa-server", about = "xa-companion microkernel server")]
pub struct Cli {
    /// Optional path to server TOML config file
    #[arg(short, long)]
    pub config: Option<PathBuf>,

    /// Override HTTP/WS bind address (e.g., 0.0.0.0:37890)
    #[arg(long)]
    pub bind: Option<String>,

    /// Override persistent data directory (env: XA_DATA_DIR)
    #[arg(long)]
    pub data_dir: Option<PathBuf>,

    /// Override built-in skills directory (env: XA_SKILLS_DIR)
    #[arg(long)]
    pub skills_dir: Option<PathBuf>,

    /// Override user custom/mounted skills directory (env: XA_CUSTOM_SKILLS_DIR, default: <data_dir>/custom-skills)
    #[arg(long)]
    pub custom_skills_dir: Option<PathBuf>,

    /// Optional speaker IP/hostname to probe & auto-bind on startup (e.g., xiaoai.lan)
    #[arg(long)]
    pub agent_ip: Option<String>,

    /// Optional speaker WebSocket port used with --agent-ip (default: 9090)
    #[arg(long, default_value_t = xa_protocol::AGENT_DEFAULT_WS_PORT)]
    pub ws_port: u16,

    /// Optional Bearer secret used with --agent-ip
    #[arg(long)]
    pub secret: Option<String>,

    /// Voice preemption interrupt mode when a skill claims a command ("soft" or "hard")
    #[arg(long)]
    pub interrupt_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_server_id")]
    pub server_id: String,
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_skills_dir")]
    pub skills_dir: PathBuf,
    #[serde(default)]
    pub custom_skills_dir: Option<PathBuf>,
    #[serde(default = "default_voice_interrupt_mode")]
    pub voice_interrupt_mode: InterruptMode,
    #[serde(default)]
    pub admin_token: Option<String>,
    #[serde(default)]
    pub agent_reverse_secret: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            server_id: default_server_id(),
            bind_addr: default_bind_addr(),
            data_dir: default_data_dir(),
            skills_dir: default_skills_dir(),
            custom_skills_dir: None,
            voice_interrupt_mode: default_voice_interrupt_mode(),
            admin_token: None,
            agent_reverse_secret: None,
        }
    }
}

impl ServerConfig {
    pub fn load(cli: &Cli) -> Result<Self> {
        let mut cfg = if let Some(path) = &cli.config {
            Self::from_file(path)?
        } else {
            Self::default()
        };

        if let Some(bind) = &cli.bind {
            cfg.bind_addr = bind.clone();
        }
        if let Some(data_dir) = cli
            .data_dir
            .clone()
            .or_else(|| env_path("XA_DATA_DIR"))
        {
            cfg.data_dir = data_dir;
        }
        if let Some(skills_dir) = cli
            .skills_dir
            .clone()
            .or_else(|| env_path("XA_SKILLS_DIR"))
        {
            cfg.skills_dir = skills_dir;
        }
        if let Some(custom_skills_dir) = cli
            .custom_skills_dir
            .clone()
            .or_else(|| env_path("XA_CUSTOM_SKILLS_DIR"))
        {
            cfg.custom_skills_dir = Some(custom_skills_dir);
        }
        if let Some(mode) = cli.interrupt_mode.as_deref() {
            cfg.voice_interrupt_mode = match mode.to_ascii_lowercase().as_str() {
                "hard" => InterruptMode::Hard,
                _ => InterruptMode::Soft,
            };
        }
        Ok(cfg)
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read server config {path:?}"))?;
        toml::from_str(&raw).with_context(|| format!("failed to parse TOML config {path:?}"))
    }

    pub fn resolved_custom_skills_dir(&self) -> PathBuf {
        self.custom_skills_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("custom-skills"))
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn default_server_id() -> String {
    "xa-server-main".to_string()
}

fn default_bind_addr() -> String {
    if cfg!(debug_assertions) {
        // Development (`cargo run`) uses 37891 so it does not collide with
        // an installed launchd/systemd production service on 37890.
        "0.0.0.0:37891".to_string()
    } else {
        "0.0.0.0:37890".to_string()
    }
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

fn default_skills_dir() -> PathBuf {
    let local = PathBuf::from("skills");
    if local.is_dir() {
        return local;
    }
    let monorepo = PathBuf::from("packages/xa-server/xa-skill");
    if monorepo.is_dir() {
        return monorepo;
    }
    local
}

fn default_voice_interrupt_mode() -> InterruptMode {
    InterruptMode::Soft
}
