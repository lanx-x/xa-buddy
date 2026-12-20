use serde::{Deserialize, Serialize};
/// High-level voice input mode controlled by the server.
/// Hardware capture backends and their automatic fallback stay inside `xa-agent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoiceInputMode {
    /// Local transcript pipeline (for example native hook first, log polling fallback).
    #[default]
    Local,
    /// Continuous microphone audio stream for external engines such as `xa-voice`.
    AudioStream,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputCapability {
    PcmStream,
    MediaUrl,
    NativeTts,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeTtsVoice {
    pub id: String,
    #[serde(default)]
    pub label: String,
}

/// Per-request native TTS voice selection capability. Only reported by a speaker
/// after verifying that its native TTS backend supports selecting a voice for a
/// single utterance without changing the device's global stock voice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct NativeTtsCapability {
    #[serde(default)]
    pub per_request_voice: bool,
    #[serde(default)]
    pub voices: Vec<NativeTtsVoice>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioDuplex {
    /// Speaker can capture while playing only after pausing/ignoring uplink.
    #[default]
    Half,
    /// Speaker handles its own echo so uplink can stay active during playback.
    Full,
}

/// High-level bidirectional audio-session capability. Hardware details such as capture
/// backend selection, sample formats, channels and echo cancellation implementation
/// stay inside the speaker/agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AudioSessionCapability {
    #[serde(default)]
    pub duplex: AudioDuplex,
    #[serde(default)]
    pub echo_reference: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SpeakerCapabilities {
    #[serde(default)]
    pub reopen_mic: bool,
    #[serde(default)]
    pub capture_all: bool,
    #[serde(default)]
    pub send_udp: bool,
    #[serde(default)]
    pub outputs: Vec<OutputCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_tts: Option<NativeTtsCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_session: Option<AudioSessionCapability>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    Playing,
    Paused,
    Idle,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackEvent {
    StateChanged,
    Finished,
}

/// Standard audio arbitration priority tiers.
pub mod priority {
    pub const EMERGENCY: i32 = 100;
    pub const VOICE: i32 = 75;
    pub const REMINDER: i32 = 50;
    pub const MUSIC: i32 = 25;
    pub const BACKGROUND: i32 = 10;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Agent,
    Cloud,
}

impl BackendKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Cloud => "cloud",
        }
    }
}

/// One datagram sent from the speaker's local network.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UdpDatagram {
    pub address: std::net::Ipv4Addr,
    pub port: u16,
    pub payload: Vec<u8>,
}

impl UdpDatagram {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(self.address.is_private()
            || self.address.is_broadcast()
            || self.address.is_link_local())
        {
            return Err("expected a LAN IPv4 or broadcast address");
        }
        self.validate_payload()
    }

    /// Local server delivery also supports host-only services.
    pub fn validate_server(&self) -> Result<(), &'static str> {
        if self.address.is_loopback() {
            self.validate_payload()
        } else {
            self.validate()
        }
    }

    fn validate_payload(&self) -> Result<(), &'static str> {
        if self.port == 0 {
            return Err("UDP port must be nonzero");
        }
        if !(1..=1400).contains(&self.payload.len()) {
            return Err("UDP payload must contain 1 to 1400 bytes");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_lan_datagrams() {
        let mut packet = UdpDatagram {
            address: "192.168.1.255".parse().unwrap(),
            port: 9,
            payload: vec![0; 1400],
        };
        assert!(packet.validate().is_ok());
        packet.address = std::net::Ipv4Addr::BROADCAST;
        assert!(packet.validate().is_ok());
        packet.payload.push(0);
        assert!(packet.validate().is_err());
        packet.payload.clear();
        assert!(packet.validate().is_err());
        packet.payload.push(255);
        packet.port = 0;
        assert!(packet.validate().is_err());
        packet.port = 1234;
        for ip in ["127.0.0.1", "203.0.113.1", "0.0.0.0"] {
            packet.address = ip.parse().unwrap();
            assert!(packet.validate().is_err());
        }
    }
}
