//! `agent-container-reaps-zombies`: the two defaults that keep a round's
//! orphans from eating the container's pid budget — `--init` at pid 1, and a
//! `--pids-limit` sized for a workspace test run rather than docker's own
//! 512. The two container tests at the bottom are the behavioural proof and
//! its defeat run; everything else [`super::docker_argv`] emits is checked in
//! [`super::confine_tests`].

use super::confine_tests::config;
use super::*;

/// `--init` is a default, not a policy: an operator who names it keeps
/// their own value, and `--init=false` is how the defeat run below drops
/// the reaper. One occurrence either way — docker taking the last of two
/// is not something to rest the zombie guarantee on.
#[test]
fn an_operators_own_init_replaces_the_default_rather_than_doubling_it() {
    for theirs in ["--init=false", "--init"] {
        let mut cfg = config("agent:1");
        cfg.docker_args = vec![theirs.to_string()];
        let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
        assert_eq!(
            argv.iter().filter(|a| a.starts_with("--init")).count(),
            1,
            "{} must stand alone: {:?}",
            theirs,
            argv
        );
        assert!(argv.contains(&theirs.to_string()), "{:?}", argv);
    }
}

/// The pid limit is a limit on *tasks*, and the kernel's pids controller
/// uncharges a process when it is reaped rather than when it exits — so
/// an unreaped orphan holds its slot forever. That is the whole shape of
/// `agent-container-reaps-zombies`, and it is the reason the default
/// ceiling is sized for a workspace test run rather than left at
/// docker's 512.
#[test]
fn the_default_pid_ceiling_is_sized_for_a_workspace_test_run() {
    assert_eq!(
        limit_value("", DEFAULT_SANDBOX_PIDS),
        Some("4096"),
        "docker's own 512 did not fit `cargo test --workspace` (measured 2026-10-20)"
    );
    // A configured value still wins, and `unlimited` still emits nothing.
    assert_eq!(limit_value("64", DEFAULT_SANDBOX_PIDS), Some("64"));
    assert_eq!(limit_value(SANDBOX_UNLIMITED, DEFAULT_SANDBOX_PIDS), None);
}

/// The script the two real-container runs below share: orphan 100
/// short-lived children onto pid 1, then make pid 1 a process that
/// provably never calls `wait()`, and have a reporter that outlives that
/// `exec` print the container's own `pids.current` and zombie count.
///
/// The orphans outlive the spawn loop on purpose. If they could exit
/// while the shell is still waiting on a foreground child, the shell's
/// own `wait` could reap an adopted orphan and the defeat run would be a
/// race rather than a demonstration.
fn orphan_reaping_script() -> String {
    r#"
baseline=$(cat /sys/fs/cgroup/pids.current 2>/dev/null || cat /sys/fs/cgroup/pids/pids.current 2>/dev/null || echo -1)
echo "baseline=$baseline"
i=0
while [ "$i" -lt 100 ]; do ( sleep 1 & ) ; i=$((i+1)); done
(
  sleep 3
  after=$(cat /sys/fs/cgroup/pids.current 2>/dev/null || cat /sys/fs/cgroup/pids/pids.current 2>/dev/null || echo -1)
  z=0
  for d in /proc/[0-9]*; do
    st=$(cut -d' ' -f3 "$d/stat" 2>/dev/null)
    if [ "$st" = "Z" ]; then z=$((z+1)); fi
  done
  echo "pids=$after"
  echo "zombies=$z"
) &
exec sleep 6
"#
    .to_string()
}

fn reported(text: &str, key: &str) -> i64 {
    text.lines()
        .find_map(|l| l.trim().strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key}= line in:\n{text}"))
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("unreadable {key}= in:\n{text}\n{e}"))
}

fn run_orphan_reaping(cfg: &SandboxConfig, tag: &str) -> String {
    let dir = {
        sweep_dead_scratch_dirs_7dbc1fbf();
        std::env::temp_dir()
    }
    .join(format!(
        "forge-sandbox-reap-{}-{}-{:?}",
        tag,
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (program, args) = confine(
        cfg,
        &dir,
        &[],
        "sh",
        &["-c".to_string(), orphan_reaping_script()],
    )
    .unwrap();
    let out = Command::new(&program)
        .args(&args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {} {:?}: {}", program, args, e));
    let _ = std::fs::remove_dir_all(&dir);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "container failed:\n{text}");
    text
}

fn alpine3_present() -> bool {
    Command::new("docker")
        .args(["image", "inspect", "alpine:3"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `agent-container-reaps-zombies`, the acceptance criterion: a real
/// confined container orphans 100 short-lived children onto pid 1, and
/// its own `pids.current` comes back to where it started because pid 1
/// reaped every one of them. Nothing accumulates over a round.
#[test]
fn a_confined_container_reaps_100_orphans_and_pids_current_returns_to_baseline() {
    if !docker_available() || !program_answers_version("docker") {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    if !alpine3_present() {
        forge_test_skip::skipping!("alpine:3 is not present locally");
        return;
    }
    let text = run_orphan_reaping(&config("alpine:3"), "init");
    let zombies = reported(&text, "zombies");
    assert_eq!(zombies, 0, "pid 1 left orphans unreaped:\n{text}");
    let baseline = reported(&text, "baseline");
    let after = reported(&text, "pids");
    if baseline > 0 && after > 0 {
        assert!(
            after <= baseline + 8,
            "pids.current did not return to baseline ({baseline} -> {after}):\n{text}"
        );
    }
}

/// The defeat run the criterion is worth nothing without: drop `--init`
/// (`--arg=--init=false`) and the same script leaves ~100 zombies behind,
/// each still charged against `--pids-limit` — the kernel's pids
/// controller uncharges at reap, not at exit. This is the state measured
/// on 2026-10-20, where about 460 of them had built up and the next
/// `cargo test --workspace` could no longer spawn a thread.
#[test]
fn without_init_the_same_orphans_stay_as_zombies_and_hold_their_pid_slots() {
    if !docker_available() || !program_answers_version("docker") {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    if !alpine3_present() {
        forge_test_skip::skipping!("alpine:3 is not present locally");
        return;
    }
    let mut cfg = config("alpine:3");
    cfg.docker_args = vec!["--init=false".to_string()];
    let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
    assert!(
        !argv.contains(&"--init".to_string()),
        "the defeat run still has the reaper: {argv:?}"
    );
    let text = run_orphan_reaping(&cfg, "noinit");
    let zombies = reported(&text, "zombies");
    assert!(
        zombies >= 90,
        "expected ~100 zombies without --init, got {zombies}:\n{text}"
    );
    let baseline = reported(&text, "baseline");
    let after = reported(&text, "pids");
    if baseline > 0 && after > 0 {
        assert!(
            after >= 90,
            "the zombies were expected to still hold their pid slots \
             ({baseline} -> {after}):\n{text}"
        );
    }
}
