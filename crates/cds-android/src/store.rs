//! What the app keeps in its private files dir: `identity.key` (this phone's Noise secret key)
//! and `peer` (the paired Mac: its key, name and addresses). One Mac per phone for now.

use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;

use cds_proto::{Identity, MAX_ADDRS, MAX_NAME_LEN, PublicKey};

pub const IDENTITY_FILE: &str = "identity.key";
/// Exists once a Mac is paired.
pub const PEER_FILE: &str = "peer";

/// The paired Mac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mac {
    pub key: PublicKey,
    /// The name from the Mac's Hello.
    pub name: String,
    /// Where it was last seen, best first.
    pub addrs: Vec<SocketAddr>,
}

/// Loads this phone's identity, creating it on first use.
pub fn identity(dir: &Path) -> io::Result<Identity> {
    let path = dir.join(IDENTITY_FILE);
    match fs::read(&path) {
        Ok(bytes) => Identity::from_secret_slice(&bytes)
            .map_err(|e| io::Error::other(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let id = Identity::generate();
            write_atomic(dir, IDENTITY_FILE, &id.to_secret_bytes())?;
            Ok(id)
        }
        Err(e) => Err(e),
    }
}

/// The paired Mac, if there is one and its file reads.
pub fn load_mac(dir: &Path) -> Option<Mac> {
    match fs::read_to_string(dir.join(PEER_FILE)) {
        Ok(text) => {
            let mac = parse_mac(&text);
            if mac.is_none() {
                log::warn!("store: the paired Mac's file is damaged");
            }
            mac
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            log::error!("store: reading the paired Mac: {e}");
            None
        }
    }
}

/// Stores `mac` as the paired Mac, replacing any earlier one.
pub fn save_mac(dir: &Path, mac: &Mac) -> io::Result<()> {
    write_atomic(dir, PEER_FILE, format_mac(mac).as_bytes())
}

/// A name from the Mac's Hello, made safe to store and show: no control characters, at most
/// [`MAX_NAME_LEN`] bytes. `None` if nothing is left.
pub fn clean_name(name: &str) -> Option<String> {
    let mut out = String::new();
    for c in name.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME_LEN {
            break;
        }
        out.push(c);
    }
    let out = out.trim().to_string();
    (!out.is_empty()).then_some(out)
}

fn format_mac(mac: &Mac) -> String {
    let mut s = format!("key {}\nname {}\n", mac.key, clean_name(&mac.name).unwrap_or_else(|| "Mac".into()));
    for a in mac.addrs.iter().take(MAX_ADDRS) {
        s.push_str(&format!("addr {a}\n"));
    }
    s
}

fn parse_mac(text: &str) -> Option<Mac> {
    let (mut key, mut name, mut addrs) = (None, None, Vec::new());
    for line in text.lines() {
        match line.split_once(' ') {
            Some(("key", v)) => key = v.parse().ok(),
            Some(("name", v)) => name = clean_name(v),
            Some(("addr", v)) => addrs.extend(v.parse::<SocketAddr>().ok()),
            _ => {}
        }
    }
    Some(Mac { key: key?, name: name?, addrs })
}

/// Writes `name` in `dir` through a temporary file and a rename, so a crash leaves the old
/// file or the new one. The files dir is private to the app.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let mut f = fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(tmp, dir.join(name))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A fresh empty dir under the system temp dir.
    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cds-android-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mac_round_trip() {
        let dir = temp_dir("store");
        assert_eq!(load_mac(&dir), None);
        let mac = Mac {
            key: Identity::generate().public(),
            name: "Ana’s\nMacBook".into(),
            addrs: vec!["192.168.1.2:47843".parse().unwrap(), "[2001:db8::1]:47843".parse().unwrap()],
        };
        save_mac(&dir, &mac).unwrap();
        assert_eq!(load_mac(&dir), Some(Mac { name: "Ana’sMacBook".into(), ..mac.clone() }));
        std::fs::write(dir.join(PEER_FILE), "name x\n").unwrap();
        assert_eq!(load_mac(&dir), None);
        let a = identity(&dir).unwrap();
        assert_eq!(identity(&dir).unwrap().public(), a.public());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name(" Studio\t"), Some("Studio".into()));
        assert_eq!(clean_name("\n"), None);
        let long = "é".repeat(40);
        assert_eq!(clean_name(&long).unwrap().len(), 62);
    }
}
