//! Pairing, encryption and messages shared by the Mac and Android sides.
//!
//! See `PROTOCOL.md` for the wire format.

mod client;
mod conn;
#[cfg(feature = "mdns")]
pub mod discovery;
mod error;
mod handshake;
mod identity;
mod message;
mod pair;

pub use client::{Backoff, CONNECT_TIMEOUT, connect_any, pair_any, reconnect};
pub use conn::{Connection, DEAD_TIMEOUT, MAX_MESSAGE_LEN, PING_INTERVAL, Sender};
pub use error::{Error, Result};
pub use handshake::{Accepted, HANDSHAKE_TIMEOUT, accept, connect, pair};
pub use identity::{Identity, PublicKey};
pub use message::{Clip, ClipContent, Envelope, Hello, MAX_CLIP_IMAGE, Message, Platform, kind};
pub use pair::{
    MAX_ADDRS, MAX_NAME_LEN, MAX_PAIRING_FAILURES, MAX_URI_LEN, PAIRING_TTL, PairSecret, PairUri,
    PairingOffer, build_pair_uri, clean_name, parse_pair_uri,
};
