//! mDNS discovery (feature `mdns`): the Mac advertises `_cds._tcp.local.`
//! with TXT `id=<fingerprint>`; the phone browses and matches the paired
//! Mac's fingerprint. Uses mdns-sd, which runs one plain thread (mio, no
//! async runtime) per daemon; drop the value to stop it.
//!
//! On Android the app must hold a `WifiManager.MulticastLock` while
//! browsing or multicast replies are dropped.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::{Error, PublicKey, Result};

/// The DNS-SD service type.
pub const SERVICE_TYPE: &str = "_cds._tcp.local.";

fn mdns_err(e: mdns_sd::Error) -> Error {
    Error::Io(io::Error::other(e))
}

/// A running advertisement (Mac side). Dropping it says goodbye and stops
/// the mDNS thread.
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    /// Advertise `name` (cut to 63 bytes) at `port` on every interface,
    /// following address changes.
    pub fn start(name: &str, key: &PublicKey, port: u16) -> Result<Self> {
        let fp = key.fingerprint();
        let mut end = name.len().min(63);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let daemon = ServiceDaemon::new().map_err(mdns_err)?;
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            &name[..end],
            &format!("cds-{fp}.local."),
            "",
            port,
            &[("id", fp.as_str())][..],
        )
        .map_err(mdns_err)?
        .enable_addr_auto();
        let fullname = info.get_fullname().to_string();
        daemon.register(info).map_err(mdns_err)?;
        Ok(Advertiser { daemon, fullname })
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// A Mac seen on the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The `id` TXT value: the Mac key's fingerprint (a hint only; the
    /// handshake authenticates).
    pub fingerprint: String,
    /// The advertised instance name.
    pub name: String,
    pub addrs: Vec<SocketAddr>,
}

/// A running browse (phone side). Dropping it stops the mDNS thread.
pub struct Browser {
    daemon: ServiceDaemon,
    events: mdns_sd::Receiver<ServiceEvent>,
}

impl Browser {
    pub fn start() -> Result<Self> {
        let daemon = ServiceDaemon::new().map_err(mdns_err)?;
        let events = daemon.browse(SERVICE_TYPE).map_err(mdns_err)?;
        Ok(Browser { daemon, events })
    }

    /// The next resolved Mac, or `None` once the browse has stopped.
    pub async fn next(&mut self) -> Option<Found> {
        loop {
            let ServiceEvent::ServiceResolved(s) = self.events.recv_async().await.ok()? else {
                continue;
            };
            let Some(fingerprint) = s.get_property_val_str("id") else { continue };
            let port = s.get_port();
            let mut addrs: Vec<SocketAddr> =
                s.get_addresses().iter().map(|ip| SocketAddr::new(ip.to_ip_addr(), port)).collect();
            // IPv4 first: link-local IPv6 needs a scope the phone may lack.
            addrs.sort_by_key(|a| !a.is_ipv4());
            return Some(Found {
                fingerprint: fingerprint.to_string(),
                name: mdns_sd::instance_name_unescaped(s.get_fullname())
                    .trim_end_matches(&format!(".{SERVICE_TYPE}"))
                    .to_string(),
                addrs,
            });
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.daemon.stop_browse(SERVICE_TYPE);
        let _ = self.daemon.shutdown();
    }
}

/// Browse for up to `within` for the Mac with `key` and return its
/// addresses ([`Error::Timeout`] if it does not show up).
pub async fn find(key: &PublicKey, within: Duration) -> Result<Vec<SocketAddr>> {
    let fp = key.fingerprint();
    let mut b = Browser::start()?;
    tokio::time::timeout(within, async {
        while let Some(f) = b.next().await {
            if f.fingerprint == fp && !f.addrs.is_empty() {
                return Ok(f.addrs);
            }
        }
        Err(Error::Closed)
    })
    .await
    .map_err(|_| Error::Timeout)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Identity;

    /// Needs a network interface with multicast; run with `--ignored`.
    #[tokio::test]
    #[ignore]
    async fn advertise_and_find() {
        let key = Identity::generate().public();
        let _ad = Advertiser::start("cds test Mac", &key, 47123).unwrap();
        let addrs = find(&key, Duration::from_secs(10)).await.unwrap();
        assert!(addrs.iter().all(|a| a.port() == 47123), "{addrs:?}");
    }
}
