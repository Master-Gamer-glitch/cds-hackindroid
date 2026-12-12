use std::fmt;
use std::io;

/// Everything that can go wrong in cds-proto.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Socket error.
    Io(io::Error),
    /// Noise failure: bad key, failed decryption (wrong PSK, tampering).
    Noise(snow::Error),
    /// The peer closed the connection.
    Closed,
    /// A handshake or the dead-peer timer ran out.
    Timeout,
    /// A pairing URI is malformed; the text says which part.
    BadUri(&'static str),
    /// A key or secret has the wrong encoding or length.
    BadKey,
    /// The peer broke the protocol (bad preamble, oversized message, ...).
    Protocol(&'static str),
    /// A message body does not decode.
    Decode(&'static str),
    /// The pairing peer's static key is not the one in the QR code.
    PeerMismatch,
    /// Server side: the client is not paired, or no pairing offer is open.
    /// The connection was closed without a reply.
    Rejected,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o: {e}"),
            Error::Noise(e) => write!(f, "noise: {e}"),
            Error::Closed => f.write_str("connection closed"),
            Error::Timeout => f.write_str("timed out"),
            Error::BadUri(what) => write!(f, "bad pairing uri: {what}"),
            Error::BadKey => f.write_str("bad key"),
            Error::Protocol(what) => write!(f, "protocol error: {what}"),
            Error::Decode(what) => write!(f, "cannot decode message: {what}"),
            Error::PeerMismatch => f.write_str("peer key does not match the pairing code"),
            Error::Rejected => f.write_str("rejected"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Noise(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe => Error::Closed,
            _ => Error::Io(e),
        }
    }
}

impl From<snow::Error> for Error {
    fn from(e: snow::Error) -> Self {
        Error::Noise(e)
    }
}
