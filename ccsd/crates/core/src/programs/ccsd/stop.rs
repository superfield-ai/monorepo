//! The daemon's stop signals. `ccsd` handles SIGINT and SIGTERM from before it
//! opens its store or binds its socket, so a stop during startup ends the way a
//! stop while serving does: with the store closed cleanly (ADR 0010). The start
//! sequence asks [`Stop::reached`] before each step and ends at the first one
//! that finds a stop.

use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::watch;

/// The startup phases, in order. A signal is logged with the one it arrived in.
pub(super) const CHECKING_FLAGS: &str = "checking-flags";
pub(super) const OPENING_STORE: &str = "opening-store";
pub(super) const BINDING_SOCKET: &str = "binding-socket";
pub(super) const LOADING_SIGNING_KEYS: &str = "loading-signing-keys";
pub(super) const STARTING_SERVICES: &str = "starting-services";
pub(super) const LISTENING: &str = "listening";

pub(super) struct Stop {
    /// The startup phase now running. None once the daemon serves.
    phase: Arc<Mutex<Option<&'static str>>>,
    requested: watch::Sender<bool>,
}

fn lock<'a>(m: &'a Mutex<Option<&'static str>>) -> MutexGuard<'a, Option<&'static str>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Writes one line to standard error. Unlike `eprintln!` it never panics, so a
/// closed log pipe cannot lose a stop.
fn say(line: String) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

impl Stop {
    pub(super) fn new() -> Self {
        Stop {
            phase: Arc::new(Mutex::new(Some(CHECKING_FLAGS))),
            requested: watch::Sender::new(false),
        }
    }

    /// Takes over SIGINT and SIGTERM. From here neither one kills the process.
    pub(super) fn install(&self, rt: &tokio::runtime::Runtime) -> std::io::Result<()> {
        let _g = rt.enter();
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        let phase = Arc::clone(&self.phase);
        let requested = self.requested.clone();
        rt.spawn(async move {
            let name = tokio::select! {
                _ = sigint.recv() => "SIGINT",
                _ = sigterm.recv() => "SIGTERM",
            };
            if let Some(p) = *lock(&phase) {
                say(format!("ccsd: {name} during startup phase {p}; stopping"));
            }
            requested.send_replace(true);
        });
        Ok(())
    }

    /// Enters the startup phase `phase` and says whether a stop has arrived.
    pub(super) fn reached(&self, phase: &'static str) -> bool {
        *lock(&self.phase) = Some(phase);
        #[cfg(feature = "test-startup-pause")]
        self.pause(phase);
        *self.requested.borrow()
    }

    /// Startup is over: a signal from here on is an ordinary stop.
    pub(super) fn serving(&self) {
        *lock(&self.phase) = None;
    }

    /// Returns once a stop has arrived, at once if it already has.
    pub(super) async fn wait(&self) {
        // The sender lives in `self`, so the channel cannot close here.
        let _ = self.requested.subscribe().wait_for(|s| *s).await;
    }

    /// Test-only: holds the phase `CCSD_TEST_STARTUP_PAUSE` names until a stop
    /// arrives, for at most a minute.
    #[cfg(feature = "test-startup-pause")]
    fn pause(&self, phase: &str) {
        if std::env::var("CCSD_TEST_STARTUP_PAUSE").as_deref() != Ok(phase) {
            return;
        }
        say(format!("ccsd: test pause in startup phase {phase}"));
        let started = std::time::Instant::now();
        while !*self.requested.borrow() && started.elapsed().as_secs() < 60 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// Test-only: `CCSD_TEST_LATE_STOP_HANDLER` moves [`Stop::install`] back to
/// after the socket bind, the defeat run of `tests/startup_stop_process.rs`.
pub(super) fn install_late() -> bool {
    #[cfg(feature = "test-startup-pause")]
    if std::env::var_os("CCSD_TEST_LATE_STOP_HANDLER").is_some() {
        return true;
    }
    false
}
