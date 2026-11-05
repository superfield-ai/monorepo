// run_cgroup.rs — the per-run cgroup under the delegated subtree (I-7).
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 3, I-7, and the
//     job contract table in section 4 ("Limits")
//   - crates/fastenv/docs/rootless-design.md evidence 4
//   - crates/fastenv/docs/prd.md RL-5
//
// fastenv makes one cgroup per run under the cgroup v2 subtree systemd
// delegated to the invoking user (user@UID.service), writes the limits, and
// fastenv-ns joins it before it creates any namespace. memory.max is always
// paired with memory.swap.max 0, because a capped workload is swapped, not
// killed, without it. On exit fastenv writes cgroup.kill, so no process of
// the run survives, then removes the cgroup.
//
// A limit the job asks for that this host cannot apply is a refusal by name,
// never a run without the limit (N-6). This is fastenv's own code; it shares
// nothing with melt's unprivileged tier (section 6).

use std::path::{Path, PathBuf};

use crate::grant::Refusal;

/// The limits of one run. `None` leaves the controller unset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    /// memory.max in bytes, with memory.swap.max 0.
    pub memory: Option<u64>,
    /// pids.max.
    pub pids: Option<u64>,
    /// cpu.max as a number of CPUs (quota over a 100 ms period).
    pub cpus: Option<f64>,
    /// cpu.weight, from OCI-style shares.
    pub cpu_weight: Option<u64>,
}

impl Limits {
    pub fn is_empty(&self) -> bool {
        *self == Limits::default()
    }

    /// The controller files and values to write, in order.
    pub fn files(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(m) = self.memory {
            out.push(("memory.max", m.to_string()));
            out.push(("memory.swap.max", "0".to_owned()));
            // Group OOM: one OOM kill takes the whole cgroup, never one process of
            // it, so a workload is not left half alive.
            out.push(("memory.oom.group", "1".to_owned()));
        }
        if let Some(p) = self.pids {
            out.push(("pids.max", p.to_string()));
        }
        if let Some(c) = self.cpus {
            let quota = (c * 100_000.0).round().max(1000.0) as u64;
            out.push(("cpu.max", format!("{quota} 100000")));
        }
        if let Some(w) = self.cpu_weight {
            out.push(("cpu.weight", w.to_string()));
        }
        out
    }

    fn controllers(&self) -> Vec<&'static str> {
        let mut c = Vec::new();
        if self.memory.is_some() {
            c.push("memory");
        }
        if self.pids.is_some() {
            c.push("pids");
        }
        if self.cpus.is_some() || self.cpu_weight.is_some() {
            c.push("cpu");
        }
        c
    }
}

/// Convert OCI cpu shares (2..=262144) to a cgroup v2 cpu.weight (1..=10000),
/// with the formula crun and runc use.
pub fn shares_to_weight(shares: u64) -> u64 {
    let s = shares.clamp(2, 262_144);
    1 + ((s - 2) * 9999) / 262_142
}

/// The delegated subtree of the invoking user: the `user@UID.service` cgroup
/// that holds this process, from /proc/self/cgroup.
pub fn delegation_root(proc_self_cgroup: &str, mount: &Path) -> Option<PathBuf> {
    let line = proc_self_cgroup.lines().find(|l| l.starts_with("0::"))?;
    let rel = line.trim_start_matches("0::");
    let mut path = mount.to_path_buf();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        path.push(part);
        if part.starts_with("user@") && part.ends_with(".service") {
            return Some(path);
        }
    }
    None
}

/// Read-only admission check: every controller `limits` needs is delegated at `root`.
/// It creates nothing and writes nothing. A host with no readable cgroup v2 layer at
/// `root` fails it, because an unreadable controller list proves nothing. Whether
/// `+controller` can then be enabled is decided by `RunCgroup::create_under`, which
/// refuses by name when it cannot.
pub fn check_controllers(root: &Path, limits: &Limits) -> Result<(), Refusal> {
    let available = std::fs::read_to_string(root.join("cgroup.controllers")).map_err(|e| {
        refuse(format!(
            "the controllers at {} cannot be read ({e})",
            root.display()
        ))
    })?;
    for c in limits.controllers() {
        if !available.split_whitespace().any(|a| a == c) {
            return Err(refuse(format!(
                "the job asks for a {c} limit, and the {c} controller is not delegated at {}",
                root.display()
            )));
        }
    }
    Ok(())
}

/// The kernel's own counters for one run cgroup. A file that is absent reads as zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LimitCounters {
    /// cpu.stat nr_throttled: periods in which cpu.max held the group back.
    pub cpu_throttled_periods: u64,
    /// cpu.stat throttled_usec.
    pub cpu_throttled_usec: u64,
    /// memory.events max: times the group hit memory.max (reclaim, not death).
    pub memory_at_limit: u64,
    /// memory.events oom_kill: processes the OOM killer killed in the group.
    pub oom_kill: u64,
    /// memory.events oom_group_kill: group-wide OOM kills (memory.oom.group).
    pub oom_group_kill: u64,
    /// pids.events max: forks refused because pids.max was reached.
    pub pids_refused: u64,
}

/// What a counter movement means. Only `OomKilled` ends a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitEvent {
    /// cpu.max slowed the group. Nothing was killed and nothing exited.
    CpuThrottled { periods: u64, usec: u64 },
    /// The group reached memory.max and was reclaimed. Nothing was killed by this alone.
    MemoryAtLimit { times: u64 },
    /// The OOM killer ended processes. `group` is true for a whole-group kill.
    OomKilled { kills: u64, group: bool },
    /// The kernel refused to create processes. No existing process exited.
    PidCreationRefused { times: u64 },
}

impl LimitEvent {
    /// Whether this event is itself an exit of a workload process. Throttling,
    /// reaching the memory limit and refused forks are not: the caller must not
    /// invent an exit status for them.
    pub fn is_exit(&self) -> bool {
        matches!(self, LimitEvent::OomKilled { .. })
    }
}

fn field(text: &str, key: &str) -> u64 {
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Parse the three kernel files. Pure, for tests without a cgroup.
pub fn parse_counters(cpu_stat: &str, memory_events: &str, pids_events: &str) -> LimitCounters {
    LimitCounters {
        cpu_throttled_periods: field(cpu_stat, "nr_throttled"),
        cpu_throttled_usec: field(cpu_stat, "throttled_usec"),
        memory_at_limit: field(memory_events, "max"),
        oom_kill: field(memory_events, "oom_kill"),
        oom_group_kill: field(memory_events, "oom_group_kill"),
        pids_refused: field(pids_events, "max"),
    }
}

/// Read a run cgroup's counters.
pub fn read_counters(cgroup: &Path) -> LimitCounters {
    let read = |f: &str| std::fs::read_to_string(cgroup.join(f)).unwrap_or_default();
    parse_counters(
        &read("cpu.stat"),
        &read("memory.events"),
        &read("pids.events"),
    )
}

/// The events between two readings, in a fixed order. Counters that did not move
/// produce no event. A counter that went down (a recreated cgroup) produces none.
pub fn events_between(before: &LimitCounters, after: &LimitCounters) -> Vec<LimitEvent> {
    let mut out = Vec::new();
    let up = |a: u64, b: u64| b.saturating_sub(a);
    let periods = up(before.cpu_throttled_periods, after.cpu_throttled_periods);
    if periods > 0 {
        out.push(LimitEvent::CpuThrottled {
            periods,
            usec: up(before.cpu_throttled_usec, after.cpu_throttled_usec),
        });
    }
    let at = up(before.memory_at_limit, after.memory_at_limit);
    if at > 0 {
        out.push(LimitEvent::MemoryAtLimit { times: at });
    }
    let kills = up(before.oom_kill, after.oom_kill);
    let group = up(before.oom_group_kill, after.oom_group_kill);
    if kills > 0 || group > 0 {
        out.push(LimitEvent::OomKilled {
            kills: kills.max(group),
            group: group > 0,
        });
    }
    let refused = up(before.pids_refused, after.pids_refused);
    if refused > 0 {
        out.push(LimitEvent::PidCreationRefused { times: refused });
    }
    out
}

/// The prefix of the lifecycle note the version 1 server records when a run cgroup's limit counters
/// moved (`wire_server::record_own_exit`). A client reads it from the snapshot's `note` and the
/// lifecycle event's `data.note`.
pub const LIMIT_NOTE_PREFIX: &str = "limits:";

impl LimitEvent {
    /// The stable name a client matches on.
    pub fn name(&self) -> &'static str {
        match self {
            LimitEvent::CpuThrottled { .. } => "cpu-throttled",
            LimitEvent::MemoryAtLimit { .. } => "memory-at-limit",
            LimitEvent::OomKilled { .. } => "oom-killed",
            LimitEvent::PidCreationRefused { .. } => "pids-refused",
        }
    }
}

/// The note for `events`, or `None` when no counter moved. Each event is its name and its counts,
/// for example `limits: oom-killed kills=1 group=true; pids-refused times=3`.
pub fn limit_note(events: &[LimitEvent]) -> Option<String> {
    if events.is_empty() {
        return None;
    }
    let parts: Vec<String> = events
        .iter()
        .map(|e| match e {
            LimitEvent::CpuThrottled { periods, usec } => {
                format!("{} periods={periods} usec={usec}", e.name())
            }
            LimitEvent::MemoryAtLimit { times } => format!("{} times={times}", e.name()),
            LimitEvent::OomKilled { kills, group } => {
                format!("{} kills={kills} group={group}", e.name())
            }
            LimitEvent::PidCreationRefused { times } => format!("{} times={times}", e.name()),
        })
        .collect();
    Some(format!("{LIMIT_NOTE_PREFIX} {}", parts.join("; ")))
}

/// One run's cgroup. Dropping it kills every process in it and removes it.
#[derive(Debug)]
pub struct RunCgroup {
    pub path: PathBuf,
}

fn refuse(what: String) -> Refusal {
    Refusal::Unsupported { what }
}

/// Make the cgroup `name` under the delegated `root`, with `limits` written,
/// and return its path. The caller owns its lifetime: unlike [`RunCgroup`],
/// nothing is killed or removed when the value is dropped. The version 1
/// lifecycle server uses this, and names an incarnation's cgroup
/// `inc-<incarnation>` (`journal::cgroup_name`), because the journal's durable
/// process identity and `recovery::reconcile` prove membership by that exact
/// name. A daemon that shuts down must not kill a running service, so its
/// cgroups do not die with the value that made them.
pub fn create_cgroup(root: &Path, name: &str, limits: &Limits) -> Result<PathBuf, Refusal> {
    let available = std::fs::read_to_string(root.join("cgroup.controllers")).unwrap_or_default();
    let enabled = std::fs::read_to_string(root.join("cgroup.subtree_control")).unwrap_or_default();
    for c in limits.controllers() {
        if !available.split_whitespace().any(|a| a == c) {
            return Err(refuse(format!(
                "the job asks for a {c} limit, and the {c} controller is not delegated at {}",
                root.display()
            )));
        }
        if !enabled.split_whitespace().any(|a| a == c) {
            std::fs::write(root.join("cgroup.subtree_control"), format!("+{c}")).map_err(|e| {
                refuse(format!(
                    "the job asks for a {c} limit, and {c} cannot be enabled at {} ({e})",
                    root.display()
                ))
            })?;
        }
    }
    let path = root.join(name);
    std::fs::create_dir(&path).map_err(|e| {
        refuse(format!(
            "the run cgroup {} cannot be created ({e})",
            path.display()
        ))
    })?;
    for (file, value) in limits.files() {
        std::fs::write(path.join(file), &value).map_err(|e| {
            refuse(format!(
                "the job asks for {file} {value}, and it cannot be written at {} ({e})",
                path.display()
            ))
        })?;
    }
    Ok(path)
}

impl RunCgroup {
    /// Make the run cgroup `fastenv-<run_id>` under the delegated subtree
    /// and write `limits`.
    pub fn create(run_id: &str, limits: &Limits) -> Result<RunCgroup, Refusal> {
        let cgroup = std::fs::read_to_string("/proc/self/cgroup")
            .map_err(|e| refuse(format!("the cgroup layer cannot be read ({e})")))?;
        let root = delegation_root(&cgroup, Path::new("/sys/fs/cgroup")).ok_or_else(|| {
            refuse(
                "the job asks for cgroup limits, and this process is not under a \
                 delegated user@UID.service cgroup"
                    .to_owned(),
            )
        })?;
        Self::create_under(&root, run_id, limits)
    }

    /// As `create`, under an explicit delegated cgroup directory.
    pub fn create_under(root: &Path, run_id: &str, limits: &Limits) -> Result<RunCgroup, Refusal> {
        Self::create_named(root, &format!("fastenv-{run_id}"), limits)
    }

    /// As `create_under`, with the cgroup directory named outright, and killed
    /// and removed when the value is dropped.
    pub fn create_named(root: &Path, name: &str, limits: &Limits) -> Result<RunCgroup, Refusal> {
        Ok(RunCgroup {
            path: create_cgroup(root, name, limits)?,
        })
    }

    /// Kill every process in the cgroup and wait until it is empty.
    pub fn kill_all(&self) {
        let _ = std::fs::write(self.path.join("cgroup.kill"), b"1");
        for _ in 0..200 {
            let procs = std::fs::read_to_string(self.path.join("cgroup.procs")).unwrap_or_default();
            if procs.trim().is_empty() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

impl Drop for RunCgroup {
    fn drop(&mut self) {
        self.kill_all();
        let _ = std::fs::remove_dir(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_always_capped_with_swap_zero() {
        let l = Limits {
            memory: Some(64 << 20),
            ..Limits::default()
        };
        assert_eq!(
            l.files(),
            vec![
                ("memory.max", "67108864".to_owned()),
                ("memory.swap.max", "0".to_owned()),
                ("memory.oom.group", "1".to_owned())
            ]
        );
    }

    #[test]
    fn cpus_and_pids_map_to_their_files() {
        let l = Limits {
            pids: Some(64),
            cpus: Some(1.5),
            ..Limits::default()
        };
        assert_eq!(
            l.files(),
            vec![
                ("pids.max", "64".to_owned()),
                ("cpu.max", "150000 100000".to_owned())
            ]
        );
        assert!(Limits::default().is_empty());
    }

    #[test]
    fn shares_convert_to_a_weight_in_range() {
        assert_eq!(shares_to_weight(2), 1);
        assert_eq!(shares_to_weight(1024), 39);
        assert_eq!(shares_to_weight(262_144), 10_000);
    }

    #[test]
    fn the_delegation_root_is_the_user_service() {
        let c = "0::/user.slice/user-1003.slice/user@1003.service/app.slice/x.scope\n";
        assert_eq!(
            delegation_root(c, Path::new("/sys/fs/cgroup")),
            Some(PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1003.slice/user@1003.service"
            ))
        );
        assert_eq!(
            delegation_root("0::/system.slice/x\n", Path::new("/c")),
            None
        );
    }

    #[test]
    fn check_controllers_is_read_only_and_refuses_an_absent_or_unreadable_layer() {
        let dir = tempfile::tempdir().unwrap();
        let l = Limits {
            memory: Some(1 << 20),
            pids: Some(8),
            ..Limits::default()
        };
        // No cgroup.controllers file: unreadable proves nothing, so it is a refusal.
        assert!(check_controllers(dir.path(), &l).is_err());
        std::fs::write(dir.path().join("cgroup.controllers"), "cpu pids\n").unwrap();
        let r = check_controllers(dir.path(), &l).unwrap_err();
        assert!(r.to_string().contains("memory controller is not delegated"));
        std::fs::write(dir.path().join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        assert!(check_controllers(dir.path(), &l).is_ok());
        // Nothing was created or written.
        let n = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_limit_note_names_each_moved_counter_and_none_for_no_movement() {
        assert_eq!(limit_note(&[]), None);
        let n = limit_note(&[
            LimitEvent::CpuThrottled {
                periods: 4,
                usec: 900,
            },
            LimitEvent::OomKilled {
                kills: 2,
                group: true,
            },
            LimitEvent::PidCreationRefused { times: 3 },
        ])
        .unwrap();
        assert_eq!(
            n,
            "limits: cpu-throttled periods=4 usec=900; oom-killed kills=2 group=true; pids-refused times=3"
        );
    }

    #[test]
    fn counters_parse_and_only_an_oom_kill_is_an_exit() {
        let before = parse_counters(
            "usage_usec 5\nnr_periods 10\nnr_throttled 1\nthrottled_usec 100\n",
            "low 0\nhigh 0\nmax 2\noom 0\noom_kill 0\noom_group_kill 0\n",
            "max 0\n",
        );
        assert_eq!(before.cpu_throttled_periods, 1);
        let after = parse_counters(
            "nr_throttled 4\nthrottled_usec 900\n",
            "max 5\noom 1\noom_kill 3\noom_group_kill 1\n",
            "max 7\n",
        );
        let ev = events_between(&before, &after);
        assert_eq!(
            ev,
            vec![
                LimitEvent::CpuThrottled {
                    periods: 3,
                    usec: 800
                },
                LimitEvent::MemoryAtLimit { times: 3 },
                LimitEvent::OomKilled {
                    kills: 3,
                    group: true
                },
                LimitEvent::PidCreationRefused { times: 7 },
            ]
        );
        let exits: Vec<_> = ev.iter().filter(|e| e.is_exit()).collect();
        assert_eq!(exits.len(), 1, "throttling and refused forks are not exits");
        // A reset counter yields nothing, and no counters yield nothing.
        assert!(events_between(&after, &before).is_empty());
        assert!(events_between(&LimitCounters::default(), &LimitCounters::default()).is_empty());
    }

    #[test]
    fn an_undelegated_controller_is_a_refusal_by_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cgroup.controllers"), "cpu pids\n").unwrap();
        std::fs::write(dir.path().join("cgroup.subtree_control"), "cpu pids\n").unwrap();
        let l = Limits {
            memory: Some(1 << 20),
            ..Limits::default()
        };
        let r = RunCgroup::create_under(dir.path(), "t", &l).unwrap_err();
        assert!(r.to_string().contains("memory controller is not delegated"));
        assert!(!dir.path().join("fastenv-t").exists());
    }
}
