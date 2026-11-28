//! Router-side CAT PTT lease. The router does not interpret radio-specific bytes.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    time,
};

use crate::PTT_LEASE;

const MAX_COMMAND_BYTES: usize = 256;
const SERIAL_WRITE_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Default)]
pub struct CatPtt {
    off: Option<Vec<u8>>,
    deadline: Option<Instant>,
}

impl CatPtt {
    /// Arm the off command before writing the on command, so partial writes are cleaned up.
    pub async fn start<W: AsyncWrite + Unpin>(
        &mut self,
        serial: &mut W,
        on: &[u8],
        off: Vec<u8>,
        now: Instant,
    ) -> Result<()> {
        if self.off.is_some() {
            bail!("CAT PTT lease already active");
        }
        if on.is_empty()
            || on.len() > MAX_COMMAND_BYTES
            || off.is_empty()
            || off.len() > MAX_COMMAND_BYTES
        {
            bail!("invalid CAT PTT command length");
        }
        self.off = Some(off);
        self.deadline = Some(now + PTT_LEASE);
        write_command(serial, on).await.context("send CAT PTT on")
    }

    /// A late heartbeat never re-keys the radio after the lease expired.
    pub fn refresh(&mut self, now: Instant) {
        if self.off.is_some() && self.deadline.is_some_and(|deadline| now < deadline) {
            self.deadline = Some(now + PTT_LEASE);
        }
    }

    pub async fn expire<W: AsyncWrite + Unpin>(
        &mut self,
        serial: &mut W,
        now: Instant,
    ) -> Result<bool> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.release(serial).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Keep the off command armed after a failed write, so cleanup can retry it.
    pub async fn release<W: AsyncWrite + Unpin>(&mut self, serial: &mut W) -> Result<()> {
        if let Some(off) = &self.off {
            write_command(serial, off)
                .await
                .context("send CAT PTT off")?;
            self.off = None;
            self.deadline = None;
        }
        Ok(())
    }
}

async fn write_command<W: AsyncWrite + Unpin>(serial: &mut W, bytes: &[u8]) -> Result<()> {
    time::timeout(SERIAL_WRITE_TIMEOUT, serial.write_all(bytes))
        .await
        .context("serial write timed out")??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CatPtt, MAX_COMMAND_BYTES};
    use crate::PTT_LEASE;
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
        time::Instant,
    };
    use tokio::io::{self as tokio_io, AsyncReadExt, AsyncWrite};

    #[tokio::test]
    async fn expiry_and_disconnect_write_the_original_off_command() {
        let (mut serial, mut radio) = tokio_io::duplex(32);
        let mut lease = CatPtt::default();
        let now = Instant::now();
        lease
            .start(&mut serial, &[1, 2], vec![3, 4], now)
            .await
            .unwrap();
        let mut bytes = [0; 2];
        radio.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, [1, 2]);
        lease.refresh(now + PTT_LEASE / 2);
        assert!(!lease.expire(&mut serial, now + PTT_LEASE).await.unwrap());
        assert!(
            lease
                .expire(&mut serial, now + PTT_LEASE + PTT_LEASE / 2)
                .await
                .unwrap()
        );
        radio.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, [3, 4]);
        lease.refresh(now + PTT_LEASE * 2);
        assert!(
            !lease
                .expire(&mut serial, now + PTT_LEASE * 3)
                .await
                .unwrap()
        );
        lease.start(&mut serial, &[5], vec![6], now).await.unwrap();
        let mut byte = [0];
        radio.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, [5]);
        lease.release(&mut serial).await.unwrap();
        radio.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, [6]);
    }

    struct BrokenWriter;
    impl AsyncWrite for BrokenWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::other("serial failed")))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn failed_key_write_retains_off_command_for_cleanup() {
        let mut lease = CatPtt::default();
        let now = Instant::now();
        assert!(
            lease
                .start(&mut BrokenWriter, &[1], vec![2], now)
                .await
                .is_err()
        );
        let (mut serial, mut radio) = tokio_io::duplex(8);
        assert!(lease.start(&mut serial, &[1], vec![2], now).await.is_err());
        lease.release(&mut serial).await.unwrap();
        let mut byte = [0];
        radio.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, [2]);
        assert!(lease.start(&mut serial, &[], vec![2], now).await.is_err());
        assert!(
            lease
                .start(&mut serial, &[1], vec![0; MAX_COMMAND_BYTES + 1], now)
                .await
                .is_err()
        );
    }
}
