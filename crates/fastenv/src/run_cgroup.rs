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

/// One run's cgroup. Dropping it kills every process in it and removes it.
#[derive(Debug)]
pub struct RunCgroup {
    pub path: PathBuf,
}

fn refuse(what: String) -> Refusal {
    Refusal::Unsupported { what }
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
        let available =
            std::fs::read_to_string(root.join("cgroup.controllers")).unwrap_or_default();
        let enabled =
            std::fs::read_to_string(root.join("cgroup.subtree_control")).unwrap_or_default();
        for c in limits.controllers() {
            if !available.split_whitespace().any(|a| a == c) {
                return Err(refuse(format!(
                    "the job asks for a {c} limit, and the {c} controller is not delegated at {}",
                    root.display()
                )));
            }
            if !enabled.split_whitespace().any(|a| a == c) {
                std::fs::write(root.join("cgroup.subtree_control"), format!("+{c}")).map_err(
                    |e| {
                        refuse(format!(
                            "the job asks for a {c} limit, and {c} cannot be enabled at {} ({e})",
                            root.display()
                        ))
                    },
                )?;
            }
        }
        let path = root.join(format!("fastenv-{run_id}"));
        std::fs::create_dir(&path).map_err(|e| {
            refuse(format!(
                "the run cgroup {} cannot be created ({e})",
                path.display()
            ))
        })?;
        let cg = RunCgroup { path };
        for (file, value) in limits.files() {
            std::fs::write(cg.path.join(file), &value).map_err(|e| {
                refuse(format!(
                    "the job asks for {file} {value}, and it cannot be written at {} ({e})",
                    cg.path.display()
                ))
            })?;
        }
        Ok(cg)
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
                ("memory.swap.max", "0".to_owned())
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
