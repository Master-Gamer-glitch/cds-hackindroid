//! The daemon: accepts phones on TCP, pairs new ones while a pairing offer is open, and
//! answers `cds pair` / `cds devices` / `cds unpair` on a control socket.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cds_proto::{Envelope, Hello, Identity, Message, PairUri, PairingOffer, Platform, PublicKey, Sender, kind};
use log::{debug, info, warn};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::clipboard::{self, Clipboard, Recent};
use crate::{bonjour, notify, store, system};

/// The port cds listens on. If it is taken, any free port is used: phones find the
/// Mac through Bonjour, so only the pairing QR code carries the port.
pub const PORT: u16 = 47843;

/// Connections still in the handshake (not yet known to be a paired phone or a pairing one),
/// in all and from one address. Each lasts at most [`cds_proto::HANDSHAKE_TIMEOUT`].
const MAX_HANDSHAKES: usize = 32;
const MAX_HANDSHAKES_PER_IP: usize = 4;
/// Wait after a failed accept (out of file descriptors, say) before the next one.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// Open files the daemon asks for (capped by the hard limit).
const NOFILE: u64 = 4096;
/// Longest control request, and how long one may take to arrive.
const MAX_CTL_LINE: u64 = 4096;
const CTL_TIMEOUT: Duration = Duration::from_secs(5);

pub struct State {
    dir: PathBuf,
    me: Identity,
    hello: Hello,
    port: u16,
    peers: Mutex<Vec<store::Peer>>,
    offer: Mutex<Option<Arc<PairingOffer>>>,
    connected: Mutex<HashMap<PublicKey, Link>>,
    next_id: AtomicU64,
    /// `None` with `--no-clipboard`.
    clipboard: Option<Clipboard>,
    /// Clips sent or received lately.
    clips: Mutex<Recent>,
    handshakes: Arc<Mutex<Handshakes>>,
    /// `ctl.lock`, locked for the daemon's life.
    _lock: std::fs::File,
}

/// A connected phone. `sender` is how features reach it; `kick` ends the session.
struct Link {
    id: u64,
    sender: Sender,
    kick: Arc<Notify>,
    /// Its Hello lists [`clipboard::CAP`].
    clipboard: bool,
}

pub fn ctl_path(dir: &std::path::Path) -> PathBuf {
    dir.join("ctl.sock")
}

/// Binds everything, then runs until the process is stopped. `pair` opens a pairing
/// offer at start and prints its QR code (for `cds pair` with no daemon running).
/// `share_clipboard` false (`--no-clipboard`) leaves the clipboard alone.
pub async fn run(dir: PathBuf, pair: Option<crate::PairShow>, share_clipboard: bool) -> io::Result<()> {
    raise_fd_limit();
    let (ctl, lock) = bind_ctl(&dir).await?;
    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT)).await {
        Ok(l) => l,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            warn!("port {PORT} is taken; using another one");
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await?
        }
        Err(e) => return Err(e),
    };
    let port = listener.local_addr()?.port();
    let me = store::identity(&dir)?;
    let name = system::computer_name();
    let (clipboard, copies) = match share_clipboard {
        true => Clipboard::start().map(|(c, rx)| (Some(c), Some(rx)))?,
        false => (None, None),
    };
    let st = Arc::new(State {
        peers: Mutex::new(store::peers(&dir)?),
        hello: Hello {
            name: name.clone(),
            platform: Platform::Mac,
            version: env!("CARGO_PKG_VERSION").into(),
            caps: clipboard.iter().map(|_| clipboard::CAP.to_string()).collect(),
        },
        dir,
        me,
        port,
        offer: Mutex::new(None),
        connected: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(0),
        clipboard,
        clips: Mutex::new(Recent::new()),
        handshakes: Arc::new(Mutex::new(Handshakes::default())),
        _lock: lock,
    });
    let fingerprint = st.me.public().fingerprint();
    let _bonjour = bonjour::register(&name, "_cds._tcp", port, &[("id", &fingerprint)])
        .inspect_err(|e| warn!("Bonjour registration failed, phones must use the address they paired with: {e}"))
        .ok();
    info!("cds {} listening on port {port} as {name:?} ({fingerprint})", env!("CARGO_PKG_VERSION"));

    if let Some(show) = pair {
        let uri = st.open_offer()?;
        println!("{}", crate::pair_text(&uri, show));
    }
    tokio::spawn(control(st.clone(), ctl));
    if let Some(mut copies) = copies {
        let st = st.clone();
        tokio::spawn(async move {
            while let Some(clip) = copies.recv().await {
                st.clips.lock().unwrap().seen(clip.id);
                st.send_clip(Message::Clip(clip).to_envelope(), None);
            }
        });
    }
    let mut failing = false;
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(accepted) => {
                failing = false;
                accepted
            }
            Err(e) => {
                // Out of descriptors or memory, or a connection reset before it was taken:
                // none of it is a reason to stop. Logged once per run of failures.
                if !failing {
                    warn!("can't accept connections: {e}; retrying");
                }
                failing = true;
                sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        let Some(pass) = Handshakes::enter(&st.handshakes, addr.ip()) else {
            debug!("{addr}: too many handshakes in progress; closed");
            continue;
        };
        let st = st.clone();
        tokio::spawn(async move {
            if let Err(e) = st.serve(stream, addr, pass).await {
                debug!("{addr}: {e}");
            }
        });
    }
}

/// Raises the soft open-files limit (256 by default on macOS) toward [`NOFILE`], so a burst
/// of connections doesn't starve the daemon of descriptors.
fn raise_fd_limit() {
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit and setrlimit only read and write `lim`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return;
        }
        let want = lim.rlim_max.min(NOFILE);
        if lim.rlim_cur < want {
            lim.rlim_cur = want;
            match libc::setrlimit(libc::RLIMIT_NOFILE, &lim) {
                0 => debug!("open-files limit raised to {want}"),
                _ => debug!("can't raise the open-files limit: {}", io::Error::last_os_error()),
            }
        }
    }
}

/// Counts connections in the handshake, in all and per source address.
#[derive(Default)]
struct Handshakes {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

/// One connection's place in [`Handshakes`], given back on drop.
struct Pass {
    handshakes: Arc<Mutex<Handshakes>>,
    ip: IpAddr,
}

impl Handshakes {
    /// Takes a place for a connection from `ip`, unless the limits are reached.
    fn enter(this: &Arc<Mutex<Handshakes>>, ip: IpAddr) -> Option<Pass> {
        let mut h = this.lock().unwrap();
        let n = h.per_ip.get(&ip).copied().unwrap_or(0);
        if h.total >= MAX_HANDSHAKES || n >= MAX_HANDSHAKES_PER_IP {
            return None;
        }
        h.total += 1;
        h.per_ip.insert(ip, n + 1);
        Some(Pass { handshakes: this.clone(), ip })
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        let mut h = self.handshakes.lock().unwrap();
        h.total -= 1;
        if let Some(n) = h.per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                h.per_ip.remove(&self.ip);
            }
        }
    }
}

impl State {
    fn is_paired(&self, key: &PublicKey) -> bool {
        self.peers.lock().unwrap().iter().any(|p| p.key == *key)
    }

    /// Replaces any open offer with a new one and returns its pairing URI.
    fn open_offer(&self) -> io::Result<String> {
        let addrs: Vec<SocketAddr> = system::lan_addrs()
            .into_iter()
            .take(cds_proto::MAX_ADDRS)
            .map(|ip| SocketAddr::new(ip.into(), self.port))
            .collect();
        if addrs.is_empty() {
            return Err(io::Error::other("this Mac has no network address; connect to Wi-Fi first"));
        }
        let offer = Arc::new(PairingOffer::new(cds_proto::PAIRING_TTL));
        let uri = cds_proto::build_pair_uri(&PairUri {
            key: self.me.public(),
            secret: offer.secret().clone(),
            name: self.hello.name.clone(),
            addrs,
        })
        .map_err(io::Error::other)?;
        *self.offer.lock().unwrap() = Some(offer);
        Ok(uri)
    }

    async fn serve(self: Arc<Self>, stream: TcpStream, addr: SocketAddr, pass: Pass) -> cds_proto::Result<()> {
        stream.set_nodelay(true)?;
        let offer = self.offer.lock().unwrap().clone().filter(|o| o.is_live());
        let acc = cds_proto::accept(stream, &self.me, &self.hello, |k| self.is_paired(k), offer.as_deref()).await;
        drop(pass); // the handshake is over, whichever way it went
        let acc = acc?;
        let key = acc.conn.peer();
        // The phone picks its name: keep it to one short line before it goes anywhere.
        let name = cds_proto::clean_name(&acc.hello.name).unwrap_or_else(|| "Android".into());
        if acc.new_pairing {
            // A `cds pair` during the handshake may have opened a new offer: leave that one.
            if let Some(used) = &offer {
                close_offer(&mut self.offer.lock().unwrap(), used);
            }
            self.add_peer(key, &name);
            info!("paired with {name:?} ({}) at {addr}", key.fingerprint());
            notify::show("Paired", &format!("{name} is paired with this Mac."));
        } else {
            info!("{name:?} connected from {addr}");
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let kick = Arc::new(Notify::new());
        let wants_clips = acc.hello.caps.iter().any(|c| c == clipboard::CAP);
        let link = Link { id, sender: acc.conn.sender(), kick: kick.clone(), clipboard: wants_clips };
        {
            // Paired-ness was checked during the handshake, and `cds unpair` may have run
            // since: check again with the peers locked, so an unpair either sees this session
            // in `connected` and kicks it, or happens first and this session doesn't start.
            // Lock order everywhere: peers, then connected.
            let peers = self.peers.lock().unwrap();
            let mut connected = self.connected.lock().unwrap();
            if !peers.iter().any(|p| p.key == key) {
                info!("{name:?} was unpaired during the handshake; closed");
                return Ok(());
            }
            if let Some(old) = connected.insert(key, link) {
                old.kick.notify_one(); // the phone reconnected; the old session is dead
            }
        }
        let mut conn = acc.conn;
        let result = loop {
            tokio::select! {
                r = conn.recv_envelope() => match r {
                    Ok(env) if env.kind == kind::CLIP => self.clip_from(&name, key, env),
                    Ok(env) => debug!("{name:?}: message kind {:#06x}, {} bytes", env.kind, env.body.len()),
                    Err(e) => break e.to_string(),
                },
                () = kick.notified() => break "replaced or unpaired".into(),
            }
        };
        let mut connected = self.connected.lock().unwrap();
        if connected.get(&key).is_some_and(|l| l.id == id) {
            connected.remove(&key);
        }
        info!("{name:?} disconnected: {result}");
        Ok(())
    }

    /// A phone copied something: onto the Mac's clipboard (and so the iPhone's), and on
    /// to the other phones.
    fn clip_from(&self, name: &str, from: PublicKey, env: Envelope) {
        let Some(clipboard) = &self.clipboard else { return };
        let clip = match Message::decode(&env) {
            Ok(Some(Message::Clip(clip))) => clip,
            Ok(_) => return,
            Err(e) => return debug!("{name:?}: bad clip: {e}"),
        };
        if self.clips.lock().unwrap().seen(clip.id) {
            return debug!("{name:?}: clip {:016x} came back; dropped", clip.id);
        }
        let what = match &clip.content {
            cds_proto::ClipContent::Text(t) => format!("text, {} bytes", t.len()),
            cds_proto::ClipContent::Image { mime, data } => format!("{mime}, {} bytes", data.len()),
            cds_proto::ClipContent::Other(n) => format!("content type {n}"),
        };
        debug!("{name:?}: clip ({what})");
        clipboard.write(clip);
        // Forwarded as received, so phones get content types the Mac doesn't know.
        self.send_clip(env, Some(from));
    }

    /// Sends a clip to every connected phone that takes clips, but `except`.
    fn send_clip(&self, env: Envelope, except: Option<PublicKey>) {
        let to: Vec<Sender> = self
            .connected
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, l)| l.clipboard && Some(**k) != except)
            .map(|(_, l)| l.sender.clone())
            .collect();
        debug!("clip: {} bytes to {} phone(s)", env.body.len(), to.len());
        let env = Arc::new(env);
        for sender in to {
            let env = env.clone();
            tokio::spawn(async move {
                if let Err(e) = sender.send_envelope(env.kind, &env.body).await {
                    debug!("clip not sent: {e}");
                }
            });
        }
    }

    fn add_peer(&self, key: PublicKey, name: &str) {
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|p| p.key != key);
        peers.push(store::Peer { key, name: name.to_string() });
        if let Err(e) = store::save_peers(&self.dir, &peers) {
            warn!("can't save the paired phones: {e}");
        }
    }

    /// Removes paired phones whose name or fingerprint is `which`; returns their names.
    fn unpair(&self, which: &str) -> Vec<String> {
        let mut peers = self.peers.lock().unwrap();
        let (gone, kept): (Vec<_>, Vec<_>) =
            peers.drain(..).partition(|p| p.name == which || p.key.fingerprint() == which);
        *peers = kept;
        if !gone.is_empty()
            && let Err(e) = store::save_peers(&self.dir, &peers)
        {
            warn!("can't save the paired phones: {e}");
        }
        let mut connected = self.connected.lock().unwrap();
        for p in &gone {
            if let Some(link) = connected.remove(&p.key) {
                link.kick.notify_one();
            }
        }
        gone.into_iter().map(|p| p.name).collect()
    }

    fn devices(&self) -> String {
        let peers = self.peers.lock().unwrap();
        let connected = self.connected.lock().unwrap();
        crate::devices_text(peers.iter().map(|p| (p, connected.contains_key(&p.key))))
    }
}

/// Closes the open offer if it is `used` (the same Arc, not just an equal one).
fn close_offer<T>(open: &mut Option<Arc<T>>, used: &Arc<T>) {
    if open.as_ref().is_some_and(|o| Arc::ptr_eq(o, used)) {
        *open = None;
    }
}

/// Takes `ctl.lock` (an flock held until the daemon exits, released by the system even after
/// a crash), then binds the control socket. Two daemons starting at once can't both get past
/// the lock, so the one that does may replace a socket file left over from a crash. A socket
/// that answers means a cds without the lock (an older version) is running.
async fn bind_ctl(dir: &std::path::Path) -> io::Result<(UnixListener, std::fs::File)> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let running = || io::Error::new(io::ErrorKind::AddrInUse, "cds is already running");
    let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(dir.join("ctl.lock"))?;
    // SAFETY: flock on a descriptor `lock` owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(libc::EWOULDBLOCK) { running() } else { e });
    }
    let path = ctl_path(dir);
    if UnixStream::connect(&path).await.is_ok() {
        return Err(running());
    }
    let _ = std::fs::remove_file(&path);
    Ok((UnixListener::bind(&path)?, lock))
}

/// One request line per connection, answered with text and closed. A reply starting
/// with "ERR " is an error.
async fn control(st: Arc<State>, ctl: UnixListener) {
    loop {
        let stream = match ctl.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                debug!("control socket: {e}");
                sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        let st = st.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = stream.into_split();
            let mut line = String::new();
            let read = timeout(CTL_TIMEOUT, BufReader::new(rd.take(MAX_CTL_LINE)).read_line(&mut line)).await;
            if !matches!(read, Ok(Ok(_))) || !line.ends_with('\n') {
                let _ = wr.write_all(b"ERR bad request").await;
                return;
            }
            let line = line.trim_end();
            let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
            let reply = match cmd {
                "pair" => st.open_offer().unwrap_or_else(|e| format!("ERR {e}")),
                "devices" => st.devices(),
                "unpair" => match st.unpair(arg).as_slice() {
                    [] => format!("ERR no paired phone is called {arg:?}"),
                    names => format!("Unpaired {}.", names.join(", ")),
                },
                _ => "ERR unknown command".into(),
            };
            let _ = wr.write_all(reply.as_bytes()).await;
        });
    }
}

/// Sends one control request to the running daemon. `None` if no daemon is running.
pub async fn request(dir: &std::path::Path, line: &str) -> io::Result<Option<String>> {
    let Ok(mut stream) = UnixStream::connect(ctl_path(dir)).await else { return Ok(None) };
    stream.write_all(format!("{line}\n").as_bytes()).await?;
    let mut reply = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut reply).await?;
    match reply.strip_prefix("ERR ") {
        Some(e) => Err(io::Error::other(e.to_string())),
        None => Ok(Some(reply)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_used_offer_is_closed() {
        let used = Arc::new(PairingOffer::new(cds_proto::PAIRING_TTL));
        let newer = Arc::new(PairingOffer::new(cds_proto::PAIRING_TTL));
        let mut open = Some(newer.clone());
        close_offer(&mut open, &used);
        assert!(open.as_ref().is_some_and(|o| Arc::ptr_eq(o, &newer)), "a newer offer stays open");
        let mut open = Some(used.clone());
        close_offer(&mut open, &used);
        assert!(open.is_none());
    }

    #[test]
    fn handshakes_are_capped_in_all_and_per_address() {
        let h = Arc::new(Mutex::new(Handshakes::default()));
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        let mut held: Vec<Pass> = (0..MAX_HANDSHAKES_PER_IP).map(|_| Handshakes::enter(&h, ip(1)).unwrap()).collect();
        assert!(Handshakes::enter(&h, ip(1)).is_none(), "per-address limit");
        // Others still get in, up to the total.
        for n in 2.. {
            match Handshakes::enter(&h, ip(n)) {
                Some(p) => held.push(p),
                None => break,
            }
        }
        assert_eq!(held.len(), MAX_HANDSHAKES);
        assert!(Handshakes::enter(&h, ip(200)).is_none(), "total limit");
        // Places come back when handshakes end.
        held.remove(0);
        let again = Handshakes::enter(&h, ip(1)).unwrap();
        assert!(Handshakes::enter(&h, ip(1)).is_none());
        drop((again, held));
        let h = h.lock().unwrap();
        assert_eq!((h.total, h.per_ip.len()), (0, 0));
    }
}
