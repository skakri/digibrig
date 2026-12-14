use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use cpal::traits::StreamTrait;
use digirig_bridge::{
    Control, audio, decode_audio, discovery, encode_audio, playout::Playout,
    read_control, transport, write_control,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc as async_mpsc,
    time,
};
use tokio_serial::{SerialPort, SerialPortBuilderExt};

#[derive(Parser)]
struct Options {
    /// List available input and output devices and exit.
    #[arg(long)]
    list_audio: bool,
    /// List discovered LAN endpoints without connecting or authenticating them.
    #[arg(long)]
    list_servers: bool,
    /// Exchange silence and report received frames without opening PC devices.
    #[arg(long)]
    probe: bool,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=300))]
    probe_seconds: u64,
    /// Connect directly instead of discovering a Digibrig on the local network.
    #[arg(long)]
    server: Option<SocketAddr>,
    /// Server certificate DNS name.
    #[arg(long, default_value = "digibrig")]
    server_name: String,
    #[arg(long)]
    certificate: Option<PathBuf>,
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Unique substring of the capture device name (PC-to-radio audio).
    #[arg(long)]
    input: Option<String>,
    /// Unique substring of the playback device name (radio-to-PC audio).
    #[arg(long)]
    output: Option<String>,
    /// The bridge side of a virtual serial pair.
    #[arg(long)]
    serial: Option<String>,
    /// Hex-encoded serial command to send on disconnect; repeat for ordered steps.
    #[arg(long, value_parser = parse_teardown_hex)]
    teardown_hex: Vec<Vec<u8>>,
    #[arg(long, default_value_t = 9600)]
    baud: u32,
    /// Map virtual port CTS/DSR inputs to router RTS/DTR; requires a compatible virtual-port pair.
    #[arg(long)]
    map_modem: bool,
    /// Print cumulative audio and jitter statistics every 30 seconds.
    #[arg(long)]
    stats: bool,
    /// Request an audio period size in frames (device and backend permitting).
    #[arg(long, value_parser = clap::value_parser!(u32).range(64..=8192))]
    audio_period_frames: Option<u32>,
    /// Experimentally correct playback clock drift; changes audio samples.
    #[cfg(feature = "clock-recovery-experiment")]
    #[arg(long)]
    experimental_clock_recovery: bool,
}

fn parse_teardown_hex(value: &str) -> std::result::Result<Vec<u8>, String> {
    if value.is_empty() || value.len() > 512 || !value.len().is_multiple_of(2) || !value.is_ascii()
    {
        return Err("expected 1 to 256 bytes of hexadecimal".into());
    }
    (0..value.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&value[i..i + 2], 16).map_err(|_| "invalid hexadecimal".to_owned())
        })
        .collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let options = Options::parse();
    if options.list_audio {
        return list_audio();
    }
    if options.list_servers {
        for server in discovery::discover(Duration::from_secs(3)).await? {
            println!("{server} (not authenticated)");
        }
        return Ok(());
    }
    let certificate_path = options
        .certificate
        .as_ref()
        .context("--certificate is required")?;
    let token_path = options
        .token_file
        .as_ref()
        .context("--token-file is required")?;
    let token = fs::read_to_string(token_path)?.trim().to_owned();
    let cert = rustls_pemfile::certs(&mut fs::read(certificate_path)?.as_slice())
        .next()
        .context("certificate file is empty")??;
    let addresses = if let Some(server) = options.server {
        vec![server]
    } else {
        eprintln!("searching for Digibrig on the local network...");
        discovery::discover(Duration::from_secs(3)).await?
    };
    let bind = if addresses[0].is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let endpoint = transport::client_endpoint_with_spectrum(bind.parse()?, cert, false)?;
    let mut connection = None;
    for address in addresses {
        let attempt = endpoint.connect(address, &options.server_name)?;
        match time::timeout(Duration::from_secs(2), attempt).await {
            Ok(Ok(found)) => {
                eprintln!("connected to {address}");
                connection = Some(found);
                break;
            }
            Ok(Err(error)) => eprintln!("could not authenticate {address}: {error}"),
            Err(_) => eprintln!("connection to {address} timed out"),
        }
    }
    let connection = connection.context(
        "no discovered server passed TLS verification; use --server IP:PORT to connect directly",
    )?;
    let handshake = transport::authenticate_client_with_capabilities(&connection, &token).await?;
    let (mut control_out, mut control_in) = (handshake.send, handshake.receive);
    if options.probe {
        let result = probe(&connection, options.probe_seconds).await;
        connection.close(0_u32.into(), b"probe ended");
        endpoint.wait_idle().await;
        return result;
    }
    let mut pending_serial = Vec::new();
    if !options.teardown_hex.is_empty() {
        anyhow::ensure!(
            handshake.teardown_watchdog,
            "router does not support teardown instructions"
        );
        anyhow::ensure!(
            options.teardown_hex.len() <= 8
                && options.teardown_hex.iter().map(Vec::len).sum::<usize>() <= 2048,
            "teardown instructions are too large"
        );
        write_control(
            &mut control_out,
            &Control::TeardownRegister {
                steps: options.teardown_hex.clone(),
            },
        )
        .await?;
        time::timeout(Duration::from_secs(2), async {
            loop {
                match read_control(&mut control_in).await? {
                    Control::TeardownState { armed: false } => break Ok::<(), anyhow::Error>(()),
                    Control::Serial { bytes } => {
                        anyhow::ensure!(
                            pending_serial.len() + bytes.len() <= 65536,
                            "too much serial data before teardown acknowledgment"
                        );
                        pending_serial.extend(bytes);
                    }
                    _ => bail!("unexpected control message before teardown acknowledgment"),
                }
            }
        })
        .await??;
    }
    let input_name = options.input.as_deref().context("--input is required")?;
    let output_name = options.output.as_deref().context("--output is required")?;
    let (audio, mut capture, playback, metrics) =
        Audio::open(input_name, output_name, options.audio_period_frames, {
            #[cfg(feature = "clock-recovery-experiment")]
            {
                options.experimental_clock_recovery
            }
            #[cfg(not(feature = "clock-recovery-experiment"))]
            {
                false
            }
        })?;
    let (control_reader, mut control_messages) = transport::control_messages(control_in);
    let (control_tx, mut controls) = async_mpsc::channel::<Control>(32);
    let (serial_tx, serial_rx) = async_mpsc::channel::<Vec<u8>>(32);
    if let Some(port) = options.serial.clone() {
        let tx = control_tx.clone();
        let baud = options.baud;
        let map_modem = options.map_modem;
        tokio::spawn(async move {
            if let Err(error) = serial_bridge(port, baud, map_modem, tx.clone(), serial_rx).await {
                eprintln!("serial bridge stopped: {error:#}");
                let _ = tx
                    .send(Control::Error {
                        message: "client serial bridge stopped".to_owned(),
                    })
                    .await;
            }
        });
        write_control(
            &mut control_out,
            &Control::SerialSettings { baud: options.baud },
        )
        .await?;
        if !pending_serial.is_empty() {
            serial_tx.send(pending_serial).await?;
        }
    } else if options.map_modem {
        bail!("--map-modem requires --serial");
    }
    let _audio = audio;
    eprintln!("connected; press Ctrl+C to stop");
    let mut sequence = 0_u32;
    let mut tx_bytes = 0_u64;
    let mut rx_bytes = 0_u64;
    let mut rx_frames = 0_u64;
    let mut stats_clock = time::interval(Duration::from_secs(30));
    stats_clock.tick().await;
    loop {
        tokio::select! {
            frame = capture.recv() => {
                let frame = frame.context("capture device stopped")?;
                let packet = encode_audio(sequence, &frame).context("invalid captured audio frame")?;
                tx_bytes += packet.len() as u64;
                connection.send_datagram(packet.into())?;
                sequence = sequence.wrapping_add(1);
            }
            packet = connection.read_datagram() => {
                let packet = packet?;
                if let Some((n, pcm)) = decode_audio(&packet) {
                    rx_frames += 1;
                    rx_bytes += packet.len() as u64;
                    if playback.try_send((n, pcm.to_vec())).is_err() {
                        metrics.playback_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            message = controls.recv() => if let Some(message) = message { write_control(&mut control_out, &message).await?; },
            message = control_messages.recv() => match message.context("control reader stopped")?? {
                Control::Serial { bytes } => { let _ = serial_tx.send(bytes).await; }
                Control::Error { message } => bail!("router: {message}"),
                _ => bail!("unexpected control message"),
            },
            _ = stats_clock.tick(), if options.stats => {
                eprintln!("audio tx_frames={sequence} tx_payload_bytes={tx_bytes} rx_frames={rx_frames} rx_payload_bytes={rx_bytes} capture_dropped={} playback_dropped={} missing={} late={} rebuffer={} resync={} target_ms={} queued_ms={} correction_ppm={}",
                    metrics.capture_dropped.load(Ordering::Relaxed), metrics.playback_dropped.load(Ordering::Relaxed),
                    metrics.missing.load(Ordering::Relaxed), metrics.late.load(Ordering::Relaxed),
                    metrics.rebuffer.load(Ordering::Relaxed), metrics.resync.load(Ordering::Relaxed),
                    metrics.target_ms.load(Ordering::Relaxed), metrics.queued_ms.load(Ordering::Relaxed), metrics.correction_ppm.load(Ordering::Relaxed));
            },
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    let _ = write_control(
        &mut control_out,
        &Control::SetLines {
            rts: false,
            dtr: false,
        },
    )
    .await;
    control_reader.abort();
    connection.close(0_u32.into(), b"client stopped");
    endpoint.wait_idle().await;
    Ok(())
}

async fn probe(connection: &quinn::Connection, seconds: u64) -> Result<()> {
    let mut interval = time::interval(Duration::from_millis(10));
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Burst);
    let deadline = time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);
    let mut sent = 0_u32;
    let mut received = 0_u32;
    let mut last_sequence: Option<u32> = None;
    let mut missing = 0_u64;
    let mut late = 0_u64;
    let mut max_gap = Duration::ZERO;
    let mut last_arrival: Option<time::Instant> = None;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = interval.tick() => {
                let silence = [0_u8; digirig_bridge::PCM_BYTES];
                connection.send_datagram(encode_audio(sent, &silence).unwrap().into())?;
                sent = sent.wrapping_add(1);
            }
            packet = connection.read_datagram() => {
                if let Some((sequence, _)) = decode_audio(&packet?) {
                    let now = time::Instant::now();
                    if let Some(previous) = last_arrival { max_gap = max_gap.max(now.duration_since(previous)); }
                    last_arrival = Some(now);
                    if let Some(previous) = last_sequence {
                        let distance = sequence.wrapping_sub(previous);
                        if distance > 0 && distance < (1 << 31) {
                            missing += u64::from(distance - 1);
                            last_sequence = Some(sequence);
                        } else {
                            late += 1;
                        }
                    } else {
                        last_sequence = Some(sequence);
                    }
                    received += 1;
                }
            }
        }
    }
    println!(
        "audio frames sent: {sent}; received: {received}; receive sequence gaps: {missing}; late/duplicate: {late}; max receive gap: {} ms",
        max_gap.as_millis()
    );
    if received == 0 {
        bail!("no audio received");
    }
    connection.close(0_u32.into(), b"probe complete");
    Ok(())
}

async fn serial_bridge(
    port: String,
    baud: u32,
    map_modem: bool,
    to_router: async_mpsc::Sender<Control>,
    mut from_router: async_mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    let mut serial = tokio_serial::new(port, baud).open_native_async()?;
    let mut buf = [0_u8; 1024];
    let mut heartbeat = time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            read = serial.read(&mut buf) => {
                let count = read?;
                if count == 0 { bail!("virtual serial port closed"); }
                to_router.send(Control::Serial { bytes: buf[..count].to_vec() }).await?;
            },
            data = from_router.recv() => match data { Some(data) => serial.write_all(&data).await?, None => break },
            _ = heartbeat.tick(), if map_modem => {
                let rts = serial.read_clear_to_send()?;
                let dtr = serial.read_data_set_ready()?;
                to_router.send(Control::SetLines { rts, dtr }).await?;
            }
        }
    }
    Ok(())
}

fn list_audio() -> Result<()> {
    for line in audio::list()? {
        println!("{line}");
    }
    Ok(())
}

struct Audio {
    _input: cpal::Stream,
    _output: cpal::Stream,
}

#[derive(Default)]
struct AudioMetrics {
    capture_dropped: AtomicU64,
    playback_dropped: AtomicU64,
    missing: AtomicU64,
    late: AtomicU64,
    rebuffer: AtomicU64,
    resync: AtomicU64,
    target_ms: AtomicU64,
    queued_ms: AtomicU64,
    correction_ppm: AtomicI64,
}

type AudioChannels = (
    Audio,
    async_mpsc::Receiver<Vec<u8>>,
    mpsc::SyncSender<(u32, Vec<u8>)>,
    Arc<AudioMetrics>,
);

impl Audio {
    fn open(
        input_name: &str,
        output_name: &str,
        period_frames: Option<u32>,
        correct_clock: bool,
    ) -> Result<AudioChannels> {
        let input = audio::find_device(input_name, audio::Direction::Input)?;
        let output = audio::find_device(output_name, audio::Direction::Output)?;
        let (capture_tx, capture_rx) = async_mpsc::channel(8);
        let (playback_tx, playback_rx) = mpsc::sync_channel::<(u32, Vec<u8>)>(16);
        let metrics = Arc::new(AudioMetrics::default());

        let capture_metrics = metrics.clone();
        let input_stream = audio::capture(
            &input,
            period_frames,
            move |frame| {
                let pcm = frame.iter().flat_map(|sample| sample.to_le_bytes()).collect();
                if capture_tx.try_send(pcm).is_err() {
                    capture_metrics.capture_dropped.fetch_add(1, Ordering::Relaxed);
                }
            },
            |error| eprintln!("audio input: {error}"),
        )?;

        let mut playout = Playout::new(correct_clock);
        let playback_metrics = metrics.clone();
        let output_stream = audio::playback(
            &output,
            period_frames,
            move |frame| {
                while let Ok((sequence, pcm)) = playback_rx.try_recv() {
                    playout.push(sequence, &pcm);
                }
                playout.render(frame);
                let stats = playout.stats();
                let metrics = &playback_metrics;
                metrics.missing.store(stats.missing, Ordering::Relaxed);
                metrics.late.store(stats.late, Ordering::Relaxed);
                metrics.rebuffer.store(stats.rebuffering, Ordering::Relaxed);
                metrics.resync.store(stats.resyncs, Ordering::Relaxed);
                metrics.target_ms.store((playout.target_frames() * 10) as u64, Ordering::Relaxed);
                metrics.queued_ms.store((playout.buffered_frames() * 10) as u64, Ordering::Relaxed);
                metrics.correction_ppm.store(playout.correction_ppm(), Ordering::Relaxed);
            },
            |error| eprintln!("audio output: {error}"),
        )?;
        if period_frames.is_some() {
            eprintln!(
                "audio periods in frames: input={} output={}",
                input_stream.buffer_size().map_or_else(|_| "unknown".to_owned(), |n| n.to_string()),
                output_stream.buffer_size().map_or_else(|_| "unknown".to_owned(), |n| n.to_string())
            );
        }
        Ok((
            Self {
                _input: input_stream,
                _output: output_stream,
            },
            capture_rx,
            playback_tx,
            metrics,
        ))
    }
}
