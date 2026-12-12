//! APK Signature Scheme v2 with ECDSA P-256 / SHA-256, enough for Android 7+ (v1 JAR signing
//! is only needed below API 24, v3 only for key rotation), plus the debug key and its
//! self-signed certificate.

use std::path::{Path, PathBuf};

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::Generate;
use p256::pkcs8::der::pem::{self, LineEnding};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey};
use sha2::{Digest, Sha256};

const V2_BLOCK_ID: u32 = 0x7109_871a;
const ECDSA_SHA256: u32 = 0x0201;
const CHUNK: usize = 1 << 20;

pub struct Key {
    key: SigningKey,
    /// DER X.509 certificate for `key`.
    cert: Vec<u8>,
}

impl Key {
    /// CDS_APK_KEY (PKCS#8 PEM) and CDS_APK_CERT (X.509 PEM) when both are set, else the debug
    /// key in ~/.config/cds, created on first use.
    pub fn load() -> Result<(Key, String), String> {
        match (std::env::var_os("CDS_APK_KEY"), std::env::var_os("CDS_APK_CERT")) {
            (Some(k), Some(c)) => {
                let (k, c) = (PathBuf::from(k), PathBuf::from(c));
                let key = Key::read(&k, &c)?;
                Ok((key, format!("{} ({})", k.display(), c.display())))
            }
            (None, None) => {
                let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
                let dir = Path::new(&home).join(".config/cds");
                let (k, c) = (dir.join("debug-apk.key"), dir.join("debug-apk.crt"));
                if !k.exists() {
                    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                    Key::generate("cds debug").save(&k, &c)?;
                }
                Ok((Key::read(&k, &c)?, format!("debug key {}", k.display())))
            }
            _ => Err("set both CDS_APK_KEY and CDS_APK_CERT, or neither".into()),
        }
    }

    pub fn generate(name: &str) -> Key {
        let key = SigningKey::generate();
        let cert = self_signed_cert(&key, name);
        Key { key, cert }
    }

    fn read(key_path: &Path, cert_path: &Path) -> Result<Key, String> {
        let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
        let key = SigningKey::from_pkcs8_pem(&read(key_path)?)
            .map_err(|e| format!("{}: not a PKCS#8 EC P-256 named-curve key ({e})", key_path.display()))?;
        let cert_pem = read(cert_path)?;
        let decoded = pem::decode_vec(cert_pem.as_bytes());
        let (label, cert) = decoded.map_err(|e| format!("{}: {e}", cert_path.display()))?;
        if label != "CERTIFICATE" {
            return Err(format!("{}: expected a CERTIFICATE, found {label}", cert_path.display()));
        }
        let key = Key { key, cert };
        // The certificate must carry this key's public key, or Android rejects the signature.
        if !key.cert.windows(key.public_key().len()).any(|w| w == key.public_key()) {
            return Err(format!("{} does not match {}", cert_path.display(), key_path.display()));
        }
        Ok(key)
    }

    pub fn save(&self, key_path: &Path, cert_path: &Path) -> Result<(), String> {
        let key = self.key.to_pkcs8_pem(LineEnding::LF).map_err(|e| e.to_string())?;
        let cert = pem::encode_string("CERTIFICATE", LineEnding::LF, &self.cert).map_err(|e| e.to_string())?;
        write_private(key_path, key.as_bytes())?;
        std::fs::write(cert_path, cert).map_err(|e| format!("{}: {e}", cert_path.display()))
    }

    /// SubjectPublicKeyInfo, DER.
    fn public_key(&self) -> Vec<u8> {
        self.key.verifying_key().to_public_key_der().expect("P-256 public key encodes").into_vec()
    }

    fn sign(&self, data: &[u8]) -> Vec<u8> {
        let sig: Signature = self.key.sign(data);
        sig.to_der().to_bytes().into()
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(data).map_err(|e| format!("{}: {e}", path.display()))
}

// DER, just what a certificate needs.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    match n {
        0..0x80 => out.push(n as u8),
        0x80..0x100 => out.extend([0x81, n as u8]),
        _ => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend(content);
    out
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    der(0x30, &parts.concat())
}

/// UTCTime until 2049, GeneralizedTime after, as RFC 5280 asks.
fn der_time(unix: u64) -> Vec<u8> {
    let days = (unix / 86400) as i64;
    let secs = unix % 86400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let hms = format!("{:02}{:02}{:02}Z", secs / 3600, secs / 60 % 60, secs % 60);
    if y < 2050 {
        der(0x17, format!("{:02}{m:02}{d:02}{hms}", y % 100).as_bytes())
    } else {
        der(0x18, format!("{y:04}{m:02}{d:02}{hms}").as_bytes())
    }
}

/// A positive serial derived from the key, so it is unique per key.
/// The first byte is forced into 0x01..0x7f so the DER INTEGER encoding is minimal.
fn serial_from_spki(spki: &[u8]) -> Vec<u8> {
    let mut serial = Sha256::digest(spki)[..16].to_vec();
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    serial
}

/// A self-signed X.509 v3 certificate for `key`, valid for 30 years.
fn self_signed_cert(key: &SigningKey, common_name: &str) -> Vec<u8> {
    let ecdsa_with_sha256 = seq(&[&der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
    let cn = der(0x06, &[0x55, 0x04, 0x03]);
    let name = seq(&[&der(0x31, &seq(&[&cn, &der(0x0c, common_name.as_bytes())]))]);
    let spki = key.verifying_key().to_public_key_der().expect("P-256 public key encodes").into_vec();
    let serial = serial_from_spki(&spki);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let validity = seq(&[&der_time(now - now % 86400), &der_time(now + 30 * 365 * 86400)]);
    let version = der(0xa0, &der(0x02, &[2]));
    let tbs = seq(&[&version, &der(0x02, &serial), &ecdsa_with_sha256, &name, &validity, &name, &spki]);
    let sig: Signature = key.sign(&tbs);
    let mut bits = vec![0];
    bits.extend(sig.to_der().as_bytes());
    seq(&[&tbs, &ecdsa_with_sha256, &der(0x03, &bits)])
}

/// A u32 length then the bytes, as the signing block nests everything.
fn lp(data: &[u8]) -> Vec<u8> {
    let mut out = (data.len() as u32).to_le_bytes().to_vec();
    out.extend(data);
    out
}

/// The v2 content digest: SHA-256 over 1 MiB chunks of each section, then over the chunk
/// digests.
fn content_digest(sections: &[&[u8]]) -> Vec<u8> {
    let chunks: Vec<&[u8]> = sections.iter().flat_map(|s| s.chunks(CHUNK)).collect();
    let mut top = Sha256::new();
    top.update([0x5a]);
    top.update((chunks.len() as u32).to_le_bytes());
    for c in chunks {
        let mut h = Sha256::new();
        h.update([0xa5]);
        h.update((c.len() as u32).to_le_bytes());
        h.update(c);
        top.update(h.finalize());
    }
    top.finalize().to_vec()
}

/// Signs a zip given as its three parts (see `zip::Zip::finish`) and returns the APK.
pub fn sign(entries: &[u8], central: &[u8], eocd: &[u8], key: &Key) -> Vec<u8> {
    // The EOCD as hashed points at the signing block, which starts where the central
    // directory starts in the unsigned zip: it is hashed unchanged.
    let digest = content_digest(&[entries, central, eocd]);
    let digests = lp(&[&ECDSA_SHA256.to_le_bytes()[..], &lp(&digest)].concat());
    let signed_data = [lp(&digests), lp(&lp(&key.cert)), lp(&[])].concat();
    let signature = lp(&[&ECDSA_SHA256.to_le_bytes()[..], &lp(&key.sign(&signed_data))].concat());
    let signer = [lp(&signed_data), lp(&signature), lp(&key.public_key())].concat();
    let value = lp(&lp(&signer));

    let mut pair = ((4 + value.len()) as u64).to_le_bytes().to_vec();
    pair.extend(V2_BLOCK_ID.to_le_bytes());
    pair.extend(&value);
    let size = (pair.len() + 8 + 16) as u64; // pairs, the second size, the magic
    let mut block = size.to_le_bytes().to_vec();
    block.extend(&pair);
    block.extend(size.to_le_bytes());
    block.extend(b"APK Sig Block 42");

    let mut eocd = eocd.to_vec();
    let cd_offset = (entries.len() + block.len()) as u32;
    eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
    [entries, &block, central, &eocd].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(der_time(0), der(0x17, b"700101000000Z"));
        assert_eq!(der_time(1_797_000_000), der(0x17, b"261211144000Z"));
        assert_eq!(der_time(2_556_144_000), der(0x18, b"20510101000000Z"));
    }

    #[test]
    fn key_roundtrip() {
        let dir = std::env::temp_dir().join(format!("xtask-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (k, c) = (dir.join("k.pem"), dir.join("c.pem"));
        let key = Key::generate("test");
        key.save(&k, &c).unwrap();
        let back = Key::read(&k, &c).unwrap();
        assert_eq!(back.cert, key.cert);
        assert_eq!(back.public_key(), key.public_key());
        // A certificate for another key is refused.
        Key::generate("other").save(&dir.join("k2.pem"), &c).unwrap();
        assert!(Key::read(&k, &c).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn serial_der_integer_is_minimal() {
        // Many distinct inputs to exercise the serial derivation.
        for i in 0u32..1024 {
            let mut spki = vec![0u8; 64];
            spki[..4].copy_from_slice(&i.to_le_bytes());
            spki[4..8].copy_from_slice(&(i.wrapping_mul(0x9e37_79b9)).to_le_bytes());
            spki[8..12].copy_from_slice(&(i ^ 0xa5a5_5a5a).to_le_bytes());
            let serial = serial_from_spki(&spki);
            assert_eq!(serial.len(), 16);
            assert!(serial[0] != 0, "serial first byte must be nonzero (i={i})");
            assert!(serial[0] < 0x80, "serial must be positive (i={i})");
            // The DER INTEGER encoding must be minimal: 02 10 <serial> with no leading 0x00.
            let enc = der(0x02, &serial);
            assert_eq!(enc[0], 0x02);
            assert_eq!(enc[1], 0x10);
            assert_eq!(enc[2], serial[0]);
        }
    }
}
