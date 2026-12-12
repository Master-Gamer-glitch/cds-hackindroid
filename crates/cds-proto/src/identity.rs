//! Static X25519 keys (Noise static keys) and their fingerprints.

use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use snow::params::{DHChoice, HashChoice};
use snow::resolvers::{CryptoResolver, DefaultResolver};

use crate::{Error, Result};

/// A device's public static key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicKey(pub [u8; 32]);

impl PublicKey {
    /// Short identifier for display, logs and the mDNS `id` TXT record:
    /// the first 8 bytes of BLAKE2s("cds fingerprint v1" || key), as 16
    /// lowercase hex digits.
    pub fn fingerprint(&self) -> String {
        let digest = blake2s(&[b"cds fingerprint v1", &self.0]);
        let mut s = String::with_capacity(16);
        for b in &digest[..8] {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    /// The code both sides show while pairing, so the user can check that the phone is about
    /// to pair with the Mac in front of them: the fingerprint's first 6 hex digits, as two
    /// groups of 3 ("701 937").
    pub fn pair_code(&self) -> String {
        let fp = self.fingerprint();
        format!("{} {}", &fp[..3], &fp[3..6])
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn from_slice(b: &[u8]) -> Result<Self> {
        b.try_into().map(PublicKey).map_err(|_| Error::BadKey)
    }
}

/// Base64url without padding (43 characters), the form used in pairing URIs
/// and suitable for a paired-devices file.
impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&B64.encode(self.0))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.fingerprint())
    }
}

impl FromStr for PublicKey {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        let v = B64.decode(s).map_err(|_| Error::BadKey)?;
        PublicKey::from_slice(&v)
    }
}

/// A device's static key pair. The private half is wiped on drop.
pub struct Identity {
    secret: [u8; 32],
    public: PublicKey,
}

impl Identity {
    /// A fresh random key pair.
    pub fn generate() -> Self {
        let mut secret = [0u8; 32];
        random_bytes(&mut secret);
        Self::from_secret_bytes(secret)
    }

    /// Load from the 32 bytes [`Identity::to_secret_bytes`] gave. Any 32
    /// bytes are a valid X25519 private key.
    pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
        let mut dh = DefaultResolver
            .resolve_dh(&DHChoice::Curve25519)
            .expect("curve25519 is built in");
        dh.set(&secret);
        let public = PublicKey::from_slice(dh.pubkey()).expect("32-byte public key");
        Identity { secret, public }
    }

    /// Load from a slice, checking the length (for keys read from a file).
    pub fn from_secret_slice(b: &[u8]) -> Result<Self> {
        let secret: [u8; 32] = b.try_into().map_err(|_| Error::BadKey)?;
        Ok(Self::from_secret_bytes(secret))
    }

    /// The private key, to store. The caller picks the path and keeps the
    /// file private (mode 0600, app-private storage on Android).
    pub fn to_secret_bytes(&self) -> [u8; 32] {
        self.secret
    }

    pub fn public(&self) -> PublicKey {
        self.public
    }

    pub(crate) fn secret(&self) -> &[u8; 32] {
        &self.secret
    }
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Identity { secret: self.secret, public: self.public }
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identity({})", self.public.fingerprint())
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        wipe(&mut self.secret);
    }
}

pub(crate) fn wipe(b: &mut [u8]) {
    for x in b.iter_mut() {
        // SAFETY: x is a valid, aligned &mut u8; volatile keeps the store.
        unsafe { std::ptr::write_volatile(x, 0) };
    }
}

pub(crate) fn blake2s(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = DefaultResolver
        .resolve_hash(&HashChoice::Blake2s)
        .expect("blake2s is built in");
    for p in parts {
        h.input(p);
    }
    let mut out = [0u8; 32];
    h.result(&mut out);
    out
}

/// Fill `buf` from the OS random source.
pub(crate) fn random_bytes(buf: &mut [u8]) {
    DefaultResolver
        .resolve_rng()
        .expect("os rng is built in")
        .try_fill_bytes(buf)
        .expect("os rng failed");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_round_trip() {
        let a = Identity::generate();
        let b = Identity::from_secret_bytes(a.to_secret_bytes());
        assert_eq!(a.public(), b.public());
        assert_ne!(a.public(), Identity::generate().public());
        assert!(Identity::from_secret_slice(&[0; 31]).is_err());
    }

    #[test]
    fn public_key_matches_snow() {
        let kp = snow::Builder::new("Noise_IK_25519_ChaChaPoly_BLAKE2s".parse().unwrap())
            .generate_keypair()
            .unwrap();
        let id = Identity::from_secret_slice(&kp.private).unwrap();
        assert_eq!(id.public().as_bytes()[..], kp.public[..]);
    }

    #[test]
    fn public_key_text_and_fingerprint() {
        let k = Identity::generate().public();
        let s = k.to_string();
        assert_eq!(s.len(), 43);
        assert_eq!(s.parse::<PublicKey>().unwrap(), k);
        assert!("AAAA".parse::<PublicKey>().is_err());
        let fp = k.fingerprint();
        assert_eq!(fp.len(), 16);
        assert!(fp.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(fp, k.fingerprint());
        assert_eq!(k.pair_code(), format!("{} {}", &fp[..3], &fp[3..6]));
    }
}
