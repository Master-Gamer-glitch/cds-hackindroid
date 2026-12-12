//! The pairing QR code: `cds://pair?v=1&k=..&s=..&n=..&a=..[&a=..]`, and the
//! Mac-side one-time offer behind it.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use tokio::time::Instant;

use crate::identity::{blake2s, random_bytes, wipe};
use crate::{Error, PublicKey, Result};

/// Longest device name in a pairing URI or Hello, in UTF-8 bytes (an mDNS
/// label's limit).
pub const MAX_NAME_LEN: usize = 63;
/// Most addresses a pairing URI may carry.
pub const MAX_ADDRS: usize = 8;
/// Longest pairing URI accepted (a QR code at a scannable size).
pub const MAX_URI_LEN: usize = 1024;
/// How long a pairing offer stays open unless the caller picks otherwise.
pub const PAIRING_TTL: Duration = Duration::from_secs(10 * 60);
/// Failed pairing attempts (wrong secret) before an offer closes.
pub const MAX_PAIRING_FAILURES: u32 = 3;

/// The 16-byte one-time pairing secret. Wiped on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct PairSecret(pub [u8; 16]);

impl PairSecret {
    pub fn generate() -> Self {
        let mut s = [0u8; 16];
        random_bytes(&mut s);
        PairSecret(s)
    }

    /// The 32-byte Noise PSK: BLAKE2s("cds pair psk v1" || secret).
    pub(crate) fn psk(&self) -> [u8; 32] {
        blake2s(&[b"cds pair psk v1", &self.0])
    }
}

impl fmt::Debug for PairSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairSecret(..)")
    }
}

impl Drop for PairSecret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Contents of a pairing QR code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairUri {
    /// The Mac's static public key.
    pub key: PublicKey,
    pub secret: PairSecret,
    /// The Mac's name, for display before the connection is made. The
    /// verified name arrives in the Mac's Hello after the handshake.
    pub name: String,
    /// Where the Mac listens, best first.
    pub addrs: Vec<SocketAddr>,
}

/// A device name received from the other side (a Hello), made safe to store and show: control
/// characters dropped, cut to at most [`MAX_NAME_LEN`] bytes at a character boundary, spaces
/// trimmed. `None` if nothing is left.
pub fn clean_name(name: &str) -> Option<String> {
    let mut out = String::new();
    for c in name.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME_LEN {
            break;
        }
        out.push(c);
    }
    let out = out.trim();
    (!out.is_empty()).then(|| out.to_string())
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_NAME_LEN || name.chars().any(char::is_control) {
        return Err(Error::BadUri("name"));
    }
    Ok(())
}

/// Format `p` as a `cds://pair?...` URI. Fails if the name is empty, longer
/// than [`MAX_NAME_LEN`] bytes or has control characters, or if there are
/// not 1 to [`MAX_ADDRS`] addresses.
pub fn build_pair_uri(p: &PairUri) -> Result<String> {
    check_name(&p.name)?;
    if p.addrs.is_empty() || p.addrs.len() > MAX_ADDRS {
        return Err(Error::BadUri("address count"));
    }
    let mut s = format!(
        "cds://pair?v=1&k={}&s={}&n={}",
        B64.encode(p.key.0),
        B64.encode(p.secret.0),
        pct_encode(&p.name)
    );
    for a in &p.addrs {
        s.push_str("&a=");
        s.push_str(&pct_encode(&a.to_string()));
    }
    if s.len() > MAX_URI_LEN {
        return Err(Error::BadUri("too long"));
    }
    Ok(s)
}

/// Parse a pairing URI strictly. The scheme and host are case-insensitive;
/// `v` must be `1`; `k`, `s`, `n` must appear once and `a` 1 to
/// [`MAX_ADDRS`] times; unknown parameters are ignored so later versions
/// can add hints; a fragment, bad percent escapes, characters outside the
/// URI query set, bad base64 or wrong key/secret lengths are errors.
pub fn parse_pair_uri(uri: &str) -> Result<PairUri> {
    if uri.len() > MAX_URI_LEN {
        return Err(Error::BadUri("too long"));
    }
    const PREFIX: &str = "cds://pair?";
    if uri.len() < PREFIX.len()
        || !uri.is_char_boundary(PREFIX.len())
        || !uri[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
    {
        return Err(Error::BadUri("not a cds://pair? uri"));
    }
    let query = &uri[PREFIX.len()..];
    let (mut v, mut k, mut s, mut n) = (None, None, None, None);
    let mut addrs = Vec::new();
    for param in query.split('&') {
        let (key, raw) = param.split_once('=').ok_or(Error::BadUri("parameter without ="))?;
        let val = pct_decode(raw)?;
        let slot = match key {
            "v" => &mut v,
            "k" => &mut k,
            "s" => &mut s,
            "n" => &mut n,
            "a" => {
                if addrs.len() == MAX_ADDRS {
                    return Err(Error::BadUri("address count"));
                }
                addrs.push(val.parse::<SocketAddr>().map_err(|_| Error::BadUri("address"))?);
                continue;
            }
            "" => return Err(Error::BadUri("empty parameter name")),
            _ => continue,
        };
        if slot.replace(val).is_some() {
            return Err(Error::BadUri("repeated parameter"));
        }
    }
    match v.as_deref() {
        Some("1") => {}
        Some(_) => return Err(Error::BadUri("unsupported version")),
        None => return Err(Error::BadUri("missing v")),
    }
    let k = B64.decode(k.ok_or(Error::BadUri("missing k"))?).map_err(|_| Error::BadUri("k"))?;
    let key = PublicKey::from_slice(&k).map_err(|_| Error::BadUri("k"))?;
    let s = B64.decode(s.ok_or(Error::BadUri("missing s"))?).map_err(|_| Error::BadUri("s"))?;
    let secret = PairSecret(s.as_slice().try_into().map_err(|_| Error::BadUri("s"))?);
    let name = n.ok_or(Error::BadUri("missing n"))?;
    check_name(&name)?;
    if addrs.is_empty() {
        return Err(Error::BadUri("missing a"));
    }
    if addrs.iter().any(|a| a.port() == 0) {
        return Err(Error::BadUri("address"));
    }
    Ok(PairUri { key, secret, name, addrs })
}

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if is_unreserved(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decode a query value: `%XX` escapes, `+` as space, unreserved characters
/// and the sub-delimiters RFC 3986 allows in a query. The result must be
/// UTF-8.
fn pct_decode(s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = b.get(i + 1..i + 3).ok_or(Error::BadUri("percent escape"))?;
                let hex = std::str::from_utf8(hex).map_err(|_| Error::BadUri("percent escape"))?;
                if !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err(Error::BadUri("percent escape"));
                }
                out.push(u8::from_str_radix(hex, 16).expect("checked hex"));
                i += 3;
                continue;
            }
            b'+' => out.push(b' '),
            c if is_unreserved(c) || b"!$'()*,;:@/?".contains(&c) => out.push(c),
            _ => return Err(Error::BadUri("character not allowed in uri")),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| Error::BadUri("not utf-8"))
}

/// The Mac's open pairing offer: a fresh secret that is good for one
/// successful pairing, until it expires or [`MAX_PAIRING_FAILURES`] wrong
/// secrets have been tried. Share it between accepting tasks with `Arc`.
pub struct PairingOffer {
    secret: PairSecret,
    expires: Instant,
    state: Mutex<OfferState>,
}

#[derive(Default)]
struct OfferState {
    used: bool,
    failures: u32,
}

impl PairingOffer {
    /// Open an offer with a new random secret, valid for `ttl`.
    pub fn new(ttl: Duration) -> Self {
        PairingOffer {
            secret: PairSecret::generate(),
            expires: Instant::now() + ttl,
            state: Mutex::default(),
        }
    }

    pub fn secret(&self) -> &PairSecret {
        &self.secret
    }

    /// Whether a pairing attempt may still use this offer.
    pub fn is_live(&self) -> bool {
        let st = self.state.lock().unwrap();
        !st.used && st.failures < MAX_PAIRING_FAILURES && Instant::now() < self.expires
    }

    pub(crate) fn record_failure(&self) {
        self.state.lock().unwrap().failures += 1;
    }

    /// Claim the offer for a completed handshake; false if another attempt
    /// got there first or it expired meanwhile.
    pub(crate) fn complete(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.used || st.failures >= MAX_PAIRING_FAILURES || Instant::now() >= self.expires {
            return false;
        }
        st.used = true;
        true
    }
}

impl fmt::Debug for PairingOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingOffer").field("live", &self.is_live()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Identity;

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name(" Studio\t"), Some("Studio".into()));
        assert_eq!(clean_name("Galaxy\nTab\u{1b}[2J"), Some("GalaxyTab[2J".into()));
        assert_eq!(clean_name("\n\u{7f} "), None);
        // Cut at a character boundary: 31 two-byte characters fit in 63 bytes.
        let long = "é".repeat(40);
        assert_eq!(clean_name(&long), Some("é".repeat(31)));
        assert_eq!(clean_name(&"x".repeat(100)).unwrap().len(), MAX_NAME_LEN);
    }

    fn sample() -> PairUri {
        PairUri {
            key: Identity::generate().public(),
            secret: PairSecret::generate(),
            name: "Ana’s MacBook Pro & co/1".into(),
            addrs: vec![
                "192.168.1.20:47100".parse().unwrap(),
                "[fe80::1%4]:47100".parse().unwrap(),
                "[2001:db8::7]:1".parse().unwrap(),
            ],
        }
    }

    #[test]
    fn round_trip() {
        let p = sample();
        let uri = build_pair_uri(&p).unwrap();
        assert!(uri.starts_with("cds://pair?v=1&k="));
        assert!(uri.is_ascii());
        assert_eq!(parse_pair_uri(&uri).unwrap(), p);
        // Case-insensitive scheme/host, parameter order free, unknown
        // parameters ignored, `+` as space.
        let k = B64.encode(p.key.0);
        let s = B64.encode(p.secret.0);
        let alt = format!("CDS://Pair?a=10.0.0.2:9&x=y&n=My+Mac&s={s}&k={k}&v=1");
        let q = parse_pair_uri(&alt).unwrap();
        assert_eq!(q.name, "My Mac");
        assert_eq!(q.addrs, vec!["10.0.0.2:9".parse::<SocketAddr>().unwrap()]);
    }

    #[test]
    fn build_rejects_bad_input() {
        let mut p = sample();
        p.name = String::new();
        assert!(build_pair_uri(&p).is_err());
        p.name = "x".repeat(MAX_NAME_LEN + 1);
        assert!(build_pair_uri(&p).is_err());
        p.name = "a\nb".into();
        assert!(build_pair_uri(&p).is_err());
        p.name = "ok".into();
        p.addrs.clear();
        assert!(build_pair_uri(&p).is_err());
        p.addrs = vec!["1.2.3.4:5".parse().unwrap(); MAX_ADDRS + 1];
        assert!(build_pair_uri(&p).is_err());
    }

    #[test]
    fn malformed() {
        let p = sample();
        let k = B64.encode(p.key.0);
        let s = B64.encode(p.secret.0);
        let ok = format!("cds://pair?v=1&k={k}&s={s}&n=Mac&a=10.0.0.1:4000");
        assert!(parse_pair_uri(&ok).is_ok());
        let short_k = B64.encode([1u8; 31]);
        let long_s = B64.encode([1u8; 17]);
        let bad = [
            String::new(),
            "cds://pair".into(),
            "http://pair?v=1".into(),
            "cds://pairing?v=1".into(),
            ok.replace("v=1", "v=2"),
            ok.replace("v=1&", ""),
            ok.replace(&format!("k={k}&"), ""),
            ok.replace(&format!("s={s}&"), ""),
            ok.replace("n=Mac&", ""),
            ok.replace("&a=10.0.0.1:4000", ""),
            ok.replace(&k, &short_k),
            ok.replace(&s, &long_s),
            ok.replace(&k, &format!("{k}=")),
            ok.replace(&s, &s.replace(|c: char| c.is_alphanumeric(), "*")),
            ok.replace("n=Mac", "n="),
            ok.replace("n=Mac", "n=%0A"),
            ok.replace("n=Mac", "n=%ZZ"),
            ok.replace("n=Mac", "n=%4"),
            ok.replace("n=Mac", "n=%FF"),
            ok.replace("n=Mac", "n=a b"),
            ok.replace("n=Mac", "n=a#b"),
            ok.replace("n=Mac", "n=é"),
            ok.replace("n=Mac", &format!("n={}", "x".repeat(64))),
            ok.replace("10.0.0.1:4000", "10.0.0.1"),
            ok.replace("10.0.0.1:4000", "10.0.0.1:0"),
            ok.replace("10.0.0.1:4000", "host:4000"),
            format!("{ok}&v=1"),
            format!("{ok}&n=Other"),
            format!("{ok}&=x"),
            format!("{ok}&flag"),
            format!("{ok}#frag"),
            format!("{ok}{}", "&a=1.2.3.4:5".repeat(MAX_ADDRS)),
            format!("{ok}&z={}", "x".repeat(MAX_URI_LEN)),
        ];
        for b in &bad {
            assert!(parse_pair_uri(b).is_err(), "accepted {b:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn offer_lifecycle() {
        let o = PairingOffer::new(Duration::from_secs(60));
        assert!(o.is_live());
        assert!(o.complete());
        assert!(!o.is_live() && !o.complete());

        let o = PairingOffer::new(Duration::from_secs(60));
        for _ in 0..MAX_PAIRING_FAILURES {
            assert!(o.is_live());
            o.record_failure();
        }
        assert!(!o.is_live() && !o.complete());

        let o = PairingOffer::new(Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(!o.is_live() && !o.complete());
    }
}
