//! Scheduled rotation (ADR 0007, "Scheduled rotation"; feature
//! `ccsd-m6-scheduled-rotation`).
//!
//! A schedule is operator configuration ([`Config::rotation_schedules`]) that
//! names one secret path, the administrator it acts as, an interval, a bounded
//! window at the start of each interval and a bounded retry count. It is a
//! driver for the manual job of `rotation_ops.rs`, not a second authority:
//!
//! * Every step goes through the same checks as a human's step. The actor
//!   must be an administrator and typed policy must allow `Rotate` for that
//!   UID and that exact path, at every step. A policy that stops allowing it
//!   stops the schedule. A schedule never widens the policy of the secret.
//! * Each adapter ships its own coverage list ([`adapter_coverage`]). A
//!   schedule runs only when the secret's adapter implements stage, canary and
//!   retire. Any other adapter, or a secret with no adapter named, is refused
//!   by name. No adapter inherits another's claim.
//! * A Tier 2 secret is never scheduled: its start, activation and retirement
//!   each need a quorum bundle that an unattended timer cannot hold.
//! * The schedule keeps no state of its own. What was done in the current
//!   window is derived from the journaled jobs, so a restart cannot start a
//!   second rotation: a job in flight, an unknown outcome and a completed job
//!   all stay visible after replay.
//! * The old version is retired only after the job's overlap cap ends
//!   ([`ScheduleAction::Overlapping`]), and activation is refused by core when
//!   a derivative of the old version outlives the cap (`OverlapShort`). A tick
//!   does not retry that refusal on its own authority: it returns it again.
//! * A step is carried out by the provider's broker, never by core. A tick
//!   only journals the next intent ([`ScheduleAction::Ordered`]) and the
//!   broker polls it like a manual order.
//! * Never retried by a tick: a step whose outcome is unknown
//!   (`outcome_unknown`), a retire already asked [`MAX_RETIRE_ATTEMPTS`] times,
//!   a retire whose adapter reports it unsupported, and a retire the provider
//!   confirmed but outstanding leases block. A human reconciles those.
//! * A failed rotation leaves the old credential active. It is never reported
//!   rotated: [`ScheduleAction::Complete`] is returned only for a job whose
//!   provider retirement was confirmed.
//!
//! * The daemon drives the tick on a timer (`rotation_timer.rs`, feature
//!   `ccsd-daemon-runs-scheduled-rotation`). The timer is a caller like any
//!   other: it adds no authority and no state.
//! * What the last tick did for each schedule is kept in memory only to be
//!   shown ([`Runtime::rotation_schedules`], wire types 160 and 161,
//!   `ccsd-ctl rotation schedules`). No decision reads it. A refusal that only
//!   the tick can produce ([`Refusal::Schedule`]) is audited as
//!   [`AuditAction::ScheduleRefused`] once per change of refusal, not once per
//!   tick, so a standing refusal does not fill the journal. A restart audits
//!   it once more. A refusal a step returns (policy, quorum, overlap) is
//!   already audited by that step.
//!
//! Not proven by anything here: a real provider, a real clock, or the overlap
//! cap's interaction.

use std::collections::BTreeSet;

use super::*;
use crate::pg_rotation::ROTATION_COVERAGE;

/// Shortest interval a schedule may name.
pub const MIN_SCHEDULE_INTERVAL_SECS: u64 = 60;
/// Longest interval a schedule may name.
pub const MAX_SCHEDULE_INTERVAL_SECS: u64 = 366 * 86_400;
/// Most retries a schedule may allow in one window.
pub const MAX_SCHEDULE_RETRIES: u8 = 3;
/// Most schedules the runtime keeps.
pub const MAX_SCHEDULES: usize = 256;

/// One row of a coverage list: adapter, stage, canary, retire, note.
type CoverageRow = (&'static str, bool, bool, bool, &'static str);

/// What one adapter implements, from its own coverage list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterCoverage {
    pub stage_rotation: bool,
    pub canary: bool,
    pub retire: bool,
}

/// Coverage lists of the fixture adapters of the tests. Real adapters ship
/// theirs beside the adapter ([`ROTATION_COVERAGE`] in `pg_rotation.rs`).
#[cfg(any(test, feature = "test-fixture-rotation-adapter"))]
pub const FIXTURE_COVERAGE: &[CoverageRow] = &[
    ("fixture-rotation", true, true, true, "all three"),
    ("fixture-no-canary", true, false, true, "no canary"),
    ("fixture-no-retire", true, true, false, "no retirement"),
];

/// The coverage the adapter `name` ships, or `None` when no list names it.
/// Nothing is inferred from another adapter's list.
pub fn adapter_coverage(name: &str) -> Option<AdapterCoverage> {
    let lists: &[&[CoverageRow]] = &[
        ROTATION_COVERAGE,
        #[cfg(any(test, feature = "test-fixture-rotation-adapter"))]
        FIXTURE_COVERAGE,
    ];
    lists
        .iter()
        .flat_map(|l| l.iter())
        .find(|c| c.0 == name)
        .map(|c| AdapterCoverage {
            stage_rotation: c.1,
            canary: c.2,
            retire: c.3,
        })
}

/// One schedule. Operator configuration, approved by the administrator it
/// acts as and re-authorized by typed policy at every step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationSchedule {
    pub id: String,
    pub path: String,
    /// The administrator the steps run as. Typed policy must allow `Rotate`
    /// for this UID and `path`.
    pub actor_uid: u32,
    /// Window starts are `anchor + k * interval_secs`.
    pub anchor: u64,
    pub interval_secs: u64,
    /// The window: only inside `[start, start + window_secs)` does a tick
    /// start a job or advance it to activation.
    pub window_secs: u64,
    /// Retries of a failed job, or of a failed retire, per window.
    pub max_retries: u8,
    /// The job deadline each started job carries.
    pub job_deadline_secs: u64,
    /// The overlap cap each started job carries (ADR 0007): the old version
    /// is retired only after it, and core's own bound and the `Rotate` rule's
    /// smaller one still apply at the start.
    pub overlap_secs: u64,
}

/// Why a schedule was refused. Never a default: each has its own code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScheduleFault {
    /// The secret's adapter is not named, or its coverage list lacks stage or
    /// canary (or no list names it).
    UnsupportedAdapter = 0,
    /// The adapter cannot retire the old version: a scheduled rotation would
    /// leave the old credential live.
    NoRetirement = 1,
    /// A Tier 2 secret needs a quorum bundle per step.
    Tier2NeedsQuorum = 2,
    /// Not a bounded schedule, an unlisted administrator, or a repeated id.
    BadSchedule = 3,
    /// The path holds no secret.
    NoSuchSecret = 4,
}

impl ScheduleFault {
    pub const COUNT: u16 = 5;
}

/// What a tick did for one schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleAction {
    /// Before the anchor.
    NotDue,
    /// The window closed and no job was started in it.
    Missed,
    Started {
        job: [u8; 16],
    },
    /// The next provider effect's intent is journaled for the broker.
    Ordered {
        job: [u8; 16],
        step: RotationStep,
    },
    Activated {
        job: [u8; 16],
    },
    /// The job is active and the overlap cap has not ended: the old version
    /// is retired at `until`, never before.
    Overlapping {
        job: [u8; 16],
        until: u64,
    },
    /// An effect awaits its broker's report.
    InFlight {
        job: [u8; 16],
    },
    /// A job before activation is past its window: nothing advances it.
    WindowClosed {
        job: [u8; 16],
    },
    /// The job needs a human: unknown outcome, retire attempts used or
    /// retire unsupported, or old leases outstanding.
    NeedsHuman {
        job: [u8; 16],
    },
    /// The provider confirmed every step: the only action that says rotated.
    Complete {
        job: [u8; 16],
    },
    /// The window's retries are used. The old credential is still active.
    GaveUp {
        attempts: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOutcome {
    pub id: String,
    pub path: String,
    pub action: Result<ScheduleAction, Refusal>,
}

/// What the last tick did for one schedule. Shown, never read by a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastTick {
    pub time: u64,
    pub action: Result<ScheduleAction, Refusal>,
}

/// One schedule as [`Runtime::rotation_schedules`] shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleView {
    pub id: String,
    pub path: String,
    pub actor_uid: u32,
    pub interval_secs: u64,
    pub window_secs: u64,
    /// The start of the next window that has no job yet, or now when the open
    /// window has none.
    pub next_due: u64,
    /// 0 until a tick has run since this daemon started.
    pub last_tick: u64,
    pub last: Option<Result<ScheduleAction, Refusal>>,
}

impl ScheduleAction {
    /// A short stable name for a view.
    pub fn name(&self) -> String {
        match self {
            Self::NotDue => "not_due".into(),
            Self::Missed => "missed".into(),
            Self::Started { .. } => "started".into(),
            Self::Ordered { step, .. } => format!("ordered_{}", format!("{step:?}").to_lowercase()),
            Self::Activated { .. } => "activated".into(),
            Self::Overlapping { .. } => "overlapping".into(),
            Self::InFlight { .. } => "in_flight".into(),
            Self::WindowClosed { .. } => "window_closed".into(),
            Self::NeedsHuman { .. } => "needs_human".into(),
            Self::Complete { .. } => "complete".into(),
            Self::GaveUp { .. } => "gave_up".into(),
        }
    }

    /// The job the action names, if any.
    pub fn job(&self) -> Option<[u8; 16]> {
        match self {
            Self::Started { job }
            | Self::Ordered { job, .. }
            | Self::Activated { job }
            | Self::Overlapping { job, .. }
            | Self::InFlight { job }
            | Self::WindowClosed { job }
            | Self::NeedsHuman { job }
            | Self::Complete { job } => Some(*job),
            Self::NotDue | Self::Missed | Self::GaveUp { .. } => None,
        }
    }
}

fn sf(f: ScheduleFault) -> Refusal {
    Refusal::Schedule(f)
}

impl RotationSchedule {
    /// Checks the bounds of one schedule against the administrators.
    pub fn validate(&self, admins: &BTreeSet<u32>) -> Result<(), Refusal> {
        let id_ok = !self.id.is_empty()
            && self.id.len() <= 64
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
        let ok = id_ok
            && self.path.starts_with('/')
            && !self.path.contains('*')
            && (MIN_SCHEDULE_INTERVAL_SECS..=MAX_SCHEDULE_INTERVAL_SECS)
                .contains(&self.interval_secs)
            && self.window_secs >= 1
            && self.window_secs <= self.interval_secs
            && self.max_retries <= MAX_SCHEDULE_RETRIES
            && self.job_deadline_secs >= 1
            && self.overlap_secs >= 1
            && self.job_deadline_secs <= MAX_ROTATION_JOB_SECS
            && admins.contains(&self.actor_uid);
        if ok {
            Ok(())
        } else {
            Err(sf(ScheduleFault::BadSchedule))
        }
    }
}

/// What the coverage checks decide for a secret of `identity`.
pub(super) fn coverage_gate(cfg: &Config, identity: &str, tier: u8) -> Result<(), Refusal> {
    if tier >= 2 {
        return Err(sf(ScheduleFault::Tier2NeedsQuorum));
    }
    #[cfg(test)]
    if cfg.defeat_schedule_coverage {
        return Ok(());
    }
    let cov = cfg
        .rotation_adapters
        .get(identity)
        .and_then(|name| adapter_coverage(name))
        .filter(|_| cfg.rotation_providers.contains(identity));
    match cov {
        None => Err(sf(ScheduleFault::UnsupportedAdapter)),
        Some(c) if !c.retire => Err(sf(ScheduleFault::NoRetirement)),
        Some(c) if !c.stage_rotation || !c.canary => Err(sf(ScheduleFault::UnsupportedAdapter)),
        Some(_) => Ok(()),
    }
}

impl Runtime {
    /// Runs every configured schedule once and reports what each did. The
    /// caller (a timer) calls it as often as it likes: a tick that has nothing
    /// to do changes nothing, and a window is never started twice.
    pub fn scheduled_rotation_tick(&self) -> Result<Vec<ScheduleOutcome>, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let mut schedules = g.cfg.rotation_schedules.clone();
        schedules.sort_by(|a, b| a.id.cmp(&b.id));
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (n, s) in schedules.iter().enumerate() {
            let dup = !seen.insert(s.id.clone());
            let action = if dup || n >= MAX_SCHEDULES {
                Err(sf(ScheduleFault::BadSchedule))
            } else {
                g.tick_one(s)
            };
            // A step that could not be written ends the tick by name.
            g.unfaulted()?;
            g.note_tick(s, &action)?;
            out.push(ScheduleOutcome {
                id: s.id.clone(),
                path: s.path.clone(),
                action,
            });
        }
        Ok(out)
    }

    /// Each configured schedule with its next due time and what the last tick
    /// did. For an administrator, a responder or a monitor.
    pub fn rotation_schedules(&self, uid: u32) -> Result<Vec<ScheduleView>, Refusal> {
        let g = self.guard()?;
        if !g.may_see_fingerprints(uid) && !g.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        let now = g.now()?;
        let mut schedules = g.cfg.rotation_schedules.clone();
        schedules.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(schedules
            .iter()
            .take(MAX_SCHEDULES)
            .map(|s| {
                let last = g.schedule_last.get(&s.id);
                ScheduleView {
                    id: s.id.clone(),
                    path: s.path.clone(),
                    actor_uid: s.actor_uid,
                    interval_secs: s.interval_secs,
                    window_secs: s.window_secs,
                    next_due: g.next_due(s, now),
                    last_tick: last.map_or(0, |l| l.time),
                    last: last.map(|l| l.action.clone()),
                }
            })
            .collect())
    }
}

impl Inner {
    /// The start of the next window with no job for `s`, or `now` when the
    /// open window has none. Read from the journaled jobs, like a tick.
    fn next_due(&self, s: &RotationSchedule, now: u64) -> u64 {
        if s.interval_secs == 0 || now < s.anchor {
            return s.anchor;
        }
        let slot_start = s.anchor + (now - s.anchor) / s.interval_secs * s.interval_secs;
        let served = self
            .rotations
            .values()
            .any(|j| j.path == s.path && j.started >= slot_start);
        if !served && now < slot_start.saturating_add(s.window_secs) {
            now
        } else {
            slot_start.saturating_add(s.interval_secs)
        }
    }

    /// Remembers what a tick did, to show it, and audits a refusal only the
    /// tick can produce when it differs from the last one shown.
    /// A refusal that cannot be recorded is not remembered, so a later tick
    /// records it. Neither is a tick whose journal or random source failed
    /// (`Unavailable`): it may hide a refusal that has no record.
    fn note_tick(
        &mut self,
        s: &RotationSchedule,
        action: &Result<ScheduleAction, Refusal>,
    ) -> Result<(), Refusal> {
        if matches!(action, Err(Refusal::Unavailable)) {
            return Ok(());
        }
        let time = (self.cfg.clock)().max(self.high_water);
        let repeat = match (action, self.schedule_last.get(&s.id).map(|l| &l.action)) {
            (Err(a), Some(Err(b))) => a == b,
            _ => false,
        };
        if let (Err(why @ Refusal::Schedule(_)), false) = (action, repeat) {
            let mut h = Sha256::new();
            h.update(b"ccsd-rotation-schedule-v1");
            h.update(s.id.as_bytes());
            let mut id = [0u8; 16];
            id.copy_from_slice(&h.finalize()[..16]);
            let recorded: Result<(), Refusal> =
                self.refuse(s.actor_uid, AuditAction::ScheduleRefused, id, why.clone());
            // Any other answer says no record was written.
            if recorded.as_ref() != Err(why) {
                return recorded;
            }
        }
        self.schedule_last.insert(
            s.id.clone(),
            LastTick {
                time,
                action: action.clone(),
            },
        );
        Ok(())
    }

    /// Test-only: a finished-looking window reports `Complete` for a job
    /// that never completed.
    #[cfg(test)]
    fn defeat_schedule_done(&self) -> bool {
        self.cfg.defeat_schedule_done
    }

    #[cfg(not(test))]
    fn defeat_schedule_done(&self) -> bool {
        false
    }

    /// Test-only (feature `test-defeat-schedule-window`): the tick forgets
    /// every job that is no longer live, so a window that already ran starts
    /// again. The defeat run of `tests/rotation_schedule_process.rs` sets it.
    #[cfg(feature = "test-defeat-schedule-window")]
    fn defeat_schedule_window(&self) -> bool {
        self.cfg.defeat_schedule_window
    }

    #[cfg(not(feature = "test-defeat-schedule-window"))]
    fn defeat_schedule_window(&self) -> bool {
        false
    }

    fn tick_one(&mut self, s: &RotationSchedule) -> Result<ScheduleAction, Refusal> {
        s.validate(&self.cfg.admins)?;
        let now = self.now()?;
        let found = self
            .vault
            .as_ref()
            .and_then(|v| v.latest_active(&s.path))
            .map(|e| (e.tier, e.provider.clone()));
        let Some((tier, identity)) = found else {
            return Err(sf(ScheduleFault::NoSuchSecret));
        };
        coverage_gate(&self.cfg, &identity, tier)?;
        if now < s.anchor {
            return Ok(ScheduleAction::NotDue);
        }
        let slot = |t: u64| s.anchor + (t - s.anchor) / s.interval_secs * s.interval_secs;
        let slot_start = slot(now);
        let in_window = |t: u64| t < slot(t) + s.window_secs;
        // The newest job of this path, and how many started in this window.
        let forget = self.defeat_schedule_window();
        let mut jobs: Vec<(u64, [u8; 16])> = self
            .rotations
            .iter()
            .filter(|(_, j)| j.path == s.path && (!forget || j.live()))
            .map(|(id, j)| (j.started, *id))
            .collect();
        jobs.sort();
        let attempts = jobs.iter().filter(|(t, _)| *t >= slot_start).count();
        let latest = jobs.last().map(|(_, id)| *id);
        let live = jobs
            .iter()
            .find(|(_, id)| self.rotations[id].live())
            .map(|(_, id)| *id);
        if let Some(id) = live {
            return self.drive(s, id, now, &in_window);
        }
        match latest.filter(|id| self.rotations[id].started >= slot_start) {
            Some(id)
                if self.rotations[&id].state == RotationState::Complete
                    || self.defeat_schedule_done() =>
            {
                Ok(ScheduleAction::Complete { job: id })
            }
            // A failed job: only a retry inside the window and the bound.
            Some(_) if attempts > usize::from(s.max_retries) => {
                Ok(ScheduleAction::GaveUp { attempts })
            }
            _ if !in_window(now) => Ok(ScheduleAction::Missed),
            _ => {
                let job_id = random16()?;
                let v = self.start_locked(
                    s.actor_uid,
                    &s.path,
                    None,
                    s.job_deadline_secs,
                    s.overlap_secs,
                    job_id,
                    false,
                )?;
                Ok(ScheduleAction::Started { job: v.job_id })
            }
        }
    }

    /// Takes the next step of the live job `id`, or says why not.
    fn drive(
        &mut self,
        s: &RotationSchedule,
        id: [u8; 16],
        now: u64,
        in_window: &dyn Fn(u64) -> bool,
    ) -> Result<ScheduleAction, Refusal> {
        let job = self.rotations[&id].clone();
        if job.pending.is_some() {
            return Ok(ScheduleAction::InFlight { job: id });
        }
        let step = match job.state {
            RotationState::Requested => RotationStep::Stage,
            RotationState::Staged => RotationStep::Canary,
            RotationState::CanaryPassed => RotationStep::Activate,
            RotationState::Active => {
                let until = job.activated_at.saturating_add(job.overlap_secs);
                if now < until {
                    return Ok(ScheduleAction::Overlapping { job: id, until });
                }
                RotationStep::Retire
            }
            RotationState::Retiring => {
                // A retry only of a retire that definitely did not finish, and
                // only within the bound. Leases, an unsupported retire and the
                // job's own attempt cap wait for a human.
                let retry_ok = matches!(
                    job.retire_status(),
                    RetireStatus::Failed | RetireStatus::Pending | RetireStatus::Residual
                ) && job.retire_attempts <= s.max_retries;
                if !retry_ok {
                    return Ok(ScheduleAction::NeedsHuman { job: id });
                }
                RotationStep::Retire
            }
            // Unknown outcome: reconcile asks the provider, never a tick.
            _ => return Ok(ScheduleAction::NeedsHuman { job: id }),
        };
        // Before activation a job moves only inside its window. After it the
        // old credential must still be retired, whatever the clock says.
        if step != RotationStep::Retire && !in_window(now) {
            return Ok(ScheduleAction::WindowClosed { job: id });
        }
        match self.advance_locked(s.actor_uid, id, step, false)? {
            RotationAdvance::Activated => Ok(ScheduleAction::Activated { job: id }),
            RotationAdvance::Order(_) => Ok(ScheduleAction::Ordered { job: id, step }),
        }
    }
}
