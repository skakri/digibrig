//! Authenticated QUIC setup and control-channel handshake.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use quinn::{self, Connection, Endpoint, RecvStream, SendStream, rustls};
use subtle::ConstantTimeEq;
use tokio::{sync::mpsc, task::JoinHandle, time};

use crate::{Control, PROTOCOL_VERSION, read_control, write_control};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Keep frame reads in their own task: cancelling a partial read loses framing.
pub fn control_messages(
    mut receive: RecvStream,
) -> (JoinHandle<()>, mpsc::Receiver<std::io::Result<Control>>) {
    let (send, receiver) = mpsc::channel(32);
    let task = tokio::spawn(async move {
        loop {
            let message = read_control(&mut receive).await;
            let failed = message.is_err();
            if send.send(message).await.is_err() || failed {
                break;
            }
        }
    });
    (task, receiver)
}

pub fn server_endpoint(
    address: SocketAddr,
    certificate: rustls::pki_types::CertificateDer<'static>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
) -> Result<Endpoint> {
    let mut config = quinn::ServerConfig::with_single_cert(vec![certificate], key)?;
    let transport = Arc::get_mut(&mut config.transport).context("shared transport config")?;
    transport.max_concurrent_uni_streams(0_u8.into());
    transport.max_concurrent_bidi_streams(1_u8.into());
    transport.max_idle_timeout(Some(Duration::from_secs(5).try_into()?));
    // Sessions run one at a time; a flood of queued handshakes must not exhaust router memory.
    config.max_incoming(8);
    config.incoming_buffer_size_total(1 << 20);
    Ok(Endpoint::server(config, address)?)
}

pub fn client_endpoint(
    address: SocketAddr,
    certificate: rustls::pki_types::CertificateDer<'static>,
) -> Result<Endpoint> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate)?;
    let mut config = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(5).try_into()?));
    transport.keep_alive_interval(Some(Duration::from_secs(1)));
    config.transport_config(Arc::new(transport));
    let mut endpoint = Endpoint::client(address)?;
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

pub async fn authenticate_server(
    connection: &Connection,
    expected_token: &str,
) -> Result<(SendStream, RecvStream)> {
    if expected_token.len() < 32 {
        bail!("authentication token must contain at least 32 bytes");
    }
    let (send, mut recv) = time::timeout(HANDSHAKE_TIMEOUT, connection.accept_bi()).await??;
    let message = time::timeout(HANDSHAKE_TIMEOUT, read_control(&mut recv)).await??;
    match message {
        Control::Authenticate { token }
            if bool::from(token.as_bytes().ct_eq(expected_token.as_bytes())) => {}
        _ => bail!("authentication failed"),
    }
    Ok((send, recv))
}

/// The capability is absent on older routers, which must remain receive-only for CAT PTT.
pub struct ClientHandshake {
    pub send: SendStream,
    pub receive: RecvStream,
    pub cat_ptt_watchdog: bool,
    pub teardown_watchdog: bool,
}

pub async fn authenticate_client_with_capabilities(
    connection: &Connection,
    token: &str,
) -> Result<ClientHandshake> {
    if token.len() < 32 {
        bail!("authentication token must contain at least 32 bytes");
    }
    let (mut send, mut receive) = connection.open_bi().await?;
    write_control(
        &mut send,
        &Control::Authenticate {
            token: token.to_owned(),
        },
    )
    .await?;
    match time::timeout(HANDSHAKE_TIMEOUT, read_control(&mut receive)).await?? {
        Control::Ready {
            version,
            cat_ptt_watchdog,
            teardown_watchdog,
        } if version == PROTOCOL_VERSION => Ok(ClientHandshake {
            send,
            receive,
            cat_ptt_watchdog,
            teardown_watchdog,
        }),
        _ => bail!("server rejected authentication or protocol version"),
    }
}

pub async fn authenticate_client(
    connection: &Connection,
    token: &str,
) -> Result<(SendStream, RecvStream)> {
    let handshake = authenticate_client_with_capabilities(connection, token).await?;
    Ok((handshake.send, handshake.receive))
}
