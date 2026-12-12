//! The message envelope, the kinds and their bodies.
//!
//! Bodies use a small hand-rolled encoding instead of serde + postcard:
//! fields are written in order (LEB128 varints, length-prefixed strings and
//! lists); a decoder ignores bytes after the fields it knows and reads
//! missing trailing fields as their defaults. So a field can be appended to
//! a message without a new kind and old and new peers still understand each
//! other, which postcard does not give, and it costs no dependency (no
//! serde, no proc-macros).

use crate::{Error, Result};

/// Message kinds. The high byte names a feature area; a peer skips kinds
/// it does not know.
pub mod kind {
    use std::ops::RangeInclusive;

    /// Session: Hello, Ping, Pong.
    pub const CORE: RangeInclusive<u16> = 0x0000..=0x00FF;
    /// Universal clipboard.
    pub const CLIPBOARD: RangeInclusive<u16> = 0x0100..=0x01FF;
    /// AirPods popup, signals and switching (reserved).
    pub const AIRPODS: RangeInclusive<u16> = 0x0200..=0x02FF;
    /// Handoff (reserved).
    pub const HANDOFF: RangeInclusive<u16> = 0x0300..=0x03FF;
    /// Continuity Camera and mic (reserved).
    pub const CAMERA: RangeInclusive<u16> = 0x0400..=0x04FF;
    /// Experiments, never in a release.
    pub const EXPERIMENTAL: RangeInclusive<u16> = 0xF000..=0xFFFF;

    pub const HELLO: u16 = 0x0001;
    pub const PING: u16 = 0x0002;
    pub const PONG: u16 = 0x0003;
    /// [`Clip`](super::Clip): something was copied on the sender.
    pub const CLIP: u16 = 0x0101;
}

/// A message as sent on the wire: a kind and an opaque body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub kind: u16,
    pub body: Vec<u8>,
}

/// The device type in a [`Hello`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Android,
    /// A platform this version does not know.
    Other(u8),
}

impl Platform {
    fn to_u8(self) -> u8 {
        match self {
            Platform::Mac => 1,
            Platform::Android => 2,
            Platform::Other(n) => n,
        }
    }

    fn from_u8(n: u8) -> Self {
        match n {
            1 => Platform::Mac,
            2 => Platform::Android,
            n => Platform::Other(n),
        }
    }
}

/// First message each side sends after a handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    /// Device name for display ("Ana's MacBook Pro", "Galaxy Tab S9 FE+").
    pub name: String,
    pub platform: Platform,
    /// App version, e.g. `env!("CARGO_PKG_VERSION")`.
    pub version: String,
    /// Features this side supports, e.g. "clipboard"; the session uses
    /// what both list.
    pub caps: Vec<String>,
}

/// Something copied on the sender, to put on the receiver's clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clip {
    /// Random per copy. A receiver that writes the clip to its clipboard
    /// remembers the id and doesn't send that copy back.
    pub id: u64,
    pub content: ClipContent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipContent {
    /// Plain text, links included.
    Text(String),
    /// An image, e.g. `image/png`, at most [`MAX_CLIP_IMAGE`] bytes.
    Image { mime: String, data: Vec<u8> },
    /// A content type this version does not know: ignore the clip.
    Other(u8),
}

/// Largest image a clip carries; bigger images aren't sent.
pub const MAX_CLIP_IMAGE: usize = 16 << 20;

/// The messages this version understands.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    Hello(Hello),
    /// Keepalive; answered with Pong. Handled by the connection.
    Ping,
    Pong,
    Clip(Clip),
}

impl Message {
    pub fn kind(&self) -> u16 {
        match self {
            Message::Hello(_) => kind::HELLO,
            Message::Ping => kind::PING,
            Message::Pong => kind::PONG,
            Message::Clip(_) => kind::CLIP,
        }
    }

    pub fn encode_body(&self) -> Vec<u8> {
        let mut e = Enc::default();
        match self {
            Message::Hello(h) => {
                e.str(&h.name);
                e.u8(h.platform.to_u8());
                e.str(&h.version);
                e.varint(h.caps.len() as u64);
                for c in &h.caps {
                    e.str(c);
                }
            }
            Message::Ping | Message::Pong => {}
            Message::Clip(c) => {
                e.varint(c.id);
                match &c.content {
                    ClipContent::Text(t) => {
                        e.u8(1);
                        e.str(t);
                    }
                    ClipContent::Image { mime, data } => {
                        e.u8(2);
                        e.str(mime);
                        e.bytes(data);
                    }
                    ClipContent::Other(n) => e.u8(*n),
                }
            }
        }
        e.0
    }

    pub fn to_envelope(&self) -> Envelope {
        Envelope { kind: self.kind(), body: self.encode_body() }
    }

    /// Decode an envelope. `Ok(None)` for a kind this version does not know:
    /// the caller skips it.
    pub fn decode(env: &Envelope) -> Result<Option<Message>> {
        let mut d = Dec(&env.body);
        Ok(Some(match env.kind {
            kind::HELLO => {
                let name = d.str()?;
                let platform = Platform::from_u8(d.u8()?);
                let version = d.str()?;
                let n = d.count()?;
                let mut caps = Vec::with_capacity(n);
                for _ in 0..n {
                    caps.push(d.str()?);
                }
                Message::Hello(Hello { name, platform, version, caps })
            }
            kind::PING => Message::Ping,
            kind::PONG => Message::Pong,
            kind::CLIP => {
                let id = d.varint()?;
                let content = match d.u8()? {
                    1 => ClipContent::Text(d.str()?),
                    2 => ClipContent::Image { mime: d.str()?, data: d.bytes()?.to_vec() },
                    n => ClipContent::Other(n),
                };
                Message::Clip(Clip { id, content })
            }
            _ => return Ok(None),
        }))
    }
}

#[derive(Default)]
struct Enc(Vec<u8>);

impl Enc {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    fn bytes(&mut self, b: &[u8]) {
        self.varint(b.len() as u64);
        self.0.extend_from_slice(b);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

/// Reader over a body. Reading past the end yields defaults (0, empty) so
/// fields appended by newer versions can be absent; anything malformed
/// inside the present bytes is an error.
struct Dec<'a>(&'a [u8]);

impl<'a> Dec<'a> {
    fn u8(&mut self) -> Result<u8> {
        match self.0.split_first() {
            Some((&b, rest)) => {
                self.0 = rest;
                Ok(b)
            }
            None => Ok(0),
        }
    }

    fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for i in 0..10 {
            let Some((&b, rest)) = self.0.split_first() else {
                return if i == 0 { Ok(0) } else { Err(Error::Decode("truncated varint")) };
            };
            self.0 = rest;
            if i == 9 && b > 1 {
                return Err(Error::Decode("varint overflow"));
            }
            v |= u64::from(b & 0x7F) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(Error::Decode("varint overflow"))
    }

    /// A list length; each item takes at least one byte, so a count beyond
    /// the remaining bytes is an error (no huge allocations, no endless
    /// loops over absent items).
    fn count(&mut self) -> Result<usize> {
        let n = self.varint()?;
        if n > self.0.len() as u64 {
            return Err(Error::Decode("count past end"));
        }
        Ok(n as usize)
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.varint()?;
        if n > self.0.len() as u64 {
            return Err(Error::Decode("length past end"));
        }
        let (b, rest) = self.0.split_at(n as usize);
        self.0 = rest;
        Ok(b)
    }

    fn str(&mut self) -> Result<String> {
        let b = self.bytes()?;
        String::from_utf8(b.to_vec()).map_err(|_| Error::Decode("not utf-8"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> Hello {
        Hello {
            name: "Galaxy Tab".into(),
            platform: Platform::Android,
            version: "0.1.0".into(),
            caps: vec!["clipboard".into(), "airpods".into()],
        }
    }

    #[test]
    fn hello_round_trip() {
        let m = Message::Hello(hello());
        assert_eq!(Message::decode(&m.to_envelope()).unwrap(), Some(m));
        let m = Message::Hello(Hello { platform: Platform::Other(9), caps: vec![], ..hello() });
        assert_eq!(Message::decode(&m.to_envelope()).unwrap(), Some(m));
        assert_eq!(Message::decode(&Message::Ping.to_envelope()).unwrap(), Some(Message::Ping));
    }

    #[test]
    fn hello_is_extensible() {
        // A newer peer appended a field: ignored.
        let mut env = Message::Hello(hello()).to_envelope();
        env.body.extend_from_slice(&[3, b'n', b'e', b'w']);
        assert_eq!(Message::decode(&env).unwrap(), Some(Message::Hello(hello())));
        // An older peer without caps: defaults.
        let mut e = Enc::default();
        e.str("Mac");
        e.u8(1);
        let env = Envelope { kind: kind::HELLO, body: e.0 };
        let Some(Message::Hello(h)) = Message::decode(&env).unwrap() else { panic!() };
        assert_eq!((h.name.as_str(), h.platform, h.version.as_str()), ("Mac", Platform::Mac, ""));
        assert!(h.caps.is_empty());
    }

    #[test]
    fn bad_bodies() {
        for body in [&[5u8, b'a'][..], &[1, 0xFF], &[0x80], &[0xFF; 11]] {
            let env = Envelope { kind: kind::HELLO, body: body.to_vec() };
            assert!(Message::decode(&env).is_err(), "{body:?}");
        }
        // Huge list count with no items left: error, no huge allocation.
        let mut e = Enc::default();
        e.str("a");
        e.u8(2);
        e.str("v");
        e.varint(u64::MAX);
        assert!(Message::decode(&Envelope { kind: kind::HELLO, body: e.0 }).is_err());
    }

    #[test]
    fn clip_round_trip() {
        for content in [
            ClipContent::Text("https://example.com/ü".into()),
            ClipContent::Image { mime: "image/png".into(), data: vec![0x89, b'P', b'N', b'G'] },
            ClipContent::Other(7),
        ] {
            let m = Message::Clip(Clip { id: u64::MAX, content });
            assert_eq!(Message::decode(&m.to_envelope()).unwrap(), Some(m));
        }
    }

    #[test]
    fn unknown_kind_is_none() {
        let env = Envelope { kind: 0x0150, body: vec![1, 2, 3] };
        assert_eq!(Message::decode(&env).unwrap(), None);
    }
}
