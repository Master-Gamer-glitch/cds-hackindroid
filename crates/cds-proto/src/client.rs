//! Phone-side helpers: try a list of addresses, retry with backoff.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use crate::identity::random_bytes;
use crate::{Connection, Error, Hello, Identity, PairUri, PublicKey, Result, connect, pair};

/// Limit for one TCP connect attempt.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Exponential backoff with jitter: each delay is drawn from
/// `[d/2, d]`, and `d` doubles from `min` up to `max`.
#[derive(Clone, Debug)]
pub struct Backoff {
    min: Duration,
    max: Duration,
    cur: Duration,
}

impl Default for Backoff {
    /// 1 s doubling up to 60 s.
    fn default() -> Self {
        Backoff::new(Duration::from_secs(1), Duration::from_secs(60))
    }
}

impl Backoff {
    pub fn new(min: Duration, max: Duration) -> Self {
        Backoff { min, max, cur: min }
    }

    /// The next delay to wait.
    pub fn next_delay(&mut self) -> Duration {
        let d = self.cur;
        self.cur = (self.cur * 2).min(self.max);
        let mut r = [0u8; 4];
        random_bytes(&mut r);
        let frac = f64::from(u32::from_le_bytes(r)) / f64::from(u32::MAX);
        d.mul_f64(0.5 + 0.5 * frac)
    }

    /// Start over from `min`, after a connection worked.
    pub fn reset(&mut self) {
        self.cur = self.min;
    }
}

async fn tcp(addr: SocketAddr) -> Result<TcpStream> {
    let s = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| Error::Timeout)??;
    s.set_nodelay(true)?;
    Ok(s)
}

/// Try each address in order; the first that completes the reconnect
/// handshake wins. Returns the last error if none does.
pub async fn connect_any(
    addrs: &[SocketAddr],
    me: &Identity,
    server: &PublicKey,
    hello: &Hello,
) -> Result<(Connection, Hello)> {
    let mut last = Error::Protocol("no address");
    for &a in addrs {
        match async { connect(tcp(a).await?, me, server, hello).await }.await {
            Ok(c) => return Ok(c),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Pair over TCP, trying each address in `uri`. A wrong secret or key is
/// not retried on the remaining addresses.
pub async fn pair_any(uri: &PairUri, me: &Identity, hello: &Hello) -> Result<(Connection, Hello)> {
    let mut last = Error::Protocol("no address");
    for &a in &uri.addrs {
        let s = match tcp(a).await {
            Ok(s) => s,
            Err(e) => {
                last = e;
                continue;
            }
        };
        return pair(s, me, uri, hello).await;
    }
    Err(last)
}

/// Keep trying [`connect_any`] with `backoff` until it works. Cancel by
/// dropping the future. `backoff` is reset on success.
pub async fn reconnect(
    addrs: &[SocketAddr],
    me: &Identity,
    server: &PublicKey,
    hello: &Hello,
    backoff: &mut Backoff,
) -> (Connection, Hello) {
    loop {
        if let Ok(c) = connect_any(addrs, me, server, hello).await {
            backoff.reset();
            return c;
        }
        sleep(backoff.next_delay()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_capped_and_jittered() {
        let (min, max) = (Duration::from_secs(1), Duration::from_secs(60));
        let mut b = Backoff::new(min, max);
        let mut ceiling = min;
        let mut seen = Vec::new();
        for _ in 0..20 {
            let d = b.next_delay();
            assert!(d >= ceiling / 2 && d <= ceiling, "{d:?} vs {ceiling:?}");
            seen.push(d);
            ceiling = (ceiling * 2).min(max);
        }
        assert!(seen[10..].iter().any(|d| *d != seen[10]), "jitter");
        b.reset();
        assert!(b.next_delay() <= min);
    }
}
