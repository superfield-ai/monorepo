//! What the watchdog needs from a container runtime: find, stop, kill,
//! remove. Production is the `docker` CLI ([`DockerRuntime`]); tests
//! script a [`FakeRuntime`].
//!
//! Every docker call targets only the attempt's own containers: the
//! deterministic runtime name flowd persisted before `docker run`, the
//! container id once flowd reported it, and any container labelled
//! `flowd.attempt=<attempt id>` (the step container and the confined
//! builder both carry it). Nothing else is ever touched.

use std::collections::HashSet;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use crate::registry::Entry;

/// The label every flowd container carries (`flowd::runtime_identity`).
pub const ATTEMPT_LABEL_KEY: &str = "flowd.attempt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// At least one of the attempt's containers exists (running or not).
    Present,
    /// None of them exists.
    Absent,
    /// The runtime could not be asked.
    Undeterminable,
}

pub trait Runtime: Send + Sync {
    /// Look without touching.
    fn probe(&self, entry: &Entry) -> Presence;
    /// Graceful stop with `grace` before the runtime's own force kill.
    fn stop(&self, entry: &Entry, grace: Duration);
    /// Immediate force kill.
    fn kill(&self, entry: &Entry);
    /// Remove the stopped container(s) so absence can be confirmed.
    fn remove(&self, entry: &Entry);
}

/// The `docker` CLI.
#[derive(Debug, Default)]
pub struct DockerRuntime;

impl DockerRuntime {
    /// The attempt's containers: by id, by name, by label. Deduplicated;
    /// `Err` when docker could not be asked.
    fn targets(entry: &Entry) -> Result<Vec<String>, Presence> {
        let mut found: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for handle in [
            entry.runtime_identity.as_deref(),
            Some(entry.runtime_name.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            match Self::inspect_id(handle) {
                Ok(Some(id)) => {
                    if seen.insert(id.clone()) {
                        found.push(id);
                    }
                }
                Ok(None) => {}
                Err(p) => return Err(p),
            }
        }
        let output = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={ATTEMPT_LABEL_KEY}={}", entry.attempt_id),
            ])
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Presence::Absent
                } else {
                    Presence::Undeterminable
                }
            })?;
        if !output.status.success() {
            return Err(Presence::Undeterminable);
        }
        for id in String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            if seen.insert(id.to_string()) {
                found.push(id.to_string());
            }
        }
        Ok(found)
    }

    /// `docker inspect` one name/id: `Some(full id)` when it exists.
    fn inspect_id(handle: &str) -> Result<Option<String>, Presence> {
        let output = Command::new("docker")
            .args([
                "inspect",
                "--type",
                "container",
                "--format",
                "{{.Id}}",
                handle,
            ])
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Presence::Absent
                } else {
                    Presence::Undeterminable
                }
            })?;
        if output.status.success() {
            let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Ok((!id.is_empty()).then_some(id));
        }
        if String::from_utf8_lossy(&output.stderr).contains("No such") {
            Ok(None)
        } else {
            Err(Presence::Undeterminable)
        }
    }

    fn each<F: Fn(&str)>(entry: &Entry, f: F) {
        if let Ok(ids) = Self::targets(entry) {
            for id in ids {
                f(&id);
            }
        }
    }
}

impl Runtime for DockerRuntime {
    fn probe(&self, entry: &Entry) -> Presence {
        match Self::targets(entry) {
            Ok(ids) if ids.is_empty() => Presence::Absent,
            Ok(_) => Presence::Present,
            Err(Presence::Absent) => Presence::Absent,
            Err(_) => Presence::Undeterminable,
        }
    }

    fn stop(&self, entry: &Entry, grace: Duration) {
        let secs = grace.as_secs().max(1).to_string();
        Self::each(entry, |id| {
            let _ = Command::new("docker")
                .args(["stop", "-t", &secs, id])
                .output();
        });
    }

    fn kill(&self, entry: &Entry) {
        Self::each(entry, |id| {
            let _ = Command::new("docker").args(["kill", id]).output();
        });
    }

    fn remove(&self, entry: &Entry) {
        Self::each(entry, |id| {
            // `-v`: the container's anonymous volumes go with it. Spelled
            // out here rather than taken from `forge_sandbox` because this
            // crate deliberately depends on nothing (see Cargo.toml).
            let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
        });
    }
}

/// A scripted runtime for tests: containers are attempt ids; a
/// `stubborn` one survives every stop/kill/remove (the degraded path);
/// `unreachable` makes every probe undeterminable.
#[derive(Debug, Default)]
pub struct FakeRuntime {
    containers: Mutex<HashSet<String>>,
    stubborn: Mutex<HashSet<String>>,
    unreachable: AtomicBool,
    calls: Mutex<Vec<String>>,
}

impl FakeRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// A container for `attempt_id` now exists.
    pub fn create(&self, attempt_id: &str) {
        self.containers
            .lock()
            .unwrap()
            .insert(attempt_id.to_string());
    }

    pub fn exists(&self, attempt_id: &str) -> bool {
        self.containers.lock().unwrap().contains(attempt_id)
    }

    /// Make `attempt_id`'s container survive termination.
    pub fn make_stubborn(&self, attempt_id: &str) {
        self.stubborn.lock().unwrap().insert(attempt_id.to_string());
    }

    /// The container is gone after all (the host recovered).
    pub fn vanish(&self, attempt_id: &str) {
        self.stubborn.lock().unwrap().remove(attempt_id);
        self.containers.lock().unwrap().remove(attempt_id);
    }

    pub fn set_unreachable(&self, value: bool) {
        self.unreachable.store(value, Ordering::SeqCst);
    }

    /// Every call made, as `"<verb> <attempt id>"`.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, verb: &str, entry: &Entry) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{verb} {}", entry.attempt_id));
    }
}

impl Runtime for FakeRuntime {
    fn probe(&self, entry: &Entry) -> Presence {
        self.record("probe", entry);
        if self.unreachable.load(Ordering::SeqCst) {
            return Presence::Undeterminable;
        }
        if self.exists(&entry.attempt_id) {
            Presence::Present
        } else {
            Presence::Absent
        }
    }

    fn stop(&self, entry: &Entry, _grace: Duration) {
        self.record("stop", entry);
    }

    fn kill(&self, entry: &Entry) {
        self.record("kill", entry);
    }

    fn remove(&self, entry: &Entry) {
        self.record("remove", entry);
        if self.stubborn.lock().unwrap().contains(&entry.attempt_id) {
            return;
        }
        self.containers.lock().unwrap().remove(&entry.attempt_id);
    }
}
