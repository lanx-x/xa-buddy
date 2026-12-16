use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use xa_agent_protocol::InterruptMode;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    pub device_id: Option<String>,
    pub watcher: WatcherConfig,
    pub playback: PlaybackConfig,
    pub server: ServerConfig,
}

impl AgentConfig {
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read agent config from {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config from {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        let url = &self.server.url;
        if !(url.starts_with("wss://")
            || (url.starts_with("ws://") && self.server.allow_insecure_ws))
        {
            bail!(
                "set server.url to wss://… or explicitly allow ws:// with server.allow_insecure_ws"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WatcherConfig {
    pub instruction_log_path: String,
    pub poll_interval_ms: u64,
    /// Enable embedded LD_PRELOAD hook inside `mico_aivs_lab` for zero-leak synchronous preemption.
    pub enable_aivs_hook: bool,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            instruction_log_path: "/tmp/mico_aivs_lab/instruction.log".to_string(),
            poll_interval_ms: 40,
            enable_aivs_hook: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackConfig {
    pub status_poll_interval_ms: u64,
    pub default_interrupt_mode: InterruptMode,
    pub alsa_device: Option<String>,
    /// Temporarily mute speaker volume during dialog suppression to prevent any audible factory TTS leakage.
    pub suppress_mute_volume: bool,
    /// Safety TTL (ms) after which dialog suppression auto-releases and restores volume.
    pub suppress_ttl_ms: u64,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            status_poll_interval_ms: 1000,
            default_interrupt_mode: InterruptMode::Soft,
            alsa_device: None,
            suppress_mute_volume: true,
            suppress_ttl_ms: 12_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub url: String,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub allow_insecure_ws: bool,
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            secret: None,
            allow_insecure_ws: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_insecure_remote_ws_unless_explicitly_allowed() {
        let mut cfg = AgentConfig::default();
        assert!(cfg.validate().is_err());
        cfg.server.url = "ws://example.local/api/v1/agent/ws".into();
        assert!(cfg.validate().is_err());
        cfg.server.allow_insecure_ws = true;
        cfg.validate().unwrap();
        assert!(toml::from_str::<AgentConfig>("[[remote_servers]]").is_err());
    }
}
