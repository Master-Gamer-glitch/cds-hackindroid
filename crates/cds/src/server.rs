//! The daemon: accepts phones on TCP, pairs new ones while a pairing offer is open, and
//! answers `cds pair` / `cds devices` / `cds unpair` on a control socket.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cds_proto::{Envelope, Hello, Identity, Message, PairUri, PairingOffer, Platform, PublicKey, Sender, kind};
use log::{debug, info, warn};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::Notify;

use crate::clipboard::{self, Clipboard, Recent};
use crate::{bonjour, notify, store, system};

/// The port cds listens on. If it is taken, any free port is used: phones find the
/// Mac through Bonjour, so only the pairing QR code carries the port.
pub const PORT: u16 = 47843;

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
    let ctl = bind_ctl(&dir).await?;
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
    loop {
        let (stream, addr) = listener.accept().await?;
        let st = st.clone();
        tokio::spawn(async move {
            if let Err(e) = st.serve(stream, addr).await {
                debug!("{addr}: {e}");
            }
        });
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

    async fn serve(self: Arc<Self>, stream: TcpStream, addr: SocketAddr) -> cds_proto::Result<()> {
        stream.set_nodelay(true)?;
        let offer = self.offer.lock().unwrap().clone().filter(|o| o.is_live());
        let acc = cds_proto::accept(stream, &self.me, &self.hello, |k| self.is_paired(k), offer.as_deref()).await?;
        let key = acc.conn.peer();
        let name = acc.hello.name.clone();
        if acc.new_pairing {
            *self.offer.lock().unwrap() = None;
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
        if let Some(old) = self.connected.lock().unwrap().insert(key, link) {
            old.kick.notify_one(); // the phone reconnected; the old session is dead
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
        drop(peers);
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

/// Binds the control socket. A socket file nobody answers on is left over from a
/// crash and is replaced; one that answers means cds is already running.
async fn bind_ctl(dir: &std::path::Path) -> io::Result<UnixListener> {
    let path = ctl_path(dir);
    if UnixStream::connect(&path).await.is_ok() {
        return Err(io::Error::new(io::ErrorKind::AddrInUse, "cds is already running"));
    }
    let _ = std::fs::remove_file(&path);
    UnixListener::bind(&path)
}

/// One request line per connection, answered with text and closed. A reply starting
/// with "ERR " is an error.
async fn control(st: Arc<State>, ctl: UnixListener) {
    loop {
        let Ok((stream, _)) = ctl.accept().await else { continue };
        let st = st.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = stream.into_split();
            let mut line = String::new();
            if BufReader::new(rd).read_line(&mut line).await.is_err() {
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
