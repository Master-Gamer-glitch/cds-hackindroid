//! Pairing, encryption and messages shared by the Mac and Android sides.
//!
//! See `PROTOCOL.md` for the wire format.

mod error;
mod identity;
mod message;
mod pair;

pub use error::{Error, Result};
pub use identity::{Identity, PublicKey};
pub use message::{Envelope, Hello, Message, Platform, kind};
pub use pair::{
    MAX_ADDRS, MAX_NAME_LEN, MAX_PAIRING_FAILURES, MAX_URI_LEN, PAIRING_TTL, PairSecret, PairUri,
    PairingOffer, build_pair_uri, parse_pair_uri,
};
