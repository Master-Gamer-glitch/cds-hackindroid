//! The link to the paired Mac: pairs from a `cds://pair` link, then keeps one session up.
//!
//! While not connected it retries the stored addresses with a [`Backoff`] (1 s doubling to
//! 30 s, so a Mac that turns the phone away, for example after `cds unpair`, sees one attempt
//! every 15 to 30 s; while the phone sleeps, no timer runs), and retries at once when the
//! network comes back. It browses mDNS for the
//! Mac for [`BROWSE_WINDOW`] after losing the session or the network, and otherwise at most
//! every [`BROWSE_EVERY`] while retries fail, so the Wi-Fi multicast lock and the mDNS thread
//! are only held briefly. An answer carrying the Mac's fingerprint triggers a retry on the
//! addresses it gives, then the stored ones. mDNS answers are unauthenticated, so their
//! addresses are only tried: an address is stored once the Mac's key was proven on it (the IK
//! handshake succeeded there).
//!
//! Plain Rust behind [`Platform`], so it runs and is tested on the host.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use cds_proto::discovery::{Browser, Found};
use cds_proto::{Backoff, Connection, Envelope, Error, Hello, Identity, MAX_ADDRS};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{Instant, sleep_until, timeout};

use crate::core::{Event, Session, Status, Stop};
use crate::store::{self, Mac};

pub const MIN_RETRY: Duration = Duration::from_secs(1);
pub const MAX_RETRY: Duration = Duration::from_secs(30);
/// How long one mDNS browse runs.
pub const BROWSE_WINDOW: Duration = Duration::from_secs(30);
/// Least time between browses started because retries keep failing.
pub const BROWSE_EVERY: Duration = Duration::from_secs(5 * 60);
/// A session that lasted this long counts as working: the next one is tried at once and the
/// backoff starts over. A Mac that accepts and then drops the phone is not hammered.
const STABLE: Duration = Duration::from_secs(10);
/// Limit for one pairing attempt over all the link's addresses.
const PAIR_LIMIT: Duration = Duration::from_secs(60);

pub const BAD_LINK: &str = "That pairing link isn't valid. Run cds pair on the Mac for a new one.";

/// What the link needs from the app.
pub trait Platform: Send + Sync + 'static {
    fn set_status(&self, status: Status);
    fn set_session(&self, session: Option<Session>);
    /// A message from the Mac other than Hello, Ping and Pong.
    fn received(&self, envelope: Envelope);
    fn toast(&self, text: &str);
    /// Held while browsing mDNS (Android: the Wi-Fi multicast lock).
    fn multicast_lock(&self) -> Box<dyn Send>;
}

pub struct Config {
    /// Where the identity and the paired Mac are stored.
    pub dir: PathBuf,
    /// This device's Hello.
    pub hello: Hello,
    /// Browse mDNS for the Mac (off in host tests).
    pub mdns: bool,
}

/// Runs the link until `stop`. Reads `inbox` for pairing links and network changes.
pub async fn run<P: Platform>(cfg: Config, p: P, inbox: &mut UnboundedReceiver<Event>, stop: &mut Stop) {
    let me = match store::identity(&cfg.dir) {
        Ok(me) => me,
        Err(e) => {
            log::error!("link: can't load or create this device's key: {e}");
            p.set_status(Status::NotPaired);
            stop.wait().await;
            return;
        }
    };
    log::info!("link: this device is {}", me.public().fingerprint());
    let mut link =
        Link { cfg, p, me, backoff: Backoff::new(MIN_RETRY, MAX_RETRY), quick: true, last_browse: None };
    let mut conn = None;
    loop {
        let next = match (store::load_mac(&link.cfg.dir), conn.take()) {
            (None, _) => link.unpaired(inbox, stop).await,
            (Some(mac), Some((c, hello))) => link.session(mac, c, hello, inbox, stop).await,
            (Some(mac), None) => link.waiting(mac, inbox, stop).await,
        };
        match next {
            Next::Stop => break,
            Next::Again => {}
            Next::Connected(c) => conn = Some(*c),
            Next::Pair(uri) => tokio::select! {
                biased;
                _ = stop.wait() => break,
                c = link.pair(&uri) => conn = c,
            },
        }
    }
    link.p.set_session(None);
    log::info!("link: stopped");
}

/// What to tell the user after pairing with `mac` failed with `e`.
pub fn pair_error(e: &Error, mac: &str) -> String {
    match e {
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            format!("cds isn't running on {mac}. Start it, then run cds pair again.")
        }
        Error::Io(_) | Error::Timeout => {
            format!("Can't reach {mac}. Is this device on the same Wi-Fi network as the Mac?")
        }
        Error::Closed | Error::Rejected | Error::Noise(_) => {
            "This pairing code has expired or was already used. Run cds pair on the Mac for a new one."
                .into()
        }
        Error::PeerMismatch => format!("The Mac that answered isn't {mac}. Run cds pair on the Mac again."),
        e => format!("Pairing with {mac} failed: {e}"),
    }
}

enum Next {
    Stop,
    Pair(String),
    /// Look at the stored Mac again.
    Again,
    Connected(Box<(Connection, Hello)>),
}

/// A connection attempt; on success, also the address that answered.
type Attempt = Pin<Box<dyn Future<Output = cds_proto::Result<(Connection, Hello, SocketAddr)>> + Send>>;

/// A running mDNS browse. The browser drops (stopping its thread) before the lock.
struct Browse {
    browser: Browser,
    until: Instant,
    _lock: Box<dyn Send>,
}

struct Link<P> {
    cfg: Config,
    p: P,
    me: Identity,
    backoff: Backoff,
    /// Try at once when waiting starts (else after a backoff delay).
    quick: bool,
    last_browse: Option<Instant>,
}

impl<P: Platform> Link<P> {
    async fn unpaired(&mut self, inbox: &mut UnboundedReceiver<Event>, stop: &mut Stop) -> Next {
        self.p.set_status(Status::NotPaired);
        loop {
            tokio::select! {
                biased;
                _ = stop.wait() => return Next::Stop,
                ev = inbox.recv() => match ev {
                    None => return Next::Stop,
                    Some(Event::Pair(uri)) => return Next::Pair(uri),
                    Some(ev) => log::debug!("link: {ev:?} (not paired)"),
                },
            }
        }
    }

    async fn waiting(&mut self, mut mac: Mac, inbox: &mut UnboundedReceiver<Event>, stop: &mut Stop) -> Next {
        self.p.set_status(Status::Waiting(mac.name.clone()));
        let fp = mac.key.fingerprint();
        let mut browse = self.start_browse();
        // Whether mDNS has answered in this browse: later answers only matter if they move the Mac.
        let mut seen = false;
        // Where mDNS last said the Mac is: tried before the stored addresses, never stored as is.
        let mut answered: Vec<SocketAddr> = Vec::new();
        let mut attempt: Option<Attempt> = None;
        let mut retry_at = Instant::now();
        if self.quick {
            attempt = Some(self.attempt(&mac, &answered));
        } else {
            retry_at += self.backoff.next_delay();
        }
        self.quick = false;
        loop {
            tokio::select! {
                biased;
                _ = stop.wait() => return Next::Stop,
                ev = inbox.recv() => match ev {
                    None => return Next::Stop,
                    Some(Event::Pair(uri)) => return Next::Pair(uri),
                    Some(Event::NetworkAvailable) => {
                        log::info!("link: network available, looking for {}", mac.name);
                        self.backoff.reset();
                        if attempt.is_none() {
                            attempt = Some(self.attempt(&mac, &answered));
                        }
                        match &mut browse {
                            Some(b) => b.until = Instant::now() + BROWSE_WINDOW,
                            None => {
                                browse = self.start_browse();
                                seen = false;
                            }
                        }
                    }
                    Some(Event::NetworkLost) => log::info!("link: network lost"),
                },
                found = next_found(&mut browse) => match found {
                    None => {
                        log::debug!("link: mDNS browse done");
                        browse = None;
                    }
                    Some(f) if f.fingerprint == fp => {
                        let addrs = usable(f.addrs);
                        let moved = !addrs.is_empty() && !same_set(&addrs, &mac.addrs) && !same_set(&addrs, &answered);
                        if moved {
                            log::info!("link: mDNS: {} says it is at {addrs:?}", mac.name);
                            answered = addrs;
                        }
                        // A new answer means the Mac is up: try now, on the new addresses if it moved.
                        if moved || (!seen && attempt.is_none()) {
                            attempt = Some(self.attempt(&mac, &answered));
                        }
                        seen = true;
                    }
                    Some(f) => log::debug!("link: mDNS: {:?} is another Mac", f.name),
                },
                r = run_attempt(&mut attempt) => {
                    attempt = None;
                    match r {
                        Ok((conn, hello, addr)) => {
                            // The Mac proved its key on `addr`: it goes first in the stored list.
                            if remember(&mut mac.addrs, addr) {
                                log::info!("link: {} is at {addr} now", mac.name);
                                self.save(&mac);
                            }
                            return Next::Connected(Box::new((conn, hello)));
                        }
                        Err(e) => {
                            let delay = self.backoff.next_delay();
                            let delay_s = delay.as_secs_f32();
                            if reached(&e) {
                                log::info!(
                                    "link: {} turned this device away ({e}); if it unpaired it, pair again. Next try in {delay_s:.1} s",
                                    mac.name
                                );
                            } else {
                                log::info!("link: can't reach {}: {e}; next try in {delay_s:.1} s", mac.name);
                            }
                            retry_at = Instant::now() + delay;
                            if browse.is_none() && self.last_browse.is_none_or(|t| t.elapsed() >= BROWSE_EVERY) {
                                browse = self.start_browse();
                                seen = false;
                            }
                        }
                    }
                }
                _ = sleep_until(retry_at), if attempt.is_none() => attempt = Some(self.attempt(&mac, &answered)),
            }
        }
    }

    async fn session(
        &mut self,
        mut mac: Mac,
        mut conn: Connection,
        hello: Hello,
        inbox: &mut UnboundedReceiver<Event>,
        stop: &mut Stop,
    ) -> Next {
        if let Some(name) = store::clean_name(&hello.name)
            && name != mac.name
        {
            mac.name = name;
            self.save(&mac);
        }
        // Wall time: Android's monotonic clock stops while the device sleeps, which would make
        // every session look short.
        let started = SystemTime::now();
        log::info!("link: connected to {} ({}, cds {})", mac.name, mac.key.fingerprint(), hello.version);
        let clipboard = hello.caps.iter().any(|c| c == crate::clip::CAP);
        self.p.set_session(Some(Session { mac: mac.name.clone(), sender: conn.sender(), clipboard }));
        self.p.set_status(Status::Connected(mac.name.clone()));
        let next = loop {
            tokio::select! {
                biased;
                _ = stop.wait() => break Next::Stop,
                ev = inbox.recv() => match ev {
                    None => break Next::Stop,
                    Some(Event::Pair(uri)) => break Next::Pair(uri),
                    Some(Event::NetworkAvailable) => log::debug!("link: network available"),
                    Some(Event::NetworkLost) => log::info!("link: network lost"),
                },
                r = conn.recv_envelope() => match r {
                    Ok(env) => {
                        log::info!("link: message kind {:#06x} ({} bytes) from {}", env.kind, env.body.len(), mac.name);
                        self.p.received(env);
                    }
                    Err(e) => {
                        log::info!("link: lost {}: {e}", mac.name);
                        break Next::Again;
                    }
                },
            }
        };
        self.p.set_session(None);
        self.quick = started.elapsed().unwrap_or_default() >= STABLE;
        if self.quick {
            self.backoff.reset();
        }
        next
    }

    async fn pair(&mut self, uri: &str) -> Option<(Connection, Hello)> {
        let parsed = match cds_proto::parse_pair_uri(uri) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("link: {e}");
                self.p.toast(BAD_LINK);
                return None;
            }
        };
        log::info!("link: pairing with {:?} ({})", parsed.name, parsed.key.fingerprint());
        self.p.toast(&format!("Pairing with {}…", parsed.name));
        let paired = timeout(PAIR_LIMIT, cds_proto::pair_any(&parsed, &self.me, &self.cfg.hello)).await;
        match paired.unwrap_or(Err(Error::Timeout)) {
            Ok((conn, hello)) => {
                let name = store::clean_name(&hello.name).unwrap_or_else(|| parsed.name.clone());
                let mac = Mac { key: parsed.key, name: name.clone(), addrs: usable(parsed.addrs.clone()) };
                if let Err(e) = store::save_mac(&self.cfg.dir, &mac) {
                    log::error!("link: saving the paired Mac: {e}");
                    self.p.toast(&format!("Paired with {name}, but couldn't save it: {e}"));
                    return None;
                }
                log::info!("link: paired with {name:?}");
                self.p.toast(&format!("Paired with {name}"));
                self.backoff.reset();
                self.quick = true;
                Some((conn, hello))
            }
            Err(e) => {
                log::warn!("link: pairing with {:?} failed: {e}", parsed.name);
                self.p.toast(&pair_error(&e, &parsed.name));
                None
            }
        }
    }

    /// Tries `found` (from mDNS), then the stored addresses, each in turn. Of the errors, the one
    /// from furthest along is kept, so a Mac that answered but refused the handshake isn't
    /// reported as an unreachable address.
    fn attempt(&self, mac: &Mac, found: &[SocketAddr]) -> Attempt {
        let mut addrs = found.to_vec();
        // Stored IPv6 addresses (from before the Mac's were dropped) aren't tried either.
        addrs.extend(mac.addrs.iter().filter(|a| a.is_ipv4() && !found.contains(a)));
        let (key, me, hello) = (mac.key, self.me.clone(), self.cfg.hello.clone());
        Box::pin(async move {
            let mut worst: Option<Error> = None;
            for a in &addrs {
                match cds_proto::connect_any(std::slice::from_ref(a), &me, &key, &hello).await {
                    Ok((conn, hello)) => return Ok((conn, hello, *a)),
                    Err(e) if worst.as_ref().is_none_or(|w| stage(&e) >= stage(w)) => worst = Some(e),
                    Err(_) => {}
                }
            }
            Err(worst.unwrap_or(Error::Protocol("no address")))
        })
    }

    fn start_browse(&mut self) -> Option<Browse> {
        if !self.cfg.mdns {
            return None;
        }
        let lock = self.p.multicast_lock();
        match Browser::start() {
            Ok(browser) => {
                log::debug!("link: mDNS browse started");
                self.last_browse = Some(Instant::now());
                Some(Browse { browser, until: Instant::now() + BROWSE_WINDOW, _lock: lock })
            }
            Err(e) => {
                log::warn!("link: can't browse mDNS: {e}");
                None
            }
        }
    }

    fn save(&self, mac: &Mac) {
        if let Err(e) = store::save_mac(&self.cfg.dir, mac) {
            log::error!("link: saving the paired Mac: {e}");
        }
    }
}

/// The next Mac the browse finds; `None` once it has run its time (or stopped). Pending
/// forever without a browse.
async fn next_found(browse: &mut Option<Browse>) -> Option<Found> {
    let Some(b) = browse else { return std::future::pending().await };
    tokio::select! {
        f = b.browser.next() => f,
        _ = sleep_until(b.until) => None,
    }
}

/// How far a failed connection got: 0 no TCP connection, 1 timed out, 2 the Mac answered.
fn stage(e: &Error) -> u8 {
    match e {
        Error::Io(_) | Error::Protocol(_) => 0,
        Error::Timeout => 1,
        _ => 2,
    }
}

/// Whether the Mac answered and then refused or dropped the handshake.
fn reached(e: &Error) -> bool {
    stage(e) == 2
}

async fn run_attempt(attempt: &mut Option<Attempt>) -> cds_proto::Result<(Connection, Hello, SocketAddr)> {
    match attempt {
        Some(a) => a.await,
        None => std::future::pending().await,
    }
}

/// Addresses worth trying: IPv4 only, as the Mac listens on IPv4 only (mDNS also gives its
/// IPv6 addresses, which would each cost a connect timeout), and no unspecified ones.
fn usable(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for a in addrs {
        let ok = match a.ip() {
            IpAddr::V4(ip) => !ip.is_unspecified(),
            IpAddr::V6(_) => false,
        };
        if ok && a.port() != 0 && !out.contains(&a) && out.len() < MAX_ADDRS {
            out.push(a);
        }
    }
    out
}

/// Puts `addr`, where the Mac just proved its key, first in `addrs` (at most [`MAX_ADDRS`]).
/// Returns whether that changed anything.
fn remember(addrs: &mut Vec<SocketAddr>, addr: SocketAddr) -> bool {
    if addrs.first() == Some(&addr) {
        return false;
    }
    addrs.retain(|a| *a != addr && a.is_ipv4());
    addrs.insert(0, addr);
    addrs.truncate(MAX_ADDRS);
    true
}

fn same_set(a: &[SocketAddr], b: &[SocketAddr]) -> bool {
    a.len() == b.len() && a.iter().all(|x| b.contains(x))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::temp_dir;
    use cds_proto::{PairUri, PairingOffer, Platform as Os, PublicKey, accept, build_pair_uri};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    #[derive(Debug, PartialEq)]
    enum Seen {
        Status(Status),
        Session(Option<String>),
        /// A session started; whether the Mac shares its clipboard.
        Clipboard(bool),
        Received(u16),
        Toast(String),
    }

    struct Test(mpsc::UnboundedSender<Seen>);

    impl Platform for Test {
        fn set_status(&self, s: Status) {
            let _ = self.0.send(Seen::Status(s));
        }
        fn set_session(&self, s: Option<Session>) {
            if let Some(s) = &s {
                let _ = self.0.send(Seen::Clipboard(s.clipboard));
            }
            let _ = self.0.send(Seen::Session(s.map(|s| s.mac)));
        }
        fn received(&self, e: Envelope) {
            let _ = self.0.send(Seen::Received(e.kind));
        }
        fn toast(&self, t: &str) {
            let _ = self.0.send(Seen::Toast(t.into()));
        }
        fn multicast_lock(&self) -> Box<dyn Send> {
            Box::new(())
        }
    }

    fn hello(name: &str, platform: Os) -> Hello {
        Hello { name: name.into(), platform, version: "0".into(), caps: vec![] }
    }

    /// Skips what the test doesn't care about until `want` shows up.
    async fn expect(seen: &mut mpsc::UnboundedReceiver<Seen>, want: Seen) {
        let found = timeout(Duration::from_secs(10), async {
            while let Some(s) = seen.recv().await {
                if s == want {
                    return;
                }
            }
            panic!("platform channel closed");
        })
        .await;
        assert!(found.is_ok(), "never saw {want:?}");
    }

    #[tokio::test]
    async fn pairs_then_reconnects() {
        let dir = temp_dir("link");
        let mac_id = Identity::generate();
        let mac_hello = hello("Studio", Os::Mac);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let offer = Arc::new(PairingOffer::new(Duration::from_secs(60)));
        let uri = build_pair_uri(&PairUri {
            key: mac_id.public(),
            secret: offer.secret().clone(),
            name: "Pairing Name".into(),
            addrs: vec![listener.local_addr().unwrap()],
        })
        .unwrap();

        let (tx, mut seen) = mpsc::unbounded_channel();
        let (events, mut inbox) = mpsc::unbounded_channel();
        let (stop_tx, mut stop) = Stop::channel();
        let cfg = Config { dir: dir.clone(), hello: hello("Tab", Os::Android), mdns: false };
        let link = tokio::spawn(async move { run(cfg, Test(tx), &mut inbox, &mut stop).await });
        expect(&mut seen, Seen::Status(Status::NotPaired)).await;

        events.send(Event::Pair("cds://pair?v=2".into())).unwrap();
        expect(&mut seen, Seen::Toast(BAD_LINK.into())).await;

        events.send(Event::Pair(uri.clone())).unwrap();
        let (s, _) = listener.accept().await.unwrap();
        let acc = accept(s, &mac_id, &mac_hello, |_| false, Some(&offer)).await.unwrap();
        assert!(acc.new_pairing);
        assert_eq!(acc.hello.name, "Tab");
        let phone: PublicKey = acc.conn.peer();
        expect(&mut seen, Seen::Toast("Pairing with Pairing Name…".into())).await;
        expect(&mut seen, Seen::Toast("Paired with Studio".into())).await;
        // This Mac's Hello lists no clipboard (cds --no-clipboard).
        expect(&mut seen, Seen::Clipboard(false)).await;
        expect(&mut seen, Seen::Status(Status::Connected("Studio".into()))).await;
        let stored = store::load_mac(&dir).unwrap();
        assert_eq!((stored.key, stored.name.as_str()), (mac_id.public(), "Studio"));

        acc.conn.send_envelope(0xF001, b"hi").await.unwrap();
        expect(&mut seen, Seen::Received(0xF001)).await;

        // The Mac goes away; the phone waits, then reconnects with the reconnect handshake.
        drop(acc);
        expect(&mut seen, Seen::Session(None)).await;
        expect(&mut seen, Seen::Status(Status::Waiting("Studio".into()))).await;
        let (s, _) = listener.accept().await.unwrap();
        let sharing = Hello { caps: vec![crate::clip::CAP.into()], ..mac_hello.clone() };
        let acc = accept(s, &mac_id, &sharing, |k| *k == phone, None).await.unwrap();
        assert!(!acc.new_pairing);
        expect(&mut seen, Seen::Clipboard(true)).await;
        expect(&mut seen, Seen::Status(Status::Connected("Studio".into()))).await;

        // The used code again: the session gives way to the pairing, which fails.
        events.send(Event::Pair(uri)).unwrap();
        let (s, _) = listener.accept().await.unwrap();
        assert!(accept(s, &mac_id, &mac_hello, |_| false, Some(&offer)).await.is_err());
        expect(&mut seen, Seen::Toast(pair_error(&Error::Closed, "Pairing Name"))).await;
        assert_eq!(store::load_mac(&dir).unwrap().key, mac_id.public());

        stop_tx.send(true).unwrap();
        timeout(Duration::from_secs(5), link).await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pairing_errors_in_plain_words() {
        let refused = Error::Io(std::io::ErrorKind::ConnectionRefused.into());
        assert!(pair_error(&refused, "Studio").starts_with("cds isn't running on Studio"));
        assert!(pair_error(&Error::Timeout, "Studio").contains("same Wi-Fi"));
        assert!(pair_error(&Error::Rejected, "Studio").contains("expired or was already used"));
        assert!(pair_error(&Error::PeerMismatch, "Studio").contains("isn't Studio"));
    }

    #[test]
    fn usable_addresses() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let got = usable(vec![a("10.0.0.2:5"), a("[fe80::1]:5"), a("10.0.0.2:5"), a("[2001:db8::1]:5"), a("0.0.0.0:5")]);
        assert_eq!(got, vec![a("10.0.0.2:5")]);
        assert!(same_set(&[a("1.1.1.1:1"), a("2.2.2.2:2")], &[a("2.2.2.2:2"), a("1.1.1.1:1")]));
    }

    #[test]
    fn proven_addresses_go_first() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let mut addrs = vec![a("10.0.0.2:5"), a("[2001:db8::1]:5"), a("10.0.0.3:5")];
        assert!(!remember(&mut addrs, a("10.0.0.2:5")), "already first");
        assert!(remember(&mut addrs, a("10.0.0.3:5")));
        // Old IPv6 addresses go when the list changes.
        assert_eq!(addrs, [a("10.0.0.3:5"), a("10.0.0.2:5")]);
        let mut full: Vec<SocketAddr> = (1..=MAX_ADDRS as u8).map(|n| SocketAddr::from(([10, 0, 1, n], 5))).collect();
        assert!(remember(&mut full, a("10.9.9.9:5")));
        assert_eq!((full.len(), full[0]), (MAX_ADDRS, a("10.9.9.9:5")));
    }
}
