//! What cds keeps on disk, in `~/Library/Application Support/cds`:
//! `identity.key` (this Mac's Noise secret key, 0600) and `peers.tsv` (paired phones:
//! base64url public key, tab, name). The daemon also keeps `ctl.sock` (its control socket)
//! and `ctl.lock` (locked while it runs) there.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cds_proto::{Identity, PublicKey};

pub fn dir() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?;
    let dir = PathBuf::from(home).join("Library/Application Support/cds");
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Loads this Mac's identity, creating it on first run.
pub fn identity(dir: &Path) -> io::Result<Identity> {
    let path = dir.join("identity.key");
    match fs::read(&path) {
        Ok(bytes) => Identity::from_secret_slice(&bytes)
            .map_err(|e| io::Error::other(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let id = Identity::generate();
            replace_private(dir, "identity.key", &id.to_secret_bytes())?;
            Ok(id)
        }
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub key: PublicKey,
    pub name: String,
}

pub fn peers(dir: &Path) -> io::Result<Vec<Peer>> {
    match fs::read_to_string(dir.join("peers.tsv")) {
        Ok(text) => Ok(parse_peers(&text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub fn save_peers(dir: &Path, peers: &[Peer]) -> io::Result<()> {
    replace_private(dir, "peers.tsv", format_peers(peers).as_bytes())
}

fn parse_peers(text: &str) -> Vec<Peer> {
    text.lines()
        .filter_map(|line| {
            let (key, name) = line.split_once('\t')?;
            Some(Peer { key: key.parse().ok()?, name: name.to_string() })
        })
        .collect()
}

fn format_peers(peers: &[Peer]) -> String {
    peers.iter().map(|p| format!("{}\t{}\n", p.key, clean(&p.name))).collect()
}

/// Names come from the phone: keep them on one line.
fn clean(name: &str) -> String {
    name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Writes `name` in `dir` through a temporary file and a rename, so a crash or a full disk
/// leaves the old file or the new one, never a torn one.
fn replace_private(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    write_private(&tmp, bytes)?;
    fs::rename(tmp, dir.join(name))
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_round_trip_and_skip_bad_lines() {
        let a = Peer { key: Identity::generate().public(), name: "Galaxy\tTab\n".into() };
        let text = format!("{}garbage\nnot-a-key\tx\n", format_peers(std::slice::from_ref(&a)));
        let back = parse_peers(&text);
        assert_eq!(back, vec![Peer { key: a.key, name: "Galaxy Tab ".into() }]);
    }

    #[test]
    fn identity_is_created_once() {
        let dir = std::env::temp_dir().join(format!("cds-store-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let a = identity(&dir).unwrap();
        let b = identity(&dir).unwrap();
        assert_eq!(a.public(), b.public());
        let mode = fs::metadata(dir.join("identity.key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!dir.join("identity.key.tmp").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
