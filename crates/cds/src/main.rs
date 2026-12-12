//! cds: Apple's cross-device services for Android, with the Mac as relay.

mod bonjour;
mod clipboard;
mod notify;
mod server;
mod store;
mod system;

use std::io;
use std::process::ExitCode;

use log::{LevelFilter, Log, Metadata, Record};

const USAGE: &str = "\
usage: cds [command]

  (none)          run cds (keep it running)
  pair            show a QR code to pair a phone; scan it with the phone's camera
  pair --link     also print the pairing link as text, to copy to the phone (cds reads
                  it from the clipboard when opened) or for testing
  devices         list paired phones
  unpair <name>   forget a paired phone (name or fingerprint from `cds devices`)
  --version       print the version

  --no-clipboard  don't share the clipboard with phones (with no command, or with pair
                  when it starts cds)

RUST_LOG=debug for more detail.";

fn main() -> ExitCode {
    init_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let share_clipboard = !args.iter().any(|a| a == "--no-clipboard");
    let args: Vec<&str> = args.iter().map(String::as_str).filter(|a| *a != "--no-clipboard").collect();
    if matches!(args.as_slice(), [] | ["pair", ..]) && share_clipboard {
        restart_without_malloc_cache();
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    let result = match args.as_slice() {
        [] => rt.block_on(run(None, share_clipboard)),
        ["pair"] => rt.block_on(pair(PairShow::Qr, share_clipboard)),
        ["pair", "--link"] => rt.block_on(pair(PairShow::QrAndLink, share_clipboard)),
        ["devices"] => rt.block_on(devices()),
        ["unpair", which @ ..] if !which.is_empty() => rt.block_on(unpair(&which.join(" "))),
        ["--version" | "-V"] => {
            println!("cds {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["--help" | "-h" | "help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cds: {e}");
            ExitCode::FAILURE
        }
    }
}

/// How `cds pair` shows the pairing code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairShow {
    Qr,
    /// The QR code and the link as text.
    QrAndLink,
}

async fn run(pair: Option<PairShow>, share_clipboard: bool) -> io::Result<()> {
    server::run(store::dir()?, pair, share_clipboard).await
}

/// Asks the running daemon for a pairing code; without one, runs cds here with the
/// pairing code open.
async fn pair(show: PairShow, share_clipboard: bool) -> io::Result<()> {
    let dir = store::dir()?;
    match server::request(&dir, "pair").await? {
        Some(uri) => {
            println!("{}", pair_text(&uri, show));
            Ok(())
        }
        None => run(Some(show), share_clipboard).await,
    }
}

async fn devices() -> io::Result<()> {
    let dir = store::dir()?;
    let text = match server::request(&dir, "devices").await? {
        Some(text) => text,
        None => devices_text(store::peers(&dir)?.iter().map(|p| (p, false))),
    };
    print!("{text}");
    Ok(())
}

async fn unpair(which: &str) -> io::Result<()> {
    let dir = store::dir()?;
    if let Some(reply) = server::request(&dir, &format!("unpair {which}")).await? {
        println!("{reply}");
        return Ok(());
    }
    let mut peers = store::peers(&dir)?;
    let before = peers.len();
    peers.retain(|p| p.name != which && p.key.fingerprint() != which);
    if peers.len() == before {
        return Err(io::Error::other(format!("no paired phone is called {which:?}")));
    }
    store::save_peers(&dir, &peers)?;
    println!("Unpaired {which}.");
    Ok(())
}

/// The QR code (and with [`PairShow::QrAndLink`] the link) and what to do with it.
pub fn pair_text(uri: &str, show: PairShow) -> String {
    let qr = qrcode::QrCode::new(uri.as_bytes())
        .map(|c| c.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build())
        .unwrap_or_else(|e| format!("(can't draw the QR code: {e})"));
    let link = match show {
        PairShow::Qr => String::new(),
        PairShow::QrAndLink => format!(
            "\n{uri}\n\nOr copy this link to the phone and open cds: it takes the link from the clipboard.\n"
        ),
    };
    // The phone asks before it pairs and shows this code: the user checks they match.
    let check = match cds_proto::parse_pair_uri(uri) {
        Ok(p) => format!("Check the phone shows {} before you tap Pair.\n", p.key.pair_code()),
        Err(_) => String::new(),
    };
    format!(
        "{qr}{link}\nScan this with the Android phone's camera and open the link in cds.\n\
         {check}The code works once, for 10 minutes. Keep cds running.\n"
    )
}

pub fn devices_text<'a>(peers: impl Iterator<Item = (&'a store::Peer, bool)>) -> String {
    let lines: Vec<String> = peers
        .map(|(p, on)| format!("{}\t{}\t{}\n", p.name, p.key.fingerprint(), if on { "connected" } else { "not connected" }))
        .collect();
    if lines.is_empty() { "No paired phones. Pair one with `cds pair`.\n".into() } else { lines.concat() }
}

/// macOS malloc keeps freed big blocks for reuse, so one big image copied would keep
/// the daemon at its size until it exits. `MallocLargeCache=0` turns that off; malloc
/// reads it at launch, so the daemon starts itself again once with it set (same pid).
fn restart_without_malloc_cache() {
    use std::os::unix::process::CommandExt;
    if std::env::var_os("MallocLargeCache").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let err = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env("MallocLargeCache", "0")
        .exec();
    log::debug!("can't restart with MallocLargeCache=0: {err}");
}

/// Logs to stderr: `RUST_LOG` = error, warn, info (default), debug or trace.
fn init_log() {
    struct Stderr;
    impl Log for Stderr {
        fn enabled(&self, m: &Metadata) -> bool {
            m.level() <= log::max_level() && m.target().starts_with("cds")
        }
        fn log(&self, r: &Record) {
            if self.enabled(r.metadata()) {
                eprintln!("{:5} {}", r.level(), r.args());
            }
        }
        fn flush(&self) {}
    }
    let level = std::env::var("RUST_LOG").ok().and_then(|v| v.parse().ok()).unwrap_or(LevelFilter::Info);
    log::set_max_level(level);
    let _ = log::set_logger(&Stderr);
}
