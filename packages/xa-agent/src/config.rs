use std::collections::HashMap;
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
    pub audio: AudioConfig,
    pub server: ServerConfig,
}

/// Optional audio capture profile overrides for non-LX06 speakers/firmware.
/// Built-in profiles already cover LX06; these entries let operators adapt a
/// new model or firmware without rebuilding `xa-agent`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioConfig {
    /// Global profile override for this host (highest precedence).
    pub profile: Option<AudioProfileOverride>,
    /// Per-model overrides keyed by `micocfg_model` value (matched case-insensitively).
    pub models: HashMap<String, AudioProfileOverride>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioProfileOverride {
    #[serde(default)]
    pub half_duplex: Option<AlsaCaptureOverride>,
    #[serde(default)]
    pub full_duplex: Option<FullDuplexOverride>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlsaCaptureOverride {
    #[serde(default)]
    pub device: Option<String>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub channels: Option<u8>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub s32_shift: Option<u8>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FullDuplexOverride {
    /// Set false to disable echo-reference capture on this model.
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub capture: Option<AlsaCaptureOverride>,
    #[serde(default)]
    pub mic_channel: Option<u8>,
    #[serde(default)]
    pub reference_channel: Option<u8>,
    #[serde(default)]
    pub output_sample_rate: Option<u32>,
    #[serde(default)]
    pub mic_gain_db: Option<i8>,
    #[serde(default)]
    pub render_gain_db: Option<i8>,
    /// ALSA mixer enum control to enable before echo-reference capture.
    #[serde(default)]
    pub loopback_control: Option<String>,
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

    #[test]
    fn parses_audio_profile_overrides_from_toml() {
        let cfg: AgentConfig = toml::from_str(
            r#"
[audio.models.LX06]
[audio.models.LX06.half_duplex]
device = "custom_capture"
sample_rate = 48000
channels = 2
format = "S16_LE"
s32_shift = 0

[audio.models.LX06.full_duplex]
enabled = true
mic_channel = 5
reference_channel = 6
output_sample_rate = 16000
mic_gain_db = 24
render_gain_db = 10
loopback_control = "Loopback Enable"

[audio.models.LX06.full_duplex.capture]
device = "custom_capture"
sample_rate = 48000
channels = 8
format = "S32_LE"
s32_shift = 16

[audio.profile.half_duplex]
channels = 1
"#,
        )
        .unwrap();
        let model_cfg = cfg.audio.models.get("LX06").expect("model override parsed");
        let half = model_cfg.half_duplex.as_ref().unwrap();
        assert_eq!(half.device.as_deref(), Some("custom_capture"));
        assert_eq!(half.sample_rate, Some(48_000));
        let full = model_cfg.full_duplex.as_ref().unwrap();
        assert_eq!(full.enabled, Some(true));
        assert_eq!(full.mic_channel, Some(5));
        assert_eq!(full.reference_channel, Some(6));
        assert_eq!(full.loopback_control.as_deref(), Some("Loopback Enable"));
        let full_capture = full.capture.as_ref().unwrap();
        assert_eq!(full_capture.channels, Some(8));
        assert_eq!(full_capture.format.as_deref(), Some("S32_LE"));
        let global_half = cfg.audio.profile.as_ref().unwrap().half_duplex.as_ref().unwrap();
        assert_eq!(global_half.channels, Some(1));
    }
}
