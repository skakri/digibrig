//! Router-side CAT PTT lease. The router does not interpret radio-specific bytes.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    time,
};

use crate::PTT_LEASE;

const MAX_COMMAND_BYTES: usize = 256;
const MAX_TEARDOWN_COMMANDS: usize = 8;
const MAX_TEARDOWN_BYTES: usize = 2048;
const SERIAL_WRITE_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Default)]
pub struct CatPtt {
    registered: Option<Vec<Vec<u8>>>,
    off: Option<Vec<Vec<u8>>>,
    off_step: usize,
    deadline: Option<Instant>,
    expired_teardown: bool,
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
        if self.off.is_some() || self.registered.is_some() {
            bail!("CAT PTT lease already active or teardown registered");
        }
        if on.is_empty()
            || on.len() > MAX_COMMAND_BYTES
            || off.is_empty()
            || off.len() > MAX_COMMAND_BYTES
        {
            bail!("invalid CAT PTT command length");
        }
        self.off = Some(vec![off]);
        self.off_step = 0;
        self.deadline = Some(now + PTT_LEASE);
        write_command(serial, on).await.context("send CAT PTT on")
    }

    pub fn has_registered_teardown(&self) -> bool {
        self.registered.is_some()
    }

    pub fn is_armed(&self) -> bool {
        self.off.is_some()
    }

    /// The armed teardown commands not yet written, to keep across a router restart.
    pub fn pending_commands(&self) -> Option<&[Vec<u8>]> {
        self.off.as_ref().map(|off| &off[self.off_step..])
    }

    /// Re-arm a teardown left by an earlier process; it is sent like any armed one.
    pub fn restore(commands: Vec<Vec<u8>>) -> Self {
        Self { off: Some(commands), ..Self::default() }
    }

    pub fn teardown_requires_rearm(&self) -> bool {
        self.expired_teardown
    }

    /// Register an opaque teardown sequence while no lease is active.
    pub fn register_teardown(&mut self, commands: Vec<Vec<u8>>) -> Result<()> {
        if self.off.is_some() {
            bail!("CAT PTT lease already active");
        }
        if commands.is_empty()
            || commands.len() > MAX_TEARDOWN_COMMANDS
            || commands
                .iter()
                .any(|command| command.is_empty() || command.len() > MAX_COMMAND_BYTES)
            || commands.iter().map(Vec::len).sum::<usize>() > MAX_TEARDOWN_BYTES
        {
            bail!("invalid CAT teardown sequence");
        }
        self.registered = Some(commands);
        Ok(())
    }

    /// Arm before sending any command that could key the radio.
    pub fn arm_registered(&mut self, now: Instant) -> Result<()> {
        if self.off.is_some() {
            bail!("CAT PTT lease already active");
        }
        let commands = self
            .registered
            .as_ref()
            .context("CAT teardown not registered")?;
        self.off = Some(commands.clone());
        self.off_step = 0;
        self.expired_teardown = false;
        self.deadline = Some(now + PTT_LEASE);
        Ok(())
    }

    /// Execute a registered teardown now; registration is retained for cleanup.
    pub async fn run_registered<W: AsyncWrite + Unpin>(
        &mut self,
        serial: &mut W,
        now: Instant,
    ) -> Result<()> {
        if self.registered.is_none() {
            bail!("CAT teardown not registered");
        }
        if self.off.is_none() {
            self.arm_registered(now)?;
        }
        self.release(serial).await
    }

    /// Run an armed or registered teardown on session exit.
    pub async fn cleanup<W: AsyncWrite + Unpin>(
        &mut self,
        serial: &mut W,
        now: Instant,
    ) -> Result<()> {
        if self.off.is_none() && self.registered.is_some() {
            self.arm_registered(now)?;
        }
        self.release(serial).await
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
            self.expired_teardown = self.registered.is_some();
            return Ok(true);
        }
        Ok(false)
    }

    /// Keep the off command armed after a failed write, so cleanup can retry it.
    pub async fn release<W: AsyncWrite + Unpin>(&mut self, serial: &mut W) -> Result<()> {
        if let Some(off) = &self.off {
            while self.off_step < off.len() {
                write_command(serial, &off[self.off_step])
                    .await
                    .context("send CAT teardown command")?;
                self.off_step += 1;
            }
            self.off = None;
            self.off_step = 0;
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
    #[tokio::test]
    async fn registered_sequence_requires_arm_and_runs_on_disconnect_even_when_disarmed() {
        let now = Instant::now();
        let mut lease = CatPtt::default();
        assert!(lease.arm_registered(now).is_err());
        lease.register_teardown(vec![vec![1, 2], vec![3]]).unwrap();
        let (mut serial, mut radio) = tokio_io::duplex(16);
        lease.cleanup(&mut serial, now).await.unwrap();
        let mut bytes = [0; 3];
        radio.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, [1, 2, 3]);
        lease.arm_registered(now).unwrap();
        assert!(lease.arm_registered(now).is_err());
        assert!(lease.register_teardown(vec![vec![9]]).is_err());
        lease.run_registered(&mut serial, now).await.unwrap();
        radio.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, [1, 2, 3]);
        // Explicit execution retains registration for later session cleanup.
        lease.cleanup(&mut serial, now).await.unwrap();
        radio.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, [1, 2, 3]);
    }

    #[tokio::test]
    async fn registered_expiry_rejects_late_refresh_and_invalid_registration() {
        let now = Instant::now();
        let mut lease = CatPtt::default();
        assert!(lease.register_teardown(vec![]).is_err());
        assert!(lease.register_teardown(vec![vec![]]).is_err());
        assert!(
            lease
                .register_teardown(vec![vec![0; MAX_COMMAND_BYTES + 1]])
                .is_err()
        );
        assert!(
            lease
                .register_teardown(vec![vec![1]; super::MAX_TEARDOWN_COMMANDS + 1])
                .is_err()
        );
        lease.register_teardown(vec![vec![7]]).unwrap();
        lease.arm_registered(now).unwrap();
        lease.refresh(now + PTT_LEASE);
        let (mut serial, mut radio) = tokio_io::duplex(8);
        assert!(lease.expire(&mut serial, now + PTT_LEASE).await.unwrap());
        assert!(lease.teardown_requires_rearm());
        lease.arm_registered(now + PTT_LEASE).unwrap();
        assert!(!lease.teardown_requires_rearm());
        lease.release(&mut serial).await.unwrap();
        let mut byte = [0];
        radio.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, [7]);
        radio.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, [7]);
        assert!(
            !lease
                .expire(&mut serial, now + PTT_LEASE * 2)
                .await
                .unwrap()
        );
    }

    struct FailSecond {
        calls: usize,
        bytes: Vec<u8>,
    }
    impl AsyncWrite for FailSecond {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.calls += 1;
            if self.calls == 2 {
                return Poll::Ready(Err(io::Error::other("failed second step")));
            }
            self.bytes.extend_from_slice(data);
            Poll::Ready(Ok(data.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn retry_resumes_after_completed_steps_and_does_not_disarm_on_failure() {
        let now = Instant::now();
        let mut lease = CatPtt::default();
        lease
            .register_teardown(vec![vec![1], vec![2], vec![3]])
            .unwrap();
        lease.arm_registered(now).unwrap();
        let mut serial = FailSecond {
            calls: 0,
            bytes: Vec::new(),
        };
        assert!(lease.release(&mut serial).await.is_err());
        assert!(lease.arm_registered(now).is_err());
        lease.cleanup(&mut serial, now).await.unwrap();
        assert_eq!(serial.bytes, [1, 2, 3]);
        lease.arm_registered(now).unwrap();
    }
}
