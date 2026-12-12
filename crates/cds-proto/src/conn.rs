//! An established session: Noise transport frames, message chunking and
//! keepalive.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use snow::StatelessTransportState;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

use crate::message::{Envelope, Message, kind};
use crate::{Error, PublicKey, Result};

/// How often each side sends a Ping.
pub const PING_INTERVAL: Duration = Duration::from_secs(30);
/// A peer silent for this long is dead; also the limit for writing one
/// frame.
pub const DEAD_TIMEOUT: Duration = Duration::from_secs(90);
/// Largest message (kind + body) accepted or sent.
pub const MAX_MESSAGE_LEN: usize = 32 << 20;

/// Largest Noise message, and so the largest frame after its length prefix.
pub(crate) const MAX_FRAME: usize = 65535;
const TAG_LEN: usize = 16;
const MAX_PLAIN: usize = MAX_FRAME - TAG_LEN;

type BoxRead = Pin<Box<dyn AsyncRead + Send + Sync>>;
type BoxWrite = Pin<Box<dyn AsyncWrite + Send + Sync>>;

struct WriteHalf {
    w: BoxWrite,
    nonce: u64,
    broken: bool,
}

/// Sending side of a [`Connection`]. Cheap to clone; a message is sent
/// whole before the next one starts.
#[derive(Clone)]
pub struct Sender {
    noise: Arc<StatelessTransportState>,
    half: Arc<Mutex<WriteHalf>>,
}

impl Sender {
    pub async fn send(&self, m: &Message) -> Result<()> {
        self.send_envelope(m.kind(), &m.encode_body()).await
    }

    /// Send a message of any kind, e.g. one this crate has no type for yet.
    /// Not cancel-safe: dropping the future mid-message breaks the
    /// connection (later sends fail with [`Error::Closed`]).
    pub async fn send_envelope(&self, kind: u16, body: &[u8]) -> Result<()> {
        let mut half = self.half.lock().await;
        self.write_locked(&mut half, kind, body, None).await
    }

    /// Send a small message only if no other message is being sent (used
    /// for Ping/Pong so the reader never waits on the writer).
    async fn try_send(&self, kind: u16, deadline: Instant) -> Result<()> {
        let Ok(mut half) = self.half.try_lock() else { return Ok(()) };
        self.write_locked(&mut half, kind, &[], Some(deadline)).await
    }

    /// Sends a Ping or Pong from its own task, so dropping `recv` (e.g. in a
    /// `select!`) can't cut the write off halfway and leave the writer broken.
    /// A failed write marks the writer broken; the dead-peer timer ends the
    /// session.
    fn spawn_control(&self, kind: u16, deadline: Instant) {
        let s = self.clone();
        tokio::spawn(async move {
            let _ = s.try_send(kind, deadline).await;
        });
    }

    async fn write_locked(
        &self,
        half: &mut MutexGuard<'_, WriteHalf>,
        kind: u16,
        body: &[u8],
        deadline: Option<Instant>,
    ) -> Result<()> {
        if half.broken {
            return Err(Error::Closed);
        }
        let total = 2 + body.len();
        if total > MAX_MESSAGE_LEN {
            return Err(Error::Protocol("message too large"));
        }
        half.broken = true; // until the whole message is out
        let mut head = [0u8; 6];
        head[..4].copy_from_slice(&(total as u32).to_be_bytes());
        head[4..].copy_from_slice(&kind.to_be_bytes());
        let (mut head, mut rest): (&[u8], &[u8]) = (&head, body);
        let mut plain = Vec::with_capacity((head.len() + rest.len()).min(MAX_PLAIN));
        let mut frame = Vec::new();
        loop {
            plain.clear();
            plain.extend_from_slice(head);
            head = &[];
            let take = rest.len().min(MAX_PLAIN - plain.len());
            plain.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            frame.resize(2 + plain.len() + TAG_LEN, 0);
            let n = self.noise.write_message(half.nonce, &plain, &mut frame[2..])?;
            half.nonce += 1;
            frame[..2].copy_from_slice(&(n as u16).to_be_bytes());
            let write = half.w.write_all(&frame[..2 + n]);
            let done = match deadline {
                Some(d) => timeout_at(d, write).await,
                None => timeout(DEAD_TIMEOUT, write).await,
            };
            done.map_err(|_| Error::Timeout)??;
            if rest.is_empty() {
                break;
            }
        }
        half.w.flush().await?;
        half.broken = false;
        Ok(())
    }
}

/// Reads and decrypts frames; keeps partial input across cancellation.
struct FrameReader {
    r: BoxRead,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
}

impl FrameReader {
    /// Next frame's plaintext. Cancel-safe: bytes read so far stay in `buf`.
    async fn next(&mut self) -> Result<Vec<u8>> {
        loop {
            if self.buf.len() >= 2 {
                let n = usize::from(u16::from_be_bytes([self.buf[0], self.buf[1]]));
                if self.buf.len() >= 2 + n {
                    let mut plain = vec![0u8; n.saturating_sub(TAG_LEN)];
                    let len = self.noise.read_message(self.nonce, &self.buf[2..2 + n], &mut plain)?;
                    plain.truncate(len);
                    self.nonce += 1;
                    self.buf.drain(..2 + n);
                    return Ok(plain);
                }
                self.buf.reserve(2 + n - self.buf.len());
            } else {
                self.buf.reserve(512);
            }
            if self.r.read_buf(&mut self.buf).await? == 0 {
                return Err(Error::Closed);
            }
        }
    }
}

/// A message being reassembled from frames.
struct Partial {
    kind: u16,
    body: Vec<u8>,
    want: usize,
}

/// An authenticated, encrypted session with a peer.
///
/// Keep a task calling [`Connection::recv`] (or `recv_envelope`): it also
/// answers and sends pings, and fails with [`Error::Timeout`] once the peer
/// has been silent for [`DEAD_TIMEOUT`]. Send from anywhere through
/// [`Connection::sender`].
pub struct Connection {
    frames: FrameReader,
    partial: Option<Partial>,
    sender: Sender,
    peer: PublicKey,
    last_rx: Instant,
    next_ping: Instant,
    broken: bool,
}

impl Connection {
    pub(crate) fn new(
        r: BoxRead,
        w: BoxWrite,
        noise: StatelessTransportState,
        peer: PublicKey,
    ) -> Self {
        let noise = Arc::new(noise);
        let now = Instant::now();
        Connection {
            frames: FrameReader { r, noise: noise.clone(), nonce: 0, buf: Vec::new() },
            partial: None,
            sender: Sender {
                noise,
                half: Arc::new(Mutex::new(WriteHalf { w, nonce: 0, broken: false })),
            },
            peer,
            last_rx: now,
            next_ping: now + PING_INTERVAL,
            broken: false,
        }
    }

    /// The peer's static key, as authenticated by the handshake.
    pub fn peer(&self) -> PublicKey {
        self.peer
    }

    pub fn sender(&self) -> Sender {
        self.sender.clone()
    }

    pub async fn send(&self, m: &Message) -> Result<()> {
        self.sender.send(m).await
    }

    pub async fn send_envelope(&self, kind: u16, body: &[u8]) -> Result<()> {
        self.sender.send_envelope(kind, body).await
    }

    /// Next message this version understands. Unknown kinds are skipped;
    /// Ping and Pong are handled here and never returned. Cancel-safe.
    pub async fn recv(&mut self) -> Result<Message> {
        loop {
            let env = self.recv_envelope().await?;
            if let Some(m) = Message::decode(&env)? {
                return Ok(m);
            }
        }
    }

    /// Next message of any kind except Ping and Pong. Cancel-safe.
    pub async fn recv_envelope(&mut self) -> Result<Envelope> {
        if self.broken {
            return Err(Error::Closed);
        }
        let r = self.recv_inner().await;
        if r.is_err() {
            self.broken = true;
        }
        r
    }

    async fn recv_inner(&mut self) -> Result<Envelope> {
        loop {
            let dead = self.last_rx + DEAD_TIMEOUT;
            let ping_at = self.next_ping;
            let plain = tokio::select! {
                r = self.frames.next() => r?,
                _ = sleep_until(ping_at) => {
                    self.next_ping = Instant::now() + PING_INTERVAL;
                    self.sender.spawn_control(kind::PING, dead);
                    continue;
                }
                _ = sleep_until(dead) => return Err(Error::Timeout),
            };
            self.last_rx = Instant::now();
            let Some(env) = self.assemble(&plain)? else { continue };
            if self.frames.buf.is_empty() {
                self.frames.buf.shrink_to(4096);
            }
            match env.kind {
                kind::PING => self.sender.spawn_control(kind::PONG, self.last_rx + DEAD_TIMEOUT),
                kind::PONG => {}
                _ => return Ok(env),
            }
        }
    }

    fn assemble(&mut self, mut p: &[u8]) -> Result<Option<Envelope>> {
        let part = match &mut self.partial {
            Some(part) => part,
            None => {
                if p.len() < 6 {
                    return Err(Error::Protocol("short first frame"));
                }
                let total = u32::from_be_bytes(p[..4].try_into().unwrap()) as usize;
                if !(2..=MAX_MESSAGE_LEN).contains(&total) {
                    return Err(Error::Protocol("bad message length"));
                }
                let kind = u16::from_be_bytes([p[4], p[5]]);
                p = &p[6..];
                let want = total - 2;
                self.partial.insert(Partial { kind, body: Vec::with_capacity(want.min(64 * 1024)), want })
            }
        };
        if part.body.len() + p.len() > part.want {
            return Err(Error::Protocol("frame past message end"));
        }
        part.body.extend_from_slice(p);
        if part.body.len() < part.want {
            return Ok(None);
        }
        let Partial { kind, body, .. } = self.partial.take().unwrap();
        Ok(Some(Envelope { kind, body }))
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").field("peer", &self.peer).finish_non_exhaustive()
    }
}
