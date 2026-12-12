//! cds: Apple's cross-device services for Android, with the Mac as relay.

mod bonjour;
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
  devices         list paired phones
  unpair <name>   forget a paired phone (name or fingerprint from `cds devices`)
  --version       print the version

RUST_LOG=debug for more detail.";

fn main() -> ExitCode {
    init_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    let result = match args.as_slice() {
        [] => rt.block_on(run(false)),
        ["pair"] => rt.block_on(pair()),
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

async fn run(pair: bool) -> io::Result<()> {
    server::run(store::dir()?, pair).await
}

/// Asks the running daemon for a pairing code; without one, runs cds here with the
/// pairing code open.
async fn pair() -> io::Result<()> {
    let dir = store::dir()?;
    match server::request(&dir, "pair").await? {
        Some(uri) => {
            println!("{}", pair_text(&uri));
            Ok(())
        }
        None => run(true).await,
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

/// The QR code and what to do with it.
pub fn pair_text(uri: &str) -> String {
    let qr = qrcode::QrCode::new(uri.as_bytes())
        .map(|c| c.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build())
        .unwrap_or_else(|e| format!("(can't draw the QR code: {e})"));
    format!(
        "{qr}\nScan this with the Android phone's camera and open the link in cds.\n\
         The code works once, for 10 minutes. Keep cds running.\n"
    )
}

pub fn devices_text<'a>(peers: impl Iterator<Item = (&'a store::Peer, bool)>) -> String {
    let lines: Vec<String> = peers
        .map(|(p, on)| format!("{}\t{}\t{}\n", p.name, p.key.fingerprint(), if on { "connected" } else { "not connected" }))
        .collect();
    if lines.is_empty() { "No paired phones. Pair one with `cds pair`.\n".into() } else { lines.concat() }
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
