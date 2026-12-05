use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use digirig_bridge::{self as protocol, Control, cat_ptt::CatPtt, transport};
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    task::JoinHandle,
    time,
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

async fn fixture() -> (
    quinn::Endpoint,
    quinn::Connection,
    quinn::SendStream,
    quinn::RecvStream,
    io::DuplexStream,
    JoinHandle<()>,
) {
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
    let client =
        transport::client_endpoint("127.0.0.1:0".parse::<SocketAddr>().unwrap(), certificate)
            .unwrap();
    let (mut serial, radio) = io::duplex(1024);
    let task = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        let (mut send, receive) = transport::authenticate_server(&connection, TOKEN)
            .await
            .unwrap();
        protocol::write_control(
            &mut send,
            &Control::Ready {
                version: protocol::PROTOCOL_VERSION,
                cat_ptt_watchdog: true,
                teardown_watchdog: true,
            },
        )
        .await
        .unwrap();
        let (reader, mut messages) = transport::control_messages(receive);
        let mut lease = CatPtt::default();
        let mut timer = time::interval(Duration::from_millis(25));
        loop {
            tokio::select! {
                message = messages.recv() => match message {
                    Some(Ok(Control::CatPttStart { on, off })) => lease.start(&mut serial, &on, off, Instant::now()).await.unwrap(),
                    Some(Ok(Control::CatPttKeepalive)) => lease.refresh(Instant::now()),
                    Some(Ok(Control::CatPttStop)) => lease.release(&mut serial).await.unwrap(),
                    Some(Ok(Control::TeardownRegister { steps })) => {
                        lease.register_teardown(steps).unwrap();
                        protocol::write_control(&mut send, &Control::TeardownState { armed: false }).await.unwrap();
                    }
                    Some(Ok(Control::TeardownArm)) => {
                        lease.arm_registered(Instant::now()).unwrap();
                        protocol::write_control(&mut send, &Control::TeardownState { armed: true }).await.unwrap();
                    }
                    _ => break,
                },
                _ = timer.tick() => { lease.expire(&mut serial, Instant::now()).await.unwrap(); },
                _ = connection.closed() => break,
            }
        }
        lease.cleanup(&mut serial, Instant::now()).await.unwrap();
        reader.abort();
    });
    let connection = client.connect(address, "digibrig").unwrap().await.unwrap();
    let handshake = transport::authenticate_client_with_capabilities(&connection, TOKEN)
        .await
        .unwrap();
    assert!(handshake.cat_ptt_watchdog);
    (
        client,
        connection,
        handshake.send,
        handshake.receive,
        radio,
        task,
    )
}

#[tokio::test]
async fn registered_teardown_runs_in_order_on_disconnect() {
    let (_endpoint, connection, mut send, mut receive, mut radio, task) = fixture().await;
    protocol::write_control(
        &mut send,
        &Control::TeardownRegister {
            steps: vec![vec![1, 2], vec![3, 4]],
        },
    )
    .await
    .unwrap();
    assert_eq!(
        protocol::read_control(&mut receive).await.unwrap(),
        Control::TeardownState { armed: false }
    );
    connection.close(0_u32.into(), b"client disappeared");
    let mut bytes = [0; 4];
    time::timeout(Duration::from_secs(2), radio.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, [1, 2, 3, 4]);
    task.await.unwrap();
}

#[tokio::test]
async fn armed_teardown_expires_without_a_heartbeat() {
    let (_endpoint, connection, mut send, mut receive, mut radio, task) = fixture().await;
    protocol::write_control(
        &mut send,
        &Control::TeardownRegister {
            steps: vec![vec![0x31], vec![0x32]],
        },
    )
    .await
    .unwrap();
    assert_eq!(
        protocol::read_control(&mut receive).await.unwrap(),
        Control::TeardownState { armed: false }
    );
    protocol::write_control(&mut send, &Control::TeardownArm)
        .await
        .unwrap();
    assert_eq!(
        protocol::read_control(&mut receive).await.unwrap(),
        Control::TeardownState { armed: true }
    );
    let mut bytes = [0; 2];
    time::timeout(Duration::from_secs(2), radio.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, [0x31, 0x32]);
    connection.close(0_u32.into(), b"test finished");
    task.await.unwrap();
}

#[tokio::test]
async fn client_disconnection_sends_cat_unkey() {
    let (_endpoint, connection, mut send, _receive, mut radio, task) = fixture().await;
    protocol::write_control(
        &mut send,
        &Control::CatPttStart {
            on: vec![1, 2],
            off: vec![3, 4],
        },
    )
    .await
    .unwrap();
    let mut bytes = [0; 2];
    time::timeout(Duration::from_secs(2), radio.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, [1, 2]);
    connection.close(0_u32.into(), b"client disappeared");
    time::timeout(Duration::from_secs(2), radio.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, [3, 4]);
    task.await.unwrap();
}

#[tokio::test]
async fn vanished_client_without_close_expires_the_lease() {
    let (_endpoint, connection, mut send, _receive, mut radio, task) = fixture().await;
    protocol::write_control(
        &mut send,
        &Control::CatPttStart {
            on: vec![1],
            off: vec![2],
        },
    )
    .await
    .unwrap();
    let mut byte = [0];
    time::timeout(Duration::from_secs(2), radio.read_exact(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(byte, [1]);
    // Keep QUIC open but send no refresh, as when a client process stops running.
    time::timeout(Duration::from_secs(2), radio.read_exact(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(byte, [2]);
    connection.close(0_u32.into(), b"done");
    task.await.unwrap();
}

// The test harness launches this test in a separate process so the parent can
// SIGKILL it without affecting the simulated router.
#[tokio::test]
async fn child_client_for_kill_test() {
    let Ok(address) = std::env::var("DIGIBRIG_TEST_SERVER") else {
        return;
    };
    let certificate = std::fs::read(std::env::var("DIGIBRIG_TEST_CERT").unwrap()).unwrap();
    let endpoint =
        transport::client_endpoint("127.0.0.1:0".parse().unwrap(), certificate.into()).unwrap();
    let connection = endpoint
        .connect(address.parse().unwrap(), "digibrig")
        .unwrap()
        .await
        .unwrap();
    let mut handshake = transport::authenticate_client_with_capabilities(&connection, TOKEN)
        .await
        .unwrap();
    assert!(handshake.teardown_watchdog);
    protocol::write_control(
        &mut handshake.send,
        &Control::TeardownRegister {
            steps: vec![vec![0x22]],
        },
    )
    .await
    .unwrap();
    assert_eq!(
        protocol::read_control(&mut handshake.receive)
            .await
            .unwrap(),
        Control::TeardownState { armed: false }
    );
    protocol::write_control(&mut handshake.send, &Control::TeardownArm)
        .await
        .unwrap();
    assert_eq!(
        protocol::read_control(&mut handshake.receive)
            .await
            .unwrap(),
        Control::TeardownState { armed: true }
    );
    protocol::write_control(&mut handshake.send, &Control::Serial { bytes: vec![0x11] })
        .await
        .unwrap();
    // The parent kills this process after observing the key command.
    std::future::pending::<()>().await;
}

#[tokio::test]
async fn killed_client_is_unkeyed_without_a_close_message() {
    let generated = rcgen::generate_simple_self_signed(vec!["digibrig".into()]).unwrap();
    let certificate = generated.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(generated.signing_key.serialize_der());
    let server = transport::server_endpoint(
        "127.0.0.1:0".parse().unwrap(),
        certificate.clone(),
        key.into(),
    )
    .unwrap();
    let address = server.local_addr().unwrap();
    let cert_path = std::env::temp_dir().join(format!("digibrig-kill-{}.der", std::process::id()));
    std::fs::write(&cert_path, certificate.as_ref()).unwrap();
    let (mut serial, mut radio) = io::duplex(32);
    let server_task = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        let (mut send, receive) = transport::authenticate_server(&connection, TOKEN)
            .await
            .unwrap();
        protocol::write_control(
            &mut send,
            &Control::Ready {
                version: protocol::PROTOCOL_VERSION,
                cat_ptt_watchdog: false,
                teardown_watchdog: true,
            },
        )
        .await
        .unwrap();
        let (reader, mut messages) = transport::control_messages(receive);
        let mut lease = CatPtt::default();
        let mut expiry = time::interval(Duration::from_millis(25));
        loop {
            tokio::select! {
                message = messages.recv() => match message {
                    Some(Ok(Control::TeardownRegister { steps })) => {
                        lease.register_teardown(steps).unwrap();
                        protocol::write_control(&mut send, &Control::TeardownState { armed: false }).await.unwrap();
                    }
                    Some(Ok(Control::TeardownArm)) => {
                        lease.arm_registered(Instant::now()).unwrap();
                        protocol::write_control(&mut send, &Control::TeardownState { armed: true }).await.unwrap();
                    }
                    Some(Ok(Control::Serial { bytes })) => {
                        assert!(lease.is_armed());
                        serial.write_all(&bytes).await.unwrap();
                    }
                    Some(Ok(Control::TeardownKeepalive)) => lease.refresh(Instant::now()),
                    _ => break,
                },
                _ = expiry.tick() => if lease.expire(&mut serial, Instant::now()).await.unwrap() { break; },
                _ = connection.closed() => break,
            }
        }
        lease.release(&mut serial).await.unwrap();
        reader.abort();
    });
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_client_for_kill_test", "--nocapture"])
        .env("DIGIBRIG_TEST_SERVER", address.to_string())
        .env("DIGIBRIG_TEST_CERT", &cert_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut byte = [0];
    time::timeout(Duration::from_secs(5), radio.read_exact(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(byte, [0x11]);
    child.kill().unwrap();
    let _ = child.wait();
    time::timeout(Duration::from_secs(2), radio.read_exact(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(byte, [0x22]);
    server_task.await.unwrap();
    std::fs::remove_file(cert_path).unwrap();
}
