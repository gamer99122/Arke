//! Icon overlays (the small pictures File Explorer draws over a file's icon: a version control
//! program's tick, a sync client's state) come from shell extensions that programs register, and
//! are asked for in a separate process, `arke.exe --overlay-host`.
//!
//! Arke never loads those extensions in its own process, so one that crashes or hangs on a path
//! can't take it down (`platform/src/windows/overlay.rs` has what runs in the host).
//!
//! - The host loads the registered identifiers on its first request and keeps them. A request is
//!   [`Kind::Pictures`], what each identifier draws (asked once), or [`Kind::Claims`], which
//!   identifier claims each of some paths.
//! - A request past [`TIMEOUT`] means the host is stuck on one of its paths: it is killed, and none
//!   of that request's paths gets a picture. The next request starts a new host.
//! - A host that exits mid-request (a crash, or its idle exit racing the request) gets the request
//!   once more in a new host; failing again, none of its paths gets a picture.
//! - A host that can't start (blocked by policy or antivirus) isn't tried again for
//!   [`SPAWN_COOLDOWN`].
//! - Hosts belong to a job object that ends them when Arke ends, even one stuck in an extension.
//! - A host with nothing to do for [`IDLE`] exits; the next request starts another.
//!
//! Transport is one JSON message per line over stdin/stdout, as for the thumbnail host.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use arke_core::thumbs::Thumbnail;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::host_pipe;
#[cfg(not(test))]
use crate::platform::sys::Overlays;

/// Starts arke.exe as an overlay host only: no window, no tray, no settings.
pub(crate) const HOST_ARG: &str = "--overlay-host";
/// Longest a request may take: the first one loads every extension's library.
#[cfg(not(test))]
const TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const TIMEOUT: Duration = Duration::from_millis(1500);
/// The host exits after this long without a request.
#[cfg(not(test))]
const IDLE: Duration = Duration::from_secs(60);
#[cfg(test)]
const IDLE: Duration = Duration::from_millis(400);
/// After the host failed to start, how long before trying again.
#[cfg(not(test))]
const SPAWN_COOLDOWN: Duration = Duration::from_secs(60);
#[cfg(test)]
const SPAWN_COOLDOWN: Duration = Duration::from_millis(300);

/// What a request asks the host.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Kind {
    /// What each identifier draws, and its name.
    Pictures,
    /// Which identifier claims each of the request's paths.
    Claims,
}

#[derive(Debug, Serialize, Deserialize)]
struct Request {
    id: u64,
    kind: Kind,
    #[serde(default)]
    paths: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Reply {
    id: u64,
    /// [`Kind::Pictures`]: each identifier's picture, compressed
    /// ([`arke_core::thumb_cache::encode`]) as hex.
    #[serde(default)]
    pictures: Vec<Option<String>>,
    /// [`Kind::Pictures`]: each identifier's registry name, for the log.
    #[serde(default)]
    names: Vec<String>,
    /// [`Kind::Claims`]: for each path, the identifier that claims it.
    #[serde(default)]
    claims: Vec<Option<u32>>,
    /// Why the host can't answer (its identifiers didn't load), for the log.
    #[serde(default)]
    why: Option<String>,
}

/// Why no answer came.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HostError {
    /// The host process couldn't be started (or recently couldn't).
    #[error("overlay host can't start: {0}")]
    Unavailable(String),
    /// The host is running but its identifiers didn't load.
    #[error("overlay host can't load the identifiers: {0}")]
    NotLoaded(String),
}

/// What the identifiers draw, as the host says.
pub(crate) struct Pictures {
    /// Registry names, in the order [`claims`] numbers the identifiers.
    pub(crate) names: Vec<String>,
    /// Each identifier's picture.
    pub(crate) icons: Vec<Option<Thumbnail>>,
}

// ───────────────────────── Host side ─────────────────────────

/// Entry point of `arke.exe --overlay-host`: answers requests until Arke closes its input or none
/// comes for [`IDLE`].
pub(crate) fn run() {
    let (tx, rx) = flume::unbounded::<Request>();
    let _ = std::thread::Builder::new()
        .name("overlay-host-in".into())
        .spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if let Ok(request) = serde_json::from_str(&line)
                    && tx.send(request).is_err()
                {
                    break;
                }
            }
        });
    let mut out = std::io::stdout().lock();
    // The extensions' objects belong to this thread: loaded on the first request, used only here.
    let mut loaded: Option<Result<Overlays, String>> = None;
    while let Ok(request) = rx.recv_timeout(IDLE) {
        let reply = match loaded.get_or_insert_with(Overlays::load) {
            Err(why) => Reply {
                id: request.id,
                why: Some(why.clone()),
                ..Reply::default()
            },
            Ok(overlays) => answer(overlays, &request),
        };
        let Ok(line) = serde_json::to_string(&reply) else {
            continue;
        };
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            break;
        }
    }
}

fn answer(overlays: &Overlays, request: &Request) -> Reply {
    let mut reply = Reply {
        id: request.id,
        ..Reply::default()
    };
    match request.kind {
        Kind::Pictures => {
            for at in 0..overlays.len() {
                reply
                    .names
                    .push(overlays.name(at).unwrap_or_default().to_owned());
                let hex = overlays
                    .icon(at)
                    .and_then(arke_core::thumb_cache::encode)
                    .map(|bytes| arke_core::format::hex(&bytes));
                reply.pictures.push(hex);
            }
        }
        Kind::Claims => {
            reply.claims = request
                .paths
                .iter()
                .map(|path| overlays.of(path).and_then(|at| u32::try_from(at).ok()))
                .collect();
        }
    }
    reply
}

/// In tests the host is the test binary itself, and file names choose what happens: `hang*` never
/// answers, `crash*` ends the process, `versioned*` is claimed by identifier 0, `changed*` by 1.
#[cfg(test)]
struct Overlays;

#[cfg(test)]
impl Overlays {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the stand-in has the real one's shape"
    )]
    fn load() -> Result<Self, String> {
        Ok(Self)
    }

    #[expect(clippy::unused_self, reason = "the stand-in has the real one's shape")]
    fn len(&self) -> usize {
        2
    }

    #[expect(clippy::unused_self, reason = "the stand-in has the real one's shape")]
    fn name(&self, at: usize) -> Option<&str> {
        ["Versioned", "Changed"].get(at).copied()
    }

    #[expect(clippy::unused_self, reason = "the stand-in has the real one's shape")]
    fn icon(&self, at: usize) -> Option<&Thumbnail> {
        static ICON: OnceLock<Thumbnail> = OnceLock::new();
        (at < 2).then(|| {
            ICON.get_or_init(|| Thumbnail {
                width: 4,
                height: 4,
                rgba: vec![200; 4 * 4 * 4],
            })
        })
    }

    #[expect(clippy::unused_self, reason = "the stand-in has the real one's shape")]
    fn of(&self, path: &std::path::Path) -> Option<usize> {
        let name = path
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned());
        if name.starts_with("hang") {
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        if name.starts_with("crash") {
            std::process::exit(3);
        }
        if name.starts_with("versioned") {
            Some(0)
        } else if name.starts_with("changed") {
            Some(1)
        } else {
            None
        }
    }
}

// ───────────────────────── Arke side ─────────────────────────

struct Host {
    child: Child,
    stdin: ChildStdin,
    replies: flume::Receiver<Reply>,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct State {
    host: Option<Host>,
    next_id: u64,
    /// Until when not to try starting a host again.
    blocked_until: Option<Instant>,
}

/// The running host and its bookkeeping. One request at a time: the lock is held until the answer
/// is in.
static STATE: OnceLock<Mutex<State>> = OnceLock::new();

/// What each identifier draws. `Ok(None)` when the host gave no answer (stalled or crashed twice).
pub(crate) fn pictures() -> Result<Option<Pictures>, HostError> {
    let Some(reply) = exchange(Kind::Pictures, &[])? else {
        return Ok(None);
    };
    Ok(Some(Pictures {
        names: reply.names,
        icons: reply
            .pictures
            .iter()
            .map(|hex| hex.as_deref().and_then(picture_of))
            .collect(),
    }))
}

/// Which identifier claims each of `paths` (a number below [`Pictures::names`]' length), in order;
/// `Ok(None)` when the host gave no answer: it stalled or crashed on one of them, so none of the
/// batch is known, and a caller that wants to know which one is to blame asks again in parts.
pub(crate) fn claims(paths: &[PathBuf]) -> Result<Option<Vec<Option<u32>>>, HostError> {
    let Some(reply) = exchange(Kind::Claims, paths)? else {
        return Ok(None);
    };
    // One answer for each path asked, or none it can be trusted for.
    Ok((reply.claims.len() == paths.len()).then_some(reply.claims))
}

/// The picture of a reply.
fn picture_of(hex: &str) -> Option<Thumbnail> {
    let bytes = arke_core::format::from_hex(hex)?;
    arke_core::thumb_cache::decode(&bytes)
}

/// Sends one request and waits for its reply; `Ok(None)` when the host stalled on it (and was
/// ended) or crashed on it twice.
fn exchange(kind: Kind, paths: &[PathBuf]) -> Result<Option<Reply>, HostError> {
    exchange_with(&mut STATE.get_or_init(Mutex::default).lock(), kind, paths)
}

fn exchange_with(
    state: &mut State,
    kind: Kind,
    paths: &[PathBuf],
) -> Result<Option<Reply>, HostError> {
    for attempt in 0..2 {
        if state.host.is_none() {
            if state.blocked_until.is_some_and(|t| Instant::now() < t) {
                return Err(HostError::Unavailable("started recently and failed".into()));
            }
            match spawn() {
                Ok(host) => {
                    state.blocked_until = None;
                    state.host = Some(host);
                }
                Err(err) => {
                    log::warn!(
                        "overlay host can't start: {err} (code {})",
                        crate::platform::os_code(&err)
                    );
                    state.blocked_until = Some(Instant::now() + SPAWN_COOLDOWN);
                    return Err(HostError::Unavailable(err.to_string()));
                }
            }
        }
        state.next_id += 1;
        let id = state.next_id;
        let line = serde_json::to_string(&Request {
            id,
            kind,
            paths: paths.to_vec(),
        })
        .map_err(|e| HostError::Unavailable(e.to_string()))?;
        let Some(host) = state.host.as_mut() else {
            continue;
        };
        // A host that exited while idle fails the write: start a new one and send once more.
        if writeln!(host.stdin, "{line}")
            .and_then(|()| host.stdin.flush())
            .is_err()
        {
            state.host = None;
            continue;
        }
        loop {
            match host.replies.recv_timeout(TIMEOUT) {
                Ok(reply) if reply.id == id => {
                    return match reply.why {
                        Some(why) => Err(HostError::NotLoaded(why)),
                        None => Ok(Some(reply)),
                    };
                }
                // A late answer to a request given up on before.
                Ok(_) => {}
                Err(flume::RecvTimeoutError::Timeout) => {
                    log::warn!(
                        "overlay host: no answer for {} paths after {} ms, ending it",
                        paths.len(),
                        TIMEOUT.as_millis()
                    );
                    state.host = None;
                    return Ok(None);
                }
                Err(flume::RecvTimeoutError::Disconnected) => {
                    // Crashed on one of them, or its idle exit raced the request: once more.
                    log::info!(
                        "overlay host exited answering {} paths (try {})",
                        paths.len(),
                        attempt + 1
                    );
                    state.host = None;
                    break;
                }
            }
        }
    }
    Ok(None)
}

/// The command that starts a host: this exe with [`HOST_ARG`]; in tests the test binary running
/// only `tests::host_child`.
fn host_command() -> std::io::Result<Command> {
    const STAND_IN: host_pipe::StandIn = host_pipe::StandIn {
        test: "overlay_host::tests::host_child",
        env: "ARKE_OVERLAY_HOST_CHILD",
    };
    host_pipe::host_command(&[HOST_ARG], &STAND_IN)
}

/// Tests: makes starting a host fail, as on a machine that blocks child processes.
#[cfg(test)]
static BLOCK_SPAWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn spawn() -> std::io::Result<Host> {
    // ARKE_TEST_HOST_BLOCKED simulates a machine that blocks child processes.
    if std::env::var_os("ARKE_TEST_HOST_BLOCKED").is_some() {
        return Err(std::io::Error::other("blocked (test)"));
    }
    #[cfg(test)]
    if BLOCK_SPAWN.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(std::io::Error::other("blocked (test)"));
    }
    let mut command = host_command()?;
    let mut child = crate::platform::sys::as_background_helper(&mut command).spawn()?;
    crate::platform::sys::end_with_arke(&child);
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        return Err(std::io::Error::other("no pipes to the overlay host"));
    };
    // Anything else on a line (the test harness's own output) is skipped.
    let replies = host_pipe::read_replies::<Reply, _>(stdout, "overlay-host-read")?;
    Ok(Host {
        child,
        stdin,
        replies,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The host process in tests: the test binary started by [`host_command`] runs only this.
    #[test]
    #[ignore = "started by the overlay host tests as their host process"]
    #[expect(
        clippy::print_stdout,
        reason = "ends the harness's line so replies start on their own"
    )]
    fn host_child() {
        if std::env::var_os("ARKE_OVERLAY_HOST_CHILD").is_some() {
            // The harness has printed "test ... " without a line break: replies start on a line of
            // their own.
            println!();
            run();
            std::process::exit(0);
        }
    }

    /// The tests share one host (as Arke does); they run one after another.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn ask(names: &[&str]) -> Result<Option<Vec<Option<u32>>>, HostError> {
        let paths: Vec<PathBuf> = names
            .iter()
            .map(|name| PathBuf::from(format!(r"C:\work\{name}")))
            .collect();
        claims(&paths)
    }

    fn host_pid() -> Option<u32> {
        STATE
            .get()
            .and_then(|s| s.lock().host.as_ref().map(|h| h.child.id()))
    }

    /// A real host process says what each identifier draws, and which claims which path, in order.
    #[test]
    fn a_host_process_answers() {
        let _serial = SERIAL.lock();
        let pictures = pictures().unwrap().expect("pictures");
        assert_eq!(pictures.names, ["Versioned", "Changed"]);
        assert!(
            pictures
                .icons
                .iter()
                .all(|i| i.as_ref().is_some_and(|i| (i.width, i.height) == (4, 4)))
        );
        let found = ask(&["versioned.txt", "plain.txt", "changed.txt", "versioned2"]).unwrap();
        assert_eq!(found, Some(vec![Some(0), None, Some(1), Some(0)]));
        assert_eq!(ask(&[]).unwrap(), Some(Vec::new()));
    }

    /// A path an extension hangs on: given up after the timeout, its host ended, and the next
    /// request gets a new host.
    #[test]
    fn a_hung_extension_is_ended_and_the_next_request_still_works() {
        let _serial = SERIAL.lock();
        assert!(ask(&["versioned.txt"]).unwrap().is_some());
        let first = host_pid().expect("a host");
        let started = Instant::now();
        assert_eq!(ask(&["versioned.txt", "hang.txt"]).unwrap(), None);
        assert!(started.elapsed() >= TIMEOUT, "waited for the timeout");
        assert!(started.elapsed() < TIMEOUT * 3, "no second try of a hang");
        assert!(host_pid().is_none(), "the stuck host was ended");
        assert!(!crate::platform::sys::process_alive(first), "and is gone");
        assert_eq!(ask(&["changed.txt"]).unwrap(), Some(vec![Some(1)]));
        assert_ne!(host_pid(), Some(first));
    }

    /// A path an extension crashes on: tried once more in a new host, then none of the batch is
    /// known; the next request still works.
    #[test]
    fn a_crashing_extension_costs_only_its_request() {
        let _serial = SERIAL.lock();
        assert_eq!(ask(&["crash.txt"]).unwrap(), None);
        assert_eq!(ask(&["versioned.txt"]).unwrap(), Some(vec![Some(0)]));
    }

    /// The host exits when idle; the next request starts another without losing the answer.
    #[test]
    fn an_idle_host_exits_and_comes_back() {
        let _serial = SERIAL.lock();
        assert!(ask(&["versioned.txt"]).unwrap().is_some());
        let first = host_pid().expect("a host");
        let deadline = Instant::now() + Duration::from_secs(10);
        while crate::platform::sys::process_alive(first) {
            assert!(Instant::now() < deadline, "the idle host didn't exit");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(ask(&["changed.txt"]).unwrap(), Some(vec![Some(1)]));
    }

    /// A host that can't start: not tried again at once, and works again after the cooldown.
    #[test]
    fn a_host_that_cant_start_is_not_retried_at_once() {
        use std::sync::atomic::Ordering;
        let _serial = SERIAL.lock();
        if let Some(state) = STATE.get() {
            state.lock().host = None;
        }
        BLOCK_SPAWN.store(true, Ordering::Relaxed);
        assert!(matches!(
            ask(&["versioned.txt"]),
            Err(HostError::Unavailable(_))
        ));
        BLOCK_SPAWN.store(false, Ordering::Relaxed);
        assert!(
            matches!(ask(&["versioned.txt"]), Err(HostError::Unavailable(_))),
            "not retried right away"
        );
        std::thread::sleep(SPAWN_COOLDOWN + Duration::from_millis(50));
        assert!(
            ask(&["versioned.txt"]).unwrap().is_some(),
            "retried after the cooldown"
        );
    }

    /// The host is in Arke's job, so it ends with Arke even when stuck in an extension.
    #[test]
    fn the_host_ends_with_arke() {
        let _serial = SERIAL.lock();
        assert!(ask(&["versioned.txt"]).unwrap().is_some());
        let inside = STATE
            .get()
            .expect("a host was started")
            .lock()
            .host
            .as_ref()
            .map(|h| crate::platform::sys::in_helper_job(&h.child))
            .expect("a host");
        assert!(inside);
    }
}
