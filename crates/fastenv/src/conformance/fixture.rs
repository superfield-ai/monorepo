//! A journal-backed fixture backend, the "Native fixture" of the test plan.
//!
//! It implements [`Backend`] over the real [`Journal`], so request identity,
//! generations, incarnations, events and restart recovery are the shipped code.
//! Everything outside the journal is fake: no process starts, no cgroup exists,
//! an `exec` is a line appended to a marker file. That file is the "external
//! effect" the cases count. Its evidence tier is [`EvidenceTier::Fixture`] and
//! it can never be grant proof.
//!
//! Daemon death is the journal's own crash fault: the dead instance refuses
//! everything, and [`FaultControl::restart`] reopens the directory. No operating
//! system process is killed. The real-process cases are in
//! `tests/runtime_journal.rs`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use super::{EvidenceTier, FaultControl, Harness, HostInfo, ProviderKind, Subject};
use crate::backend::*;
use crate::journal::{
    cgroup_name, Begin, Clock, EventPage, Fault, Journal, JournalError, Options, Outcome, Point,
    ProcessIdentity, Ticket,
};

const PRINCIPAL: &str = "conformance-caller";
const BOOT: &str = "boot-conformance";
const CGROUP_ROOT: &str = "/fastenv-conformance";

/// A bug to put into the fixture so the suite can show it notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureDefeat {
    /// A repeated request ID runs its effect again. Retry identity removed.
    IgnoreRetryIdentity,
    /// The fixture answers a repeated request ID with a changed body by running it.
    IgnoreChangedBody,
}

struct TickClock(AtomicU64);
impl Clock for TickClock {
    fn now_ms(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst)
    }
}

/// What an operation's effect produced: its outcome and the lifecycle move that goes with it.
type Effect = (
    Outcome,
    Option<(IncarnationId, Lifecycle, Option<ExitView>)>,
);

#[derive(Default)]
struct Plan {
    die: Option<(String, Point, Fault)>,
    lose_reply: bool,
}

struct Config {
    profiles: Vec<String>,
    max_events: usize,
    defeat: Option<FixtureDefeat>,
}

pub struct JournalFixture {
    dir: tempfile::TempDir,
    clock: Arc<TickClock>,
    cfg: Mutex<Config>,
    live: Mutex<Option<Journal>>,
    plan: Arc<Mutex<Plan>>,
    pids: AtomicU64,
}

impl JournalFixture {
    /// A fixture that advertises only the executable contract subset.
    pub fn new() -> JournalFixture {
        let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
        let dir = tempfile::Builder::new()
            .prefix("fastenv-conformance-")
            .tempdir_in(base)
            .expect("a scratch directory");
        let f = JournalFixture {
            dir,
            clock: Arc::new(TickClock(AtomicU64::new(1_000_000))),
            cfg: Mutex::new(Config {
                profiles: vec![super::CORE_PROFILE.into()],
                max_events: crate::journal::DEFAULT_MAX_EVENTS,
                defeat: None,
            }),
            live: Mutex::new(None),
            plan: Arc::new(Mutex::new(Plan::default())),
            pids: AtomicU64::new(900_000),
        };
        f.open().expect("the fixture journal opens");
        f
    }

    /// Advertise one more profile. A test uses this to show that a provider
    /// which lists a deployment profile it has not earned is reported honestly.
    pub fn advertising(self, profile: &str) -> JournalFixture {
        self.cfg.lock().unwrap().profiles.push(profile.into());
        self
    }

    pub fn defeated(self, d: FixtureDefeat) -> JournalFixture {
        self.cfg.lock().unwrap().defeat = Some(d);
        self
    }

    fn effects_path(&self) -> PathBuf {
        self.dir.path().join("effects.log")
    }

    fn open(&self) -> Result<Vec<RequestId>, String> {
        let max_events = self.cfg.lock().unwrap().max_events;
        let mut o = Options::new(BOOT, CGROUP_ROOT);
        o.clock = self.clock.clone();
        o.max_events = max_events;
        let plan = self.plan.clone();
        o.fault = Some(Arc::new(move |kind, point, _attempt| {
            let mut p = plan.lock().unwrap();
            match &p.die {
                Some((k, pt, f)) if k == kind && *pt == point => {
                    let f = *f;
                    p.die = None;
                    f
                }
                _ => Fault::None,
            }
        }));
        let mut live = self.live.lock().unwrap();
        *live = None; // the old instance releases its lock first
        let (j, rec) = Journal::open(&self.journal_dir(), o).map_err(|e| e.to_string())?;
        *live = Some(j);
        Ok(rec.interrupted)
    }

    fn journal_dir(&self) -> PathBuf {
        let d = self.dir.path().join("journal");
        std::fs::create_dir_all(&d).expect("journal dir");
        d
    }

    fn run_effect(&self, request: &RequestId) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.effects_path())
            .expect("effects log");
        writeln!(f, "{request}").expect("effects log write");
    }

    fn map(e: JournalError) -> BackendError {
        match e.refusal() {
            Some(r) => BackendError::Refused(r),
            None => match e {
                JournalError::SessionExpired => BackendError::SessionExpired,
                JournalError::Crashed => BackendError::Backend("the daemon died".into()),
                other => BackendError::Backend(other.to_string()),
            },
        }
    }

    fn lifecycle_effect(
        &self,
        j: &Journal,
        t: &Ticket,
        env: &Envelope,
    ) -> Result<Effect, JournalError> {
        let inc = env.incarnation.clone();
        Ok(match &env.body {
            Mutation::Pull { .. } => (Outcome::Succeeded(json!({})), None),
            Mutation::Create { spec } | Mutation::Replace { spec } => {
                let g = j.allocate_generation(t, spec)?;
                (Outcome::Succeeded(json!({ "generation": g.get() })), None)
            }
            // This fixture declares no `launch_env`, so `admit` refuses a `prepare_launch` before it gets here.
            Mutation::Prepare | Mutation::PrepareLaunch { .. } => {
                let id = j.allocate_incarnation(t)?;
                j.transition(&id, Lifecycle::Preparing, None, None)?;
                let pid = self.pids.fetch_add(1, Ordering::SeqCst) as u32;
                j.record_identity(
                    &id,
                    ProcessIdentity {
                        boot_id: j.boot_id(),
                        pid,
                        start_time: 5000 + pid as u64,
                        cgroup: format!("{}/{}", j.cgroup_root(), cgroup_name(&id)),
                    },
                )?;
                (
                    Outcome::Succeeded(json!({ "incarnation": id })),
                    Some((id, Lifecycle::Prepared, None)),
                )
            }
            Mutation::Activate => {
                let id = inc.expect("admit requires an incarnation");
                j.transition(&id, Lifecycle::Activating, None, None)?;
                (
                    Outcome::Succeeded(json!({})),
                    Some((id, Lifecycle::Running, None)),
                )
            }
            Mutation::Stop { .. } => {
                let id = inc.expect("admit requires an incarnation");
                (
                    Outcome::Succeeded(json!({})),
                    Some((id, Lifecycle::Exited, Some(ExitView::Signal(15)))),
                )
            }
            Mutation::Remove => {
                let id = inc.expect("admit requires an incarnation");
                (
                    Outcome::Succeeded(json!({})),
                    Some((id, Lifecycle::Removed, None)),
                )
            }
            Mutation::Signal { .. } | Mutation::Exec { .. } => {
                self.run_effect(&env.request);
                (Outcome::Succeeded(json!({ "exit": 0 })), None)
            }
        })
    }
}

impl Default for JournalFixture {
    fn default() -> Self {
        JournalFixture::new()
    }
}

impl Backend for JournalFixture {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        let cfg = self.cfg.lock().unwrap();
        Ok(Capabilities {
            provider: "journal-fixture".into(),
            backend_version: 1,
            protocol_versions: vec![PROTOCOL_VERSION],
            // The contract has one tier name, and admission needs it listed.
            // The report's tier label stays `fixture`.
            tiers: vec!["grant".into()],
            profiles: cfg.profiles.clone(),
            credential_modes: vec!["none".into()],
            operations: MUTATION_OPS.iter().map(|s| s.to_string()).collect(),
            egress_endpoints: vec![],
            // The fixture declares no relay and starts no process, so it
            // exposes no ingress and probes nothing. Refusing both by field is
            // the honest report.
            network_admission: NetworkAdmission::None,
            ingress_endpoints: vec![],
            health_endpoints: vec![],
            job_endpoints: vec![],
            disk: None,
            durable_operations: true,
            generations: true,
            events: true,
            logs: false,
            bounds: Bounds::default(),
            incarnation_env: false,
            incarnation_root_pid: false,
            launch_env: false,
            map_user: false,
            makes_mount_points: false,
        })
    }

    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        self.capabilities()?.admit(env)?;
        let defeat = self.cfg.lock().unwrap().defeat;
        let live = self.live.lock().unwrap();
        let j = live
            .as_ref()
            .ok_or_else(|| BackendError::Backend("the daemon is down".into()))?;
        j.open_session(PRINCIPAL, &env.session).map_err(Self::map)?;

        let begun = j.begin(PRINCIPAL, env);
        let ticket = match (begun, defeat) {
            (Ok(Begin::Fresh(t)), _) => t,
            (Ok(Begin::Replay(op)), Some(FixtureDefeat::IgnoreRetryIdentity)) => {
                // The bug: the stored answer is returned and the effect runs again.
                if matches!(env.body, Mutation::Exec { .. } | Mutation::Signal { .. }) {
                    self.run_effect(&env.request);
                }
                return Ok(op);
            }
            (Ok(Begin::Replay(op)), _) => return Ok(op),
            (Err(JournalError::ChangedBody), Some(FixtureDefeat::IgnoreChangedBody)) => {
                // The bug: the changed body is accepted and its effect runs.
                if matches!(env.body, Mutation::Exec { .. } | Mutation::Signal { .. }) {
                    self.run_effect(&env.request);
                }
                return Err(BackendError::Backend(
                    "defeated: changed body accepted".into(),
                ));
            }
            (Err(e), _) => return Err(Self::map(e)),
        };

        let done = match self.lifecycle_effect(j, &ticket, env) {
            Ok((outcome, mv)) => j.complete(&ticket, outcome, mv),
            Err(JournalError::Crashed) => return Err(Self::map(JournalError::Crashed)),
            Err(e) => j.complete(&ticket, Outcome::Failed(e.to_string()), None),
        }
        .map_err(Self::map)?;

        let mut plan = self.plan.lock().unwrap();
        if std::mem::take(&mut plan.lose_reply) {
            return Err(BackendError::Backend("the reply was lost".into()));
        }
        Ok(done.operation)
    }

    fn operation(
        &self,
        _session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError> {
        let live = self.live.lock().unwrap();
        let j = live
            .as_ref()
            .ok_or_else(|| BackendError::Backend("the daemon is down".into()))?;
        j.operation(PRINCIPAL, request)
            .ok_or_else(|| BackendError::Refused(Refusal::new("request", "unknown-request", None)))
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let live = self.live.lock().unwrap();
        let j = live
            .as_ref()
            .ok_or_else(|| BackendError::Backend("the daemon is down".into()))?;
        let mut s = j.snapshot(PRINCIPAL);
        s.services.retain(|v| &v.scope == scope);
        Ok(s)
    }

    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        let live = self.live.lock().unwrap();
        let j = live
            .as_ref()
            .ok_or_else(|| BackendError::Backend("the daemon is down".into()))?;
        // One more than the stream holds, so a longer backlog overflows into a gap.
        let page = match j.events(PRINCIPAL, after, MAX_STREAM_BUFFER + 1) {
            Ok(p) => p,
            Err(JournalError::CursorAhead) => {
                return Err(BackendError::Refused(Refusal::new(
                    "cursor",
                    "cursor-ahead",
                    None,
                )))
            }
            Err(e) => return Err(Self::map(e)),
        };
        let (tx, rx) = stream(MAX_STREAM_BUFFER, None);
        let revision = j.snapshot(PRINCIPAL).revision;
        match page {
            EventPage::Gap {
                snapshot_revision,
                earliest_cursor,
            } => tx.end_with_gap(StreamItem::Gap {
                snapshot_revision,
                earliest_cursor,
            }),
            EventPage::Events { events, .. } => {
                for e in events {
                    let mine = e
                        .incarnation
                        .as_ref()
                        .and_then(|i| j.incarnation(i))
                        .map(|v| &v.scope == scope)
                        .unwrap_or(true);
                    if mine {
                        tx.offer(
                            e,
                            StreamItem::Gap {
                                snapshot_revision: revision,
                                earliest_cursor: Cursor(after.0 + 1),
                            },
                        );
                    }
                }
            }
        }
        Ok(rx)
    }

    fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
        Err(BackendError::Refused(Refusal::new(
            "logs",
            "the fixture keeps no logs",
            Some("logs"),
        )))
    }
}

impl FaultControl for JournalFixture {
    fn effects(&self, request: &RequestId) -> usize {
        std::fs::read_to_string(self.effects_path())
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == request.as_str())
            .count()
    }

    fn lose_next_reply(&self) {
        self.plan.lock().unwrap().lose_reply = true;
    }

    fn die_at(&self, record_kind: &str, point: Point, fault: Fault) {
        self.plan.lock().unwrap().die = Some((record_kind.to_owned(), point, fault));
    }

    fn restart(&self) -> Result<Vec<RequestId>, String> {
        {
            let mut p = self.plan.lock().unwrap();
            p.die = None;
            p.lose_reply = false;
        }
        self.open()
    }

    fn limit_event_retention(&self, max_events: usize) -> Result<(), String> {
        self.cfg.lock().unwrap().max_events = max_events;
        self.open().map(|_| ())
    }

    /// Declares adoption: the fixture runs no process, and an incarnation's journal state survives
    /// the reopen, so it is the same running incarnation after a restart.
    fn adoption(&self) -> Result<(), String> {
        Ok(())
    }
}

impl Harness for JournalFixture {
    fn subject(&self) -> Subject {
        Subject {
            provider: "journal-fixture".into(),
            kind: ProviderKind::Fixture,
            tier_label: "fixture".into(),
            evidence: EvidenceTier::Fixture,
            backend_version: 1,
            protected: false,
            host: HostInfo::observe(),
        }
    }

    fn backend(&self) -> &dyn Backend {
        self
    }

    fn faults(&self) -> Option<&dyn FaultControl> {
        Some(self)
    }

    fn method(&self) -> Vec<String> {
        vec![
            "journal: the shipped fastenv::journal over a scratch directory".into(),
            "daemon death: the journal's crash and torn-write faults, then a reopen from disk; no operating system process is killed".into(),
            "effect: a line appended to a marker file; no process, cgroup or namespace exists".into(),
        ]
    }
}
