//! Elastic cpu cap for one CI run: `--cpus` follows the host's free share
//! instead of a fixed number.
//!
//! The ceiling is the `--cpus` a project declares in `ci.docker_args`, or the
//! host's usable cores when it declares none. The cap is the lesser of that
//! ceiling and the cores the other live runs leave free. It is computed while
//! holding a node-wide lock and written into this run's own slot file, so a
//! run that starts next reads it as a reservation. The caps of concurrent runs
//! therefore never sum past the usable cores `capacity` already computes.
//!
//! A lone run gets its ceiling. A run that starts beside others gets what they
//! have not taken, and a run with less than the pessimistic floor is refused
//! as busy, the same as an over-capacity admission.

use std::fs::OpenOptions;

use forge_core::SandboxConfig;

use crate::capacity::{JobEstimate, UsableCapacity};
use crate::slots::Slot;

/// The node-wide lock that serializes cap computation. A dot-file so the
/// reservation scan, which reads every file in the slot directory, skips it:
/// its contents are empty, so it never parses as a reservation.
const CAP_LOCK_FILE: &str = ".cpu-cap.lock";

/// The longest a run waits for [`CAP_LOCK_FILE`]. The lock is held only while
/// one cap is computed, so a wait this long means a stuck holder: the waiter
/// refuses by name rather than stall behind another consumer's process
/// (`flowd-tenant-isolation-and-merge-lock-leak`).
pub const CAP_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The cap a run runs with, and the sandbox that carries it.
#[derive(Debug)]
pub struct Capped {
    /// The applied cap in millicores. Recorded in the run's log.
    pub millicores: u64,
    /// The caller's sandbox with `--cpus` replaced by the cap.
    pub sandbox: SandboxConfig,
}

/// Compute this run's cap from the live reservations, record it in `slot`, and
/// return the sandbox that runs with it.
///
/// `floor_millicores` is the least a run may take; it is the pessimistic
/// estimate admission already required to be free. `est` supplies the memory
/// and disk figures that stay in the slot file unchanged.
pub fn apply(
    slot: &mut Slot,
    est: &JobEstimate,
    usable: &UsableCapacity,
    floor_millicores: u64,
    sandbox: &SandboxConfig,
) -> Result<Capped, String> {
    apply_waiting(slot, est, usable, floor_millicores, sandbox, CAP_LOCK_WAIT)
}

/// [`apply`] that waits at most `lock_wait` for the node-wide lock.
pub fn apply_waiting(
    slot: &mut Slot,
    est: &JobEstimate,
    usable: &UsableCapacity,
    floor_millicores: u64,
    sandbox: &SandboxConfig,
    lock_wait: std::time::Duration,
) -> Result<Capped, String> {
    let ceiling = ceiling_millicores(&sandbox.docker_args, usable.cores_millicores);
    let slot_dir = slot.path().parent().unwrap_or(slot.path()).to_path_buf();
    let millicores = {
        // Held until the reservation is written: a second run must read this
        // one's cap, not the estimate it started with.
        let lock_path = slot_dir.join(CAP_LOCK_FILE);
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("cannot lock {}: {}", CAP_LOCK_FILE, e))?;
        forge_sandbox::bounded_lock::lock_bounded(
            &lock,
            forge_sandbox::bounded_lock::LockMode::Exclusive,
            lock_wait,
            &lock_path,
        )?;
        let _lock = lock;
        let others = crate::capacity::running_reserved(&slot_dir, Some(slot.path()));
        let free = usable
            .cores_millicores
            .saturating_sub(others.cpu_millicores);
        let cap = ceiling.min(free);
        if cap < floor_millicores {
            return Err(format!(
                "capacity busy (waiting): {} millicores of cpu free for this run, below its \
                 {} millicore floor; {} of {} usable millicores are held by other runs",
                free, floor_millicores, others.cpu_millicores, usable.cores_millicores
            ));
        }
        slot.reserve(&JobEstimate {
            cpu_millicores: cap,
            memory_bytes: est.memory_bytes,
            disk_bytes: est.disk_bytes,
        })
        .map_err(|e| format!("cannot record cpu cap in {}: {}", slot.path().display(), e))?;
        cap
    };
    let mut capped = sandbox.clone();
    capped.docker_args = without_cpus_flag(&sandbox.docker_args);
    capped.cpus = format!("{:.2}", millicores as f64 / 1000.0);
    Ok(Capped {
        millicores,
        sandbox: capped,
    })
}

/// The most this run may take: the `--cpus` the project declares, or every
/// usable core when it declares none (or declares one that is not a number).
pub fn ceiling_millicores(docker_args: &[String], usable_cores_millicores: u64) -> u64 {
    match forge_sandbox::flag_value(docker_args, &["--cpus"]).and_then(|v| v.parse::<f64>().ok()) {
        Some(cpus) if cpus > 0.0 => (cpus * 1000.0) as u64,
        _ => usable_cores_millicores,
    }
}

/// `docker_args` without any `--cpus`, in either spelling, so the sandbox's
/// own `--cpus` (from the cap) is the one docker receives.
pub fn without_cpus_flag(docker_args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(docker_args.len());
    let mut skip_value = false;
    for arg in docker_args {
        if skip_value {
            skip_value = false;
            continue;
        }
        if arg == "--cpus" {
            skip_value = true;
        } else if !arg.starts_with("--cpus=") {
            kept.push(arg.clone());
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::SandboxConfig;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn declared_cpus_is_the_ceiling_and_absent_means_every_usable_core() {
        assert_eq!(ceiling_millicores(&args(&["--cpus=4"]), 12_000), 4_000);
        assert_eq!(ceiling_millicores(&args(&["--cpus", "2.5"]), 12_000), 2_500);
        assert_eq!(ceiling_millicores(&args(&["-e", "X=1"]), 12_000), 12_000);
        assert_eq!(ceiling_millicores(&args(&["--cpus=junk"]), 12_000), 12_000);
    }

    #[test]
    fn cpus_flag_is_removed_in_both_spellings_and_nothing_else() {
        assert_eq!(
            without_cpus_flag(&args(&["--cpus=4", "-e", "A=1"])),
            args(&["-e", "A=1"])
        );
        assert_eq!(
            without_cpus_flag(&args(&["--cpus", "4", "--memory=8g"])),
            args(&["--memory=8g"])
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-cpu-cap-{}-{}-{:?}",
            name,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn usable(cores_millicores: u64) -> UsableCapacity {
        UsableCapacity {
            cores_millicores,
            memory_bytes: 64 * 1024 * 1024 * 1024,
            disk_bytes: 100 * 1024 * 1024 * 1024,
        }
    }

    fn sandbox(docker_args: &[&str]) -> SandboxConfig {
        SandboxConfig {
            image: "img".to_string(),
            docker_args: args(docker_args),
            ..SandboxConfig::default()
        }
    }

    fn take(dir: &std::path::Path, total: usize) -> crate::slots::Slot {
        let est = JobEstimate::pessimistic(&crate::capacity::Pessimistic::default());
        match crate::slots::acquire_with_reservation(dir, total, Some(&est)).unwrap() {
            crate::slots::Acquired::Slot(s) => s,
            crate::slots::Acquired::Busy { total } => panic!("busy {total}"),
        }
    }

    fn est() -> JobEstimate {
        JobEstimate::pessimistic(&crate::capacity::Pessimistic::default())
    }

    /// A `.cpu-cap.lock` held by a stuck process makes a waiting run refuse by
    /// name inside its bound, and take nothing.
    #[test]
    fn cpu_cap_lock_wait_is_bounded() {
        let dir = scratch("bounded-lock");
        let holder = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(CAP_LOCK_FILE))
            .unwrap();
        holder.lock().unwrap();
        let mut slot = take(&dir, 4);
        let started = std::time::Instant::now();
        let err = apply_waiting(
            &mut slot,
            &est(),
            &usable(12_000),
            1_000,
            &sandbox(&["--cpus=4"]),
            std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{err}"
        );
        assert!(err.contains(".cpu-cap.lock"), "{err}");
        assert!(err.contains("not released within"), "{err}");
        drop(holder);
        apply_waiting(
            &mut slot,
            &est(),
            &usable(12_000),
            1_000,
            &sandbox(&["--cpus=4"]),
            std::time::Duration::from_millis(200),
        )
        .expect("a released lock is taken at once");
    }

    #[test]
    fn a_lone_run_gets_its_ceiling_and_a_run_beside_it_gets_the_share() {
        let dir = scratch("lone-then-share");
        let host = usable(12_000);
        let mut a = take(&dir, 4);
        let first = apply(&mut a, &est(), &host, 1_000, &sandbox(&["--cpus=8"])).unwrap();
        assert_eq!(first.millicores, 8_000, "a lone run takes its ceiling");

        let mut b = take(&dir, 4);
        let second = apply(&mut b, &est(), &host, 1_000, &sandbox(&["--cpus=8"])).unwrap();
        assert_eq!(second.millicores, 4_000, "beside it, only the free share");
    }

    #[test]
    fn a_run_with_less_than_the_floor_free_is_refused_busy_and_takes_nothing() {
        let dir = scratch("floor");
        let host = usable(4_000);
        let mut a = take(&dir, 4);
        apply(&mut a, &est(), &host, 1_000, &sandbox(&["--cpus=4"])).unwrap();
        let mut b = take(&dir, 4);
        let err = apply(&mut b, &est(), &host, 1_000, &sandbox(&["--cpus=4"])).unwrap_err();
        assert!(err.starts_with("capacity busy (waiting)"), "{err}");
    }

    #[test]
    fn concurrent_runs_never_sum_past_host_capacity() {
        // Defeat test: every thread takes a slot and computes its cap while
        // all the others are still holding theirs, so every cap is recorded
        // against live reservations. The caps must never sum past the usable
        // cores, however the threads interleave.
        let dir = scratch("concurrent");
        let host = usable(12_000);
        let runs = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(runs));
        let handles: Vec<_> = (0..runs)
            .map(|_| {
                let dir = dir.clone();
                let barrier = barrier.clone();
                let host = host.clone();
                std::thread::spawn(move || {
                    let mut slot = take(&dir, runs);
                    let capped = apply(&mut slot, &est(), &host, 1_000, &sandbox(&["--cpus=8"]));
                    barrier.wait();
                    capped.map(|c| c.millicores)
                })
            })
            .collect();
        let caps: Vec<u64> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap().ok())
            .collect();
        assert!(!caps.is_empty());
        let sum: u64 = caps.iter().sum();
        assert!(sum <= host.cores_millicores, "caps {caps:?} sum {sum}");
        assert!(caps.iter().all(|c| *c >= 1_000), "{caps:?}");
    }

    #[test]
    fn the_applied_cap_replaces_the_declared_cpus_in_the_sandbox_that_runs() {
        let dir = scratch("applied");
        let host = usable(12_000);
        let mut a = take(&dir, 4);
        let capped = apply(
            &mut a,
            &est(),
            &host,
            1_000,
            &sandbox(&["--cpus=4", "-e", "A=1"]),
        )
        .unwrap();
        assert_eq!(capped.millicores, 4_000);
        assert_eq!(capped.sandbox.cpus, "4.00");
        assert_eq!(capped.sandbox.docker_args, args(&["-e", "A=1"]));
        // The cap is what the next run reads as this run's reservation.
        let reserved = crate::capacity::running_reserved(&dir, None);
        assert_eq!(reserved.cpu_millicores, 4_000);
    }
}
