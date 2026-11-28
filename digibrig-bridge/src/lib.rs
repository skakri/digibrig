//! Wire types shared by the router and desktop endpoints.

use serde::{Deserialize, Serialize};
use std::{
    io,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub mod cat_ptt;
#[cfg(feature = "clock-recovery-experiment")]
pub mod clock_recovery;
pub mod discovery;
pub mod jitter;
pub mod playout;
pub mod transport;

pub const PROTOCOL_VERSION: u8 = 2;
pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES: usize = 480;
pub const PCM_BYTES: usize = FRAME_SAMPLES * 2;
pub const AUDIO_HEADER_BYTES: usize = 6;
pub const MAX_CONTROL_FRAME: usize = 16 * 1024;
pub const PTT_LEASE: Duration = Duration::from_millis(750);

/// A keyed line must be refreshed; loss of control traffic expires the lease.
#[derive(Default)]
pub struct PttLease(Option<Instant>);

impl PttLease {
    pub fn update(&mut self, rts: bool, dtr: bool, now: Instant) {
        self.0 = (rts || dtr).then_some(now + PTT_LEASE);
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        if self.0.is_some_and(|deadline| now >= deadline) {
            self.0 = None;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Control {
    Authenticate {
        token: String,
    },
    Ready {
        version: u8,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cat_ptt_watchdog: bool,
    },
    Serial {
        bytes: Vec<u8>,
    },
    SetLines {
        rts: bool,
        dtr: bool,
    },
    CatPttStart {
        on: Vec<u8>,
        off: Vec<u8>,
    },
    CatPttKeepalive,
    CatPttStop,
    CatPttState {
        keyed: bool,
    },
    SerialSettings {
        baud: u32,
    },
    Error {
        message: String,
    },
}

pub async fn write_control<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Control,
) -> io::Result<()> {
    let payload = serde_json::to_vec(message).map_err(io::Error::other)?;
    if payload.len() > MAX_CONTROL_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control frame too large",
        ));
    }
    writer.write_u32(payload.len() as u32).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

pub async fn read_control<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Control> {
    let len = reader.read_u32().await? as usize;
    if len == 0 || len > MAX_CONTROL_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid control frame size",
        ));
    }
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Independently compress each 10 ms PCM block, falling back to raw if larger.
pub fn encode_audio(sequence: u32, pcm: &[u8]) -> Option<Vec<u8>> {
    if pcm.len() != PCM_BYTES {
        return None;
    }
    let mut compressed = [0_u8; lz4_flex::block::get_maximum_output_size(PCM_BYTES)];
    let length = lz4_flex::block::compress_into(pcm, &mut compressed).ok()?;
    let (encoding, payload) = if length < pcm.len() {
        (1, &compressed[..length])
    } else {
        (0, pcm)
    };
    let mut packet = Vec::with_capacity(AUDIO_HEADER_BYTES + payload.len());
    packet.extend_from_slice(&[PROTOCOL_VERSION, encoding]);
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(payload);
    Some(packet)
}

pub fn decode_audio(packet: &[u8]) -> Option<(u32, [u8; PCM_BYTES])> {
    if packet.len() <= AUDIO_HEADER_BYTES
        || packet.len() > AUDIO_HEADER_BYTES + PCM_BYTES
        || packet[0] != PROTOCOL_VERSION
    {
        return None;
    }
    let sequence = u32::from_be_bytes(packet[2..6].try_into().ok()?);
    let payload = &packet[AUDIO_HEADER_BYTES..];
    let mut pcm = [0_u8; PCM_BYTES];
    match packet[1] {
        0 if payload.len() == PCM_BYTES => pcm.copy_from_slice(payload),
        1 if lz4_flex::block::decompress_into(payload, &mut pcm).ok()? == PCM_BYTES => (),
        _ => return None,
    }
    Some((sequence, pcm))
}

/// Detects old packets while allowing the 32-bit sequence number to wrap.
pub fn sequence_is_newer(candidate: u32, previous: u32) -> bool {
    let difference = candidate.wrapping_sub(previous);
    difference != 0 && difference < (1 << 31)
}

#[cfg(test)]
mod tests {
    use super::{
        Control, PCM_BYTES, PTT_LEASE, PttLease, decode_audio, encode_audio, read_control,
        sequence_is_newer, write_control,
    };
    use tokio::io::{self, AsyncWriteExt};

    #[test]
    fn capability_negotiation_is_compatible_with_older_ready_messages() {
        let old = br#"{"type":"ready","version":2}"#;
        assert_eq!(
            serde_json::from_slice::<Control>(old).unwrap(),
            Control::Ready {
                version: super::PROTOCOL_VERSION,
                cat_ptt_watchdog: false,
            }
        );
        #[derive(serde::Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Legacy {
            Ready { version: u8 },
        }
        let modern = serde_json::to_vec(&Control::Ready {
            version: super::PROTOCOL_VERSION,
            cat_ptt_watchdog: true,
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<Legacy>(&modern).unwrap(),
            Legacy::Ready { version: 2 }
        ));
    }

    #[test]
    fn audio_round_trip_and_rejects_wrong_size() {
        let pcm = vec![0x81; PCM_BYTES];
        let packet = encode_audio(42, &pcm).unwrap();
        assert_eq!(packet[1], 1);
        assert_eq!(
            decode_audio(&packet),
            Some((42, pcm.as_slice().try_into().unwrap()))
        );
        assert!(decode_audio(&packet[..packet.len() - 1]).is_none());
        assert!(encode_audio(1, &pcm[1..]).is_none());
    }

    #[test]
    fn audio_falls_back_to_raw_for_incompressible_samples() {
        let mut seed = 0x1234_5678_u32;
        let mut pcm = [0_u8; PCM_BYTES];
        for byte in &mut pcm {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        let mut packet = encode_audio(123, &pcm).unwrap();
        assert_eq!(packet[1], 0);
        assert_eq!(decode_audio(&packet), Some((123, pcm)));
        packet[1] = 255;
        assert!(decode_audio(&packet).is_none());
    }

    #[test]
    fn sequence_order_handles_duplicates_and_wraparound() {
        assert!(sequence_is_newer(5, 4));
        assert!(!sequence_is_newer(4, 4));
        assert!(!sequence_is_newer(3, 4));
        assert!(sequence_is_newer(0, u32::MAX));
        assert!(!sequence_is_newer(u32::MAX, 0));
    }

    #[test]
    fn ptt_lease_expires_and_refreshes() {
        let start = std::time::Instant::now();
        let mut lease = PttLease::default();
        lease.update(true, false, start);
        assert!(!lease.expire(start + PTT_LEASE - std::time::Duration::from_millis(1)));
        lease.update(true, false, start + std::time::Duration::from_millis(500));
        assert!(!lease.expire(start + PTT_LEASE));
        assert!(lease.expire(start + PTT_LEASE + std::time::Duration::from_millis(500)));
        assert!(!lease.expire(start + PTT_LEASE + std::time::Duration::from_millis(501)));
        lease.update(true, true, start);
        lease.update(false, false, start);
        assert!(!lease.expire(start + PTT_LEASE));
    }

    #[tokio::test]
    async fn control_messages_round_trip_and_reject_oversized_frames() {
        let (mut sender, mut receiver) = io::duplex(1024);
        let message = Control::SetLines {
            rts: true,
            dtr: false,
        };
        write_control(&mut sender, &message).await.unwrap();
        assert_eq!(read_control(&mut receiver).await.unwrap(), message);
        sender.write_u32(u32::MAX).await.unwrap();
        assert_eq!(
            read_control(&mut receiver).await.unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}
