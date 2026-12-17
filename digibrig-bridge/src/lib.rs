//! Wire types shared by the router and desktop endpoints.

use serde::{Deserialize, Serialize};
use std::{
    io::{self, Cursor},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[cfg(feature = "cpal")]
pub mod audio;
pub mod cat_ptt;
#[cfg(feature = "clock-recovery-experiment")]
pub mod clock_recovery;
pub mod discovery;
pub mod jitter;
pub mod playout;
pub mod transport;
pub mod wire;

pub const PROTOCOL_VERSION: u8 = 3;
pub const CONTROL_VERSION: u8 = 3;
pub const CONTROL_MAGIC: [u8; 4] = *b"DBRG";
pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES: usize = 480;
pub const PCM_BYTES: usize = FRAME_SAMPLES * 2;
pub const AUDIO_HEADER_BYTES: usize = 6;
pub const MAX_CONTROL_FRAME: usize = 16 * 1024;
/// Long enough to ride out Android starving a backgrounded app for about a second.
pub const PTT_LEASE: Duration = Duration::from_millis(2_000);
/// How far ahead of real time a client may send TX audio when the router accepts it. The
/// router then holds that much audio, so a client or network stall shorter than this leaves
/// no gap on the air. Five seconds covers One UI restricting a background app for 1.5 s per
/// app launch, twice in a row, with the PTT lease still refreshed between the two.
pub const TX_LEAD_MS: u32 = 5_000;
/// Playback slots for a leading client: the lead plus room for network delay on top of it.
pub const TX_LEAD_CAPACITY: usize = (TX_LEAD_MS as usize / 10) + 64;

/// A keyed line must be refreshed; loss of control traffic expires the lease. After an expiry a
/// late heartbeat must not re-key: the client has to release the lines before keying again.
#[derive(Default)]
pub struct PttLease {
    deadline: Option<Instant>,
    expired: bool,
}

impl PttLease {
    /// Returns false, leaving the lines released, if this would re-key an expired lease.
    pub fn update(&mut self, rts: bool, dtr: bool, now: Instant) -> bool {
        if !(rts || dtr) {
            self.expired = false;
        } else if self.expired {
            return false;
        }
        self.deadline = (rts || dtr).then_some(now + PTT_LEASE);
        true
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            self.expired = true;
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
        /// The client would like to send TX audio ahead of real time; older routers ignore it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tx_lead: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reliable_tx: bool,
    },
    Ready {
        version: u8,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cat_ptt_watchdog: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        teardown_watchdog: bool,
        /// How far ahead the client may send TX audio; 0 means real time only.
        #[serde(default, skip_serializing_if = "is_zero")]
        tx_lead_ms: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reliable_tx: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        staged_tx: bool,
    },
    Serial {
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    SetLines {
        rts: bool,
        dtr: bool,
    },
    TeardownRegister {
        #[serde(with = "byte_string_list")]
        steps: Vec<Vec<u8>>,
    },
    TeardownArm,
    TeardownKeepalive,
    TeardownRun,
    TeardownState {
        armed: bool,
    },
    ReceiveRate { hz: u32 },
    SerialSettings {
        baud: u32,
    },
    Error {
        message: String,
    },
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

mod byte_string_list {
    use serde::{Deserialize, Deserializer, Serializer, ser::SerializeSeq};

    pub fn serialize<S: Serializer>(values: &[Vec<u8>], serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(values.len()))?;
        for value in values {
            sequence.serialize_element(serde_bytes::Bytes::new(value))?;
        }
        sequence.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Vec<u8>>, D::Error> {
        Vec::<serde_bytes::ByteBuf>::deserialize(deserializer).map(|values| {
            values
                .into_iter()
                .map(serde_bytes::ByteBuf::into_vec)
                .collect()
        })
    }
}

/// Versioned CBOR control frame: magic, control version, u32 length, payload.
pub async fn write_control<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Control,
) -> io::Result<()> {
    let mut payload = Vec::new();
    ciborium::ser::into_writer(message, &mut payload).map_err(io::Error::other)?;
    if payload.is_empty() || payload.len() > MAX_CONTROL_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control frame too large",
        ));
    }
    writer.write_all(&CONTROL_MAGIC).await?;
    writer.write_u8(CONTROL_VERSION).await?;
    writer.write_u32(payload.len() as u32).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

pub async fn read_control<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Control> {
    let mut magic = [0; CONTROL_MAGIC.len()];
    reader.read_exact(&mut magic).await?;
    if magic != CONTROL_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid control protocol magic",
        ));
    }
    if reader.read_u8().await? != CONTROL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported control protocol version",
        ));
    }
    let len = reader.read_u32().await? as usize;
    if len == 0 || len > MAX_CONTROL_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid control frame size",
        ));
    }
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload).await?;
    let mut cursor = Cursor::new(payload.as_slice());
    let message = ciborium::de::from_reader(&mut cursor)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if cursor.position() != payload.len() as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing control data",
        ));
    }
    Ok(message)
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
    fn an_older_router_still_accepts_a_client_asking_for_tx_lead() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldControl {
            Authenticate { token: String },
        }
        let mut bytes = Vec::new();
        let message = Control::Authenticate { token: "t".repeat(32), tx_lead: true, reliable_tx: true };
        ciborium::ser::into_writer(&message, &mut bytes).unwrap();
        let decoded: OldControl = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(decoded, OldControl::Authenticate { token: "t".repeat(32) });
    }

    #[test]
    fn capability_fields_default_to_false() {
        #[derive(serde::Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum ReadyOnly {
            Ready { version: u8 },
        }
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(
            &ReadyOnly::Ready {
                version: super::PROTOCOL_VERSION,
            },
            &mut bytes,
        )
        .unwrap();
        let decoded: Control = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(
            decoded,
            Control::Ready {
                version: super::PROTOCOL_VERSION,
                cat_ptt_watchdog: false,
                teardown_watchdog: false,
                tx_lead_ms: 0, reliable_tx: false, staged_tx: false,
            }
        );
    }

    #[test]
    fn binary_fields_are_cbor_byte_strings() {
        use ciborium::value::Value;
        let messages = [
            (
                Control::Serial {
                    bytes: vec![1, 2, 255],
                },
                "bytes",
            ),
            (
                Control::TeardownRegister {
                    steps: vec![vec![0xfe, 0xfd], vec![7]],
                },
                "steps",
            ),
        ];
        for (message, name) in messages {
            let mut encoded = Vec::new();
            ciborium::ser::into_writer(&message, &mut encoded).unwrap();
            let value: Value = ciborium::de::from_reader(encoded.as_slice()).unwrap();
            let Value::Map(map) = value else {
                panic!("expected map")
            };
            let field = map
                .into_iter()
                .find(|(key, _)| key == &Value::Text(name.into()))
                .unwrap()
                .1;
            if name == "steps" {
                let Value::Array(steps) = field else {
                    panic!("expected step list")
                };
                assert!(steps.iter().all(|step| matches!(step, Value::Bytes(_))));
            } else {
                assert!(matches!(field, Value::Bytes(_)));
            }
        }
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
        assert!(!lease.update(true, false, start + PTT_LEASE * 2), "late heartbeat re-keyed");
        assert!(lease.update(false, false, start + PTT_LEASE * 2));
        assert!(lease.update(true, true, start));
        assert!(lease.update(false, false, start));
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
        sender.write_all(&super::CONTROL_MAGIC).await.unwrap();
        sender.write_u8(super::CONTROL_VERSION).await.unwrap();
        sender.write_u32(u32::MAX).await.unwrap();
        assert_eq!(
            read_control(&mut receiver).await.unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}
