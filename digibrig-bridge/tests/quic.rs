use std::{net::SocketAddr, time::Duration};

use digirig_bridge::{
    Control, PCM_BYTES, PROTOCOL_VERSION, decode_audio, encode_audio, read_control, transport,
    write_control,
};
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::time;

#[tokio::test]
async fn authenticated_session_carries_audio_and_control_both_ways() {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let certificate = generated.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(generated.signing_key.serialize_der());
    let server = transport::server_endpoint(
        "127.0.0.1:0".parse().unwrap(),
        certificate.clone(),
        key.into(),
    )
    .unwrap();
    let server_addr = server.local_addr().unwrap();
    let client =
        transport::client_endpoint("127.0.0.1:0".parse::<SocketAddr>().unwrap(), certificate)
            .unwrap();
    let token = "0123456789abcdef0123456789abcdef";

    let server_task = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = transport::authenticate_server(&connection, token)
            .await
            .unwrap();
        write_control(
            &mut send,
            &Control::Ready {
                version: PROTOCOL_VERSION,
                cat_ptt_watchdog: true,
                teardown_watchdog: false,
                tx_lead_ms: 0,
                reliable_tx: false, staged_tx: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_control(&mut recv).await.unwrap(),
            Control::SetLines {
                rts: true,
                dtr: false
            }
        );
        write_control(
            &mut send,
            &Control::Serial {
                bytes: vec![1, 2, 3],
            },
        )
        .await
        .unwrap();
        let audio = time::timeout(Duration::from_secs(2), connection.read_datagram())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decode_audio(&audio).unwrap().0, 7);
        connection
            .send_datagram(encode_audio(8, &vec![42; PCM_BYTES]).unwrap().into())
            .unwrap();
        time::sleep(Duration::from_millis(100)).await;
        connection.close(0_u32.into(), b"done");
    });
    let connection = client
        .connect(server_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    let (mut send, mut recv) = transport::authenticate_client(&connection, token)
        .await
        .unwrap();
    write_control(
        &mut send,
        &Control::SetLines {
            rts: true,
            dtr: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_control(&mut recv).await.unwrap(),
        Control::Serial {
            bytes: vec![1, 2, 3]
        }
    );
    connection
        .send_datagram(encode_audio(7, &vec![17; PCM_BYTES]).unwrap().into())
        .unwrap();
    let audio = time::timeout(Duration::from_secs(2), connection.read_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decode_audio(&audio).unwrap(), (8, [42; PCM_BYTES]));
    server_task.await.unwrap();
    client.wait_idle().await;
}

#[tokio::test]
async fn incorrect_token_is_rejected() {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let certificate = generated.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(generated.signing_key.serialize_der());
    let server = transport::server_endpoint(
        "127.0.0.1:0".parse().unwrap(),
        certificate.clone(),
        key.into(),
    )
    .unwrap();
    let address = server.local_addr().unwrap();
    let client = transport::client_endpoint("127.0.0.1:0".parse().unwrap(), certificate).unwrap();
    let task = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        let result =
            transport::authenticate_server(&connection, "0123456789abcdef0123456789abcdef").await;
        assert!(result.is_err());
        connection.close(0_u32.into(), b"authentication failed");
    });
    let connection = client.connect(address, "localhost").unwrap().await.unwrap();
    assert!(
        transport::authenticate_client(&connection, "fedcba9876543210fedcba9876543210")
            .await
            .is_err()
    );
    task.await.unwrap();
    client.wait_idle().await;
}

#[tokio::test]
async fn untrusted_discovered_endpoint_cannot_complete_tls() {
    let expected = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let impostor = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(impostor.signing_key.serialize_der());
    let server = transport::server_endpoint(
        "127.0.0.1:0".parse().unwrap(),
        impostor.cert.der().clone(),
        key.into(),
    )
    .unwrap();
    let address = server.local_addr().unwrap();
    let client =
        transport::client_endpoint("127.0.0.1:0".parse().unwrap(), expected.cert.der().clone())
            .unwrap();
    let incoming = tokio::spawn(async move { server.accept().await.unwrap().await.is_err() });
    let result = time::timeout(
        Duration::from_secs(3),
        client.connect(address, "localhost").unwrap(),
    )
    .await
    .unwrap();
    assert!(result.is_err(), "untrusted server unexpectedly passed TLS");
    assert!(incoming.await.unwrap());
    client.wait_idle().await;
}
