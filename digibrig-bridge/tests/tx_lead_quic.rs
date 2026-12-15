use std::net::SocketAddr;

use digirig_bridge::{self as protocol, Control, transport};
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// Answers like the router: a lead only for a client that asked for one.
async fn handshake(client_wants_lead: bool, router_offers: u32) -> (bool, u32) {
    let generated = rcgen::generate_simple_self_signed(vec!["digibrig".to_owned()]).unwrap();
    let certificate = generated.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(generated.signing_key.serialize_der());
    let server = transport::server_endpoint(
        "127.0.0.1:0".parse().unwrap(),
        certificate.clone(),
        key.into(),
    )
    .unwrap();
    let address = server.local_addr().unwrap();
    let router = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        let mut accepted = transport::authenticate_server_with_capabilities(&connection, TOKEN)
            .await
            .unwrap();
        let ready = Control::Ready {
            version: protocol::PROTOCOL_VERSION,
            cat_ptt_watchdog: true,
            teardown_watchdog: true,
            tx_lead_ms: router_offers,
            reliable_tx: false, staged_tx: false,
        };
        protocol::write_control(&mut accepted.send, &ready)
            .await
            .unwrap();
        connection.closed().await;
        accepted.tx_lead
    });
    let client =
        transport::client_endpoint("127.0.0.1:0".parse::<SocketAddr>().unwrap(), certificate)
            .unwrap();
    let connection = client.connect(address, "digibrig").unwrap().await.unwrap();
    let handshake =
        transport::authenticate_client_with_options(&connection, TOKEN, client_wants_lead)
            .await
            .unwrap();
    connection.close(0_u32.into(), b"done");
    (router.await.unwrap(), handshake.tx_lead_ms)
}

#[tokio::test]
async fn a_client_gets_the_lead_it_asked_for() {
    assert_eq!(
        handshake(true, protocol::TX_LEAD_MS).await,
        (true, protocol::TX_LEAD_MS)
    );
}

#[tokio::test]
async fn an_older_router_leaves_the_client_in_real_time() {
    assert_eq!(handshake(true, 0).await, (true, 0));
}

#[tokio::test]
async fn an_unrequested_lead_is_ignored() {
    assert_eq!(handshake(false, protocol::TX_LEAD_MS).await, (false, 0));
}
