use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// Produces raw microphone PCM audio stream -> forwarded to server / `xa-voice`.
    AudioStream,
    /// Produces already-transcribed text from a vendor/built-in ASR engine.
    Transcript,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputCapability {
    PcmStream,
    MediaUrl,
    NativeTts,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InputProviderDesc {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub kind: InputKind,
    /// Optional self-contained animated SVG diagram provided by the platform/driver.
    /// Uses theme CSS variables (`--sd-stroke`, `--sd-muted`, `--sd-box-fill`,
    /// `--sd-box-stroke`, `--sd-text`, `--sd-sub`, `--sd-accent`, `--sd-warn`,
    /// `--sd-amber`) so the Web UI remains completely vendor-agnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagram_svg: Option<String>,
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
    pub inputs: Vec<InputProviderDesc>,
    #[serde(default)]
    pub outputs: Vec<OutputCapability>,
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
