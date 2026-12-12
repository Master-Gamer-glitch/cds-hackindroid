//! Universal clipboard, the part that doesn't talk to Java.
//!
//! Mac to phone: [`receive`] reads `Clip` messages from the core and hands them to a [`Target`]
//! (on Android, the system clipboard). Images go through a file in the app's cache dir, of
//! which only the latest is kept ([`save_image`]), served by the app's ContentProvider.
//!
//! Phone to Mac: [`send`] is the one way out. Whatever reads the phone's clipboard (the app
//! while it has window focus, the tile, the notification action, the share target, or later a
//! helper that reads it in the background) hands the content to it.
//!
//! The content last sent or received is remembered (by hash), so the same content doesn't go
//! out twice in a row and a clip from the Mac isn't sent back. Clip text is never logged.

use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use cds_proto::{Clip, ClipContent, MAX_CLIP_IMAGE, Message, kind};
use tokio::sync::broadcast::error::RecvError;

use crate::core::{self, Status, Stop};

/// The Hello capability for the clipboard, on both sides.
pub const CAP: &str = "clipboard";

/// Where received images are kept, under the app's cache dir.
pub const IMAGE_DIR: &str = "clip";

/// Image types the clipboard carries, with the file extension each is stored under.
const IMAGE_TYPES: &[(&str, &str)] = &[
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
    ("image/heic", "heic"),
    ("image/heif", "heif"),
    ("image/avif", "avif"),
    ("image/bmp", "bmp"),
    ("image/tiff", "tiff"),
];

/// What became of a clip handed to [`send`], or why the phone's clipboard wasn't read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// On its way to the Mac of this name.
    Sent(String),
    /// The Mac of this name already has it: it came from there, or was just sent.
    Already(String),
    /// No session; the paired Mac's name, if paired.
    NotConnected(Option<String>),
    /// The Mac of this name doesn't share its clipboard (cds --no-clipboard).
    Off(String),
    Empty,
    /// Marked sensitive (a password, say): not sent.
    Sensitive,
    /// Neither text nor an image.
    Unsupported,
    TooBig,
    /// Reading it failed.
    Failed,
}

impl Outcome {
    /// What to tell the user.
    pub fn text(&self) -> String {
        match self {
            Outcome::Sent(mac) => format!("Sent to {mac}"),
            Outcome::Already(mac) => format!("Already on {mac}"),
            Outcome::NotConnected(Some(mac)) => format!("Not connected to {mac}"),
            Outcome::NotConnected(None) => "Not paired with a Mac. Run cds pair on the Mac.".into(),
            Outcome::Off(mac) => format!("Clipboard sharing is off on {mac}"),
            Outcome::Empty => "The clipboard is empty".into(),
            Outcome::Sensitive => "Not sent: the clipboard holds something sensitive".into(),
            Outcome::Unsupported => "cds sends text and images only".into(),
            Outcome::TooBig => format!("Not sent: images over {} MB aren't sent", MAX_CLIP_IMAGE >> 20),
            Outcome::Failed => "Couldn't read the clipboard".into(),
        }
    }
}

/// What a received clip is put on.
pub trait Target: Send + Sync + 'static {
    fn set_text(&self, id: u64, text: &str) -> Result<(), String>;
    /// `data` is a supported image (see [`image_ext`]) of at most [`MAX_CLIP_IMAGE`] bytes.
    fn set_image(&self, id: u64, mime: &str, data: Vec<u8>) -> Result<(), String>;
}

/// Called once an image has been sent or put on the clipboard, to hand the freed memory back
/// to the system (set by the platform; the allocator otherwise keeps it cached).
static RELEASE: OnceLock<fn()> = OnceLock::new();

pub fn set_release(release: fn()) {
    let _ = RELEASE.set(release);
}

fn release() {
    if let Some(release) = RELEASE.get() {
        release();
    }
}

/// Hash of the content last sent or received.
static LAST: Mutex<Option<u64>> = Mutex::new(None);

fn last() -> std::sync::MutexGuard<'static, Option<u64>> {
    LAST.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sends `content` to the Mac unless it is the content last sent or received. Returns at once;
/// the message goes out on the core thread.
pub fn send(content: ClipContent) -> Outcome {
    match &content {
        ClipContent::Text(t) if t.is_empty() => return Outcome::Empty,
        ClipContent::Image { data, .. } if data.is_empty() => return Outcome::Empty,
        ClipContent::Image { data, .. } if data.len() > MAX_CLIP_IMAGE => return Outcome::TooBig,
        ClipContent::Other(_) => return Outcome::Unsupported,
        _ => {}
    }
    let Some(session) = core::session() else {
        return Outcome::NotConnected(match core::status() {
            Status::NotPaired => None,
            Status::Waiting(mac) | Status::Connected(mac) => Some(mac),
        });
    };
    if !session.clipboard {
        log::info!("clip: {} doesn't share its clipboard; not sent", session.mac);
        return Outcome::Off(session.mac);
    }
    let hash = fingerprint(&content);
    {
        let mut last = last();
        if *last == Some(hash) {
            log::info!("clip: {} already on {}", describe(&content), session.mac);
            return Outcome::Already(session.mac);
        }
        *last = Some(hash);
    }
    let id = new_id();
    log::info!("clip: sending {} to {} (id {id:016x})", describe(&content), session.mac);
    let mac = session.mac.clone();
    let image = matches!(content, ClipContent::Image { .. });
    drop(core::spawn(async move {
        let message = Message::Clip(Clip { id, content });
        let sent = session.sender.send(&message).await;
        drop(message);
        if image {
            release();
        }
        if let Err(e) = sent {
            log::warn!("clip: sending to {} failed: {e}", session.mac);
            // Let the user try again.
            let mut last = last();
            if *last == Some(hash) {
                *last = None;
            }
        }
    }));
    Outcome::Sent(mac)
}

/// How long [`send_soon`] waits for the Mac to connect.
pub const CONNECT_WAIT: Duration = Duration::from_secs(5);

/// [`send`], but if the paired Mac isn't connected yet (the process may have just started),
/// waits up to [`CONNECT_WAIT`] for it first. `done` gets the outcome on the core thread.
pub fn send_soon(content: ClipContent, done: impl FnOnce(Outcome) + Send + 'static) {
    drop(core::spawn(async move {
        if core::session().is_none() && core::status() != Status::NotPaired {
            let mut session = core::watch_session();
            let _ = tokio::time::timeout(CONNECT_WAIT, session.wait_for(Option::is_some)).await;
        }
        done(send(content));
    }));
}

/// The outcome for a clip that came from the Mac: the Mac already has it.
pub fn already() -> Outcome {
    match core::status() {
        Status::NotPaired => Outcome::NotConnected(None),
        Status::Waiting(mac) | Status::Connected(mac) => Outcome::Already(mac),
    }
}

/// Puts each clip from the Mac on `target` until `stop`.
pub async fn receive<T: Target>(target: T, mut stop: Stop) {
    let mut incoming = core::incoming();
    loop {
        let envelope = tokio::select! {
            biased;
            _ = stop.wait() => break,
            r = incoming.recv() => match r {
                Ok(e) => e,
                Err(RecvError::Lagged(n)) => {
                    log::warn!("clip: missed {n} messages from the Mac");
                    continue;
                }
                Err(RecvError::Closed) => break,
            },
        };
        if envelope.kind != kind::CLIP {
            continue;
        }
        let clip = match Message::decode(&envelope) {
            Ok(Some(Message::Clip(clip))) => clip,
            Ok(_) => continue,
            Err(e) => {
                log::warn!("clip: bad clip from the Mac: {e}");
                continue;
            }
        };
        // An image would otherwise be held twice while it is written out.
        drop(envelope);
        apply(&target, clip);
    }
}

/// Puts one clip from the Mac on `target`.
pub fn apply<T: Target>(target: &T, clip: Clip) {
    let Clip { id, content } = clip;
    let what = describe(&content);
    // Remembered even if setting it fails: the Mac has it either way.
    *last() = Some(fingerprint(&content));
    let set = match content {
        ClipContent::Text(text) if !text.is_empty() => target.set_text(id, &text),
        ClipContent::Image { mime, data } if image_ext(&mime).is_some() && data.len() <= MAX_CLIP_IMAGE => {
            let set = target.set_image(id, &mime, data);
            release();
            set
        }
        _ => {
            log::info!("clip: ignoring {what} from the Mac (id {id:016x})");
            return;
        }
    };
    match set {
        Ok(()) => log::info!("clip: {what} from the Mac on the clipboard (id {id:016x})"),
        Err(e) => log::error!("clip: putting {what} on the clipboard: {e}"),
    }
}

/// A short description for logs: the kind and size, never the text.
pub fn describe(content: &ClipContent) -> String {
    match content {
        ClipContent::Text(t) => format!("text ({} bytes)", t.len()),
        ClipContent::Image { mime, data } => format!("{mime} ({} bytes)", data.len()),
        ClipContent::Other(n) => format!("content of type {n}"),
    }
}

fn fingerprint(content: &ClipContent) -> u64 {
    // Fixed keys, so equal content always hashes equal.
    let mut h = DefaultHasher::new();
    match content {
        ClipContent::Text(t) => (1u8, t).hash(&mut h),
        ClipContent::Image { mime, data } => (2u8, mime, data).hash(&mut h),
        ClipContent::Other(n) => (3u8, n).hash(&mut h),
    }
    h.finish()
}

/// A random id for a new clip (never 0).
pub fn new_id() -> u64 {
    // RandomState is seeded from the OS once per thread and changes with every instance.
    let mut h = RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos());
    h.finish().max(1)
}

/// The file extension a supported image type is stored under.
pub fn image_ext(mime: &str) -> Option<&'static str> {
    let mime = mime.split(';').next().unwrap_or_default().trim();
    IMAGE_TYPES.iter().find(|(m, _)| m.eq_ignore_ascii_case(mime)).map(|&(_, e)| e)
}

/// The image type of a stored image's file name.
pub fn image_mime(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1;
    IMAGE_TYPES.iter().find(|(_, e)| *e == ext).map(|&(m, _)| m)
}

/// The image type `data` starts like, for images that come with a vague one (`image/*`).
pub fn sniff_image(data: &[u8]) -> Option<&'static str> {
    let at = |o: usize, magic: &[u8]| data.get(o..o + magic.len()) == Some(magic);
    Some(if at(0, b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if at(0, b"\xff\xd8\xff") {
        "image/jpeg"
    } else if at(0, b"GIF8") {
        "image/gif"
    } else if at(0, b"RIFF") && at(8, b"WEBP") {
        "image/webp"
    } else if at(0, b"BM") {
        "image/bmp"
    } else if at(0, b"II*\0") || at(0, b"MM\0*") {
        "image/tiff"
    } else if at(4, b"ftypavif") {
        "image/avif"
    } else if at(4, b"ftypheic") || at(4, b"ftypheix") {
        "image/heic"
    } else if at(4, b"ftypmif1") || at(4, b"ftypmsf1") {
        "image/heif"
    } else {
        return None;
    })
}

/// Stores a received image as the only file in `<cache>/clip` and returns its file name
/// (`<id>.<ext>`, so each clip gets a URI of its own).
pub fn save_image(cache: &Path, id: u64, mime: &str, data: &[u8]) -> io::Result<String> {
    let ext = image_ext(mime).ok_or_else(|| io::Error::other(format!("unsupported image type {mime}")))?;
    let dir = cache.join(IMAGE_DIR);
    std::fs::create_dir_all(&dir)?;
    let name = format!("{id:016x}.{ext}");
    let tmp = dir.join(".partial");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, dir.join(&name))?;
    for entry in std::fs::read_dir(&dir)?.flatten() {
        if entry.file_name() != name.as_str() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(name)
}

/// The stored image named `name`, if `name` is one [`save_image`] could have written and it is
/// there. Anything else (other paths included) is refused.
pub fn image_path(cache: &Path, name: &str) -> Option<PathBuf> {
    let (stem, _) = name.split_once('.')?;
    if stem.len() != 16 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) || image_mime(name).is_none() {
        return None;
    }
    let path = cache.join(IMAGE_DIR).join(name);
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> ClipContent {
        ClipContent::Text(s.into())
    }

    #[test]
    fn outcome_texts() {
        assert_eq!(Outcome::Sent("Studio".into()).text(), "Sent to Studio");
        assert_eq!(Outcome::NotConnected(Some("Studio".into())).text(), "Not connected to Studio");
        assert_eq!(Outcome::TooBig.text(), "Not sent: images over 16 MB aren't sent");
        assert_eq!(Outcome::Off("Studio".into()).text(), "Clipboard sharing is off on Studio");
    }

    #[test]
    fn nothing_to_send_is_not_sent() {
        assert_eq!(send(text("")), Outcome::Empty);
        assert_eq!(send(ClipContent::Other(9)), Outcome::Unsupported);
        let big = ClipContent::Image { mime: "image/png".into(), data: vec![0; MAX_CLIP_IMAGE + 1] };
        assert_eq!(send(big), Outcome::TooBig);
        // No session in tests.
        assert!(matches!(send(text("hello")), Outcome::NotConnected(_)));
    }

    struct Seen(Mutex<Vec<String>>);

    impl Target for &'static Seen {
        fn set_text(&self, id: u64, text: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("{id} {text}"));
            Ok(())
        }
        fn set_image(&self, id: u64, mime: &str, data: Vec<u8>) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("{id} {mime} {}", data.len()));
            Ok(())
        }
    }

    #[test]
    fn received_clips_reach_the_target_and_are_remembered() {
        let seen: &'static Seen = Box::leak(Box::new(Seen(Mutex::new(Vec::new()))));
        apply(&seen, Clip { id: 7, content: text("from the Mac") });
        assert_eq!(*last(), Some(fingerprint(&text("from the Mac"))));
        let png = ClipContent::Image { mime: "image/png".into(), data: vec![1, 2, 3] };
        apply(&seen, Clip { id: 8, content: png });
        apply(&seen, Clip { id: 9, content: ClipContent::Image { mime: "text/html".into(), data: vec![1] } });
        apply(&seen, Clip { id: 10, content: ClipContent::Other(5) });
        assert_eq!(*seen.0.lock().unwrap(), ["7 from the Mac", "8 image/png 3"]);
    }

    #[test]
    fn image_types() {
        assert_eq!(image_ext("image/PNG"), Some("png"));
        assert_eq!(image_ext("image/jpeg; q=1"), Some("jpg"));
        assert_eq!(image_ext("image/x-unknown"), None);
        assert_eq!(image_mime("0123456789abcdef.jpg"), Some("image/jpeg"));
        assert_eq!(image_mime("x.exe"), None);
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"\0\0\0\x18ftypheic"), Some("image/heic"));
        assert_eq!(sniff_image(b"hello"), None);
    }

    #[test]
    fn only_the_latest_image_is_kept() {
        let cache = std::env::temp_dir().join(format!("cds-clip-test-{}", std::process::id()));
        let a = save_image(&cache, 1, "image/png", b"one").unwrap();
        assert_eq!(a, "0000000000000001.png");
        let b = save_image(&cache, 0xabc, "image/jpeg", b"two").unwrap();
        assert!(image_path(&cache, &a).is_none());
        let path = image_path(&cache, &b).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(cache.join(IMAGE_DIR)).unwrap().count(), 1);
        assert!(save_image(&cache, 2, "image/x-foo", b"x").is_err());
        for bad in ["../0000000000000abc.jpg", "0000000000000abc.jpg/..", ".partial", "abc.jpg"] {
            assert!(image_path(&cache, bad).is_none(), "{bad}");
        }
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn ids_differ() {
        let (a, b) = (new_id(), new_id());
        assert!(a != 0 && b != 0 && a != b);
    }
}
