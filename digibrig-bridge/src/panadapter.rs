//! Optional ICUSBAUDIO2D capture. Never open the default ALSA input here.
use alsa::{
    Direction, ValueOr,
    pcm::{Access, Format, HwParams, PCM},
};
use anyhow::{Context, Result, ensure};
use rustfft::{Fft, FftPlanner, num_complex::Complex32 as C};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, time::timeout};

use digirig_bridge::wire::{
    IQ01, IQ01_BINS as N, IQ02, IQ02_BINS as HIGH_RES, SAMPLE_RATE, SPECTRUM_PRIORITY,
};
const HOP: usize = 3072; // 32 ms at 96 kHz
const WAIT: Duration = Duration::from_secs(2);

type Capture = fn(watch::Sender<Vec<u8>>, bool) -> Result<()>;

pub async fn serve(connection: quinn::Connection) {
    serve_with(connection, capture).await;
}

async fn serve_with(connection: quinn::Connection, capture: Capture) {
    // QUIC open_uni waits for peer credit without opening the card or writing
    // anything. FT8YL advertises zero credit and opens IQ02 only on demand.
    let mut default_push = true;
    loop {
        let (tx, rx) = tokio::select! {
            result = connection.open_uni(), if default_push => {
                let Ok(tx) = result else { return };
                (tx, None)
            }
            result = connection.accept_bi() => {
                let Ok((tx,rx)) = result else { return };
                (tx, Some(rx))
            }
        };
        // Never restart unsolicited traffic after a consumer stops the stream.
        default_push = false;
        if let Err(error) = subscription(tx, rx, capture).await {
            // QUIC STOP_SENDING(0) is the phone closing a pipelined subscription.
            if !matches!(error.downcast_ref::<quinn::WriteError>(),
                Some(quinn::WriteError::Stopped(code)) if code.into_inner() == 0)
            {
                eprintln!("panadapter stopped: {error:#}");
            }
        }
    }
}

async fn subscription(
    mut tx: quinn::SendStream,
    mut rx: Option<quinn::RecvStream>,
    capture: Capture,
) -> Result<()> {
    tx.set_priority(SPECTRUM_PRIORITY)?;
    let mut high_res = false;
    if let Some(requests) = rx.as_mut() {
        let mut magic = [0; 4];
        timeout(WAIT, requests.read_exact(&mut magic)).await??;
        high_res = magic == IQ02;
        ensure!(high_res || magic == IQ01, "unknown spectrum request");
    }
    let (writer, mut rows) = watch::channel(Vec::new());
    std::thread::Builder::new()
        .name("iq-capture".into())
        .spawn(move || {
            // A dropped subscription can still be finishing an ALSA read.
            // Serialize opens across reconnects too, without blocking Tokio.
            static CARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = CARD.lock().unwrap_or_else(|e| e.into_inner());
            if writer.is_closed() {
                return;
            }
            if let Err(error) = capture(writer, high_res) {
                eprintln!("I/Q capture: {error:#}");
            }
        })?;
    if rx.is_none() {
        timeout(WAIT, tx.write_all(&IQ01)).await??;
    }
    loop {
        if let Some(requests) = rx.as_mut() {
            let Some(_) = timeout(WAIT, requests.read(&mut [0])).await?? else {
                return Ok(());
            };
        }
        timeout(WAIT, rows.changed()).await??;
        let row = rows.borrow_and_update().clone();
        timeout(WAIT, tx.write_all(&row)).await??;
    }
}

pub fn usb_card(expected: &str) -> Option<usize> {
    (0..32).find(|i| {
        std::fs::read_to_string(format!("/proc/asound/card{i}/usbid"))
            .is_ok_and(|id| id.trim() == expected)
    })
}

fn capture(rows: watch::Sender<Vec<u8>>, high_res: bool) -> Result<()> {
    if high_res {
        stream::<HIGH_RES>(rows, HOP)
    } else {
        stream::<N>(rows, N)
    }
}

fn stream<const N: usize>(rows: watch::Sender<Vec<u8>>, hop: usize) -> Result<()> {
    let card = usb_card("0d8c:8810").context("ICUSBAUDIO2D missing")?;
    let pcm = PCM::new(&format!("hw:{card},0"), Direction::Capture, false)?;
    {
        let params = HwParams::any(&pcm)?;
        params.set_access(Access::RWInterleaved)?;
        params.set_format(Format::S243LE)?;
        params.set_channels(2)?;
        params.set_rate(SAMPLE_RATE, ValueOr::Nearest)?;
        params.set_period_size_near(if hop == HOP { 1024 } else { 2048 }, ValueOr::Nearest)?;
        params.set_buffer_size_near(32768)?;
        pcm.hw_params(&params)?;
    }
    let io = pcm.io_bytes();
    let mut data = vec![0; N * 6];
    let mut fft = Spectrum::<N>::new();
    let mut noise = std::fs::read("/etc/digirig/noise.iqn")
        .ok()
        .and_then(|bytes| Noise::parse(&bytes, N));
    if noise.is_some() {
        eprintln!("I/Q display compensation enabled ({N} bins)");
    }
    let mut filled = 0;
    while !rows.is_closed() {
        while filled < N {
            match io.readi(&mut data[filled * 6..]) {
                Ok(n) => {
                    ensure!(n > 0, "empty capture");
                    filled += n;
                }
                Err(error) => {
                    pcm.try_recover(error, true)?;
                    filled = 0;
                }
            }
            if rows.is_closed() {
                return Ok(());
            }
        }
        let mut row = fft.row(&data);
        if let Some(profile) = noise.as_mut() {
            profile.apply(&mut row);
        }
        if rows.send(row).is_err() {
            break;
        }
        // Keep the overlap for the next window. A capture overrun above
        // discards this history so no FFT straddles a discontinuity.
        data.copy_within(hop * 6.., 0);
        filled = N - hop;
    }
    Ok(())
}

// The local profile bounds attenuation in half-dB units. No modifications
// to the sampled waveform, the FT8 decoder, or the complex image estimator.
struct Noise {
    limit: Vec<u8>,
    excess: Vec<f32>,
}

impl Noise {
    fn parse(bytes: &[u8], size: usize) -> Option<Self> {
        if bytes.len() != 4 + N + HIGH_RES || !bytes.starts_with(b"IQN1") {
            return None;
        }
        let start = match size {
            N => 4,
            HIGH_RES => 4 + N,
            _ => return None,
        };
        let limit = bytes[start..start + size].to_vec();
        if limit.iter().any(|&v| v > 80) {
            return None;
        }
        Some(Self {
            limit,
            excess: vec![0.0; size],
        })
    }

    fn apply(&mut self, row: &mut [u8]) {
        // Sample the central 80 kHz. A relative reference follows gain changes
        // between the radio-off calibration and receive operation.
        let mut histogram = [0usize; 256];
        let edge = row.len() / 12;
        let mut count = 0;
        for &v in row[edge..row.len() - edge].iter().step_by(4) {
            histogram[v as usize] += 1;
            count += 1;
        }
        let mut sum = 0;
        let floor = histogram
            .iter()
            .position(|&n| {
                sum += n;
                sum > count / 2
            })
            .unwrap() as f32;
        let alpha = if row.len() == HIGH_RES { 0.06 } else { 0.15 };
        for ((value, &cap), avg) in row.iter_mut().zip(&self.limit).zip(&mut self.excess) {
            if cap == 0 {
                continue;
            }
            let delta = *value as f32 - floor;
            *avg += alpha * (delta - *avg);
            // Do not notch bins down to black. Release the correction for
            // signals rising 6 to 12 dB above the calibrated interference.
            let keep = ((cap as f32 + 24.0 - delta) / 12.0).clamp(0.0, 1.0);
            let cut = (*avg - 2.0).clamp(0.0, cap as f32) * keep;
            *value = value.saturating_sub(cut.round() as u8);
        }
    }
}

struct Spectrum<const N: usize> {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    bins: Vec<C>,
    scratch: Vec<C>,
    image: C,
}

fn sample(p: &[u8]) -> f32 {
    i32::from_le_bytes([0, p[0], p[1], p[2]]) as f32 / 2147483648.0
}

impl<const N: usize> Spectrum<N> {
    fn new() -> Self {
        let fft = FftPlanner::new().plan_fft_forward(N);
        Self {
            scratch: vec![C::default(); fft.get_inplace_scratch_len()],
            fft,
            image: C::default(),
            bins: vec![C::default(); N],
            window: (0..N)
                .map(|k| (1.0 - (std::f32::consts::TAU * k as f32 / N as f32).cos()) / N as f32)
                .collect(),
        }
    }

    fn row(&mut self, pcm: &[u8]) -> Vec<u8> {
        // The measured G90 cable puts upper sideband at positive offsets with L - jR.
        let mut mean = C::default();
        for (z, p) in self.bins.iter_mut().zip(pcm.chunks_exact(6)) {
            *z = C::new(sample(p), -sample(&p[3..]));
            mean += *z;
        }
        mean /= N as f32;
        for (z, w) in self.bins.iter_mut().zip(&self.window) {
            *z = (*z - mean) * w;
        }
        self.fft
            .process_with_scratch(&mut self.bins, &mut self.scratch);
        self.correct();
        self.bins.rotate_left(N / 2);
        self.bins[N / 2] = C::default();
        self.bins
            .iter()
            .map(|z| (256.0 + 20.0 * z.norm_sqr().max(1e-14).log10()).round() as u8)
            .collect()
    }

    fn correct(&mut self) {
        // Estimate conjugate leakage only from strongly one-sided peaks. Ignore
        // balanced spurs (notably the USB comb) and weak noise. Smooth across rows.
        let mut cross = C::default();
        let mut power = 0.0;
        for k in 4..N / 2 {
            let (a, b) = (self.bins[k], self.bins[N - k]);
            let (x, y) = (a.norm_sqr(), b.norm_sqr());
            let strong = x.max(y);
            if strong > 1e-8 && strong > 100.0 * x.min(y) {
                cross += a * b;
                power += strong;
            }
        }
        if power > 0.0 {
            self.image += (cross / power - self.image) * 0.08;
        }
        for k in 1..N / 2 {
            let (a, b) = (self.bins[k], self.bins[N - k]);
            self.bins[k] -= self.image * b.conj();
            self.bins[N - k] -= self.image * a.conj();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn audio_only_client_declines_push() {
        use digirig_bridge::transport;
        let generated = rcgen::generate_simple_self_signed(vec!["digibrig".into()]).unwrap();
        let cert = generated.cert.der().clone();
        let key = quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(
            generated.signing_key.serialize_der(),
        );
        let addr = "127.0.0.1:0".parse().unwrap();
        let server = transport::server_endpoint(addr, cert.clone(), key.into()).unwrap();
        let client = transport::client_endpoint_with_spectrum(addr, cert, false).unwrap();
        let connecting = client
            .connect(server.local_addr().unwrap(), "digibrig")
            .unwrap();
        let router = server.accept().await.unwrap().await.unwrap();
        let _peer = connecting.await.unwrap();
        assert!(
            timeout(Duration::from_millis(100), router.open_uni())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn default_push_then_explicit_requests_only() {
        use digirig_bridge::transport;
        let generated = rcgen::generate_simple_self_signed(vec!["digibrig".into()]).unwrap();
        let cert = generated.cert.der().clone();
        let key = quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(
            generated.signing_key.serialize_der(),
        );
        let addr = "127.0.0.1:0".parse().unwrap();
        let server = transport::server_endpoint(addr, cert.clone(), key.into()).unwrap();
        let client = transport::client_endpoint(addr, cert).unwrap();
        let connecting = client
            .connect(server.local_addr().unwrap(), "digibrig")
            .unwrap();
        let test = async {
            let router = server.accept().await.unwrap().await.unwrap();
            let peer = connecting.await.unwrap();
            let task = tokio::spawn(serve_with(router, |rows, high_res| {
                use std::sync::atomic::{AtomicBool, Ordering};
                static BUSY: AtomicBool = AtomicBool::new(false);
                assert!(!BUSY.swap(true, Ordering::SeqCst), "overlapping capture");
                let size = if high_res { HIGH_RES } else { N };
                while rows.send(vec![73; size]).is_ok() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::thread::sleep(Duration::from_millis(100));
                BUSY.store(false, Ordering::SeqCst);
                Ok(())
            }));
            let mut pushed = peer.accept_uni().await.unwrap();
            let mut header = [0; 4];
            pushed.read_exact(&mut header).await.unwrap();
            assert_eq!(header, *b"IQ01");
            let mut row = vec![0; N];
            for _ in 0..2 {
                pushed.read_exact(&mut row).await.unwrap();
                assert_eq!(row, vec![73; N]);
            }
            pushed.stop(0u32.into()).unwrap();
            let (mut requests, mut replies) = peer.open_bi().await.unwrap();
            row.resize(HIGH_RES, 0);
            requests.write_all(b"IQ02\x01").await.unwrap();
            replies.read_exact(&mut row).await.unwrap();
            assert!(
                timeout(Duration::from_millis(80), replies.read(&mut row))
                    .await
                    .is_err()
            );
            requests.finish().unwrap();
            assert_eq!(replies.read(&mut row).await.unwrap(), None);
            assert!(
                timeout(Duration::from_millis(80), peer.accept_uni())
                    .await
                    .is_err()
            );
            task.abort();
        };
        timeout(Duration::from_secs(5), test).await.unwrap();
    }

    #[test]
    fn compensation_is_bounded_and_only_for_calibrated_bins() {
        let mut file = vec![0; 4 + N + HIGH_RES];
        file[..4].copy_from_slice(b"IQN1");
        file[4 + N + 5000] = 32;
        assert!(Noise::parse(&file[..500], HIGH_RES).is_none());
        let mut profile = Noise::parse(&file, HIGH_RES).unwrap();
        let mut row = vec![50; HIGH_RES];
        for _ in 0..100 {
            row[5000] = 82;
            row[5001] = 82;
            profile.apply(&mut row);
        }
        assert_eq!(&row[5000..5002], &[52, 82]);
        row[5000] = 120;
        profile.apply(&mut row);
        assert_eq!(row[5000], 120);
        file[4] = 255;
        assert!(Noise::parse(&file, N).is_none());
    }

    #[test]
    fn stereo_sign_dc_and_image() {
        verify_tone::<N>();
        verify_tone::<HIGH_RES>();
    }

    fn verify_tone<const N: usize>() {
        let mut s = Spectrum::<N>::new();
        let mut pcm = Vec::new();
        for i in 0..N {
            let (sin, cos) = (std::f32::consts::TAU * 128.0 * i as f32 / N as f32).sin_cos();
            for v in [0.2 + 0.52 * cos, -0.48 * sin + 0.01 * cos] {
                pcm.extend_from_slice(&((v * 8388608.0) as i32).to_le_bytes()[..3]);
            }
        }
        let first = s.row(&pcm);
        assert_eq!(first[N / 2], 0);
        assert!(first[N / 2 + 128] > 240);
        let mut last = vec![];
        for _ in 0..50 {
            last = s.row(&pcm);
        }
        assert!(last[N / 2 - 128] + 50 < first[N / 2 - 128]);
        assert_eq!(last[N / 2 + 128], first[N / 2 + 128]);
    }
}
