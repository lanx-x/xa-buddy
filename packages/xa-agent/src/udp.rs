use tokio::net::UdpSocket;
use xa_agent_protocol::UdpDatagram;

pub async fn send(packet: &UdpDatagram) -> anyhow::Result<()> {
    packet.validate().map_err(anyhow::Error::msg)?;
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket.set_broadcast(true)?;
    socket
        .send_to(&packet.payload, (packet.address, packet.port))
        .await?;
    Ok(())
}
