//! QUIC client policy and spectrum wire format shared with FT8YL.
use anyhow::Result;
use quinn::{Endpoint, rustls};
use std::{net::SocketAddr, sync::Arc, time::Duration};

pub const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
pub const SPECTRUM_PRIORITY: i32 = -10;
pub const SAMPLE_RATE: u32 = 96_000;
pub const IQ01: [u8; 4] = *b"IQ01";
pub const IQ02: [u8; 4] = *b"IQ02";
pub const IQ01_BINS: usize = 8192;
pub const IQ02_BINS: usize = 16384;
pub const ROW_REQUEST: u8 = 1;
/// Requested client UDP receive buffer. One UI freezes a backgrounded app for up to 1.5 s;
/// the default 384 KiB held about 90 RX12 datagrams and the kernel dropped the rest.
pub const CLIENT_RECEIVE_BUFFER: usize = 4 << 20;

/// What `Endpoint::client` binds, with room for RX12 to queue while the client is frozen.
pub fn client_socket(address: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(address), Type::DGRAM, Some(Protocol::UDP))?;
    if address.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    // The kernel caps this at net.core.rmem_max; a smaller buffer still works.
    let _ = socket.set_recv_buffer_size(CLIENT_RECEIVE_BUFFER);
    socket.bind(&address.into())?;
    Ok(socket.into())
}

/// Decline server-pushed spectrum before connecting when no reader is installed.
pub fn client_endpoint_with_spectrum(
    address: SocketAddr,
    certificate: rustls::pki_types::CertificateDer<'static>,
    receive_spectrum: bool,
) -> Result<Endpoint> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate)?;
    let mut config = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
    let mut transport = quinn::TransportConfig::default();
    if !receive_spectrum {
        transport.max_concurrent_uni_streams(0_u8.into());
    }
    transport.max_idle_timeout(Some(CONNECTION_TIMEOUT.try_into()?));
    transport.keep_alive_interval(Some(Duration::from_secs(1)));
    config.transport_config(Arc::new(transport));
    let runtime = quinn::default_runtime().ok_or_else(|| anyhow::anyhow!("no async runtime"))?;
    let mut endpoint =
        Endpoint::new(quinn::EndpointConfig::default(), None, client_socket(address)?, runtime)?;
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

/// Client uni stream per armed window: magic, u64 epoch, then u16-length
/// prefixed encode_audio packets. All integers are big-endian.
pub const TX_STREAM: [u8; 4] = *b"TX01";

/// Optional TX03: magic, next u64 epoch, fixed raw S16LE prefix, GO marker,
/// then TX01 length-prefixed packets starting at sequence TX_PREFIX_FRAMES.
/// The prefix (2 s) covers a phone stall right after GO, before the sender has built its lead.
/// TX02 carried 48 frames; a new magic keeps old clients and routers from misreading each other.
pub const TX_STAGED: [u8; 4] = *b"TX03";
pub const TX_PREFIX_FRAMES: usize = 200;
pub const TX_ACTIVATE: [u8; 2] = *b"GO";
/// Router-initiated bidirectional stream: magic and the staged uni stream index.
pub const TX_READY: [u8; 4] = *b"TXOK";

/// 10 ms of filtered mono S16LE, identified independently on each datagram.
pub const RX12: [u8; 4] = *b"RX12";
pub const RX12_SAMPLES: usize = 120;
pub const RX12_BYTES: usize = 8 + RX12_SAMPLES * 2;

#[cfg(test)]
mod tests {
    #[test]
    fn the_client_socket_holds_seconds_of_receive_audio() {
        let socket = super::client_socket("127.0.0.1:0".parse().unwrap()).unwrap();
        let limit: usize = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let size = socket2::SockRef::from(&socket).recv_buffer_size().unwrap();
        assert!(size >= super::CLIENT_RECEIVE_BUFFER.min(limit), "receive buffer {size}");
    }
}
