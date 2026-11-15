//! The daemon's scheduled-rotation timer (ADR 0007, "Scheduled rotation";
//! feature `ccsd-daemon-runs-scheduled-rotation`).
//!
//! One thread calls [`Runtime::scheduled_rotation_tick`] every `period`. The
//! timer is a caller, nothing more: it holds no schedule, no clock and no
//! state of its own. The schedules come from [`Config::rotation_schedules`],
//! the clock a tick reads is the runtime's own (`Config::clock`, injectable),
//! and what was done in a window is read from the journaled jobs. So a timer
//! that ticks twice per interval, a timer that restarts with the daemon and a
//! timer that falls behind all see the same journal and cannot start a second
//! rotation in a window.
//!
//! The thread logs one line when the result for a schedule changes, never one
//! per tick. It ends on [`RotationTimer::stop`], which joins it and so lets go
//! of the runtime before the store closes.
//!
//! Also here: the `--rotation-schedule FILE` reader the daemon uses.
//!
//! Not proven by anything here: a real provider, or a timer that survives a
//! host suspend (a tick after a suspend sees the real clock, and a window it
//! missed is `Missed`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Deserialize;

use crate::runtime::{RotationSchedule, Runtime, ScheduleAction};

/// The shortest period a timer runs at.
pub const MIN_TICK_PERIOD: Duration = Duration::from_millis(50);
/// The period the daemon uses when none is given.
pub const DEFAULT_TICK_PERIOD: Duration = Duration::from_secs(30);

/// A line sink, as the daemon's other threads use.
pub type TimerLog = Arc<dyn Fn(&str) + Send + Sync>;

/// A running timer. Dropping it stops it.
pub struct RotationTimer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RotationTimer {
    /// Starts the thread. The first tick is at once.
    pub fn start(
        rt: Arc<Runtime>,
        period: Duration,
        log: TimerLog,
    ) -> std::io::Result<RotationTimer> {
        let period = period.max(MIN_TICK_PERIOD);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("ccsd-rotation-timer".into())
            .spawn(move || {
                let mut shown: BTreeMap<String, String> = BTreeMap::new();
                while !flag.load(Ordering::SeqCst) {
                    tick_once(&rt, &mut shown, &*log);
                    std::thread::park_timeout(period);
                }
            })?;
        Ok(RotationTimer {
            stop,
            handle: Some(handle),
        })
    }

    /// Ends the thread and waits for it. After this no tick runs and the
    /// runtime reference the thread held is gone.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

impl Drop for RotationTimer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One tick, and one log line per schedule whose result changed.
fn tick_once(rt: &Runtime, shown: &mut BTreeMap<String, String>, log: &dyn Fn(&str)) {
    let outcomes = match rt.scheduled_rotation_tick() {
        Ok(o) => o,
        Err(why) => {
            let line = format!("rotation tick refused: {why:?}");
            if shown.insert(String::new(), line.clone()).as_deref() != Some(line.as_str()) {
                log(&line);
            }
            return;
        }
    };
    shown.remove("");
    for o in outcomes {
        let line = match &o.action {
            Ok(a) => describe(a),
            Err(why) => format!("refused: {why:?}"),
        };
        if shown.insert(o.id.clone(), line.clone()).as_deref() != Some(line.as_str()) {
            log(&format!(
                "rotation schedule {:?} for {}: {line}",
                o.id, o.path
            ));
        }
    }
}

fn describe(a: &ScheduleAction) -> String {
    match a.job() {
        Some(j) => format!(
            "{} (job {})",
            a.name(),
            j.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ),
        None => a.name(),
    }
}

/// The JSON a `--rotation-schedule` file holds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleFile {
    id: String,
    path: String,
    actor_uid: u32,
    anchor: u64,
    interval_secs: u64,
    window_secs: u64,
    max_retries: u8,
    job_deadline_secs: u64,
    overlap_secs: u64,
}

/// Reads one schedule file. The bounds are checked against `admins` too, so a
/// schedule that could never run is refused at start, by name.
pub fn schedule_from_file(
    file: &str,
    admins: &std::collections::BTreeSet<u32>,
) -> Result<RotationSchedule, String> {
    let bad = |e: String| format!("--rotation-schedule {file:?}: {e}");
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let f: ScheduleFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let s = RotationSchedule {
        id: f.id,
        path: f.path,
        actor_uid: f.actor_uid,
        anchor: f.anchor,
        interval_secs: f.interval_secs,
        window_secs: f.window_secs,
        max_retries: f.max_retries,
        job_deadline_secs: f.job_deadline_secs,
        overlap_secs: f.overlap_secs,
    };
    s.validate(admins).map_err(|_| {
        bad("not a bounded schedule: check id, path, interval, window, retries, deadline, overlap and that actor_uid is an --admin".into())
    })?;
    Ok(s)
}

/// One `--rotation-adapter PROVIDER=NAME`. The name must be one a coverage
/// list holds, and a provider names one adapter.
pub fn rotation_adapter_arg(v: &str, into: &mut BTreeMap<String, String>) -> Result<(), String> {
    let (p, n) = v
        .split_once('=')
        .ok_or_else(|| format!("--rotation-adapter: expected PROVIDER=NAME, got {v:?}"))?;
    if crate::runtime::adapter_coverage(n).is_none() {
        return Err(format!("--rotation-adapter: no coverage list names {n:?}"));
    }
    if into.insert(p.into(), n.into()).is_some() {
        return Err(format!("--rotation-adapter {p:?} is given twice"));
    }
    Ok(())
}

/// `--rotation-tick-ms`.
pub fn rotation_tick_arg(v: &str) -> Result<Duration, String> {
    let ms: u64 = v
        .parse()
        .map_err(|_| format!("--rotation-tick-ms: not a whole number of milliseconds: {v:?}"))?;
    match Duration::from_millis(ms) {
        d if d < MIN_TICK_PERIOD => Err("--rotation-tick-ms: at least 50".into()),
        d => Ok(d),
    }
}

/// Every `--rotation-schedule` file, with the cross-checks: each adapter flag
/// names a `--rotation-provider`, and no schedule id repeats.
pub fn rotation_schedules_from(
    files: &[String],
    admins: &std::collections::BTreeSet<u32>,
    providers: &std::collections::BTreeSet<String>,
    adapters: &BTreeMap<String, String>,
) -> Result<Vec<RotationSchedule>, String> {
    if let Some(p) = adapters.keys().find(|p| !providers.contains(*p)) {
        return Err(format!(
            "--rotation-adapter {p:?} is not a --rotation-provider"
        ));
    }
    let all = files
        .iter()
        .map(|f| schedule_from_file(f, admins))
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids = std::collections::BTreeSet::new();
    match all.iter().find(|s| !ids.insert(&s.id)) {
        Some(s) => Err(format!("--rotation-schedule: id {:?} is given twice", s.id)),
        None => Ok(all),
    }
}
