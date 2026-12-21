//! Data-driven ALSA capture profiles for Xiaomi/Linux speakers.
//!
//! Built-in profiles are keyed by `micocfg_model` (for example `LX06`). New
//! models or firmware revisions with a different ALSA PCM name, channel layout
//! or sample format can be described through `[audio.models.<MODEL>]` or
//! `[audio.profile]` in `agent.toml` without rebuilding the agent.

use crate::config::{
    AlsaCaptureOverride, AudioConfig, AudioProfileOverride, FullDuplexOverride,
};

/// ALSA capture parameters for one input role (half-duplex or echo-reference).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlsaCaptureProfile {
    pub device: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
    pub s32_shift: u8,
}

impl Default for AlsaCaptureProfile {
    fn default() -> Self {
        Self {
            device: "default".to_string(),
            sample_rate: 16_000,
            channels: 1,
            format: "S16_LE".to_string(),
            s32_shift: 0,
        }
    }
}

impl AlsaCaptureProfile {
    fn apply(&mut self, ov: &AlsaCaptureOverride) {
        if let Some(device) = &ov.device {
            if !device.trim().is_empty() {
                self.device = device.clone();
            }
        }
        if let Some(sample_rate) = ov.sample_rate {
            self.sample_rate = sample_rate;
        }
        if let Some(channels) = ov.channels {
            self.channels = channels;
        }
        if let Some(format) = &ov.format {
            if !format.trim().is_empty() {
                self.format = format.to_ascii_uppercase();
            }
        }
        if let Some(s32_shift) = ov.s32_shift {
            self.s32_shift = s32_shift.min(24);
        }
    }
}

/// Configures `AlsaUplinkInput` to extract a synchronized `(mic, reference)`
/// channel pair from a multi-channel ALSA capture device and emit a compact
/// 2-channel `S16_LE` stream with `echo_reference` metadata for server-side AEC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlsaEchoRefConfig {
    /// Zero-based channel index in the raw ALSA stream carrying the microphone.
    pub mic_channel: u8,
    /// Zero-based channel index in the raw ALSA stream carrying the playback reference.
    pub reference_channel: u8,
    /// Target uplink sample rate (must equal capture `sample_rate`, or `16_000`
    /// when capturing natively at `48_000` Hz to avoid ALSA software resampling).
    pub output_sample_rate: u32,
    /// Post-AEC microphone gain in dB reported to `xa-server`.
    pub mic_gain_db: i8,
    /// Render power gain compensation in dB reported to `xa-server`.
    pub render_gain_db: i8,
}

/// Full-duplex echo-reference capture profile for one device model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EchoRefProfile {
    pub capture: AlsaCaptureProfile,
    pub config: AlsaEchoRefConfig,
    /// Optional ALSA mixer enum control (e.g. `Loopback Enable`) that must be
    /// enabled before capture so the hardware reference lane is active.
    pub loopback_control: Option<String>,
}

impl Default for EchoRefProfile {
    fn default() -> Self {
        Self {
            capture: AlsaCaptureProfile::default(),
            config: AlsaEchoRefConfig {
                mic_channel: 0,
                reference_channel: 1,
                output_sample_rate: 16_000,
                mic_gain_db: 0,
                render_gain_db: 0,
            },
            loopback_control: None,
        }
    }
}

impl EchoRefProfile {
    fn apply(&mut self, ov: &FullDuplexOverride) {
        if let Some(capture) = &ov.capture {
            self.capture.apply(capture);
        }
        if let Some(mic_channel) = ov.mic_channel {
            self.config.mic_channel = mic_channel;
        }
        if let Some(reference_channel) = ov.reference_channel {
            self.config.reference_channel = reference_channel;
        }
        if let Some(output_sample_rate) = ov.output_sample_rate {
            self.config.output_sample_rate = output_sample_rate;
        }
        if let Some(mic_gain_db) = ov.mic_gain_db {
            self.config.mic_gain_db = mic_gain_db;
        }
        if let Some(render_gain_db) = ov.render_gain_db {
            self.config.render_gain_db = render_gain_db;
        }
        if let Some(loopback_control) = &ov.loopback_control {
            let trimmed = loopback_control.trim();
            self.loopback_control = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
    }
}

/// Complete audio capture profile for a speaker model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioProfile {
    pub half_duplex: AlsaCaptureProfile,
    pub full_duplex: Option<EchoRefProfile>,
}

impl AudioProfile {
    /// Built-in LX06 layout: 48 kHz 8-channel `S32_LE` dsnoop stream with six
    /// microphones (ch0..5) and post-volume loopback reference (ch6..7).
    pub fn lx06() -> Self {
        Self {
            half_duplex: AlsaCaptureProfile {
                device: "noop".to_string(),
                sample_rate: 16_000,
                channels: 4,
                format: "S32_LE".to_string(),
                s32_shift: 16,
            },
            full_duplex: Some(EchoRefProfile {
                capture: AlsaCaptureProfile {
                    device: "noop".to_string(),
                    sample_rate: 48_000,
                    channels: 8,
                    format: "S32_LE".to_string(),
                    s32_shift: 16,
                },
                config: AlsaEchoRefConfig {
                    mic_channel: 5,
                    reference_channel: 6,
                    output_sample_rate: 16_000,
                    // Raw LX06 MEMS mics precede firmware AGC; loopback is post-volume.
                    mic_gain_db: 24,
                    render_gain_db: 10,
                },
                loopback_control: Some("Loopback Enable".to_string()),
            }),
        }
    }

    /// Portable fallback for models without a dedicated layout description.
    pub fn portable_default() -> Self {
        Self {
            half_duplex: AlsaCaptureProfile::default(),
            full_duplex: None,
        }
    }

    /// Resolves the profile for `model`, applying agent config overrides on top
    /// of the built-in table. `[audio.profile]` has the highest precedence.
    pub fn resolve(model: &str, audio: &AudioConfig) -> Self {
        let mut profile = builtin_for_model(model);
        let trimmed = model.trim();
        if let Some((_, override_cfg)) = audio
            .models
            .iter()
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(trimmed))
        {
            profile.apply(override_cfg);
        }
        if let Some(override_cfg) = &audio.profile {
            profile.apply(override_cfg);
        }
        profile
    }

    fn apply(&mut self, ov: &AudioProfileOverride) {
        if let Some(half_duplex) = &ov.half_duplex {
            self.half_duplex.apply(half_duplex);
        }
        if let Some(full_duplex) = &ov.full_duplex {
            if full_duplex.enabled == Some(false) {
                self.full_duplex = None;
            } else if let Some(existing) = self.full_duplex.as_mut() {
                existing.apply(full_duplex);
            } else if full_duplex.enabled == Some(true) || full_duplex.is_configured() {
                let mut profile = EchoRefProfile::default();
                profile.apply(full_duplex);
                self.full_duplex = Some(profile);
            }
        }
    }
}

/// Built-in model profile table. Unknown models fall back to portable defaults.
pub fn builtin_for_model(model: &str) -> AudioProfile {
    match model.trim().to_ascii_uppercase().as_str() {
        "LX06" => AudioProfile::lx06(),
        _ => AudioProfile::portable_default(),
    }
}

impl FullDuplexOverride {
    fn is_configured(&self) -> bool {
        self.capture.is_some()
            || self.mic_channel.is_some()
            || self.reference_channel.is_some()
            || self.output_sample_rate.is_some()
            || self.mic_gain_db.is_some()
            || self.render_gain_db.is_some()
            || self.loopback_control.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_lx06_profile_matches_verified_hardware_layout() {
        let profile = AudioProfile::resolve("lx06", &AudioConfig::default());
        assert_eq!(profile.half_duplex.device, "noop");
        assert_eq!(profile.half_duplex.sample_rate, 16_000);
        assert_eq!(profile.half_duplex.channels, 4);
        assert_eq!(profile.half_duplex.format, "S32_LE");
        assert_eq!(profile.half_duplex.s32_shift, 16);
        let full = profile.full_duplex.expect("LX06 must have echo-ref profile");
        assert_eq!(full.capture.device, "noop");
        assert_eq!(full.capture.sample_rate, 48_000);
        assert_eq!(full.capture.channels, 8);
        assert_eq!(full.config.mic_channel, 5);
        assert_eq!(full.config.reference_channel, 6);
        assert_eq!(full.config.output_sample_rate, 16_000);
        assert_eq!(full.config.mic_gain_db, 24);
        assert_eq!(full.config.render_gain_db, 10);
        assert_eq!(full.loopback_control.as_deref(), Some("Loopback Enable"));
    }

    #[test]
    fn unknown_model_defaults_to_portable_half_duplex() {
        let profile = AudioProfile::resolve("LX05A", &AudioConfig::default());
        assert_eq!(profile.half_duplex, AlsaCaptureProfile::default());
        assert!(profile.full_duplex.is_none());
    }

    #[test]
    fn config_overrides_merge_by_model_case_insensitively_and_global_wins() {
        let mut cfg = AudioConfig::default();
        cfg.models.insert(
            "lx06".to_string(),
            AudioProfileOverride {
                half_duplex: Some(AlsaCaptureOverride {
                    channels: Some(2),
                    format: Some("s16_le".into()),
                    s32_shift: Some(0),
                    ..Default::default()
                }),
                full_duplex: Some(FullDuplexOverride {
                    reference_channel: Some(4),
                    mic_gain_db: Some(12),
                    ..Default::default()
                }),
            },
        );
        cfg.profile = Some(AudioProfileOverride {
            half_duplex: Some(AlsaCaptureOverride {
                device: Some("custom_capture".into()),
                ..Default::default()
            }),
            ..Default::default()
        });

        let profile = AudioProfile::resolve("LX06", &cfg);
        assert_eq!(profile.half_duplex.device, "custom_capture");
        assert_eq!(profile.half_duplex.channels, 2);
        assert_eq!(profile.half_duplex.format, "S16_LE");
        assert_eq!(profile.half_duplex.s32_shift, 0);
        let full = profile.full_duplex.unwrap();
        assert_eq!(full.capture.device, "noop");
        assert_eq!(full.config.reference_channel, 4);
        assert_eq!(full.config.mic_gain_db, 12);
        assert_eq!(full.config.mic_channel, 5);
    }

    #[test]
    fn config_can_disable_or_define_full_duplex_for_new_model() {
        let mut cfg = AudioConfig::default();
        cfg.models.insert(
            "LX06".to_string(),
            AudioProfileOverride {
                full_duplex: Some(FullDuplexOverride {
                    enabled: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(AudioProfile::resolve("LX06", &cfg).full_duplex.is_none());

        let mut cfg = AudioConfig::default();
        cfg.models.insert(
            "LX05A".to_string(),
            AudioProfileOverride {
                half_duplex: Some(AlsaCaptureOverride {
                    device: Some("hw:0,3".into()),
                    sample_rate: Some(48_000),
                    channels: Some(2),
                    format: Some("S16_LE".into()),
                    s32_shift: Some(0),
                }),
                full_duplex: Some(FullDuplexOverride {
                    enabled: Some(true),
                    capture: Some(AlsaCaptureOverride {
                        device: Some("hw:0,3".into()),
                        sample_rate: Some(48_000),
                        channels: Some(4),
                        format: Some("S32_LE".into()),
                        s32_shift: Some(16),
                    }),
                    mic_channel: Some(0),
                    reference_channel: Some(3),
                    output_sample_rate: Some(16_000),
                    mic_gain_db: Some(18),
                    render_gain_db: Some(6),
                    loopback_control: Some("Loopback Enable".into()),
                }),
            },
        );
        let profile = AudioProfile::resolve("lx05a", &cfg);
        assert_eq!(profile.half_duplex.device, "hw:0,3");
        assert_eq!(profile.half_duplex.channels, 2);
        let full = profile.full_duplex.unwrap();
        assert_eq!(full.capture.channels, 4);
        assert_eq!(full.config.mic_channel, 0);
        assert_eq!(full.config.reference_channel, 3);
    }
}
