#[path = "../decimator.rs"]
mod decimator;
#[cfg(target_os = "linux")]
#[path = "../panadapter.rs"]
mod panadapter;
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use digirig_bridge::{
    Control, FRAME_SAMPLES, PCM_BYTES, PROTOCOL_VERSION, PttLease, TX_LEAD_CAPACITY, TX_LEAD_MS,
    audio, cat_ptt::CatPtt, decode_audio, discovery::Advertisement, encode_audio, playout::Playout,
    transport, write_control, wire,
};
use quinn::{Connection, rustls::pki_types::CertificateDer};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
    time,
};
use tokio_serial::{SerialPort, SerialPortBuilderExt, SerialStream};

#[cfg(all(feature = "jemalloc", target_os = "linux", target_arch = "arm"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser, Clone)]
struct Options {
    #[arg(long, default_value = "0.0.0.0:7443")]
    listen: SocketAddr,
    #[arg(long, default_value = "/etc/digirig/cert.pem")]
    certificate: PathBuf,
    #[arg(long, default_value = "/etc/digirig/key.pem")]
    private_key: PathBuf,
    #[arg(long, default_value = "/etc/digirig/token")]
    token_file: PathBuf,
    #[arg(long, default_value = "/dev/ttyUSB0")]
    serial: String,
    /// Sound card: a cpal device ID, its device name on the default host (on Linux the ALSA
    /// name, such as hw:Device,0), or a unique part of its description.
    #[arg(long, default_value = "hw:Device,0")]
    audio: String,
    /// ALSA card containing the Digirig's Auto Gain Control switch. By name: the index can
    /// change when the Digirig re-enumerates.
    #[arg(long, default_value = "Device")]
    mixer_card: String,
    #[arg(long, default_value_t = 9600)]
    baud: u32,
    /// Where an unsent CAT teardown is kept, so a restart still unkeys the radio.
    #[arg(long, default_value = "/etc/digirig/pending-teardown")]
    pending_file: PathBuf,
    /// Log serial byte counts without logging the data itself.
    #[arg(long)]
    verbose: bool,
    /// Report audio buffering statistics every 30 seconds.
    #[arg(long)]
    stats: bool,
    /// Sound card period in 48 kHz frames: 480 is 10 ms.
    #[arg(long, default_value_t = 480, value_parser = clap::value_parser!(u32).range(120..=4_800))]
    audio_period_frames: u32,
    /// Experimentally correct playback clock drift; changes audio samples.
    #[cfg(feature = "clock-recovery-experiment")]
    #[arg(long)]
    experimental_clock_recovery: bool,
    /// Permit remote RTS/DTR assertions. Disabled until explicitly enabled.
    #[arg(long)]
    allow_ptt: bool,
    /// Disable LAN service advertisement.
    #[arg(long)]
    no_mdns: bool,
    /// List the sound cards' input and output devices and exit.
    #[arg(long)]
    list_audio: bool,
    /// Capture from the sound card and play silence to it for this many seconds, report the
    /// frames each way, and exit. Run it with the service stopped.
    #[arg(long, value_name = "SECONDS")]
    test_audio: Option<u64>,
}

// Two USB Audio devices can trade the ALSA names Device and Device_1 on reboot.
// Resolve the Digirig on each connection. Keep custom device selections intact.
#[cfg(target_os = "linux")]
fn resolve_audio(options: &Options) -> Result<Options> {
    let mut resolved = options.clone();
    if let Some(index) = panadapter::usb_card("0d8c:0012") {
        let id = fs::read_to_string(format!("/proc/asound/card{index}/id"))?;
        if options.audio == "hw:Device,0" {
            resolved.audio = format!("hw:{},0", id.trim());
        }
        if options.mixer_card == "Device" {
            resolved.mixer_card = index.to_string();
        }
    } else if options.audio == "hw:Device,0"
        && fs::read_to_string("/proc/asound/Device/usbid").is_ok_and(|s| s.trim() == "0d8c:8810")
    {
        bail!("default sound card is the I/Q input; Digirig missing");
    }
    Ok(resolved)
}

#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse();
    if options.list_audio {
        for line in audio::list()? {
            println!("{line}");
        }
        return Ok(());
    }
    if let Some(seconds) = options.test_audio {
        #[cfg(target_os = "linux")]
        let options = resolve_audio(&options)?;
        return test_audio(&options, seconds);
    }
    let certs = rustls_pemfile::certs(&mut fs::read(&options.certificate)?.as_slice())
        .collect::<std::result::Result<Vec<CertificateDer<'static>>, _>>()?;
    let cert = certs
        .into_iter()
        .next()
        .context("certificate file is empty")?;
    let key = rustls_pemfile::private_key(&mut fs::read(&options.private_key)?.as_slice())?
        .context("private key file is empty")?;
    let token = fs::read_to_string(&options.token_file)?.trim().to_owned();
    if token.len() < 32 {
        bail!("token must contain at least 32 bytes");
    }
    let endpoint = transport::server_endpoint(options.listen, cert, key)?;
    eprintln!("listening on {}", endpoint.local_addr()?);
    let _advertisement = if options.no_mdns {
        None
    } else {
        match Advertisement::start(endpoint.local_addr()?) {
            Ok(advertisement) => {
                eprintln!("advertising Digibrig via mDNS");
                Some(advertisement)
            }
            Err(error) => {
                eprintln!("mDNS unavailable: {error:#}; explicit --server connections still work");
                None
            }
        }
    };
    let mut pending = PendingTeardown::load(options.pending_file.clone(), options.baud);
    if pending.ptt.is_armed() {
        eprintln!("restored a CAT teardown left by the previous run; sending it when the port opens");
    }
    // Stopping the service must end the session through its teardown, or a keyed radio stays keyed.
    let (stop_tx, mut stop) = watch::channel(false);
    tokio::spawn(async move {
        stop_requested().await;
        let _ = stop_tx.send(true);
    });
    let mut retry = time::interval(Duration::from_millis(500));
    retry.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    loop {
        let incoming = tokio::select! {
            incoming = endpoint.accept() => incoming,
            _ = stop.changed() => break,
            // The adapter may stay off USB for longer than any client waits; keep trying without one.
            _ = retry.tick(), if pending.ptt.is_armed() => {
                pending.retry(&options).await;
                pending.save();
                continue;
            }
        };
        let Some(incoming) = incoming else { break };
        // A slow handshake must not hold up a service stop past procd's term_timeout.
        let connecting = tokio::select! {
            connecting = incoming => connecting,
            _ = stop.changed() => break,
        };
        match connecting {
            Ok(connection) => {
                if let Err(error) = session(connection, &token, &options, &mut pending, stop.clone()).await {
                    eprintln!("session ended: {error:#}");
                }
            }
            Err(error) => eprintln!("connection failed: {error}"),
        }
        pending.save();
        if *stop.borrow() { break; }
    }
    for _ in 0..6 {
        if !pending.ptt.is_armed() || pending.backing_off() { break; }
        pending.retry(&options).await;
        time::sleep(Duration::from_millis(500)).await;
    }
    pending.save();
    if pending.ptt.is_armed() {
        eprintln!("exiting with a CAT teardown that could not be sent; the next start retries it");
    }
    Ok(())
}

/// Close the TX window: playback stops and the next window gets a new epoch. A window ends
/// once: the client mirrors the epoch and counts only its own release, so a release after the
/// lease watchdog already closed the window must not count again.
fn end_window(active: &watch::Sender<Option<u64>>, flushes: &AtomicU64) {
    if active.send_replace(None).is_some() {
        flushes.fetch_add(1, Ordering::AcqRel);
    }
}

fn open_serial(options: &Options, baud: u32) -> Result<SerialStream> {
    let mut serial = tokio_serial::new(&options.serial, baud)
        .dtr_on_open(false)
        .open_native_async()?;
    serial.write_request_to_send(false)?;
    serial.write_data_terminal_ready(false)?;
    Ok(serial)
}

fn decode_hex(line: &str) -> Option<Vec<u8>> {
    let line = line.trim();
    if !line.len().is_multiple_of(2) { return None; }
    (0..line.len()).step_by(2).map(|i| u8::from_str_radix(line.get(i..i + 2)?, 16).ok()).collect()
}

/// A CAT teardown that could not be written (the serial adapter vanished) outlives its session.
/// Retries reopen the port at the speed the client chose, not --baud.
/// It is also kept in a file, so a crash or service restart still sends it.
struct PendingTeardown {
    ptt: CatPtt,
    baud: u32,
    write_failures: u32,
    quiet_until: Instant,
    file: PathBuf,
}

impl PendingTeardown {
    /// File format: the baud rate, then one hex-encoded command per line.
    fn load(file: PathBuf, default_baud: u32) -> Self {
        let mut pending = Self {
            ptt: CatPtt::default(),
            baud: default_baud,
            write_failures: 0,
            quiet_until: Instant::now(),
            file,
        };
        let Ok(text) = fs::read_to_string(&pending.file) else { return pending };
        let mut lines = text.lines();
        let baud = lines.next().and_then(|line| line.trim().parse().ok());
        let commands: Option<Vec<Vec<u8>>> = lines.filter(|line| !line.is_empty()).map(decode_hex).collect();
        match (baud, commands) {
            (Some(baud), Some(commands)) if !commands.is_empty() => {
                pending.baud = baud;
                pending.ptt = CatPtt::restore(commands);
            }
            _ => eprintln!("ignoring unreadable {}", pending.file.display()),
        }
        pending
    }

    fn save(&self) {
        let result = match self.ptt.pending_commands() {
            Some(commands) => {
                let mut text = format!("{}\n", self.baud);
                for command in commands {
                    text.extend(command.iter().map(|byte| format!("{byte:02x}")));
                    text.push('\n');
                }
                let tmp = self.file.with_extension("tmp");
                fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, &self.file))
            }
            None => match fs::remove_file(&self.file) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
        };
        if let Err(error) = result {
            eprintln!("could not update {}: {error}", self.file.display());
        }
    }

    /// Every open pulses RTS (hardware PTT). Once the port has opened but the write failed five
    /// times, retry every 30 s instead of keying the radio at 2 Hz. A port that does not open
    /// leaves the count alone, so a flapping adapter still backs off.
    fn backing_off(&self) -> bool {
        self.write_failures >= 5
    }

    async fn retry(&mut self, options: &Options) {
        if Instant::now() < self.quiet_until { return; }
        let Ok(mut serial) = open_serial(options, self.baud) else { return };
        match self.ptt.release(&mut serial).await {
            Ok(()) => {
                eprintln!("CAT teardown sent after the serial port came back");
                self.sent();
            }
            Err(error) => {
                eprintln!("CAT teardown retry failed: {error:#}");
                self.write_failed();
            }
        }
    }

    fn write_failed(&mut self) {
        self.write_failures += 1;
        if self.backing_off() {
            self.quiet_until = Instant::now() + Duration::from_secs(30);
        }
    }

    fn sent(&mut self) {
        self.write_failures = 0;
        self.quiet_until = Instant::now();
    }
}

async fn session(
    connection: Connection,
    token: &str,
    options: &Options,
    pending: &mut PendingTeardown,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let handshake = tokio::select! {
        authenticated = transport::authenticate_server_with_capabilities(&connection, token) => authenticated?,
        _ = stop.changed() => bail!("service stopping"),
    };
    let tx_lead = handshake.tx_lead;
    let reliable = handshake.reliable_tx;
    if reliable {
        connection.set_max_concurrent_uni_streams(1_u8.into());
        eprintln!("TX audio: reliable stream");
    }
    let (mut control_out, control_in) = (handshake.send, handshake.receive);
    let mut baud = pending.baud;
    let mut serial = open_serial(options, baud)?;
    if pending.ptt.is_armed() {
        // A client reconnect reopens the port too, so a failure here counts toward the backoff.
        if let Err(error) = pending.ptt.release(&mut serial).await {
            pending.write_failed();
            return Err(error).context("send CAT teardown left from the previous session");
        }
        pending.sent();
        eprintln!("sent CAT teardown left from the previous session");
    }
    #[cfg(target_os = "linux")]
    let options = &resolve_audio(options)?;
    disable_auto_gain(&options.mixer_card).await?;
    let (control_reader, mut control_messages) = transport::control_messages(control_in);
    let mut playout = Playout::with_capacity(
        {
            // A leading client keeps seconds of audio queued, which the queue-depth clock
            // controller would read as drift; a 12.6 s FT8 burst drifts well under 1 ms.
            #[cfg(feature = "clock-recovery-experiment")]
            {
                options.experimental_clock_recovery && !tx_lead
            }
            #[cfg(not(feature = "clock-recovery-experiment"))]
            {
                false
            }
        },
        if tx_lead { TX_LEAD_CAPACITY } else { 0 },
    );
    if reliable {
        // 24 frames arrive in about 120 ms at twice real time.
        if let Playout::Plain(buffer) = &mut playout { buffer.set_startup(24); }
    }
    // Do not release the client until the mixer, serial port, and sound card are ready;
    // otherwise initial packets accumulate during device setup.
    let (sound, mut sound_errors, captured, playback) = match SoundCard::open(options, playout) {
        Ok(card) => card,
        Err(error) => {
            control_reader.abort();
            return Err(error);
        }
    };
    if let Err(error) = write_control(
        &mut control_out,
        &Control::Ready {
            version: PROTOCOL_VERSION,
            cat_ptt_watchdog: true,
            teardown_watchdog: true,
            reliable_tx: reliable,
            staged_tx: reliable,
            tx_lead_ms: if tx_lead { TX_LEAD_MS } else { 0 },
        },
    )
    .await
    {
        control_reader.abort();
        return Err(error.into());
    }
    #[cfg(target_os = "linux")]
    let spectrum = tokio::spawn(panadapter::serve(connection.clone()));
    // Every new session starts with the PC audio format until explicitly changed.
    let (capture_rate, rate) = watch::channel(48_000u32);
    let mut audio_capture = tokio::spawn(send_capture(connection.clone(), captured, rate));
    let flush_playback = playback.stats.clone();
    let (active_tx, window) = watch::channel(None);
    let mut audio_playback = tokio::spawn(receive_playback(
        connection.clone(),
        playback,
        options.stats,
        reliable.then_some(window),
    ));
    let mut cat_ptt = CatPtt::default();
    let result = async {
        let mut buf = [0; 1024];
        let mut expiry = time::interval(Duration::from_millis(100));
        let mut ptt_lease = PttLease::default();
        loop {
            tokio::select! {
                read = serial.read(&mut buf) => {
                    let n = read?;
                    if n == 0 { bail!("serial port closed"); }
                    reply(&mut control_out, &Control::Serial { bytes: buf[..n].to_vec() }).await?;
                }
                message = control_messages.recv() => match message.context("control reader stopped")?? {
                    Control::Serial { bytes } => {
                        // A delayed command must not race past an expired teardown lease.
                        if cat_ptt.expire(&mut serial, Instant::now()).await? {
                            eprintln!("CAT PTT lease expired; sent release command before serial request");
                            end_window(&active_tx, &flush_playback.flushes);
                            reply(&mut control_out, &Control::TeardownState { armed: false }).await?;
                        }
                        if cat_ptt.teardown_requires_rearm() {
                            bail!("teardown lease expired; rearm before sending serial data");
                        }
                        time::timeout(Duration::from_millis(150), serial.write_all(&bytes)).await??;
                        if options.verbose { eprintln!("serial TX: {} bytes", bytes.len()); }
                    },
                    Control::TeardownRegister { steps } => {
                        cat_ptt.register_teardown(steps)?;
                        reply(&mut control_out, &Control::TeardownState { armed: false }).await?;
                    }
                    Control::TeardownArm => {
                        cat_ptt.arm_registered(Instant::now())?;
                        let epoch = flush_playback.flushes.fetch_add(1, Ordering::AcqRel) + 1;
                        active_tx.send_replace(Some(epoch));
                        reply(&mut control_out, &Control::TeardownState { armed: true }).await?;
                    }
                    Control::TeardownKeepalive => cat_ptt.refresh(Instant::now()),
                    Control::TeardownRun => {
                        end_window(&active_tx, &flush_playback.flushes);
                        cat_ptt.run_registered(&mut serial, Instant::now()).await?;
                        eprintln!("CAT PTT release written source=client");
                        reply(&mut control_out, &Control::TeardownState { armed: false }).await?;
                    }
                    Control::SetLines { rts, dtr } => {
                        if (rts || dtr) && !options.allow_ptt { bail!("remote RTS/DTR control is disabled"); }
                        if ptt_lease.update(rts, dtr, Instant::now()) {
                            serial.write_request_to_send(rts)?;
                            serial.write_data_terminal_ready(dtr)?;
                        }
                    }
                    Control::ReceiveRate { hz: hz @ (12_000 | 48_000) } => {
                        capture_rate.send_replace(hz);
                    }
                    Control::SerialSettings { baud: new } if (300..=4_000_000).contains(&new) => {
                        serial.set_baud_rate(new)?;
                        baud = new;
                    }
                    _ => bail!("unexpected control message"),
                },
                _ = expiry.tick() => {
                    if cat_ptt.expire(&mut serial, Instant::now()).await? {
                        end_window(&active_tx, &flush_playback.flushes);
                        eprintln!("CAT PTT lease expired; sent release command");
                        reply(&mut control_out, &Control::TeardownState { armed: false }).await?;
                    }
                    if ptt_lease.expire(Instant::now()) {
                        serial.write_request_to_send(false)?;
                        serial.write_data_terminal_ready(false)?;
                    }
                }
                _ = connection.closed() => bail!("QUIC connection closed"),
                _ = stop.changed() => bail!("service stopping"),
                result = &mut audio_capture => { result??; bail!("audio capture stopped"); }
                result = &mut audio_playback => { result??; bail!("audio playback stopped"); }
                Some((side, error)) = sound_errors.recv() => {
                    // A brief overrun or underrun is logged; anything else ends the session.
                    if error.kind() != cpal::ErrorKind::Xrun { bail!("sound card {side}: {error}"); }
                    eprintln!("sound card {side} {}", if side == "capture" {
                        "overrun: audio was lost before numbering, so later audio reaches the client early"
                    } else {
                        "underrun: the radio got a gap in the transmit audio"
                    });
                }
            }
        }
    }.await;
    flush_playback.flushes.fetch_add(1, Ordering::AcqRel);
    drop(active_tx);
    for attempt in 1..=3 {
        match cat_ptt.cleanup(&mut serial, Instant::now()).await {
            Ok(()) => {
                eprintln!("CAT teardown cleanup completed attempt={attempt}");
                break;
            }
            Err(error) => eprintln!("CAT teardown cleanup attempt {attempt} failed: {error:#}"),
        }
    }
    let _ = serial.write_request_to_send(false);
    let _ = serial.write_data_terminal_ready(false);
    control_reader.abort();
    #[cfg(target_os = "linux")]
    spectrum.abort();
    audio_capture.abort();
    audio_playback.abort();
    // A handle the select above already completed must not be polled again.
    if !audio_capture.is_finished() { let _ = audio_capture.await; }
    if !audio_playback.is_finished() { let _ = audio_playback.await; }
    // Close the card before the next session opens it.
    drop(sound);
    connection.close(0_u32.into(), b"session ended");
    if cat_ptt.is_armed() {
        eprintln!("CAT teardown pending; retrying until the serial port comes back");
        pending.ptt = cat_ptt;
    }
    pending.baud = baud;
    result
}

/// Control replies must not stall the session loop behind a slow client.
async fn reply<W: tokio::io::AsyncWrite + Unpin>(out: &mut W, message: &Control) -> Result<()> {
    time::timeout(Duration::from_millis(150), write_control(out, message)).await??;
    Ok(())
}

/// The Digirig's automatic gain distorts FT8. On Linux it is an ALSA mixer switch; other systems
/// set it once in their own sound settings.
#[cfg(target_os = "linux")]
async fn disable_auto_gain(card: &str) -> Result<()> {
    let output = tokio::process::Command::new("amixer")
        .env("LC_ALL", "C")
        .args(["-c", card, "sset", "Auto Gain Control", "off"])
        .output()
        .await
        .context("could not run amixer to disable automatic gain")?;
    if !output.status.success() || !String::from_utf8_lossy(&output.stdout).contains("[off]") {
        bail!("could not verify that automatic gain is off on ALSA card {card}");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn disable_auto_gain(_card: &str) -> Result<()> {
    Ok(())
}

/// Check that the sound card captures and plays at 48 kHz, step by step.
fn test_audio(options: &Options, seconds: u64) -> Result<()> {
    let period = Some(options.audio_period_frames);
    let captured = Arc::new(AtomicU64::new(0));
    let played = Arc::new(AtomicU64::new(0));
    eprintln!("finding input {:?}", options.audio);
    let input = audio::find_device(&options.audio, audio::Direction::Input)?;
    eprintln!("finding output {:?}", options.audio);
    let output = audio::find_device(&options.audio, audio::Direction::Output)?;
    eprintln!("opening capture");
    let counter = captured.clone();
    let _capture = audio::capture(&input, period, move |_| { counter.fetch_add(1, Ordering::Relaxed); },
        |error| eprintln!("capture error: {error}"))?;
    eprintln!("opening playback");
    let counter = played.clone();
    let _playback = audio::playback(&output, period, move |frame| {
        frame.fill(0);
        counter.fetch_add(1, Ordering::Relaxed);
    }, |error| eprintln!("playback error: {error}"))?;
    eprintln!("running for {seconds} s");
    std::thread::sleep(Duration::from_secs(seconds));
    let expected = seconds * 100;
    println!("10 ms frames in {seconds} s: captured {}, played {} (expected about {expected} each)",
        captured.load(Ordering::Relaxed), played.load(Ordering::Relaxed));
    Ok(())
}

/// SIGTERM from the service manager, or Ctrl-C.
#[cfg(unix)]
async fn stop_requested() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} }
}

#[cfg(not(unix))]
async fn stop_requested() {
    let _ = tokio::signal::ctrl_c().await;
}

/// One captured 10 ms frame, numbered on the audio thread.
type Captured = (u32, [i16; FRAME_SAMPLES]);

/// Received TX audio on its way to the playback callback, tagged with the flush generation
/// it arrived in, so audio queued before a flush is never played after it.
struct Packet {
    generation: u64,
    sequence: u32,
    pcm: Vec<u8>,
}

/// Playback figures for the stats line, written by the playback callback.
#[derive(Default)]
struct PlaybackStats {
    flushes: AtomicU64,
    max_gap: AtomicU64,
    received: AtomicU64,
    rendered: AtomicU64,
    late: AtomicU64,
    duplicates: AtomicU64,
    missing: AtomicU64,
    rebuffering: AtomicU64,
    resyncs: AtomicU64,
    target_ms: AtomicU64,
    queued_ms: AtomicU64,
    correction_ppm: AtomicI64,
    /// Packets the callback had no room for.
    dropped: AtomicU64,
}

/// Receive side of the playback callback: packets, and the stats it keeps.
struct PlaybackLink {
    packets: std_mpsc::SyncSender<Packet>,
    stats: Arc<PlaybackStats>,
}

/// The session's sound card. Capture frames are numbered on the audio thread, so a frame the
/// network side has no room for leaves a gap the client plays as silence rather than shifting
/// the audio after it. Playback renders received TX audio when the card asks for it.
struct SoundCard {
    _capture: cpal::Stream,
    _playback: cpal::Stream,
}

type SoundCardChannels = (
    SoundCard,
    mpsc::UnboundedReceiver<(&'static str, cpal::Error)>,
    mpsc::Receiver<Captured>,
    PlaybackLink,
);

impl SoundCard {
    fn open(options: &Options, mut playout: Playout) -> Result<SoundCardChannels> {
        let period = Some(options.audio_period_frames);
        let (errors, error_rx) = mpsc::unbounded_channel();

        let (captured, captured_rx) = mpsc::channel::<Captured>(64);
        let mut clock = CaptureClock::default();
        let overrun = Arc::new(AtomicBool::new(false));
        let mark_overrun = overrun.clone();
        let capture_errors = errors.clone();
        let capture = audio::capture(
            &audio::find_device(&options.audio, audio::Direction::Input)?,
            period,
            move |frame| {
                // A full queue drops the frame but keeps its number: the client sees the gap.
                let sequence = clock.next(Instant::now(), overrun.swap(false, Ordering::AcqRel));
                let _ = captured.try_send((sequence, *frame));
            },
            move |error| {
                if error.kind() == cpal::ErrorKind::Xrun {
                    mark_overrun.store(true, Ordering::Release);
                }
                let _ = capture_errors.send(("capture", error));
            },
        )
        .context("open the sound card for capture")?;

        // Seconds of TX lead can arrive in a burst between callbacks.
        let (packets, packet_rx) = std_mpsc::sync_channel::<Packet>(TX_LEAD_CAPACITY.max(512));
        let stats = Arc::new(PlaybackStats::default());
        let shared = stats.clone();
        let mut generation = 0;
        let epoch = stats.clone();
        let playback = audio::playback_with_epoch(
            &audio::find_device(&options.audio, audio::Direction::Output)?,
            period,
            move || epoch.flushes.load(Ordering::Acquire),
            move |frame| {
                let current = shared.flushes.load(Ordering::Acquire);
                if current != generation {
                    playout.reset();
                    generation = current;
                }
                while let Ok(packet) = packet_rx.try_recv() {
                    if packet.generation != generation {
                        let current = shared.flushes.load(Ordering::Acquire);
                        if current != generation {
                            playout.reset();
                            generation = current;
                        }
                    }
                    if packet.generation == generation {
                        playout.push(packet.sequence, &packet.pcm);
                    }
                }
                playout.render(frame);
                let figures = playout.stats();
                shared.received.store(figures.received, Ordering::Relaxed);
                shared.rendered.store(figures.rendered, Ordering::Relaxed);
                shared.late.store(figures.late, Ordering::Relaxed);
                shared.duplicates.store(figures.duplicates, Ordering::Relaxed);
                shared.missing.store(figures.missing, Ordering::Relaxed);
                shared.rebuffering.store(figures.rebuffering, Ordering::Relaxed);
                shared.resyncs.store(figures.resyncs, Ordering::Relaxed);
                shared.target_ms.store(playout.target_frames() as u64 * 10, Ordering::Relaxed);
                shared.queued_ms.store(playout.buffered_frames() as u64 * 10, Ordering::Relaxed);
                shared.correction_ppm.store(playout.correction_ppm(), Ordering::Relaxed);
                generation
            },
            move |error| {
                let _ = errors.send(("playback", error));
            },
        )
        .context("open the sound card for playback")?;
        Ok((
            Self { _capture: capture, _playback: playback },
            error_rx,
            captured_rx,
            PlaybackLink { packets, stats },
        ))
    }
}

#[derive(Default)]
struct CaptureClock {
    sequence: u32,
    last: Option<Instant>,
}

impl CaptureClock {
    fn next(&mut self, now: Instant, overrun: bool) -> u32 {
        // Only a confirmed device overrun warrants estimating missing 10 ms
        // periods. Scheduling stalls and full queues already preserve numbering.
        if overrun && let Some(last) = self.last {
            let periods = (now.duration_since(last).as_millis() + 5) / 10;
            self.sequence = self.sequence.wrapping_add(periods.saturating_sub(1) as u32);
        }
        self.last = Some(now);
        let sequence = self.sequence;
        self.sequence = sequence.wrapping_add(1);
        sequence
    }
}

#[test]
fn capture_gaps_require_an_overrun() {
    let mut clock = CaptureClock::default();
    let start = Instant::now();
    assert_eq!(clock.next(start, false), 0);
    assert_eq!(clock.next(start + Duration::from_millis(90), false), 1);
    assert_eq!(clock.next(start + Duration::from_millis(149), true), 7);
    assert_eq!(clock.next(start + Duration::from_millis(159), false), 8);
}

/// Send captured frames to the client as they come from the sound card.
fn compact_audio(filter: &mut decimator::Decimator, output: &mut Vec<f32>,
                 sequence: u32, frame: &[i16; FRAME_SAMPLES]) -> [u8; wire::RX12_BYTES] {
    output.clear();
    filter.process(frame, output);
    let mut packet = [0; wire::RX12_BYTES];
    packet[..4].copy_from_slice(&wire::RX12);
    packet[4..8].copy_from_slice(&sequence.to_be_bytes());
    for (bytes, sample) in packet[8..].chunks_exact_mut(2).zip(output.iter()) {
        bytes.copy_from_slice(&((*sample * 32768.0).round() as i16).to_le_bytes());
    }
    packet
}

#[test]
fn compact_rx_filters_before_decimation() {
    fn energy(hz: f32) -> f64 {
        let mut filter = decimator::Decimator::default();
        let mut output = Vec::new();
        let frame = std::array::from_fn(|i|
            ((std::f32::consts::TAU * hz * i as f32 / 48000.0).sin() * 12000.0) as i16);
        compact_audio(&mut filter, &mut output, 0, &frame);
        let packet = compact_audio(&mut filter, &mut output, 1, &frame);
        assert_eq!(&packet[..8], b"RX12\x00\x00\x00\x01");
        assert_eq!(output.len(), 120);
        packet[8..].chunks_exact(2).map(|p| f64::from(i16::from_le_bytes([p[0],p[1]])).powi(2)).sum()
    }
    let pass = energy(1500.0);
    assert!(pass > 8e9);
    assert!(energy(10000.0) < pass * 0.0001);
}

async fn send_capture(connection: Connection, mut captured: mpsc::Receiver<Captured>,
                      rate: watch::Receiver<u32>) -> Result<()> {
    let mut hz = 48_000;
    let mut filter = decimator::Decimator::default();
    let mut output = Vec::with_capacity(wire::RX12_SAMPLES);
    let mut loss = CaptureLoss::default();
    let mut expected: Option<u32> = None;
    let mut bytes = [0_u8; PCM_BYTES];
    while let Some((sequence, frame)) = captured.recv().await {
        if let Some(lost_ms) = loss.frame(sequence, Instant::now()) {
            eprintln!("audio capture lost about {lost_ms} ms before frame {sequence}; \
                       the audio after it reaches the client that much early");
        }
        if let Some(gap) = expected.map(|next| sequence.wrapping_sub(next)).filter(|&gap| gap > 0) {
            eprintln!("audio capture: {gap} frames missing after capture overrun or queue drop; the client plays silence for them");
        }
        let requested = *rate.borrow();
        if requested != hz {
            hz = requested;
            filter = decimator::Decimator::default();
            eprintln!("audio capture rate_hz={hz} sequence={sequence}");
        }
        if hz == 12_000 && expected.is_some_and(|next| next != sequence) {
            filter = decimator::Decimator::default();
        }
        expected = Some(sequence.wrapping_add(1));
        if hz == 12_000 {
            let packet = compact_audio(&mut filter, &mut output, sequence, &frame);
            connection.send_datagram(packet.to_vec().into())?;
            continue;
        }
        for (out, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(frame) {
            *out = sample.to_le_bytes();
        }
        connection.send_datagram(encode_audio(sequence, &bytes).unwrap().into())?;
    }
    bail!("audio capture stopped")
}

/// Detects capture audio lost before frames are numbered, which the client cannot see.
///
/// When the sound card overruns, it drops samples, so frame numbers fall behind the clock for
/// good. Frames also arrive bunched after scheduling delays, but catch up within a second, so
/// each second's least lag is compared with the previous second's: a step of `STEP_MS` is lost
/// audio, while the sound card's slow clock drift never accumulates. Counting by frame number
/// leaves out frames that were captured but had no room to be sent.
#[derive(Default)]
struct CaptureLoss {
    first: Option<(u32, Instant)>,
    frames: u64,
    floor: Option<i64>,
    previous_floor: Option<i64>,
}

impl CaptureLoss {
    const FRAME_MS: i64 = 10;
    const WINDOW_FRAMES: u64 = 100;
    const STEP_MS: i64 = 20;

    fn frame(&mut self, sequence: u32, now: Instant) -> Option<i64> {
        let (first_sequence, first_time) = *self.first.get_or_insert((sequence, now));
        let index = i64::from(sequence.wrapping_sub(first_sequence));
        let lag = (now - first_time).as_millis() as i64 - index * Self::FRAME_MS;
        self.frames += 1;
        self.floor = Some(self.floor.map_or(lag, |floor| floor.min(lag)));
        if !self.frames.is_multiple_of(Self::WINDOW_FRAMES) {
            return None;
        }
        let floor = self.floor.take()?;
        let step = self.previous_floor.map(|previous| floor - previous);
        self.previous_floor = Some(floor);
        step.filter(|&lost| lost >= Self::STEP_MS)
    }
}

fn record_gap(stats: &PlaybackStats, last: &mut Option<Instant>) {
    let now = Instant::now();
    if let Some(previous) = last.replace(now) {
        stats.max_gap.fetch_max(now.duration_since(previous).as_millis() as u64, Ordering::Relaxed);
    }
}

// Samples taken just before enqueueing each complete frame. UDP deltas
// include the rest of the connection and the packet ending the gap.
#[derive(Default)]
struct DeliveryTrace {
    last: Option<(Instant, u64)>,
    longest: Duration,
    frame: u32,
    udp_delta: u64,
    queue_at_gap: u64,
    min_queue: Option<u64>,
}

impl DeliveryTrace {
    fn sample(&mut self, now: Instant, frame: u32, udp: u64, queued: u64, playing: bool) {
        if playing {
            self.min_queue = Some(self.min_queue.map_or(queued, |old| old.min(queued)));
        }
        if let Some((previous, before)) = self.last.replace((now, udp)) {
            let gap = now.duration_since(previous);
            if gap > self.longest {
                self.longest = gap;
                self.frame = frame;
                self.udp_delta = udp.saturating_sub(before);
                self.queue_at_gap = queued;
            }
        }
    }
}

// Read separately from the control loop. Never transfer an unfinished read to
// a new window, even if the first bytes were retransmitted after release.
async fn receive_streams(
    connection: &Connection,
    mut window: watch::Receiver<Option<u64>>,
    packets: &std_mpsc::SyncSender<Packet>,
    stats: &PlaybackStats,
) -> Result<()> {
    let mut previous = None;
    loop {
        let mut stream = connection.accept_uni().await?;
        let mut header = [0; 12];
        if !matches!(time::timeout(Duration::from_secs(1), stream.read_exact(&mut header)).await, Ok(Ok(()))) {
            continue;
        }
        let generation = u64::from_be_bytes(header[4..].try_into().unwrap());
        if previous == Some(generation) { continue; }
        // Only a prefix on this exact stream can be activated. A reset, FIN,
        // timeout or session exit drops the private bytes without touching playout.
        let mut prefix = Vec::new();
        if header[..4] == wire::TX_STAGED {
            let current = stats.flushes.load(Ordering::Acquire);
            if generation % 2 == 0 || (generation != current && generation != current.wrapping_add(1)) {
                continue;
            }
            prefix.resize(wire::TX_PREFIX_FRAMES * PCM_BYTES, 0);
            let staged = Instant::now();
            let receive = async {
                stream.read_exact(&mut prefix).await?;
                let ready = staged.elapsed();
                // The stream index distinguishes cancelled attempts at the same epoch.
                // Server-initiated bidirectional streams are separate from IQ requests.
                let (mut ack, _) = connection.open_bi().await?;
                ack.write_all(&wire::TX_READY).await?;
                ack.write_all(&stream.id().index().to_be_bytes()).await?;
                ack.finish()?;
                let mut marker = [0; 2];
                stream.read_exact(&mut marker).await?;
                Ok::<_, anyhow::Error>((ready, marker))
            };
            let Ok(Ok((ready, wire::TX_ACTIVATE))) =
                time::timeout(Duration::from_millis(2500), receive).await else {
                eprintln!("TX stream epoch={generation} reason=staging_cancelled");
                continue;
            };
            eprintln!("TX delivery epoch={generation} prefix_ms={} hold_ms={}",
                ready.as_millis(), staged.elapsed().saturating_sub(ready).as_millis());
        } else if header[..4] != wire::TX_STREAM {
            continue;
        }
        // Check after GO: the arm may have arrived while receiving the prefix.
        if Some(generation) != *window.borrow_and_update() { continue; }
        previous = Some(generation);
        let mut last = None;
        let mut frame = [0; PCM_BYTES + digirig_bridge::AUDIO_HEADER_BYTES];
        let rendered = stats.rendered.load(Ordering::Acquire);
        let mut first = None;
        let mut trace = DeliveryTrace::default();
        let mut count = 0u32;
        let missing = stats.missing.load(Ordering::Acquire);
        let read = async {
            if !prefix.is_empty() {
                first = Some(Instant::now());
                for pcm in prefix.chunks_exact(PCM_BYTES) {
                    if packets.try_send(Packet { generation, sequence: count, pcm: pcm.to_vec() }).is_err() {
                        stats.dropped.fetch_add(1, Ordering::Relaxed);
                        return "queue_rejected";
                    }
                    count += 1;
                }
                trace.last = Some((Instant::now(), connection.stats().udp_rx.datagrams));
            }
            loop {
                let mut len = [0; 2];
                match stream.read_exact(&mut len).await {
                    Ok(()) => {}
                    Err(quinn::ReadExactError::FinishedEarly(0)) => break "fin",
                    Err(quinn::ReadExactError::FinishedEarly(_)) => break "partial_length",
                    Err(_) => break "length_read_error",
                }
                let size = u16::from_be_bytes(len) as usize;
                if size > frame.len() { break "oversize"; }
                if stream.read_exact(&mut frame[..size]).await.is_err() { break "payload_read_error"; }
                let Some((sequence, pcm)) = decode_audio(&frame[..size]) else { break "decode" };
                // Once playback underruns, do not replay a delayed tail.
                if sequence != count { break "sequence"; }
                if stats.missing.load(Ordering::Acquire) != missing { break "underrun"; }
                // Reject a stalled partial startup even when no audio has
                // played yet. The client allows 250 ms for the final drain.
                let origin = first.get_or_insert_with(Instant::now);
                if origin.elapsed() > Duration::from_millis(count as u64 * 10 + 250) { break "deadline"; }
                let now = Instant::now();
                trace.sample(now, sequence, connection.stats().udp_rx.datagrams,
                    stats.queued_ms.load(Ordering::Relaxed),
                    stats.rendered.load(Ordering::Acquire) > rendered);
                record_gap(stats, &mut last);
                if packets.try_send(Packet { generation, sequence, pcm: pcm.to_vec() }).is_err() {
                    stats.dropped.fetch_add(1, Ordering::Relaxed);
                    break "queue_rejected";
                }
                count += 1;
            }
        };
        let reason = tokio::select! {
            biased;
            result = window.changed() => { result?; "window_changed" }
            reason = read => reason,
        };
        // A rejected frame never reaches trace.sample. Keep the final wait separate
        // from gaps between valid frames, including when a release cancels the read.
        let since_last_ms = trace.last.map_or(-1, |(at, _)| at.elapsed().as_millis() as i64);
        let missing_delta = stats.missing.load(Ordering::Acquire).saturating_sub(missing);
        eprintln!("TX delivery epoch={generation} max_gap_ms={} before_frame={} udp_delta={} queue_at_gap_ms={} min_playing_queue_ms={}",
            trace.longest.as_millis(), trace.frame, trace.udp_delta, trace.queue_at_gap,
            trace.min_queue.map_or(-1, |v| v as i64));
        eprintln!("TX stream epoch={generation} received={count} rendered={} queued_ms={} reason={reason} since_last_ms={since_last_ms} missing_delta={missing_delta}",
            stats.rendered.load(Ordering::Acquire).saturating_sub(rendered),
            stats.queued_ms.load(Ordering::Acquire));
    }
}

/// Pass received TX audio to the playback callback. Control advances the epoch before acknowledging PTT.
async fn receive_playback(
    connection: Connection,
    link: PlaybackLink,
    report_stats: bool,
    window: Option<watch::Receiver<Option<u64>>>,
) -> Result<()> {
    let PlaybackLink { packets, stats } = link;
    let incoming = async {
        let mut last = None;
        if let Some(window) = window {
            return receive_streams(&connection, window, &packets, &stats).await;
        }
        loop {
            let packet = connection.read_datagram().await?;
            if let Some((sequence, pcm)) = decode_audio(&packet) {
                record_gap(&stats, &mut last);
                let generation = stats.flushes.load(Ordering::Acquire);
                if packets.try_send(Packet { generation, sequence, pcm: pcm.to_vec() }).is_err() {
                    stats.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    };
    tokio::pin!(incoming);
    let mut stats_clock = time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            result = &mut incoming => return result,
            _ = stats_clock.tick(), if report_stats => {
                let get = |value: &AtomicU64| value.load(Ordering::Relaxed);
                eprintln!("audio rx={} late={} duplicate={} missing={} rebuffer={} resync={} target_ms={} queued_ms={} correction_ppm={} max_gap_ms={} dropped={} rendered={}",
                    get(&stats.received), get(&stats.late), get(&stats.duplicates), get(&stats.missing),
                    get(&stats.rebuffering), get(&stats.resyncs), get(&stats.target_ms), get(&stats.queued_ms),
                    stats.correction_ppm.load(Ordering::Relaxed), stats.max_gap.swap(0, Ordering::Relaxed), get(&stats.dropped), get(&stats.rendered));

            }
        }
    }
}

#[cfg(test)]
mod pending_file_tests {
    use super::{CatPtt, PendingTeardown};

    #[test]
    fn a_pending_teardown_survives_a_restart() {
        let file = std::env::temp_dir().join(format!("digibrig-pending-{}", std::process::id()));
        let mut pending = PendingTeardown::load(file.clone(), 9600);
        assert!(!pending.ptt.is_armed());
        pending.ptt = CatPtt::restore(vec![vec![0xfe, 0xfe, 0xa4, 0xe0, 0x1c, 0x00, 0x00, 0xfd]]);
        pending.baud = 19200;
        pending.save();
        let restored = PendingTeardown::load(file.clone(), 9600);
        assert_eq!(restored.baud, 19200);
        assert_eq!(restored.ptt.pending_commands().unwrap(), [vec![0xfe, 0xfe, 0xa4, 0xe0, 0x1c, 0x00, 0x00, 0xfd]]);
        let mut cleared = restored;
        cleared.ptt = CatPtt::default();
        cleared.save();
        assert!(!file.exists());
    }
}

#[cfg(test)]
mod window_tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::sync::watch;

    use super::end_window;

    #[test]
    fn a_release_after_the_lease_expired_does_not_end_the_window_twice() {
        // 2026-12-18: One UI froze FT8YL past its PTT lease; the router expired the window, then
        // the thawed client released it again. The second count put the client one epoch
        // behind, and every later transmission was stopped right after GO.
        let (active, _seen) = watch::channel(Some(59_u64));
        let flushes = AtomicU64::new(59);
        end_window(&active, &flushes); // lease expired
        end_window(&active, &flushes); // client release
        assert_eq!(flushes.load(Ordering::Acquire), 60);
        assert_eq!(*active.borrow(), None);
    }
}

#[cfg(test)]
mod capture_loss_tests {
    use std::time::{Duration, Instant};

    use super::CaptureLoss;

    /// Feed `count` frames numbered from `first`, 10 ms apart from `at` ms, each `late(i)` ms late.
    fn feed(loss: &mut CaptureLoss, start: Instant, first: u32, at: u64, count: u32,
            late: impl Fn(u64) -> u64) -> Vec<i64> {
        (0..count)
            .filter_map(|i| {
                let i_ms = u64::from(i);
                loss.frame(first + i, start + Duration::from_millis(at + i_ms * 10 + late(i_ms)))
            })
            .collect()
    }

    #[test]
    fn an_overrun_is_loss_but_bunched_reads_drift_and_numbered_gaps_are_not() {
        let start = Instant::now();
        let mut loss = CaptureLoss::default();
        // Frames held back up to 80 ms that then catch up, plus slow clock drift.
        let quiet = feed(&mut loss, start, 0, 0, 500, |i| {
            let held = if i % 100 < 8 { 80 - i % 100 * 10 } else { 0 };
            held + i / 1_000
        });
        assert!(quiet.is_empty(), "reported {quiet:?}");
        // Frames 500-505 had no room to be sent: their numbers are skipped, nothing is shifted.
        let skipped = feed(&mut loss, start, 506, 5_060, 300, |_| 0);
        assert!(skipped.is_empty(), "numbered gap reported as loss: {skipped:?}");
        // The card drops 60 ms before numbering: frame 806 comes 60 ms after its count.
        let lost = feed(&mut loss, start, 806, 8_120, 300, |_| 0);
        assert_eq!(lost.len(), 1, "reported {lost:?}");
        assert!((55..=65).contains(&lost[0]), "reported {lost:?}");
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn gap_diagnostics_exclude_startup_from_queue_minimum() {
        let mut trace = DeliveryTrace::default();
        let start = Instant::now();
        trace.sample(start, 0, 100, 0, false);
        trace.sample(start + Duration::from_millis(5), 1, 101, 10, false);
        trace.sample(start + Duration::from_millis(359), 2, 118, 150, true);
        trace.sample(start + Duration::from_millis(370), 3, 119, 140, true);
        assert_eq!(trace.longest.as_millis(), 354);
        assert_eq!((trace.frame, trace.udp_delta, trace.queue_at_gap), (2, 17, 150));
        assert_eq!(trace.min_queue, Some(140));
    }

    use quinn::rustls::pki_types::PrivatePkcs8KeyDer;

    async fn stream(peer: &Connection, epoch: u64) -> quinn::SendStream {
        let mut out = peer.open_uni().await.unwrap();
        out.write_all(b"TX01").await.unwrap();
        out.write_all(&epoch.to_be_bytes()).await.unwrap();
        out
    }

    async fn frame(out: &mut quinn::SendStream, seq: u32) {
        let data = encode_audio(seq, &[7; PCM_BYTES]).unwrap();
        out.write_all(&(data.len() as u16).to_be_bytes()).await.unwrap();
        out.write_all(&data).await.unwrap();
    }

    #[tokio::test]
    async fn capture_rate_changes_on_frame_boundaries_without_renumbering() {
        time::timeout(Duration::from_secs(5), async {
            let identity = rcgen::generate_simple_self_signed(vec!["digibrig".into()]).unwrap();
            let cert = identity.cert.der().clone();
            let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
            let addr = "127.0.0.1:0".parse().unwrap();
            let server = transport::server_endpoint(addr, cert.clone(), key.into()).unwrap();
            let client = transport::client_endpoint(addr, cert).unwrap();
            let (peer, router) = tokio::join!(
                client.connect(server.local_addr().unwrap(), "digibrig").unwrap(),
                async { server.accept().await.unwrap().await }
            );
            let peer = peer.unwrap();
            let router = router.unwrap();
            let (source, frames) = mpsc::channel(2);
            let (rate, current) = watch::channel(48_000);
            let task = tokio::spawn(send_capture(router, frames, current));
            for (seq, hz) in [(31, 48_000u16), (32, 12_000), (33, 48_000)] {
                if seq > 31 {
                    // Same CBOR payload as the Android JNI loopback test.
                    let mut data = b"\xa2\x64type\x6creceive_rate\x62hz\x19".to_vec();
                    data.extend_from_slice(&hz.to_be_bytes());
                    let Control::ReceiveRate { hz } = ciborium::from_reader(data.as_slice()).unwrap()
                        else { panic!("capture command not recognized") };
                    rate.send_replace(hz);
                }
                source.send((seq, [123; FRAME_SAMPLES])).await.unwrap();
                let packet = peer.read_datagram().await.unwrap();
                if hz == 12_000 {
                    assert_eq!(packet.len(), 248);
                    assert_eq!(&packet[..4], b"RX12");
                    assert_eq!(&packet[4..8], &seq.to_be_bytes());
                } else {
                    let (number, pcm) = decode_audio(&packet).unwrap();
                    assert_eq!(number, seq);
                    assert_eq!(&pcm[..2], &123i16.to_le_bytes());
                }
            }
            task.abort();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn release_cancels_partial_audio_and_rejects_stale_streams() {
        time::timeout(Duration::from_secs(5), async {
            let identity = rcgen::generate_simple_self_signed(vec!["digibrig".into()]).unwrap();
            let cert = identity.cert.der().clone();
            let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
            let addr = "127.0.0.1:0".parse().unwrap();
            let server = transport::server_endpoint(addr, cert.clone(), key.into()).unwrap();
            let client = transport::client_endpoint(addr, cert).unwrap();
            let (peer, router) = tokio::join!(
                client.connect(server.local_addr().unwrap(), "digibrig").unwrap(),
                async { server.accept().await.unwrap().await }
            );
            let peer = peer.unwrap();
            let router = router.unwrap();
            router.set_max_concurrent_uni_streams(1_u8.into());
            let (tx, rx) = std_mpsc::sync_channel(TX_LEAD_CAPACITY.max(512)); // as the router sizes it
            let (active, window) = watch::channel(Some(1));
            let stats = std::sync::Arc::new(PlaybackStats::default());
            let playback = stats.clone();
            let task = tokio::spawn(async move {
                receive_streams(&router, window, &tx, &playback).await
            });
            let mut first = stream(&peer, 1).await;
            frame(&mut first, 0).await;
            first.write_all(&[0]).await.unwrap();
            let wait_packet = || async {
                loop {
                    if let Ok(p) = rx.try_recv() { return p; }
                    time::sleep(Duration::from_millis(1)).await;
                }
            };
            assert_eq!(wait_packet().await.generation, 1);
            active.send_replace(None);
            assert!(first.stopped().await.unwrap().is_some());
            drop(first);
            active.send_replace(Some(3));
            let stale = stream(&peer, 1).await;
            assert!(stale.stopped().await.unwrap().is_some());
            drop(stale);
            let mut current = stream(&peer, 3).await;
            frame(&mut current, 0).await;
            let good = wait_packet().await;
            assert_eq!((good.generation, good.sequence), (3, 0));
            assert_eq!(good.pcm, [7; PCM_BYTES]);
            frame(&mut current, 2).await;
            assert!(current.stopped().await.unwrap().is_some());
            assert!(rx.try_recv().is_err());
            drop(current);
            active.send_replace(Some(5));
            let mut stalled = stream(&peer, 5).await;
            frame(&mut stalled, 0).await;
            assert_eq!(wait_packet().await.generation, 5);
            stats.missing.fetch_add(1, Ordering::Release);
            frame(&mut stalled, 1).await;
            assert!(stalled.stopped().await.unwrap().is_some());
            assert!(rx.try_recv().is_err());
            drop(stalled);
            active.send_replace(None);
            stats.flushes.store(6, Ordering::Release);
            let stage = || async {
                let mut out = peer.open_uni().await.unwrap();
                out.write_all(&wire::TX_STAGED).await.unwrap();
                out.write_all(&7u64.to_be_bytes()).await.unwrap();
                out.write_all(&vec![9; PCM_BYTES * wire::TX_PREFIX_FRAMES]).await.unwrap();
                out
            };
            // A cancelled attempt can reuse the next epoch but never its bytes.
            let mut cancelled = stage().await;
            cancelled.reset(1u32.into()).unwrap();
            let mut early = stage().await;
            early.write_all(&wire::TX_ACTIVATE).await.unwrap();
            assert!(early.stopped().await.unwrap().is_some());
            drop(early);
            assert!(rx.try_recv().is_err());
            let mut staged = stage().await;
            loop {
                let (_, mut ack) = peer.accept_bi().await.unwrap();
                assert_eq!(ack.read_u32().await.unwrap(), u32::from_be_bytes(wire::TX_READY));
                if ack.read_u64().await.unwrap() == staged.id().index() { break; }
            }
            assert!(rx.try_recv().is_err());
            stats.flushes.store(7, Ordering::Release);
            active.send_replace(Some(7));
            time::sleep(Duration::from_millis(20)).await;
            assert!(rx.try_recv().is_err(), "arming alone must never start audio");
            staged.write_all(&wire::TX_ACTIVATE).await.unwrap();
            frame(&mut staged, wire::TX_PREFIX_FRAMES as u32).await;
            for seq in 0..=wire::TX_PREFIX_FRAMES {
                let packet = wait_packet().await;
                assert_eq!((packet.generation, packet.sequence), (7, seq as u32));
                assert_eq!(packet.pcm, [if seq < wire::TX_PREFIX_FRAMES { 9 } else { 7 }; PCM_BYTES]);
            }
            active.send_replace(None);
            assert!(staged.stopped().await.unwrap().is_some());
            task.abort();
        }).await.unwrap();
    }
}
