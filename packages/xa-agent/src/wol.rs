use anyhow::{Context, Result, bail};
use tokio::net::UdpSocket;
use tracing::info;

pub fn parse_mac(mac: &str) -> Result<[u8; 6]> {
    let parts: Vec<&str> = mac.split([':', '-']).collect();
    if parts.len() != 6 {
        bail!("invalid MAC address `{mac}`: expected 6 octets");
    }
    let mut bytes = [0u8; 6];
    for (idx, part) in parts.iter().enumerate() {
        bytes[idx] = u8::from_str_radix(part, 16)
            .with_context(|| format!("invalid hex octet `{part}` in MAC `{mac}`"))?;
    }
    Ok(bytes)
}

pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    packet
}

pub async fn send_wol(mac: &str, broadcast: &str, port: u16) -> Result<()> {
    let mac_bytes = parse_mac(mac)?;
    let packet = build_magic_packet(mac_bytes);
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("failed to bind UDP socket for WoL")?;
    socket
        .set_broadcast(true)
        .context("failed to enable UDP broadcast for WoL")?;
    let target = format!("{broadcast}:{port}");
    socket
        .send_to(&packet, &target)
        .await
        .with_context(|| format!("failed to send WoL magic packet to {target}"))?;
    info!(%mac, %target, "sent Wake-on-LAN magic packet");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_102_byte_magic_packet() {
        let mac = parse_mac("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);

        let dash_mac = parse_mac("00-11-22-33-44-55").unwrap();
        assert_eq!(dash_mac, [0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);

        let packet = build_magic_packet(mac);
        assert_eq!(&packet[..6], &[0xFF; 6]);
        for i in 0..16 {
            let start = 6 + i * 6;
            assert_eq!(&packet[start..start + 6], &mac);
        }
    }

    #[test]
    fn rejects_malformed_mac() {
        assert!(parse_mac("AA:BB:CC").is_err());
        assert!(parse_mac("ZZ:BB:CC:DD:EE:FF").is_err());
    }
}
