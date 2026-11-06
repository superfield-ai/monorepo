//! Platform on a host, deployed by `melt deploy` onto melt-runtime's unprivileged tier: the API edge and its Git
//! worker (one image, the edge starts the worker), a digest-pinned OCI image, with no Kubernetes, no Docker daemon,
//! and no root. The proof is the whole loop an operator runs:
//!
//! 1. Postgres runs from melt-runtime's `testpg`: the digest-pinned image, as a plain process of this user.
//! 2. `melt init-host` creates the application roles and stores every role password, the admin's included, in CCSD.
//!    No password is a file. The harness binds a CCSD session for each database workload and starts its Postgres
//!    broker, standing in for what CCSD does not do yet (`common/deployed.rs`, `Brokers`).
//! 3. `melt deploy` seeds the schema in a job, as the admin role through its own broker, then starts Platform with
//!    its token mounted read-only and a `database` block: melt-pg's `MELT_DB_*` name the edge's own broker endpoint,
//!    and Platform holds no database password. No secret is in any environment, and no file holds a database
//!    password. The tier has no mount namespace, so Platform finds its mounts through `MELT_MOUNT_<TARGET>`
//!    (`melt_core::mount`) and the spec names in-container paths.
//! 4. A real `git` client creates, pushes, and clones through the deployed edge, and the registry row is in the
//!    deployed database.
//! 5. The same release again changes nothing.
//! 6. A broken release fails its health check, and the previous release is back, with its repositories.
//! 7. A good upgrade keeps the repositories on the volume.
//!
//! The test runs as an ordinary user. `melt` is capped to the unprivileged tier (`MELT_RUNTIME_TIER`), so it runs
//! the same way as root on a host that opts into root. A host that cannot give the tier (Landlock ABI 4 and a seccomp filter)
//! fails the test by name. It never skips. Each test process keeps its runtime root, layer cache, and scratch files
//! in its own directory under `target/melt-deploy-test/<pid>-<n>`, removed at the end. The `melt` binary is built by
//! this test unless `MELT_BIN` names one.
//!
//! A test process that is killed never unwinds, so its `Host` never stops what it deployed. Two tests kill one with
//! `SIGKILL` after a real deploy, in a child test process with a runs directory of its own:
//!
//! - `a_killed_deploy_test_leaves_no_melt_or_platform_process_behind`: melt-runtime's `testreap` watchdog kills
//!   every `melt` and `superfield-platform` process of the dead process's runs, and removes the runs, within
//!   `REAP_BOUND`. Defeat run: `MELT_TEST_NO_REAPER=<target>/melt-deploy-test-reap-killed` keeps the watchdog from
//!   starting, and the test fails naming the processes that outlived the child.
//! - `a_new_run_removes_the_runs_and_processes_a_killed_run_left`: the child runs without a watchdog, its processes
//!   outlive it, and the next process's `prepare_runs`, which `Host` calls before it starts, stops and removes them.
//!
//! Every process is found by its run directory on its command line, so nothing else on the host is touched.
//!
//! `defeat_run_mounting_the_password_file_again_fails_the_no_secret_scan` puts the interim `app_rw` password file
//! back, mounted into the edge as the harness did before Platform moved to the broker, and the same no-secret scan
//! finds it. The scan is not blind.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use melt_runtime::{testreap, Digest};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use deployed::*;
use melt_pg::Connection;
use support::*;

#[test]
fn platform_deploys_serves_git_rolls_back_a_bad_release_and_upgrades_on_melt_runtime() {
    let h = Host::new();
    let work = h.dir.join("work");

    // 1. Postgres, from melt-runtime's testpg: a plain process of this user from the digest-pinned image.

    // 2. init-host makes the roles and stores every password in CCSD. Each database workload gets its own broker.
    let Secrets { token } = init_host(&h);
    // 3. The release: a seed job, then the edge, on the unprivileged tier, which says so.
    let image1 = write_image(&h.layout, &platform_image("1")).digest;
    let release = |name: &str, digest: &Digest, env: &str| {
        h.spec(name, &h.seed_job(digest), &[h.edge(digest, &token, env)])
    };
    let r1 = release("platform-1", &image1, "");
    let run = h.deploy(&r1);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("launcher tier: unprivileged"),
        "{}",
        run.text
    );
    assert!(run.text.contains("isolation is weak"), "{}", run.text);
    assert!(run.text.contains("job seed: done"), "{}", run.text);
    assert!(
        run.text.contains("release platform-1 is running"),
        "{}",
        run.text
    );
    let (state, edge_pid, current) = h.service(&r1, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image1.to_string().as_str())
    );

    // No secret is in the edge's environment, and it runs as the invoking user: the tier has no user remap.
    let environ = fs::read(format!("/proc/{edge_pid}/environ")).unwrap();
    let environ = String::from_utf8_lossy(&environ).into_owned();
    assert!(!environ.contains(TOKEN), "the token is in the environment");
    assert!(
        environ.contains("PLATFORM_TOKEN_FILE=/run/secrets/token"),
        "{environ}"
    );
    // The edge reaches Postgres through its own CCSD broker, named by melt-pg's settings, and holds no password:
    // not in its environment, not in a file the deploy, init-host or CCSD wrote.
    let brokers = h.brokers();
    let endpoint = brokers.endpoint("platform", APP_ROLE, APP_DB);
    assert!(
        environ.contains("MELT_DB_CREDENTIALS=ccsd-broker"),
        "{environ}"
    );
    assert!(
        environ.contains(&format!("MELT_DB_HOST={}", endpoint.display())),
        "{environ}"
    );
    assert!(
        environ.contains(&format!("MELT_DB_USER={APP_ROLE}")),
        "{environ}"
    );
    assert!(!environ.contains("MELT_DB_PASSWORD"), "{environ}");
    assert!(!environ.contains("PLATFORM_DB_"), "{environ}");
    assert_eq!(
        brokers.leaks(environ.as_bytes()),
        Vec::<usize>::new(),
        "a database password is in the environment"
    );
    assert_eq!(
        brokers.files_with_a_password(&[&h.dir]),
        Vec::<PathBuf>::new()
    );
    assert!(
        !h.root.join("secrets/platform/db-password").exists(),
        "a database password file is mounted"
    );
    let status = fs::read_to_string(format!("/proc/{edge_pid}/status")).unwrap();
    // SAFETY: geteuid takes no arguments.
    let me = unsafe { libc::geteuid() }.to_string();
    assert!(
        status
            .lines()
            .any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(1) == Some(me.as_str())),
        "{status}"
    );

    // 4. Git through the deployed edge, and the registry row in the deployed database.
    let agent = push_and_clone(&h.base(), None, &work, "blank", "first\n");
    let mut conn = Connection::connect(&h.db_options("superfield_app")).unwrap();
    let rows = conn
        .query(
            "select owner, name from repos where name = $1",
            &[Some("blank")],
        )
        .unwrap();
    assert_eq!(
        rows.rows,
        vec![vec![Some("acme".to_string()), Some("blank".to_string())]]
    );

    // 5. The same release again changes nothing.
    let again = h.deploy(&r1);
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(again.text.contains("nothing to change"), "{}", again.text);
    assert!(
        !again.text.contains("job seed"),
        "the seed job ran again: {}",
        again.text
    );
    assert_eq!(h.service(&r1, "platform").1, edge_pid);

    // 6. A release whose server cannot start never becomes healthy, so the old one is put back.
    let image2 = write_image(&h.layout, &platform_image("2")).digest;
    let broken = release(
        "platform-2-broken",
        &image2,
        "      PLATFORM_PAIRING_TTL_SECS: not-a-number\n",
    );
    let run = h.deploy(&broken);
    assert_eq!(run.code, 1, "{}", run.text);
    assert!(
        run.text.contains("platform: rolled back to"),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("release platform-1 is back in place"),
        "{}",
        run.text
    );
    let (state, _, current) = h.service(&r1, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image1.to_string().as_str())
    );
    // The repositories were on the volume, so the old release still has them.
    clone_and_read(
        &h.base(),
        None,
        &work,
        &agent,
        "blank",
        "blank-after-rollback",
        "first\n",
    );
    let log = fs::read_to_string(h.root.join("deploy/deployments.jsonl")).unwrap();
    assert!(log.lines().last().unwrap().contains("rolled-back"), "{log}");

    // 7. The same upgrade without the fault goes through, and the data stays.
    let good = release("platform-2", &image2, "");
    let run = h.deploy(&good);
    assert_eq!(run.code, 0, "{}", run.text);
    let (state, _, current) = h.service(&good, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image2.to_string().as_str())
    );
    clone_and_read(
        &h.base(),
        None,
        &work,
        &agent,
        "blank",
        "blank-after-upgrade",
        "first\n",
    );
    push_and_clone(&h.base(), None, &work, "second", "second\n");

    h.stop(&good);
}

/// Defeat run: put the interim password file back, written to the run's scratch and mounted into the edge the way
/// the harness did before Platform moved to the broker. The deploy still works, because Platform never reads it, and
/// the same no-secret scan that passes above finds the file. The scan is not blind.
#[test]
fn defeat_run_mounting_the_password_file_again_fails_the_no_secret_scan() {
    let h = Host::new();
    let Secrets { token } = init_host(&h);
    let brokers = h.brokers();
    // The password is the application role's, index 1: the admin's is 0.
    let file = h.secret("app-rw-password", &brokers.passwords[1]);
    let image = write_image(&h.layout, &platform_image("1")).digest;
    let spec = h.spec(
        "platform-defeat",
        &h.seed_job(&image),
        &[h.edge_named(
            "platform",
            h.edge_port,
            &image,
            &token,
            "",
            &[("db-password", &file)],
        )],
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.service(&spec, "platform").0, "healthy");
    let found = brokers.files_with_a_password(&[&h.dir]);
    assert!(
        found.contains(&file),
        "the scan missed the password file in the scratch: {found:?}"
    );
    assert!(
        found.iter().any(|f| f.starts_with(h.root.join("secrets"))),
        "the scan missed the deploy's mounted copy of the password: {found:?}"
    );
    h.stop(&spec);
}

/// Names the test a child process deploys for.
const REAP_CHILD: &str = "PLATFORM_DEPLOY_REAP_CHILD";
/// How long the watchdog gets after the test process is gone: it looks once a second, then kills.
const REAP_BOUND: Duration = Duration::from_secs(30);
/// How long a child gets to deploy.
const DEPLOY_LIMIT: Duration = Duration::from_secs(600);

/// In a child started by [`start_deployed_child`] for `name`: deploy one Platform release, the seed job and the
/// edge, print `DEPLOYED <run dir>`, and wait to be killed. Returns `false` in any other process.
fn deployed_child_role(name: &str) -> bool {
    if std::env::var_os(REAP_CHILD).is_none_or(|v| v != name) {
        return false;
    }
    let h = Host::new();
    let Secrets { token } = init_host(&h);
    let image = write_image(&h.layout, &platform_image("1")).digest;
    let spec = h.spec(
        "platform-1",
        &h.seed_job(&image),
        &[h.edge(&image, &token, "")],
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.service(&spec, "platform").0, "healthy");
    println!("DEPLOYED {}", h.dir.display());
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// Start the test `name` again in a child test process whose runs are under `runs`, with `env`, and wait until it
/// has deployed. Returns the child and its run directory.
fn start_deployed_child(name: &str, runs: &Path, env: &[(&str, &str)]) -> (Child, PathBuf) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(REAP_CHILD, name)
        .env(RUNS_ENV, runs)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // libtest prints `test <name> ... ` before the test's own output, on the same line.
            if let Some((_, dir)) = line.split_once("DEPLOYED ") {
                let _ = tx.send(Ok(PathBuf::from(dir.trim())));
                return;
            }
            seen.push(line);
        }
        let _ = tx.send(Err(seen.join("\n")));
    });
    match rx.recv_timeout(DEPLOY_LIMIT) {
        Ok(Ok(dir)) => (child, dir),
        Ok(Err(out)) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the child test process for {name} never deployed:\n{out}");
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the child test process for {name} did not deploy within {DEPLOY_LIMIT:?}");
        }
    }
}

/// The run directories of process `pid` under `runs`.
fn runs_of(runs: &Path, pid: u32) -> Vec<PathBuf> {
    fs::read_dir(runs)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| testreap::owner(p) == Some(pid as i32))
                .collect()
        })
        .unwrap_or_default()
}

/// Whatever a reaper test left under its runs directory goes, also when the test fails.
struct ReapCleanup {
    melt: PathBuf,
    runs: PathBuf,
}

impl Drop for ReapCleanup {
    fn drop(&mut self) {
        testreap::sweep(&self.runs, |run| stop_run(&self.melt, run));
        let _ = testreap::reap(&format!("{}/", self.runs.display()));
        testreap::remove_tree(&self.runs);
    }
}

#[test]
fn a_killed_deploy_test_leaves_no_melt_or_platform_process_behind() {
    let name = "a_killed_deploy_test_leaves_no_melt_or_platform_process_behind";
    if deployed_child_role(name) {
        return;
    }
    let runs = target_dir().join("melt-deploy-test-reap-killed");
    let _cleanup = ReapCleanup {
        melt: melt_binary(),
        runs: runs.clone(),
    };
    let (mut child, dir) = start_deployed_child(name, &runs, &[]);
    let pattern = format!("{}/{}-", runs.display(), child.id());
    let before = testreap::processes(&pattern);
    assert!(
        before
            .iter()
            .any(|(_, c)| c.contains("superfield-platform")),
        "no Platform process names {pattern}: {before:?}"
    );
    // The service's path supervisor is a fork of `melt deploy`, and it names the run's spec.
    assert!(
        before.iter().any(|(_, c)| c.contains("melt deploy")),
        "no melt process names {pattern}: {before:?}"
    );
    assert!(dir.is_dir());

    child.kill().unwrap();
    child.wait().unwrap();
    let deadline = Instant::now() + REAP_BOUND;
    loop {
        let left = testreap::processes(&pattern);
        let dirs = runs_of(&runs, child.id());
        if left.is_empty() && dirs.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{REAP_BOUND:?} after the test process was killed, these processes of its runs still run: {left:?}, \
             and these runs are still there: {dirs:?}. Before the kill they were: {before:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_new_run_removes_the_runs_and_processes_a_killed_run_left() {
    let name = "a_new_run_removes_the_runs_and_processes_a_killed_run_left";
    if deployed_child_role(name) {
        return;
    }
    let runs = target_dir().join("melt-deploy-test-reap-sweep");
    let melt = melt_binary();
    let _cleanup = ReapCleanup {
        melt: melt.clone(),
        runs: runs.clone(),
    };
    // The child starts no watchdog for its runs, as a run killed together with its watchdog would.
    let (mut child, dir) = start_deployed_child(
        name,
        &runs,
        &[(testreap::NO_REAPER, runs.to_str().unwrap())],
    );
    let pattern = format!("{}/{}-", runs.display(), child.id());
    child.kill().unwrap();
    child.wait().unwrap();
    // Longer than a watchdog would take: there is none, so the deployed processes outlive the child.
    std::thread::sleep(Duration::from_secs(3));
    let orphans = testreap::processes(&pattern);
    assert!(
        orphans
            .iter()
            .any(|(_, c)| c.contains("superfield-platform")),
        "the killed run left no Platform process to sweep: {orphans:?}"
    );
    assert!(dir.is_dir());

    // What a test process does before it starts a run.
    prepare_runs(&melt, &runs);
    let left = testreap::processes(&pattern);
    assert!(
        left.is_empty(),
        "these processes of the killed run outlived the sweep: {left:?}"
    );
    assert!(
        runs_of(&runs, child.id()).is_empty(),
        "{} is still there",
        dir.display()
    );
}
