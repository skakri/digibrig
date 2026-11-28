//! LAN discovery only locates endpoints; TLS and the token authenticate them.

use anyhow::{Context, Result, bail};
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::time;

pub const SERVICE_TYPE: &str = "_digibrig._udp.local.";

/// Keep this value alive as long as the listener is serving.
pub struct Advertisement(ServiceDaemon);

impl Advertisement {
    pub fn start(listen: SocketAddr) -> Result<Self> {
        let IpAddr::V4(ip) = listen.ip() else {
            bail!("IPv6-only advertisement is not supported");
        };
        let daemon = ServiceDaemon::new().context("start mDNS responder")?;
        daemon
            .disable_interface(IfKind::IPv6)
            .context("disable IPv6 mDNS")?;
        let mut info = ServiceInfo::new(
            SERVICE_TYPE,
            "Digibrig",
            "digibrig.local.",
            "",
            listen.port(),
            &[("protocol", "2")][..],
        )?
        .enable_addr_auto();
        if !ip.is_unspecified() {
            info.set_interfaces(vec![IfKind::Addr(IpAddr::V4(ip))]);
        }
        daemon
            .register(info)
            .context("register Digibrig mDNS service")?;
        Ok(Self(daemon))
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

fn add_addresses(
    candidates: &mut BTreeSet<SocketAddr>,
    port: u16,
    addresses: impl IntoIterator<Item = Ipv4Addr>,
) {
    if port == 0 {
        return;
    }
    for address in addresses {
        if !address.is_unspecified() && !address.is_multicast() && !address.is_broadcast() {
            candidates.insert(SocketAddr::V4(SocketAddrV4::new(address, port)));
        }
    }
}

/// Collect service addresses for a bounded interval, independent of DNS-SD names.
pub async fn discover(timeout: Duration) -> Result<Vec<SocketAddr>> {
    let daemon = ServiceDaemon::new().context("start mDNS browser")?;
    let result = async {
        daemon
            .disable_interface(IfKind::IPv6)
            .context("disable IPv6 mDNS")?;
        let events = daemon
            .browse(SERVICE_TYPE)
            .context("browse Digibrig services")?;
        let deadline = time::Instant::now() + timeout;
        let mut candidates = BTreeSet::new();
        while let Ok(event) = time::timeout_at(deadline, events.recv_async()).await {
            if let ServiceEvent::ServiceResolved(info) = event.context("mDNS browser stopped")? {
                add_addresses(&mut candidates, info.get_port(), info.get_addresses_v4());
                if candidates.len() >= 16 {
                    break;
                }
            }
        }
        if candidates.is_empty() {
            bail!("no Digibrig service found; check multicast/firewall or use --server IP:PORT");
        }
        Ok(candidates.into_iter().take(16).collect())
    }
    .await;
    let _ = daemon.shutdown();
    result
}

#[cfg(test)]
mod tests {
    use super::{BTreeSet, Ipv4Addr, add_addresses};

    #[test]
    fn collects_unique_unicast_addresses_and_valid_ports() {
        let mut addresses = BTreeSet::new();
        let local = Ipv4Addr::new(192, 168, 1, 2);
        add_addresses(&mut addresses, 0, [local]);
        assert!(addresses.is_empty());
        add_addresses(
            &mut addresses,
            7443,
            [
                local,
                local,
                Ipv4Addr::UNSPECIFIED,
                Ipv4Addr::BROADCAST,
                Ipv4Addr::new(224, 0, 0, 251),
            ],
        );
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses.first().unwrap().to_string(), "192.168.1.2:7443");
    }
}
