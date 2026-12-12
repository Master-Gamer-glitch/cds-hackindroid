//! The process-wide Rust core: one `cds-core` thread running a tokio current-thread runtime.
//!
//! Whichever Android component runs first (the activity, `CdsService.onCreate`,
//! `BootReceiver.onReceive`) calls [`start`]; later calls return the same core. The thread
//! lives as long as the process and costs nothing while idle (a parked thread, no timers).
//!
//! Long-running work (the link to the Mac) is owned by the foreground service: it calls
//! [`start_work`] when it is created and [`stop_work`] when it is destroyed, so the work stops
//! cleanly while the runtime stays up for the next start.
//!
//! The rest of the app talks to the link through the core: [`send_event`] (pairing links,
//! network changes) goes in, [`session`] and [`incoming`] give later features a way to send
//! messages to the Mac and to receive its messages.

use std::future::Future;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use cds_proto::{Envelope, Sender};
use tokio::runtime::{Builder, Handle};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;

use crate::store;

/// Messages from the Mac that subscribers have not read yet, per subscriber.
const INCOMING_BACKLOG: usize = 16;

/// How long stopped work gets to wind down before it is aborted.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What the foreground notification shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    NotPaired,
    /// Paired with the Mac of this name, but not connected to it right now.
    Waiting(String),
    /// Connected to the Mac with this name.
    Connected(String),
}

impl Status {
    /// The notification's text. The system shows the app name ("cds") above it.
    pub fn text(&self) -> String {
        match self {
            Status::NotPaired => "Not paired".into(),
            Status::Waiting(mac) => format!("Waiting for {mac}"),
            Status::Connected(mac) => format!("Connected to {mac}"),
        }
    }
}

/// What the link to the Mac is told from outside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A `cds://pair?...` link arrived (opened, or found on the clipboard).
    Pair(String),
    /// The default network came up (or changed): retry the Mac now.
    NetworkAvailable,
    /// The default network went away.
    NetworkLost,
}

/// The live session with the Mac.
#[derive(Clone)]
pub struct Session {
    /// The Mac's name.
    pub mac: String,
    /// Sends messages to the Mac; fails once the session has ended.
    pub sender: Sender,
    /// The Mac shares its clipboard (its Hello lists [`crate::clip::CAP`]); it doesn't with
    /// `cds --no-clipboard`.
    pub clipboard: bool,
}

pub struct Core {
    handle: Handle,
    status: watch::Sender<Status>,
    work: Mutex<Option<Work>>,
    events: mpsc::UnboundedSender<Event>,
    /// The link's inbox; whoever runs the link holds the lock.
    inbox: tokio::sync::Mutex<mpsc::UnboundedReceiver<Event>>,
    session: watch::Sender<Option<Session>>,
    incoming: broadcast::Sender<Envelope>,
}

struct Work {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// Handed to the work future; resolves once [`stop_work`] is called.
#[derive(Clone)]
pub struct Stop(watch::Receiver<bool>);

impl Stop {
    /// A stop signal: send `true` on the returned sender (or drop it) to stop.
    pub fn channel() -> (watch::Sender<bool>, Stop) {
        let (tx, rx) = watch::channel(false);
        (tx, Stop(rx))
    }

    pub async fn wait(&mut self) {
        // An error means the sender is gone, which also means stop.
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

static CORE: OnceLock<Core> = OnceLock::new();

/// Starts the core thread if it isn't running yet, and returns the core.
pub fn start() -> &'static Core {
    CORE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("cds-core".into())
            .spawn(move || {
                let rt = match Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        log::error!("core: can't build the tokio runtime: {e}");
                        return;
                    }
                };
                let _ = tx.send(rt.handle().clone());
                // Park here for the life of the process, running whatever is spawned.
                rt.block_on(std::future::pending::<()>());
            })
            .expect("spawn the cds-core thread");
        let handle = rx.recv().expect("the cds-core runtime starts");
        log::info!("core: started");
        let (events, inbox) = mpsc::unbounded_channel();
        Core {
            handle,
            status: watch::Sender::new(Status::NotPaired),
            work: Mutex::new(None),
            events,
            inbox: tokio::sync::Mutex::new(inbox),
            session: watch::Sender::new(None),
            incoming: broadcast::Sender::new(INCOMING_BACKLOG),
        }
    })
}

/// The core, if something already started it.
pub fn get() -> Option<&'static Core> {
    CORE.get()
}

/// Runs `fut` on the core thread.
pub fn spawn<F>(fut: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    start().handle.spawn(fut)
}

/// Runs `f` on the core thread (for work that must not run on the caller's thread, such as
/// Android's main thread).
pub fn post(f: impl FnOnce() + Send + 'static) {
    drop(spawn(async move { f() }));
}

/// Starts the long-running work unless it is already running. `work` gets a [`Stop`] that
/// resolves when [`stop_work`] is called; it should return soon after.
pub fn start_work<F, Fut>(work: F)
where
    F: FnOnce(Stop) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let core = start();
    let mut slot = lock(&core.work);
    if slot.as_ref().is_some_and(|w| !w.task.is_finished()) {
        return;
    }
    let (stop, rx) = Stop::channel();
    let task = core.handle.spawn(work(rx));
    *slot = Some(Work { stop, task });
    log::info!("core: work started");
}

/// Asks the running work to stop, and aborts it if it hasn't after a short grace period.
/// Returns at once; the work winds down on the core thread.
pub fn stop_work() {
    let Some(core) = get() else { return };
    let Some(Work { stop, mut task }) = lock(&core.work).take() else { return };
    let _ = stop.send(true);
    core.handle.spawn(async move {
        if tokio::time::timeout(STOP_GRACE, &mut task).await.is_err() {
            log::warn!("core: work didn't stop in {STOP_GRACE:?}, aborting it");
            task.abort();
        }
        log::info!("core: work stopped");
    });
}

/// Whether the long-running work is running.
pub fn working() -> bool {
    get().is_some_and(|core| lock(&core.work).as_ref().is_some_and(|w| !w.task.is_finished()))
}

pub fn status() -> Status {
    start().status.borrow().clone()
}

pub fn set_status(status: Status) {
    start().status.send_if_modified(|current| {
        let changed = *current != status;
        *current = status;
        changed
    });
}

/// Marks the status changed without changing it, so watchers redraw (for example once the
/// notification permission is granted).
pub fn refresh_status() {
    start().status.send_modify(|_| {});
}

/// A receiver that sees every status change.
pub fn watch_status() -> watch::Receiver<Status> {
    start().status.subscribe()
}

/// Whether a Mac is paired, judged by the peer file in the app's files dir.
pub fn is_paired(files_dir: &Path) -> bool {
    files_dir.join(store::PEER_FILE).is_file()
}

/// Tells the link about `event`. Events wait in the link's inbox while it isn't running.
pub fn send_event(event: Event) {
    let _ = start().events.send(event);
}

/// A `cds://pair?...` link arrived: the link pairs with it. The query holds pairing secrets,
/// so only its length is logged.
pub fn on_pair_uri(uri: String) {
    log::info!("core: pairing link received ({} bytes)", uri.len());
    send_event(Event::Pair(uri));
}

/// The link's inbox. The link holds the lock while it runs, so there is one reader.
pub async fn inbox() -> tokio::sync::MutexGuard<'static, mpsc::UnboundedReceiver<Event>> {
    start().inbox.lock().await
}

/// The session with the Mac, if connected.
pub fn session() -> Option<Session> {
    start().session.borrow().clone()
}

/// A receiver that sees the session come and go.
pub fn watch_session() -> watch::Receiver<Option<Session>> {
    start().session.subscribe()
}

pub fn set_session(session: Option<Session>) {
    start().session.send_replace(session);
}

/// Messages from the Mac (except Hello, Ping and Pong), from now on. A slow reader loses the
/// oldest ones beyond a small backlog.
pub fn incoming() -> broadcast::Receiver<Envelope> {
    start().incoming.subscribe()
}

/// Hands a message from the Mac to the subscribers (dropped if there are none).
pub fn publish(envelope: Envelope) {
    let _ = start().incoming.send(envelope);
}

/// Locks `m`, recovering from a poisoned lock (a panic elsewhere must not wedge the core).
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // The core is process-wide, so the tests that start and stop work share one test.
    #[test]
    fn work_starts_once_and_stops() {
        let stopped = Arc::new(AtomicBool::new(false));
        let s = stopped.clone();
        start_work(move |mut stop| async move {
            stop.wait().await;
            s.store(true, Ordering::SeqCst);
        });
        assert!(working());
        // A second start while running is ignored.
        start_work(|_| async { panic!("second work must not run") });
        stop_work();
        for _ in 0..200 {
            if stopped.load(Ordering::SeqCst) && !working() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stopped.load(Ordering::SeqCst));
        assert!(!working());
        // It can start again after a stop.
        start_work(|mut stop| async move { stop.wait().await });
        assert!(working());
        stop_work();
    }

    #[test]
    fn post_runs_on_the_core_thread() {
        let (tx, rx) = std::sync::mpsc::channel();
        post(move || tx.send(std::thread::current().name().map(String::from)).unwrap());
        let name = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(name.as_deref(), Some("cds-core"));
    }

    #[test]
    fn status_changes_reach_watchers() {
        let mut rx = watch_status();
        rx.mark_unchanged();
        set_status(Status::Connected("Studio".into()));
        assert!(rx.has_changed().unwrap());
        assert_eq!(rx.borrow_and_update().text(), "Connected to Studio");
        refresh_status();
        assert!(rx.has_changed().unwrap());
        set_status(Status::NotPaired);
    }

    #[test]
    fn status_text() {
        assert_eq!(Status::NotPaired.text(), "Not paired");
        assert_eq!(Status::Waiting("Studio".into()).text(), "Waiting for Studio");
    }

    #[test]
    fn pair_uri_reaches_the_inbox() {
        on_pair_uri("cds://pair?k=abc".into());
        let (tx, rx) = std::sync::mpsc::channel();
        drop(spawn(async move {
            let mut inbox = inbox().await;
            tx.send(inbox.recv().await).unwrap();
        }));
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got, Some(Event::Pair("cds://pair?k=abc".into())));
    }

    #[test]
    fn paired_means_peer_file() {
        let dir = std::env::temp_dir().join(format!("cds-android-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_paired(&dir));
        std::fs::write(dir.join(store::PEER_FILE), b"x").unwrap();
        assert!(is_paired(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
