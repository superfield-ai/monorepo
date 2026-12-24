//! `testreap` with stand-in services: a child test process starts a process that is not its child's to wait for,
//! in a process group of its own as `melt deploy` starts a service, and is then killed with `SIGKILL`.
//!
//! - With the watchdog, the stand-in and its group are gone within a few seconds, and so is the run directory.
//! - Without it (`MELT_TEST_NO_REAPER` names the runs directory), the stand-in outlives the child, and a later
//!   `sweep` removes it and its directory.
//!
//! Every process is found by the run directory on its command line, so nothing else on the host is touched. The
//! runs live in this build's `CARGO_TARGET_TMPDIR`. Defeat run: `MELT_TEST_NO_REAPER=1 cargo test -p melt-runtime
//! --test testreap` fails the first test and names the process that outlived its test.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use melt_runtime::testreap;

/// Names the test a child process runs for, and the runs directory it uses.
const CHILD: &str = "TESTREAP_CHILD";
const RUNS: &str = "TESTREAP_RUNS";
/// How long the watchdog gets: it looks once a second, then kills.
const BOUND: Duration = Duration::from_secs(15);

fn runs(name: &str) -> PathBuf {
    PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("testreap")
    .join(name)
}

/// In the child: a run directory, a stand-in service that names it and has a member that does not, then wait to
/// be killed. Returns `false` in the parent.
fn child_role(name: &str) -> bool {
    if std::env::var_os(CHILD).is_none_or(|v| v != name) {
        return false;
    }
    let runs = PathBuf::from(std::env::var_os(RUNS).unwrap());
    testreap::guard(&runs);
    let dir = runs.join(format!("{}-0", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // The leader names the run. Its `sleep` names nothing, and only the group kill reaches it. Like a service
    // `melt deploy` leaves running, it is never waited for: this process waits only to be killed.
    #[allow(clippy::zombie_processes)]
    let mut service = Command::new("/bin/sh")
        .arg("-c")
        .arg("sleep 600 & echo $!; wait")
        .arg(dir.join("service"))
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let member = BufReader::new(service.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    // `sh` prints the member's pid as soon as it has forked it, and the fork runs `sh` with the leader's command
    // line, which names the run, until it has exec'd `sleep`. The run has its stand-in and a member that names
    // nothing only from then on, so that is when it is reported.
    let deadline = Instant::now() + BOUND;
    while !std::fs::read(format!("/proc/{member}/cmdline")).is_ok_and(|c| c.starts_with(b"sleep\0"))
    {
        assert!(
            Instant::now() < deadline,
            "the group member {member} did not run `sleep` within {BOUND:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("STARTED {} {member} {}", service.id(), dir.display());
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// Start `name` again in a child with `runs`, wait until its stand-in runs, and return the child, the stand-in's
/// pid, its group member's pid, and the run directory.
fn start_child(name: &str, runs: &Path, env: &[(&str, &str)]) -> (Child, i32, i32, PathBuf) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .env(RUNS, runs)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // libtest prints `test <name> ... ` before the test's own output, on the same line.
    let line = lines
        .find_map(|l| {
            l.ok()
                .and_then(|l| l.split_once("STARTED ").map(|(_, r)| r.to_string()))
        })
        .expect("the child never started its stand-in");
    let mut f = line.split_whitespace();
    let service = f.next().unwrap().parse().unwrap();
    let member = f.next().unwrap().parse().unwrap();
    let dir = PathBuf::from(f.next().unwrap());
    (child, service, member, dir)
}

fn running(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit_once(')')
            .and_then(|(_, r)| r.split_whitespace().next())
            .is_some_and(|state| state != "Z")
    })
}

/// Whatever a test left under its runs directory goes, also when it fails.
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = testreap::reap(&format!("{}/", self.0.display()));
        testreap::remove_tree(&self.0);
    }
}

#[test]
fn a_killed_test_process_takes_its_stand_in_service_and_its_group_with_it() {
    if child_role("a_killed_test_process_takes_its_stand_in_service_and_its_group_with_it") {
        return;
    }
    let runs = runs("killed");
    let _cleanup = Cleanup(runs.clone());
    let (mut child, service, member, dir) = start_child(
        "a_killed_test_process_takes_its_stand_in_service_and_its_group_with_it",
        &runs,
        &[],
    );
    let pattern = format!("{}/{}-", runs.display(), child.id());
    assert!(running(service) && running(member));
    // Only the leader names the run: the member is reached by the group kill alone.
    let named = testreap::processes(&pattern);
    assert_eq!(
        named.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        vec![service],
        "only the stand-in {service} should name {pattern}, not its group member {member}: {named:?}"
    );
    child.kill().unwrap();
    child.wait().unwrap();
    let deadline = Instant::now() + BOUND;
    while (running(service) || running(member) || dir.exists()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !running(service) && !running(member),
        "{BOUND:?} after its test process was killed, the stand-in {service} running: {}, its group member \
         {member} running: {}, processes naming the run: {:?}",
        running(service),
        running(member),
        testreap::processes(&pattern)
    );
    assert!(!dir.exists(), "{} is still there", dir.display());
}

#[test]
fn a_sweep_removes_what_a_killed_test_process_left_without_its_watchdog() {
    if child_role("a_sweep_removes_what_a_killed_test_process_left_without_its_watchdog") {
        return;
    }
    let runs = runs("swept");
    let _cleanup = Cleanup(runs.clone());
    let (mut child, service, member, dir) = start_child(
        "a_sweep_removes_what_a_killed_test_process_left_without_its_watchdog",
        &runs,
        &[(testreap::NO_REAPER, runs.to_str().unwrap())],
    );
    child.kill().unwrap();
    child.wait().unwrap();
    // Longer than the watchdog takes: with none, the stand-in is an orphan.
    std::thread::sleep(Duration::from_secs(3));
    assert!(running(service) && running(member) && dir.is_dir());
    // This process's own runs directory entry is not a dead one, and a name that is no run is left alone.
    let own = runs.join(format!("{}-0", std::process::id()));
    let other = runs.join("not-a-run");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let removed = testreap::sweep(&runs, |_| {});
    assert_eq!(removed, vec![dir.clone()]);
    assert!(!running(service) && !running(member));
    assert!(!dir.exists() && own.is_dir() && other.is_dir());
}
