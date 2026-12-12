//! Pairing (Noise XXpsk3) and reconnect (Noise IK) handshakes, then the
//! Hello exchange.

use std::time::Duration;

use snow::{Builder, HandshakeState};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::conn::{Connection, MAX_FRAME};
use crate::message::{Hello, Message, kind};
use crate::{Error, Identity, PairUri, PairingOffer, PublicKey, Result};

/// Limit for the whole handshake including the Hello exchange.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

const PAIR_PARAMS: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
const CONNECT_PARAMS: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const MAGIC: &[u8; 4] = b"CDS1";
const MODE_PAIR: u8 = 1;
const MODE_CONNECT: u8 = 2;

/// A connection the server accepted.
#[derive(Debug)]
pub struct Accepted {
    /// The session; `conn.peer()` is the phone's static key.
    pub conn: Connection,
    /// The phone's Hello.
    pub hello: Hello,
    /// True if this was a pairing: store `conn.peer()` and `hello.name` in
    /// the paired list.
    pub new_pairing: bool,
}

/// Server side (Mac): run the handshake the client asks for.
///
/// A reconnect is accepted if `is_paired` returns true for the client's
/// static key; a pairing if `offer` is live and the client knows its
/// secret, which then uses the offer up. Otherwise the stream is closed
/// without a reply and [`Error::Rejected`] returned: an unpaired key, a
/// failed decryption and a missing offer look the same to the client.
/// (A pairing attempt does get the Mac's second XX message, with its
/// static key, before the secret is checked in the third.) Set
/// `TCP_NODELAY` on TCP streams first; spawn one task per connection.
pub async fn accept<S>(
    stream: S,
    me: &Identity,
    hello: &Hello,
    is_paired: impl Fn(&PublicKey) -> bool,
    offer: Option<&PairingOffer>,
) -> Result<Accepted>
where
    S: AsyncRead + AsyncWrite + Send + Sync + 'static,
{
    timeout(HANDSHAKE_TIMEOUT, accept_inner(stream, me, hello, is_paired, offer))
        .await
        .map_err(|_| Error::Timeout)?
}

async fn accept_inner<S>(
    stream: S,
    me: &Identity,
    hello: &Hello,
    is_paired: impl Fn(&PublicKey) -> bool,
    offer: Option<&PairingOffer>,
) -> Result<Accepted>
where
    S: AsyncRead + AsyncWrite + Send + Sync + 'static,
{
    let (r, w) = tokio::io::split(stream);
    let (mut r, mut w) = (Box::pin(r), Box::pin(w));
    let mut pre = [0u8; 5];
    r.read_exact(&mut pre).await?;
    if &pre[..4] != MAGIC {
        return Err(Error::Protocol("bad preamble"));
    }
    let mut buf = vec![0u8; MAX_FRAME];
    let (hs, pairing) = match pre[4] {
        MODE_PAIR => {
            let offer = offer.filter(|o| o.is_live()).ok_or(Error::Rejected)?;
            let psk = offer.secret().psk();
            let mut hs = Builder::new(PAIR_PARAMS.parse()?)
                .local_private_key(me.secret())?
                .prologue(&pre)?
                .psk(3, &psk)?
                .build_responder()?;
            read_hs(&mut r, &mut hs, &mut buf).await?;
            write_hs(&mut w, &mut hs, &mut buf, &[]).await?;
            match read_hs(&mut r, &mut hs, &mut buf).await {
                Err(Error::Noise(_)) => {
                    offer.record_failure();
                    return Err(Error::Rejected);
                }
                r => r?,
            }
            (hs, Some(offer))
        }
        MODE_CONNECT => {
            let mut hs = Builder::new(CONNECT_PARAMS.parse()?)
                .local_private_key(me.secret())?
                .prologue(&pre)?
                .build_responder()?;
            match read_hs(&mut r, &mut hs, &mut buf).await {
                Err(Error::Noise(_)) => return Err(Error::Rejected),
                r => r?,
            }
            let peer = remote_static(&hs)?;
            if !is_paired(&peer) {
                return Err(Error::Rejected);
            }
            write_hs(&mut w, &mut hs, &mut buf, &[]).await?;
            (hs, None)
        }
        _ => return Err(Error::Protocol("unknown mode")),
    };
    let peer = remote_static(&hs)?;
    let mut conn = Connection::new(r, w, hs.into_stateless_transport_mode()?, peer);
    let hello = exchange_hello(&mut conn, hello).await?;
    // Use the offer up only now, so a pairing that fails in the Hello
    // exchange leaves the code good for another try.
    if let Some(offer) = pairing
        && !offer.complete()
    {
        return Err(Error::Rejected);
    }
    Ok(Accepted { conn, hello, new_pairing: pairing.is_some() })
}

/// Client side (phone): pair with the Mac from a scanned QR code. The Mac's
/// static key must match `uri.key`. Returns the session and the Mac's
/// Hello, whose name is the verified one to store with `uri.key`.
pub async fn pair<S>(stream: S, me: &Identity, uri: &PairUri, hello: &Hello) -> Result<(Connection, Hello)>
where
    S: AsyncRead + AsyncWrite + Send + Sync + 'static,
{
    timeout(HANDSHAKE_TIMEOUT, async {
        let pre = preamble(MODE_PAIR);
        let psk = uri.secret.psk();
        let mut hs = Builder::new(PAIR_PARAMS.parse()?)
            .local_private_key(me.secret())?
            .prologue(&pre)?
            .psk(3, &psk)?
            .build_initiator()?;
        let (r, w) = tokio::io::split(stream);
        let (mut r, mut w) = (Box::pin(r), Box::pin(w));
        let mut buf = vec![0u8; MAX_FRAME];
        write_hs(&mut w, &mut hs, &mut buf, &pre).await?;
        read_hs(&mut r, &mut hs, &mut buf).await?;
        if remote_static(&hs)? != uri.key {
            return Err(Error::PeerMismatch);
        }
        write_hs(&mut w, &mut hs, &mut buf, &[]).await?;
        let mut conn = Connection::new(r, w, hs.into_stateless_transport_mode()?, uri.key);
        let peer_hello = exchange_hello(&mut conn, hello).await?;
        Ok((conn, peer_hello))
    })
    .await
    .map_err(|_| Error::Timeout)?
}

/// Client side (phone): reconnect to a paired Mac whose static key is
/// `server`. Returns the session and the Mac's Hello.
pub async fn connect<S>(stream: S, me: &Identity, server: &PublicKey, hello: &Hello) -> Result<(Connection, Hello)>
where
    S: AsyncRead + AsyncWrite + Send + Sync + 'static,
{
    timeout(HANDSHAKE_TIMEOUT, async {
        let pre = preamble(MODE_CONNECT);
        let mut hs = Builder::new(CONNECT_PARAMS.parse()?)
            .local_private_key(me.secret())?
            .remote_public_key(server.as_bytes())?
            .prologue(&pre)?
            .build_initiator()?;
        let (r, w) = tokio::io::split(stream);
        let (mut r, mut w) = (Box::pin(r), Box::pin(w));
        let mut buf = vec![0u8; MAX_FRAME];
        write_hs(&mut w, &mut hs, &mut buf, &pre).await?;
        read_hs(&mut r, &mut hs, &mut buf).await?;
        let mut conn = Connection::new(r, w, hs.into_stateless_transport_mode()?, *server);
        let peer_hello = exchange_hello(&mut conn, hello).await?;
        Ok((conn, peer_hello))
    })
    .await
    .map_err(|_| Error::Timeout)?
}

fn preamble(mode: u8) -> [u8; 5] {
    let mut p = [0u8; 5];
    p[..4].copy_from_slice(MAGIC);
    p[4] = mode;
    p
}

fn remote_static(hs: &HandshakeState) -> Result<PublicKey> {
    PublicKey::from_slice(hs.get_remote_static().ok_or(Error::Protocol("no remote key"))?)
}

/// Write the next handshake message (empty payload) as one frame, after
/// `prefix` in the same write.
async fn write_hs<W: AsyncWrite + Unpin>(
    w: &mut W,
    hs: &mut HandshakeState,
    buf: &mut [u8],
    prefix: &[u8],
) -> Result<()> {
    let n = hs.write_message(&[], buf)?;
    let mut out = Vec::with_capacity(prefix.len() + 2 + n);
    out.extend_from_slice(prefix);
    out.extend_from_slice(&(n as u16).to_be_bytes());
    out.extend_from_slice(&buf[..n]);
    w.write_all(&out).await?;
    w.flush().await?;
    Ok(())
}

/// Read and process one handshake frame; its payload is ignored (reserved).
async fn read_hs<R: AsyncRead + Unpin>(r: &mut R, hs: &mut HandshakeState, buf: &mut [u8]) -> Result<()> {
    let n = usize::from(r.read_u16().await?);
    let mut msg = vec![0u8; n];
    r.read_exact(&mut msg).await?;
    hs.read_message(&msg, buf)?;
    Ok(())
}

async fn exchange_hello(conn: &mut Connection, mine: &Hello) -> Result<Hello> {
    conn.send(&Message::Hello(mine.clone())).await?;
    let env = conn.recv_envelope().await?;
    if env.kind != kind::HELLO {
        return Err(Error::Protocol("expected hello"));
    }
    match Message::decode(&env)? {
        Some(Message::Hello(h)) => Ok(h),
        _ => Err(Error::Protocol("expected hello")),
    }
}
