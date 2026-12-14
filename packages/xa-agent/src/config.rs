use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use xa_protocol::{AGENT_DEFAULT_WS_PORT, DISCOVER_DEFAULT_PORT, InterruptMode};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub device_id: Option<String>,
    pub watcher: WatcherConfig,
    pub playback: PlaybackConfig,
    pub listen: ListenConfig,
    pub discovery: DiscoveryConfig,
    pub remote_servers: Vec<RemoteServerConfig>,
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

    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let body = toml::to_string_pretty(self).context("failed to serialize agent TOML config")?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, body)
            .with_context(|| format!("failed to write temp config {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to replace config {}", path.display()))?;
        Ok(())
    }

    pub fn upsert_remote_server(&mut self, next: RemoteServerConfig) -> Result<()> {
        if let Some(existing) = self.remote_servers.iter_mut().find(|r| r.id == next.id) {
            *existing = next;
        } else {
            self.remote_servers.push(next);
        }
        self.validate()
    }

    pub fn validate(&self) -> Result<()> {
        if self.listen.enabled {
            self.listen.socket_addr()?;
        }
        for remote in &self.remote_servers {
            let is_wss = remote.url.starts_with("wss://");
            let is_ws = remote.url.starts_with("ws://");
            if !is_wss && !(is_ws && remote.allow_insecure_ws) {
                bail!(
                    "remote server `{}` url `{}` must use `wss://` (set `allow_insecure_ws = true` to explicitly allow `ws://`)",
                    remote.id,
                    remote.url
                );
            }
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
pub struct ListenConfig {
    pub enabled: bool,
    pub bind_addr: String,
    pub secret: Option<String>,
}

impl Default for ListenConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind_addr: format!("0.0.0.0:{AGENT_DEFAULT_WS_PORT}"),
            secret: None,
        }
    }
}

impl ListenConfig {
    pub fn socket_addr(&self) -> Result<SocketAddr> {
        self.bind_addr
            .parse::<SocketAddr>()
            .with_context(|| format!("invalid listen.bind_addr `{}`", self.bind_addr))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    pub udp_port: u16,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            udp_port: DISCOVER_DEFAULT_PORT,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteServerConfig {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub allow_insecure_ws: bool,
    #[serde(default = "default_reconnect_initial_ms")]
    pub reconnect_initial_ms: u64,
    #[serde(default = "default_reconnect_max_ms")]
    pub reconnect_max_ms: u64,
}

fn default_reconnect_initial_ms() -> u64 {
    1000
}

fn default_reconnect_max_ms() -> u64 {
    30_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_insecure_remote_ws_unless_explicitly_allowed() {
        let mut cfg = AgentConfig::default();
        cfg.remote_servers.push(RemoteServerConfig {
            id: "s1".into(),
            url: "ws://example.com/ws".into(),
            secret: Some("tok".into()),
            allow_insecure_ws: false,
            reconnect_initial_ms: 1000,
            reconnect_max_ms: 30_000,
        });
        assert!(cfg.validate().is_err());

        cfg.remote_servers[0].allow_insecure_ws = true;
        assert!(cfg.validate().is_ok());
    }
}
