//! `melt dev run|hold|up|stop` (feature `melt-dev-run`).
//!
//! Canonical docs: "Dev runs: `melt dev`" in `melt/docs/design/deploy.md`.
//!
//! `plan_*`, `refused_*` and `status_*` run everywhere, the CI lane included: the plan is pure, every refusal but the
//! cgroup one is made before the host is asked for a cgroup, and `status_*` is answered by the test itself, with no
//! server. The refusal of a host with no delegated cgroup runs only on such
//! a host, as the CI image is. `teardown_*` fails a bring-up under a stand-in fastenv-ns that this test builds, so a
//! real throwaway server starts and is torn down. It needs a delegated cgroup v2 subtree. `live_*` is the real thing:
//! the shipped `melt`, the launcher `FASTENV_THROWAWAY_NS` names, the recorded `native-service` run, images this test
//! builds with `melt image build`, and the typical app profile. Where a prerequisite is missing, a test prints
//! `not run:` and returns, which is no evidence. `teardown_*` and `live_*` are named in `ci/not-run-in-ci.tsv`.
//! Advisory developer-host evidence, never protected-runner proof.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use argon2::{Argon2, PasswordHash, PasswordVerifier};
use fastenv::relay::{Declarations, Declared};
use serde_json::{json, Value};

#[allow(dead_code)]
#[path = "../src/dev_plan.rs"]
mod dev_plan;

const TYPICAL: &str = include_str!("fixtures/native/typical-app.yaml");
const TYPICAL_RELAY: &str = include_str!("fixtures/native/typical-app.relay.json");
const TYPICAL_PLAN: &str = include_str!("fixtures/native/typical-app.dev-plan.json");

fn typical() -> Value {
    serde_saphyr::from_str(TYPICAL).expect("the typical profile parses")
}

fn typical_relay() -> Vec<Declared> {
    let relay: Vec<Declared> = serde_json::from_str(TYPICAL_RELAY).expect("the relay file parses");
    Declarations::load(relay.clone()).expect("the relay file is a table a server loads");
    relay
}

// ---- the plan -----------------------------------------------------------------------------------

#[test]
fn plan_of_the_typical_app_is_the_committed_plan() {
    let plan = dev_plan::plan(&typical(), &typical_relay()).expect("a plan");
    let committed: Value = serde_json::from_str(TYPICAL_PLAN).expect("the committed plan parses");
    assert_eq!(plan.to_json(), committed);
}

#[test]
fn plan_deploy_grant_is_the_grant_for_the_spec() {
    let plan = dev_plan::plan(&typical(), &typical_relay()).expect("a plan");
    assert_eq!(plan.grant, dev_plan::grant_for_spec(&typical()));
}

/// The volume rules: a read-only mount, a database broker volume, a lease volume and a scaled service's volume are
/// shared, a scaled service's volumes belong to the scheduler, and a volume a job and a service write belongs to the
/// service's scope.
#[test]
fn plan_volumes_have_the_owner_scope_and_sharing_their_mounts_need() {
    let spec = json!({
        "fastenv": {"deployment": "d"},
        "jobs": [
            {"name": "load", "image": "app@sha256:a", "volumes": {"data": "/d", "socket": "/s"},
             "database": {"role": "r", "volume": "job-broker"}},
        ],
        "services": [
            {"name": "db", "image": "app@sha256:a", "volumes": {"data": "/d"}},
            {"name": "api", "image": "app@sha256:a",
             "volumes": {"socket": {"path": "/s", "read_only": true}},
             "databases": [{"role": "r", "volume": "api-broker"}]},
            {"name": "worker", "image": "app@sha256:a", "scale": {"max": 3},
             "volumes": {"scratch": "/w"}, "lease_volume": {"volume": "lease"}},
        ],
    });
    let plan = dev_plan::plan(&spec, &[]).expect("a plan");
    let rows: BTreeSet<(String, &str, bool, String)> = plan
        .volumes
        .iter()
        .map(|v| (v.name.clone(), v.owner, v.shared, v.workload.clone()))
        .collect();
    let row = |n: &str, o: &'static str, s: bool, w: &str| (n.to_owned(), o, s, w.to_owned());
    let (deploy, scheduler) = (dev_plan::DEPLOY_PRINCIPAL, dev_plan::SCHEDULER_PRINCIPAL);
    let expected: BTreeSet<_> = [
        row("data", deploy, false, "db"),
        // The job writes it and the api mounts it read-only.
        row("socket", deploy, true, "load"),
        row("scratch", scheduler, true, "worker"),
        row("api-broker", deploy, true, "api"),
        row("job-broker", deploy, true, "load"),
        row("lease", scheduler, true, "worker"),
    ]
    .into_iter()
    .collect();
    assert_eq!(rows, expected);
    assert_eq!(plan.volumes.len(), expected.len(), "each volume once");
    // A workload mounts its database broker volume, so the deploy's grant names it.
    assert!(plan.grant.mounts.contains("api-broker") && plan.grant.mounts.contains("job-broker"));
    assert_eq!(
        plan.controllers[scheduler].volume_prefixes,
        ["scratch", "lease"]
    );
}

/// `melt deploy` reads a `scram_verifier` job's prepared record before it binds the job's CCSD session, so the deploy
/// principal's grant holds `attest`. No other grant does, and a spec with no such job grants it to nobody.
#[test]
fn plan_a_scram_verifier_job_grants_attest_to_the_deploy_principal_alone() {
    let mut spec = typical();
    spec["jobs"][0]["scram_verifier"] = json!({"ccsd_socket": "/srv/run/ccsd.sock",
        "path": "/melt/db/postgres", "destination": "127.0.0.1:6543"});
    let plan = dev_plan::plan(&spec, &typical_relay()).expect("a plan");
    let (deploy, scheduler) = (dev_plan::DEPLOY_PRINCIPAL, dev_plan::SCHEDULER_PRINCIPAL);
    assert!(plan.grant.ops.contains("attest"));
    assert!(plan.controllers[deploy].grant().ops.contains("attest"));
    assert!(!plan.controllers[scheduler].grant().ops.contains("attest"));
    assert!(!dev_plan::grant_for_spec(&typical()).ops.contains("attest"));
}

#[test]
fn plan_image_principals_name_repositories_without_a_registry_or_a_tag() {
    let spec = json!({
        "fastenv": {"deployment": "d"},
        "services": [
            {"name": "a", "image": "docker.io/library/postgres:16@sha256:a"},
            {"name": "b", "image": "localhost/team/app@sha256:b"},
            {"name": "c", "image": "team/tool:2@sha256:c"},
            {"name": "d", "image": "registry:5000/mirror/app@sha256:d"},
        ],
    });
    let plan = dev_plan::plan(&spec, &[]).expect("a plan");
    assert_eq!(
        plan.image_principals[dev_plan::DEPLOY_PRINCIPAL],
        ["library/postgres", "mirror/app", "team/app", "team/tool"]
    );
}

#[test]
fn plan_names_an_undeclared_endpoint_and_takes_an_outside_one_declared_in_lowercase() {
    let spec = |endpoint: &str| {
        json!({"fastenv": {"deployment": "d"},
               "services": [{"name": "w", "image": "app@sha256:a", "egress": [endpoint]}]})
    };
    let relay: Vec<Declared> = serde_json::from_value(json!([
        {"name": "api.example.com:443", "class": "outside", "listen_port": 9443,
         "to": {"kind": "outside", "host": "api.example.com", "port": 443},
         "slots": 1, "max_buffer_bytes": 4096}
    ]))
    .unwrap();
    assert!(dev_plan::plan(&spec("API.Example.com:443"), &relay).is_ok());
    let refused = dev_plan::plan(&spec("collector"), &relay).unwrap_err();
    assert_eq!(refused.to_string(), "relay: undeclared endpoint collector");
}

/// The typical profile with a `scram_verifier` job, and a `pg_rotation` entry.
fn typical_with_rotation() -> Value {
    let mut spec = typical();
    spec["jobs"][0]["scram_verifier"] = json!({"ccsd_socket": "/srv/run/ccsd.sock",
        "path": "/melt/db/postgres", "destination": "127.0.0.1:6543"});
    spec["pg_rotation"] = json!([{"role": "app_rw", "database": "app", "ccsd_socket": "/srv/run/ccsd.sock",
        "broker": {"endpoint": "/srv/run/pg/api", "socket": 6571},
        "admin": {"role": "app_admin", "endpoint": "/srv/run/pg/admin", "socket": 6572},
        "upstream": "127.0.0.1:6543"}]);
    spec
}

/// The first phase of a two-phase run is the `scram_verifier` job and the service that mounts the volume it writes,
/// with no `queue_api` and no `pg_rotation`. Every other field is the spec's.
#[test]
fn plan_database_phase_is_the_scram_verifier_job_and_its_database_service() {
    let spec = typical_with_rotation();
    let (job, database) = (&spec["jobs"][0], &spec["services"][0]);
    assert_eq!(
        (&job["name"], &database["name"]),
        (&json!("initdb"), &json!("postgres"))
    );
    let phase = dev_plan::database_phase(&spec).expect("a first phase");
    assert_eq!(phase["jobs"], json!([job]));
    assert_eq!(phase["services"], json!([database]));
    let mut expected = spec.clone();
    let fields = expected.as_object_mut().unwrap();
    assert!(fields.remove("queue_api").is_some() && fields.remove("pg_rotation").is_some());
    fields.insert("jobs".into(), json!([job]));
    fields.insert("services".into(), json!([database]));
    assert_eq!(phase, expected);
}

/// No `scram_verifier`, or none that writes a volume a service mounts, as when the database server is outside the
/// spec: there is no first phase.
#[test]
fn plan_database_phase_is_none_without_a_scram_verifier_or_a_database_of_the_spec() {
    let mut none = typical_with_rotation();
    none["jobs"][0]
        .as_object_mut()
        .unwrap()
        .remove("scram_verifier");
    assert_eq!(dev_plan::database_phase(&none), None);
    assert_eq!(dev_plan::database_phase(&typical()), None);
    let mut outside = typical_with_rotation();
    outside["jobs"][0]["volumes"] = json!({"verifier": "/var/lib/verifier"});
    assert_eq!(dev_plan::database_phase(&outside), None);
    let mut reads = typical_with_rotation();
    reads["jobs"][0]["volumes"] = json!({"pgdata": {"path": "/data", "read_only": true}});
    assert_eq!(dev_plan::database_phase(&reads), None);
}

// ---- running melt -------------------------------------------------------------------------------

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A private directory with a short path under `$HOME/tmp`, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = home
            .join("tmp")
            .join(format!("{tag}{}-{n}", std::process::id()));
        unseal(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Dir(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        unseal(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn unseal(p: &Path) {
    if std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
        for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
            unseal(&e.path());
        }
    }
}

/// The names under `dir`, empty when it does not exist.
fn entries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// The shipped `melt`, with no `TARGET_DIGEST` of this test's own environment.
fn melt() -> Command {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    cmd.env_remove("TARGET_DIGEST");
    cmd
}

#[derive(Debug)]
struct Ran {
    pid: u32,
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

fn drain(from: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut from = from;
        let mut bytes = Vec::new();
        let _ = from.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Wait for `child` up to `within`. Past it the child is asked to end, so it tears its run down, and the test fails.
fn wait_within(child: &mut std::process::Child, within: Duration, what: &str) -> ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            // SAFETY: kill takes the pid of a child this test holds.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            std::thread::sleep(Duration::from_secs(60));
            let _ = child.kill();
            panic!("{what} ran past {within:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn bounded(cmd: &mut Command, within: Duration) -> Ran {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let (out, err) = (
        drain(child.stdout.take().unwrap()),
        drain(child.stderr.take().unwrap()),
    );
    let status = wait_within(&mut child, within, &format!("{cmd:?}"));
    Ran {
        pid,
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

/// Send `signal` to a process, or to a process group when `pid` is negative.
fn signal(pid: libc::pid_t, signal: libc::c_int) {
    assert!(!(-1..=1).contains(&pid), "never every process");
    // SAFETY: kill takes the pid or group of a child this test holds.
    unsafe { libc::kill(pid, signal) };
}

/// The processes whose arguments name `needle`, as `pgrep -f` lists them.
fn pgrep(needle: &Path) -> String {
    let out = Command::new("pgrep")
        .args(["-a", "-f", "--"])
        .arg(needle)
        .output()
        .expect("pgrep runs");
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "pgrep failed: {out:?}"
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// ---- the refusals -------------------------------------------------------------------------------

/// A stand-in fastenv-ns that answers `features` with `listed`. A child `sh` writes it, so this process never holds
/// a write descriptor on a file another test thread then runs.
fn scripted_launcher(dir: &Path, listed: &str) -> PathBuf {
    let path = dir.join("fastenv-ns");
    let body = format!("#!/bin/sh\n[ \"$1\" = features ] && echo '{listed}' && exit 0\nexit 2\n");
    let st = Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$1\" > \"$2\"", "sh", &body])
        .arg(&path)
        .status()
        .unwrap();
    assert!(st.success(), "write {}: {st}", path.display());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `melt dev run`, `hold` and `up` of `spec`, each with `home` as `$HOME`. Each must exit 2, name `why`, print
/// nothing on stdout and make no root.
fn refused(home: &Dir, spec: &Path, relay: &Path, launcher: &Path, why: &[&str]) {
    let up_root = home.0.join("up-root");
    let marker = home.0.join("check-ran");
    for mode in ["run", "hold", "up"] {
        let mut cmd = melt();
        cmd.args(["dev", mode])
            .arg(spec)
            .arg("--relay")
            .arg(relay)
            .env("HOME", &home.0)
            .env("FASTENV_THROWAWAY_NS", launcher);
        match mode {
            "run" => {
                cmd.arg("--").arg("touch").arg(&marker);
            }
            "up" => {
                cmd.arg("--root").arg(&up_root);
            }
            _ => {}
        }
        let ran = bounded(&mut cmd, Duration::from_secs(60));
        assert_eq!(ran.status.code(), Some(2), "{mode}: {ran:?}");
        for part in why {
            assert!(ran.stderr.contains(part), "{mode}: {part}: {ran:?}");
        }
        assert!(ran.stdout.is_empty(), "{mode}: {ran:?}");
        assert!(
            entries(&home.0.join("tmp")).is_empty(),
            "{mode} left {:?} in the parent",
            entries(&home.0.join("tmp"))
        );
        assert!(!up_root.exists(), "{mode} made the root");
        assert!(!marker.exists(), "{mode} ran the check");
    }
}

#[test]
fn refused_a_spec_endpoint_the_relay_file_does_not_declare() {
    let home = Dir::new("mdr");
    let spec = home.write("typical-app.yaml", TYPICAL);
    let mut relay: Vec<Value> = serde_json::from_str(TYPICAL_RELAY).unwrap();
    relay.retain(|e| e["name"] != "api");
    let relay = home.write("relay.json", &Value::from(relay).to_string());
    let launcher = scripted_launcher(&home.0, "barrier relay pinned-root");
    refused(
        &home,
        &spec,
        &relay,
        &launcher,
        &["error: relay: undeclared endpoint api\n"],
    );
}

#[test]
fn refused_a_launcher_that_lacks_relay_or_pinned_root() {
    for (listed, missing) in [
        ("barrier map-user pinned-root", "relay"),
        ("barrier map-user relay", "pinned-root"),
    ] {
        let home = Dir::new("mdr");
        let spec = home.write("typical-app.yaml", TYPICAL);
        let relay = home.write("relay.json", TYPICAL_RELAY);
        let launcher = scripted_launcher(&home.0, listed);
        refused(
            &home,
            &spec,
            &relay,
            &launcher,
            &["launcher-lacks-features", &format!("lacks {missing}")],
        );
    }
}

#[test]
fn refused_a_spec_that_is_not_provider_fastenv() {
    let home = Dir::new("mdr");
    let legacy = "release: r1\nruntime: {root: \"@ROOT@/melt\", cgroup: /sys/fs/cgroup/melt}\n\
                  services:\n  - name: web\n    image: registry.example/web:1@sha256:0000000000000000000000000000000000000000000000000000000000000001\n";
    let spec = home.write("legacy.yaml", legacy);
    let relay = home.write("relay.json", "[]");
    let launcher = scripted_launcher(&home.0, "barrier relay pinned-root");
    refused(
        &home,
        &spec,
        &relay,
        &launcher,
        &["error: provider: melt dev runs a spec with `provider: fastenv`"],
    );
}

/// A dev run stores no CCSD secret, so a spec that names one is refused before anything exists, whether its socket
/// is the host's or under the root. The spec names no other CCSD socket.
#[test]
fn refused_a_spec_with_a_ccsd_secret() {
    let home = Dir::new("mdr");
    let relay = home.write("relay.json", TYPICAL_RELAY);
    // It lacks every feature, so a refusal of the CCSD stage is made before the launcher's.
    let launcher = scripted_launcher(&home.0, "none");
    for socket in ["/srv/outside/ccsd.sock", "@ROOT@/ccsd.sock"] {
        let spec = swap(
            TYPICAL,
            "    scale: {max: 2}\n",
            &format!("    scale: {{max: 2}}\n    secrets: {{model-key: {{ccsd: /app/model-key, ccsd_socket: '{socket}'}}}}\n"),
        );
        let spec = home.write("spec.yaml", &spec);
        refused(
            &home,
            &spec,
            &relay,
            &launcher,
            &["error: ccsd: services.worker.secrets.model-key: a CCSD secret is refused in a dev run"],
        );
    }
}

/// Feature `melt-scheduler-queue-api-keys-from-ccsd`: a dev run takes no queue API key from CCSD. Its
/// `queue_api.ccsd_socket` outside the run's root is refused as every CCSD socket there is, so no dev run asks a
/// daemon of the host for a key. One under the root is refused by the key's field. `run`, `hold`, `up` and `check`
/// refuse alike.
#[test]
fn refused_a_queue_api_key_from_ccsd_and_a_queue_ccsd_socket_outside_the_root() {
    let home = Dir::new("mdr");
    let relay = home.write("relay.json", TYPICAL_RELAY);
    // It lacks every feature, so a refusal of the CCSD stage is made before the launcher's.
    let launcher = scripted_launcher(&home.0, "none");
    let outside =
        "error: ccsd: the CCSD socket /srv/outside/ccsd.sock is not under the dev run's root ";
    for (field, file) in [
        ("key", "key_file: \"@ROOT@/ctl.key\""),
        ("worker_ca_key", "worker_ca_key_file: \"@ROOT@/ca.key\""),
    ] {
        let inside = format!(
            "error: ccsd: queue_api.{field}_ccsd is refused in a dev run, whose new CCSD store holds no queue API key: name {field}_file\n"
        );
        for (socket, why) in [
            ("/srv/outside/ccsd.sock", outside),
            ("@ROOT@/ccsd.sock", inside.as_str()),
        ] {
            let from_ccsd = format!("ccsd_socket: \"{socket}\", {field}_ccsd: /melt/queue/{field}");
            let spec = home.write("spec.yaml", &swap(TYPICAL, file, &from_ccsd));
            refused(&home, &spec, &relay, &launcher, &[why]);
            let mut check = melt();
            check
                .args(["dev", "check"])
                .arg(&spec)
                .arg("--relay")
                .arg(&relay)
                .env("HOME", &home.0)
                .env("FASTENV_THROWAWAY_NS", &launcher);
            let ran = bounded(&mut check, Duration::from_secs(60));
            assert_eq!(ran.status.code(), Some(2), "{ran:?}");
            assert!(ran.stderr.contains(why), "{why}: {ran:?}");
        }
    }
}

/// The run binds sockets under its root: the profile run's, and each replica's lease socket in the lease volume.
#[test]
fn refused_a_root_too_long_for_the_sockets_under_it() {
    let home = Dir::new("mdr");
    let spec = home.write("typical-app.yaml", TYPICAL);
    let relay = home.write("relay.json", TYPICAL_RELAY);
    let taken = home.0.as_os_str().len() + 1;
    // 75 bytes leave no room for `volumes/data/worker-lease/<replica>.sock`. 90 leave none for any run.
    for (length, why) in [
        (
            75,
            "volumes/data/worker-lease/99999.sock would be longer than 107 bytes",
        ),
        (90, "is longer than 77 bytes"),
    ] {
        let root = home.0.join("r".repeat(length - taken));
        let ran = bounded(
            melt()
                .args(["dev", "up"])
                .arg(&spec)
                .arg("--relay")
                .arg(&relay)
                .arg("--root")
                .arg(&root)
                .env("HOME", &home.0),
            Duration::from_secs(60),
        );
        assert_eq!(ran.status.code(), Some(2), "{ran:?}");
        assert!(ran.stderr.contains("socket-path-too-long"), "{ran:?}");
        assert!(ran.stderr.contains(why), "{ran:?}");
        assert!(!root.exists(), "the root was made");
    }
}

#[test]
fn refused_an_up_root_that_holds_something_and_leaves_it() {
    let home = Dir::new("mdr");
    let spec = home.write("typical-app.yaml", TYPICAL);
    let relay = home.write("relay.json", TYPICAL_RELAY);
    let root = home.0.join("kept");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("mine"), "keep").unwrap();
    for mode in ["up", "supervise"] {
        let ran = bounded(
            melt()
                .args(["dev", mode])
                .arg(&spec)
                .arg("--relay")
                .arg(&relay)
                .arg("--root")
                .arg(&root)
                .env("HOME", &home.0),
            Duration::from_secs(60),
        );
        assert_eq!(ran.status.code(), Some(2), "{mode}: {ran:?}");
        assert!(ran.stderr.contains("exists and is not empty"), "{ran:?}");
        assert_eq!(std::fs::read_to_string(root.join("mine")).unwrap(), "keep");
    }
}

#[test]
fn refused_an_up_root_that_is_a_symlink_or_climbs() {
    let home = Dir::new("mdr");
    let spec = home.write("typical-app.yaml", TYPICAL);
    let relay = home.write("relay.json", TYPICAL_RELAY);
    let target = home.0.join("target");
    std::fs::create_dir(&target).unwrap();
    let link = home.0.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let (link, home_text) = (link.display().to_string(), home.0.display().to_string());
    for (root, why) in [
        (link.clone(), "is a symlink"),
        // A trailing slash or `.` would follow the link.
        (format!("{link}/"), "is a symlink"),
        (format!("{link}/."), "is a symlink"),
        // `absent/..` reads as nothing there and names the directory that holds everything else.
        (format!("{home_text}/absent/.."), "holds `..`"),
    ] {
        let ran = bounded(
            melt()
                .args(["dev", "up"])
                .arg(&spec)
                .arg("--relay")
                .arg(&relay)
                .arg("--root")
                .arg(&root)
                .env("HOME", &home.0)
                // No launcher: a root let through is refused next, and nothing runs.
                .env("FASTENV_THROWAWAY_NS", home.0.join("no-launcher")),
            Duration::from_secs(60),
        );
        assert_eq!(ran.status.code(), Some(2), "{root}: {ran:?}");
        assert!(
            ran.stderr.starts_with("error: root: ") && ran.stderr.contains(why),
            "{root}: {ran:?}"
        );
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(entries(&target).is_empty(), "{root} wrote through the link");
        assert!(!home.0.join("absent").exists(), "{root} made a directory");
        assert!(spec.is_file(), "{root} removed the directory above");
    }
}

/// The typical profile with a `scram_verifier` job whose CCSD socket is where `socket` says.
fn typical_with_socket(socket: &str) -> String {
    swap(
        TYPICAL,
        "    run_once: true\n",
        &format!("    run_once: true\n    scram_verifier: {{ccsd_socket: '{socket}', path: /melt/db/postgres, destination: '127.0.0.1:6543'}}\n"),
    )
}

/// The CCSD stage refuses before anything exists, before the launcher is asked for anything: a `--ccsd-policy` file of
/// another mode than `development`, and a CCSD socket outside the run's root.
#[test]
fn refused_a_team_ccsd_policy_and_a_ccsd_socket_outside_the_root() {
    let home = Dir::new("mdr");
    let relay = home.write("relay.json", TYPICAL_RELAY);
    let policy = home.write(
        "team-policy.json",
        include_str!("fixtures/dev_ccsd/team-policy.json"),
    );
    // It lacks every feature, so a refusal of the CCSD stage is made before the launcher's.
    let launcher = scripted_launcher(&home.0, "none");
    for (spec, policy, why) in [
        (
            TYPICAL.to_owned(),
            Some(&policy),
            "error: ccsd policy: mode \"team\" is refused; a dev run applies only a development policy (ccsd ADR 0012)\n",
        ),
        (
            typical_with_socket("/srv/outside/ccsd.sock"),
            None,
            "error: ccsd: the CCSD socket /srv/outside/ccsd.sock is not under the dev run's root ",
        ),
    ] {
        let spec = home.write("spec.yaml", &spec);
        let up_root = home.0.join("up-root");
        for mode in ["run", "hold", "up"] {
            let mut cmd = melt();
            cmd.args(["dev", mode])
                .arg(&spec)
                .arg("--relay")
                .arg(&relay)
                .env("HOME", &home.0)
                .env("FASTENV_THROWAWAY_NS", &launcher);
            if let Some(policy) = policy {
                cmd.arg("--ccsd-policy").arg(policy);
            }
            match mode {
                "run" => {
                    cmd.args(["--", "true"]);
                }
                "up" => {
                    cmd.arg("--root").arg(&up_root);
                }
                _ => {}
            }
            let ran = bounded(&mut cmd, Duration::from_secs(60));
            assert_eq!(ran.status.code(), Some(2), "{mode}: {ran:?}");
            assert!(ran.stderr.contains(why), "{mode}: {why}: {ran:?}");
            assert!(ran.stdout.is_empty(), "{mode}: {ran:?}");
            assert!(entries(&home.0.join("tmp")).is_empty(), "{mode}: {ran:?}");
            assert!(!up_root.exists(), "{mode} made the root");
        }
    }
}

/// The cgroup refusal, which only a host with no delegation can show: the CI image reads `0::/`.
#[test]
fn refused_a_host_with_no_delegated_cgroup() {
    if delegated().is_some() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "needs a host with no cgroup v2 subtree delegated to this uid, such as the CI image",
        );
        return;
    }
    let home = Dir::new("mdr");
    let spec = home.write("typical-app.yaml", TYPICAL);
    let relay = home.write("relay.json", TYPICAL_RELAY);
    // It passes the launcher checks, so the cgroup check is the one that refuses.
    let launcher = static_binary(&home.0, "stand-in-ns", STAND_IN);
    refused(&home, &spec, &relay, &launcher, &["(no-cgroup-delegation)"]);
}

/// The refusals of `--init-host` and `--first-admin`, asked of `run`, `hold`, `up` and `check`: each exits 2 with its
/// text and makes no path. They come after the CCSD stage's and before the launcher's, which a launcher that lacks
/// every feature then shows for flags that pass.
#[test]
fn refused_init_host_and_first_admin_before_anything_exists() {
    const SECRET: &str = "a-first-password-that-no-line-may-hold";
    let home = Dir::new("mdr");
    let relay = home.write("relay.json", TYPICAL_RELAY);
    let plain = home.write("plain.yaml", TYPICAL);
    let ccsd = home.write("ccsd.yaml", &typical_with_socket("@ROOT@/ccsd.sock"));
    let launcher = scripted_launcher(&home.0, "none");
    let password = home.write("first.password", &format!("{SECRET}\n"));
    let empty = home.write("empty.password", &format!("\n{SECRET}\n"));
    let full = home.0.join("full");
    std::fs::create_dir(&full).unwrap();
    std::fs::write(full.join("mine"), "keep").unwrap();
    let new = home.0.join("new");
    std::fs::create_dir(&new).unwrap();
    std::os::unix::fs::symlink(&new, home.0.join("link")).unwrap();
    std::os::unix::fs::symlink(&home.0, home.0.join("alias")).unwrap();
    let up_root = home.0.join("up-root");
    let at = |p: &Path| p.display().to_string();

    // The names under the parent directory and under each directory a flag names.
    let held =
        || [&home.0, &full, &new].map(|dir| entries(dir).into_iter().collect::<BTreeSet<_>>());
    // `melt dev <mode>` with `flags`, which must exit 2, print nothing on stdout and make no path. Returns stderr.
    let refused = |mode: &str, spec: &Path, flags: &[&str]| {
        let before = held();
        let mut cmd = melt();
        cmd.args(["dev", mode])
            .arg(spec)
            .arg("--relay")
            .arg(&relay)
            .args(flags)
            .current_dir(&home.0)
            .env("HOME", &home.0)
            // No program is looked for on it.
            .env("PATH", "")
            .env("FASTENV_THROWAWAY_NS", &launcher);
        match mode {
            "run" => {
                cmd.args(["--", "true"]);
            }
            "up" if !flags.contains(&"--root") => {
                cmd.arg("--root").arg(&up_root);
            }
            _ => {}
        }
        let ran = bounded(&mut cmd, Duration::from_secs(60));
        assert_eq!(ran.status.code(), Some(2), "{mode} {flags:?}: {ran:?}");
        assert!(ran.stdout.is_empty(), "{mode} {flags:?}: {ran:?}");
        assert_eq!(held(), before, "{mode} {flags:?} made a path");
        assert!(!up_root.exists(), "{mode} {flags:?} made the root");
        assert!(
            !ran.stderr.contains(SECRET),
            "{mode} {flags:?} printed the password"
        );
        ran.stderr
    };
    const MODES: [&str; 4] = ["run", "hold", "up", "check"];

    let first = format!("/carbonext/admin/first={}", at(&password));
    let host = at(&home.0.join("host"));
    for mode in MODES {
        // A spec that names no CCSD socket.
        for (flags, flag) in [
            (vec!["--init-host", &host], "--init-host"),
            (vec!["--first-admin", &first], "--first-admin"),
            (
                vec!["--first-admin", &first, "--init-host", &host],
                "--init-host",
            ),
        ] {
            assert_eq!(
                refused(mode, &plain, &flags),
                format!("error: ccsd: {flag} needs a spec that names a CCSD socket\n"),
                "{mode}"
            );
        }
        // The directory of --init-host.
        for (dir, why) in [
            ("host".to_owned(), "is not an absolute path"),
            (format!("{}/../host", at(&new)), "holds `..`"),
            (at(&home.0.join("link")), "is a symlink"),
            (format!("{}/", at(&home.0.join("link"))), "is a symlink"),
            (at(&full), "is not empty"),
        ] {
            assert_eq!(
                refused(mode, &ccsd, &["--init-host", &dir]),
                format!("error: ccsd: --init-host {dir} {why}\n"),
                "{mode}"
            );
        }
        let file = at(&password);
        let said = refused(mode, &ccsd, &["--init-host", &file]);
        let start =
            format!("error: ccsd: --init-host {file} is not a directory that can be read: ");
        assert!(said.starts_with(&start), "{mode}: {said}");
        // --first-admin.
        for (value, why) in [
            (
                "typed-by-mistake".to_owned(),
                "takes <ccsd-path>=<file>, and its value holds no `=`".to_owned(),
            ),
            (
                format!("carbonext/first={}", at(&password)),
                ": the CCSD path before `=` is not absolute".to_owned(),
            ),
            (
                format!("/first={}", at(&empty)),
                format!(": the first line of {} is empty", at(&empty)),
            ),
        ] {
            let gap = if why.starts_with(':') { "" } else { " " };
            assert_eq!(
                refused(mode, &ccsd, &["--first-admin", &value]),
                format!("error: ccsd: --first-admin{gap}{why}\n"),
                "{mode}"
            );
        }
        for unread in [home.0.join("absent"), full.clone()] {
            let said = refused(
                mode,
                &ccsd,
                &["--first-admin", &format!("/first={}", at(&unread))],
            );
            let start = format!("error: ccsd: --first-admin: cannot read {}: ", at(&unread));
            assert!(said.starts_with(&start), "{mode}: {said}");
        }
        // Flags that pass: the refusal is the launcher's, the one after them.
        let said = refused(
            mode,
            &ccsd,
            &["--init-host", &at(&new), "--first-admin", &first],
        );
        assert!(said.contains("launcher-lacks-features"), "{mode}: {said}");
        assert!(
            !said.contains("--init-host") && !said.contains("--first-admin"),
            "{mode}: {said}"
        );
    }
    // A directory in the root, which the run removes: `up` is given one, and `check` stands in `/r`.
    for (mode, dir, root) in [
        ("up", at(&up_root.join("host")), at(&up_root)),
        ("up", at(&up_root), at(&up_root)),
        ("up", at(&home.0.join("alias/up-root/host")), at(&up_root)),
        ("check", "/r/host".to_owned(), "/r".to_owned()),
    ] {
        assert_eq!(
            refused(mode, &ccsd, &["--init-host", &dir]),
            format!("error: ccsd: --init-host {dir} is inside the dev run's root {root}, which the run removes\n")
        );
    }
    // A root with no room for the longest init broker socket, `<root>/ccsd/init/superfield_analytics/.s.PGSQL.1`: 66
    // bytes, one more than fits. Only `--init-host` binds it, and `check` stands in `/r`.
    let root_of = |bytes: usize| {
        let name = bytes
            .checked_sub(at(&home.0).len() + 1)
            .expect("a short HOME");
        at(&home.0.join("r".repeat(name)))
    };
    for bytes in [66, 70] {
        let root = root_of(bytes);
        assert_eq!(root.len(), bytes);
        assert_eq!(
            refused("up", &ccsd, &["--init-host", &at(&new), "--root", &root]),
            format!("error: root: socket-path-too-long: an init broker's socket {root}/ccsd/init/superfield_analytics/.s.PGSQL.1 would be longer than 107 bytes; name a shorter root\n")
        );
    }
    for (bytes, flags) in [
        (65, vec!["--init-host".to_owned(), at(&new)]),
        (66, vec!["--first-admin".to_owned(), first.clone()]),
    ] {
        let root = root_of(bytes);
        let mut flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        flags.extend(["--root", &root]);
        let said = refused("up", &ccsd, &flags);
        assert!(said.contains("launcher-lacks-features"), "{bytes}: {said}");
    }
    let said = refused("check", &ccsd, &["--init-host", &at(&new)]);
    assert!(said.contains("launcher-lacks-features"), "{said}");
    // A directory that holds the root the run makes: it is not empty once the run stands.
    let parent = at(&home.0.join("tmp"));
    for mode in ["run", "hold"] {
        let said = refused(mode, &ccsd, &["--init-host", &parent]);
        let start = format!(
            "error: ccsd: --init-host {parent} holds the dev run's root {parent}/melt-dev-"
        );
        assert!(said.starts_with(&start), "{mode}: {said}");
    }
}

// ---- melt dev check and melt dev status ---------------------------------------------------------

/// `melt dev check` refuses what `melt dev up` refuses, with the same text. It exits 2, prints nothing on stdout and
/// makes no path. It is asked as a runbook step asks it, with no `HOME`.
fn refused_check(home: &Dir, spec: &Path, relay: &Path, launcher: &Path, why: &str) {
    let held = || entries(&home.0).into_iter().collect::<BTreeSet<_>>();
    let before = held();
    let ask = |mode: &str, up_root: Option<&Path>| {
        let mut cmd = melt();
        cmd.args(["dev", mode])
            .arg(spec)
            .arg("--relay")
            .arg(relay)
            .current_dir(&home.0)
            .env("FASTENV_THROWAWAY_NS", launcher);
        match up_root {
            Some(root) => cmd.arg("--root").arg(root).env("HOME", &home.0),
            None => cmd.env_remove("HOME"),
        };
        bounded(&mut cmd, Duration::from_secs(60))
    };
    let check = ask("check", None);
    assert_eq!(check.status.code(), Some(2), "{check:?}");
    assert!(check.stderr.contains(why), "{why}: {check:?}");
    assert!(check.stdout.is_empty(), "{check:?}");
    assert_eq!(held(), before, "check made a path");
    let up_root = home.0.join("up-root");
    let up = ask("up", Some(&up_root));
    assert_eq!(up.status.code(), Some(2), "{up:?}");
    assert_eq!(check.stderr, up.stderr);
    assert_eq!(held(), before, "up made a path");
}

#[test]
fn refused_check_a_spec_endpoint_the_relay_file_does_not_declare() {
    let home = Dir::new("mdc");
    let spec = home.write("typical-app.yaml", TYPICAL);
    let mut relay: Vec<Value> = serde_json::from_str(TYPICAL_RELAY).unwrap();
    relay.retain(|e| e["name"] != "api");
    let relay = home.write("relay.json", &Value::from(relay).to_string());
    let launcher = scripted_launcher(&home.0, "barrier relay pinned-root");
    refused_check(
        &home,
        &spec,
        &relay,
        &launcher,
        "error: relay: undeclared endpoint api\n",
    );
}

#[test]
fn refused_check_a_launcher_that_lacks_relay_or_pinned_root() {
    for (listed, missing) in [
        ("barrier map-user pinned-root", "lacks relay"),
        ("barrier map-user relay", "lacks pinned-root"),
    ] {
        let home = Dir::new("mdc");
        let spec = home.write("typical-app.yaml", TYPICAL);
        let relay = home.write("relay.json", TYPICAL_RELAY);
        let launcher = scripted_launcher(&home.0, listed);
        refused_check(&home, &spec, &relay, &launcher, missing);
    }
}

#[test]
fn refused_check_a_spec_that_is_not_provider_fastenv() {
    let home = Dir::new("mdc");
    let legacy = "release: r1\nruntime: {root: \"@ROOT@/melt\", cgroup: /sys/fs/cgroup/melt}\n\
                  services:\n  - name: web\n    image: registry.example/web:1@sha256:0000000000000000000000000000000000000000000000000000000000000001\n";
    let spec = home.write("legacy.yaml", legacy);
    let relay = home.write("relay.json", "[]");
    let launcher = scripted_launcher(&home.0, "barrier relay pinned-root");
    refused_check(
        &home,
        &spec,
        &relay,
        &launcher,
        "error: provider: melt dev runs a spec with `provider: fastenv`",
    );
}

/// As `refused_a_host_with_no_delegated_cgroup`: only a host with no delegation can show it, as the CI image is.
#[test]
fn refused_check_a_host_with_no_delegated_cgroup() {
    if delegated().is_some() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "needs a host with no cgroup v2 subtree delegated to this uid, such as the CI image",
        );
        return;
    }
    let home = Dir::new("mdc");
    let spec = home.write("typical-app.yaml", TYPICAL);
    let relay = home.write("relay.json", TYPICAL_RELAY);
    let launcher = static_binary(&home.0, "stand-in-ns", STAND_IN);
    refused_check(&home, &spec, &relay, &launcher, "(no-cgroup-delegation)");
}

/// The one line `melt dev status <root>` prints when it exits 1.
fn status_failed(root: &Path) -> String {
    let ran = bounded(
        melt().args(["dev", "status"]).arg(root),
        Duration::from_secs(60),
    );
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    assert!(ran.stdout.is_empty(), "{ran:?}");
    ran.stderr
}

/// The run record of this test process, which lives, as a run of the boot `boot` writes it.
fn record_of_this_process(boot: &str) -> String {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    // After the command name, the start time is the twentieth field.
    let after = stat.rsplit_once(')').unwrap().1;
    let start: u64 = after.split_whitespace().nth(19).unwrap().parse().unwrap();
    json!({"pid": std::process::id(), "start_time": start, "boot_id": boot}).to_string()
}

#[test]
fn status_on_a_root_with_no_run_exits_1() {
    let home = Dir::new("mds");
    let root = home.0.join("run");
    let none = format!("dev status: no run at {}\n", root.display());
    assert_eq!(status_failed(&root), none);
    assert!(!root.exists(), "status made the root");
    std::fs::create_dir(&root).unwrap();
    assert_eq!(status_failed(&root), none);
    assert!(entries(&root).is_empty(), "status wrote in the root");
    // A record of an earlier boot names no live run, whatever its pid names now.
    std::fs::write(
        root.join(".melt-dev-run"),
        record_of_this_process("an earlier boot"),
    )
    .unwrap();
    assert_eq!(status_failed(&root), none);
}

/// A root whose record names this test process, a live run, with the socket its holder would answer on.
fn held_run(home: &Dir) -> (PathBuf, UnixListener) {
    let root = home.0.join("run");
    std::fs::create_dir(&root).unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    std::fs::write(
        root.join(".melt-dev-run"),
        record_of_this_process(boot.trim()),
    )
    .unwrap();
    let socket = UnixListener::bind(root.join("status.sock")).unwrap();
    (root, socket)
}

/// `melt dev status` of a run whose holder is this test, which answers the one connection with `reply` and closes
/// it. Returns the exit code and what the command printed.
fn status_answered(reply: &'static str) -> (Option<i32>, String, PathBuf) {
    let home = Dir::new("mds");
    let (root, socket) = held_run(&home);
    let holder = std::thread::spawn(move || {
        let (mut client, _) = socket.accept().unwrap();
        client.write_all(reply.as_bytes()).unwrap();
    });
    let ran = bounded(
        melt().args(["dev", "status"]).arg(&root),
        Duration::from_secs(60),
    );
    holder.join().unwrap();
    assert!(ran.stdout.is_empty(), "{ran:?}");
    (ran.status.code(), ran.stderr, root)
}

/// What `melt dev status` prints for a run it got no answer from.
fn no_answer(root: &Path) -> String {
    format!("dev status: no answer from the run at {}: ", root.display())
}

#[test]
fn status_exits_0_for_a_ready_answer() {
    let (code, said, _) = status_answered("ready\n");
    assert_eq!((code, said.as_str()), (Some(0), "dev status: ready\n"));
}

#[test]
fn status_exits_1_with_the_holders_answer_for_a_run_that_is_not_ready() {
    for reply in [
        "not ready: server (Exited/Healthy), db (the provider has no such service)\n",
        "error: snapshot of server: refused\n",
        "readyx\n",
        "ready \n",
    ] {
        let (code, said, _) = status_answered(reply);
        assert_eq!((code, said), (Some(1), format!("dev status: {reply}")));
    }
}

#[test]
fn status_exits_1_on_a_lost_short_or_malformed_reply() {
    for reply in ["", "ready", "ready\nready\n", "\n", "ready\nnot ready: a"] {
        let (code, said, root) = status_answered(reply);
        assert_eq!(code, Some(1), "{reply:?}: {said}");
        assert!(said.starts_with(&no_answer(&root)), "{reply:?}: {said}");
    }
}

/// A live run that has no socket, as one still coming up or tearing down, and one whose socket nobody serves.
#[test]
fn status_of_a_live_run_that_does_not_listen_exits_1() {
    let home = Dir::new("mds");
    let (root, socket) = held_run(&home);
    drop(socket);
    let said = status_failed(&root);
    assert!(said.starts_with(&no_answer(&root)), "{said}");
    std::fs::remove_file(root.join("status.sock")).unwrap();
    let said = status_failed(&root);
    assert!(said.starts_with(&no_answer(&root)), "{said}");
    assert_eq!(
        entries(&root),
        [".melt-dev-run"],
        "status wrote in the root"
    );
}

#[test]
fn status_exits_1_when_the_holder_never_answers() {
    let home = Dir::new("mds");
    let (root, socket) = held_run(&home);
    // The listener takes no connection and answers none.
    let said = status_failed(&root);
    assert_eq!(
        said,
        format!("{}nothing ended within 40 s\n", no_answer(&root))
    );
    drop(socket);
}

// ---- melt dev status and pg_rotation ------------------------------------------------------------

/// A held run this test plays, whose rendered spec has the two `pg_rotation` entries `app_rw` and `ingest` of the
/// full CCSD fixture. No database, CCSD or broker of it runs.
struct Rotations {
    /// Holds the run, and removes it when dropped.
    _home: Dir,
    root: PathBuf,
    socket: UnixListener,
}

/// A process that passes for the session supervisor of one entry: its arguments end `pg-supervise <spec> <role>`, and
/// its standard error is the supervisor's log. Ended on drop.
struct Supervisor(std::process::Child);

impl Drop for Supervisor {
    fn drop(&mut self) {
        // The group this test started, whose leader is not reaped yet.
        signal(-(self.0.id() as libc::pid_t), libc::SIGKILL);
        let _ = self.0.wait();
    }
}

/// What stands in for the serving broker of one entry: its listener and its session supervisor. `None` is a broker
/// that stopped listening, or a supervisor that ended.
struct Serving {
    broker: Option<UnixListener>,
    supervisor: Option<Supervisor>,
}

impl Rotations {
    fn new() -> Rotations {
        let home = Dir::new("mds");
        let (root, socket) = held_run(&home);
        let spec = include_str!("fixtures/dev_ccsd/full.yaml")
            .replace("@ROOT@", &root.display().to_string())
            .replace("@PG@", "1");
        std::fs::write(root.join("dev.yaml"), spec).unwrap();
        std::fs::create_dir_all(root.join("melt/pg-rotation")).unwrap();
        Rotations {
            _home: home,
            root,
            socket,
        }
    }

    /// The file `<role>.<kind>` of the deploy's rotation state.
    fn state(&self, role: &str, kind: &str) -> PathBuf {
        self.root.join(format!("melt/pg-rotation/{role}.{kind}"))
    }

    /// The socket of the broker of `role`, as the fixture names it.
    fn broker_socket(&self, role: &str) -> PathBuf {
        let (dir, number) = match role {
            "app_rw" => ("api", 6571),
            _ => ("ingest", 6573),
        };
        self.root
            .join("pg")
            .join(dir)
            .join(format!(".s.PGSQL.{number}"))
    }

    /// A listener at the socket of the broker of `role`, in place of the file one that stopped left.
    fn listen(&self, role: &str) -> UnixListener {
        let socket = self.broker_socket(role);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&socket);
        UnixListener::bind(socket).unwrap()
    }

    /// A stand-in session supervisor of `role`, whose pid is recorded as the entry's.
    fn supervise(&self, role: &str) -> Supervisor {
        let log = std::fs::File::create(self.state(role, "supervisor.log")).unwrap();
        // The second command keeps the shell from replacing itself with `sleep`.
        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 3600; :", "stand-in", "pg-supervise"])
            .arg(self.root.join("dev.yaml"))
            .arg(role)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()
            .unwrap();
        let supervisor = Supervisor(child);
        std::fs::write(
            self.state(role, "supervisor.pid"),
            format!("{}\n", supervisor.0.id()),
        )
        .unwrap();
        supervisor
    }

    /// The state of a broker of `role` that serves, as `melt deploy` and its supervisor leave it.
    fn serve(&self, role: &str) -> Serving {
        let serving = Serving {
            broker: Some(self.listen(role)),
            supervisor: Some(self.supervise(role)),
        };
        self.record(role, "ok", "session renewed");
        serving
    }

    /// The status the supervisor of `role` records, now.
    fn record(&self, role: &str, state: &str, detail: &str) {
        self.record_aged(role, state, detail, 0);
    }

    /// The status the supervisor of `role` recorded `age` seconds ago.
    fn record_aged(&self, role: &str, state: &str, detail: &str, age: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let at = now - age;
        std::fs::write(
            self.state(role, "status"),
            format!("state={state}\nat={at}\nrenewed={at}\ndetail={detail}\n"),
        )
        .unwrap();
    }

    /// `melt dev status` of the run, whose holder answers `reply`. The exit code and the lines it printed.
    fn status(&self, reply: &'static str) -> (Option<i32>, Vec<String>) {
        let socket = self.socket.try_clone().unwrap();
        let holder = std::thread::spawn(move || {
            let (mut client, _) = socket.accept().unwrap();
            client.write_all(reply.as_bytes()).unwrap();
        });
        let ran = bounded(
            melt().args(["dev", "status"]).arg(&self.root),
            Duration::from_secs(60),
        );
        holder.join().unwrap();
        assert!(ran.stdout.is_empty(), "{ran:?}");
        let lines = ran.stderr.lines().map(str::to_owned).collect();
        (ran.status.code(), lines)
    }
}

#[test]
fn status_pg_rotation_line_of_each_serving_broker_exits_0_after_the_answer() {
    let run = Rotations::new();
    let _app = run.serve("app_rw");
    let _ingest = run.serve("ingest");
    let (code, lines) = run.status("ready\n");
    assert_eq!(code, Some(0), "{lines:?}");
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0], "dev status: ready");
    for (line, role) in lines[1..].iter().zip(["app_rw", "ingest"]) {
        let start = format!("pg_rotation {role}: broker serving, session renewed at unix ");
        assert!(line.starts_with(&start), "{lines:?}");
    }
    // A run that is not ready stays so with every broker serving, and its answer is the last line.
    let (code, lines) = run.status("not ready: postgres (Exited/Healthy)\n");
    assert_eq!(code, Some(1), "{lines:?}");
    assert_eq!(
        lines.last().map(String::as_str),
        Some("dev status: not ready: postgres (Exited/Healthy)"),
        "{lines:?}"
    );
}

/// The defeat run: an entry whose broker does not listen, or whose session supervisor does not run, fails `status`,
/// though the holder answers `ready`, and its `FAILED` line is the last, the one a runbook step reports. A line
/// reports the broker and its supervisor alone. No database runs in this test or is asked, and the line of a broker
/// that listens under a supervisor that renews is `broker serving`.
#[test]
fn status_pg_rotation_line_that_fails_exits_1_and_is_the_last_line() {
    let run = Rotations::new();
    let failed = |role: &str, why: &str| {
        let (code, lines) = run.status("ready\n");
        assert_eq!(code, Some(1), "{why}: {lines:?}");
        assert_eq!(lines.len(), 3, "{why}: {lines:?}");
        let start = format!("pg_rotation {role}: FAILED: {why}");
        assert!(lines[2].starts_with(&start), "{why}: {lines:?}");
        lines
    };
    // Nothing recorded for any entry: no broker was started.
    let (code, lines) = run.status("ready\n");
    assert_eq!(code, Some(1), "{lines:?}");
    for (line, role) in lines[1..].iter().zip(["app_rw", "ingest"]) {
        let start = format!("pg_rotation {role}: no session supervisor ");
        assert!(line.starts_with(&start), "{lines:?}");
    }
    let mut ingest = run.serve("ingest");
    // A session and no status.
    std::fs::write(run.state("app_rw", "session"), "session\n").unwrap();
    let lines = failed("app_rw", "no session status is recorded");
    assert!(
        lines[1].starts_with("pg_rotation ingest: broker serving,"),
        "{lines:?}"
    );
    // A recorded status and no supervisor.
    run.record("app_rw", "ok", "session renewed");
    failed("app_rw", "the session supervisor is not running");
    // The broker of the other entry stops listening, and then its supervisor ends.
    let app = run.serve("app_rw");
    ingest.broker = None;
    let lines = failed("ingest", "the broker does not listen at ");
    assert!(
        lines[1].starts_with("pg_rotation app_rw: broker serving,"),
        "{lines:?}"
    );
    drop(ingest);
    failed("ingest", "the session supervisor is not running");
    drop(app);
    // A rendered spec that does not parse says nothing of a broker, so the status fails.
    std::fs::write(run.root.join("dev.yaml"), "release: [").unwrap();
    let (code, lines) = run.status("ready\n");
    assert_eq!(code, Some(1), "{lines:?}");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].starts_with("dev status: "), "{lines:?}");
}

/// The grading text of the feature's criterion 6 (plan owner decision, 30 November 2026): when a started broker stops
/// listening, or its session supervisor ends, `status` exits 1 with another line than `broker serving` for the entry,
/// though the holder answers `ready`, until the supervisor has a serving broker again. The line follows what the
/// supervisor recorded last, and how long ago. Each age is written into the record, so nothing here waits.
#[test]
fn status_pg_rotation_line_is_not_broker_serving_until_the_supervisor_restarts_the_broker() {
    let run = Rotations::new();
    let _ingest = run.serve("ingest");
    let mut app = run.serve("app_rw");
    let pid = |app: &Serving| app.supervisor.as_ref().expect("a supervisor").0.id();
    // The one line of `app_rw`, and the exit code, while the holder answers `ready` and `ingest` serves.
    let asked = |case: &str| -> (Option<i32>, String) {
        run.record("ingest", "ok", "session renewed");
        let (code, lines) = run.status("ready\n");
        assert!(
            lines.iter().any(|l| l == "dev status: ready"),
            "{case}: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("pg_rotation ingest: broker serving,")),
            "{case}: {lines:?}"
        );
        let mut own: Vec<String> = lines
            .iter()
            .filter(|l| l.starts_with("pg_rotation app_rw: "))
            .cloned()
            .collect();
        assert_eq!(own.len(), 1, "{case}: {lines:?}");
        (code, own.remove(0))
    };
    // Exit 1, and the line of `app_rw` starts `start`: it is no `broker serving` line.
    let not_serving = |case: &str, start: String| {
        let (code, line) = asked(case);
        assert_eq!(code, Some(1), "{case}: {line}");
        let start = format!("pg_rotation app_rw: {start}");
        assert!(line.starts_with(&start), "{case}: {line}");
        assert!(
            !line.starts_with("pg_rotation app_rw: broker serving"),
            "{case}: {line}"
        );
    };
    let gone = |recorded: &str| {
        format!(
            "FAILED: the session supervisor is not running (it last recorded {recorded} at unix "
        )
    };
    let (retrying, restarting) = (
        "the session is not renewed, retrying: why",
        "restart in progress: why",
    );

    // The supervisor runs, and the broker stops listening.
    app.broker = None;
    let socket = run.broker_socket("app_rw");
    not_serving(
        "a: recorded ok",
        format!(
            "FAILED: the broker does not listen at {} (supervisor pid {} ",
            socket.display(),
            pid(&app)
        ),
    );
    run.record("app_rw", "degraded", retrying);
    not_serving(
        "b: recorded degraded",
        format!("DEGRADED: {retrying} (supervisor pid {}, ", pid(&app)),
    );
    run.record("app_rw", "restarting", restarting);
    not_serving(
        "c: recorded restarting",
        format!("DEGRADED: {restarting} (supervisor pid {}, ", pid(&app)),
    );

    // The broker listens, and the supervisor ends.
    app.broker = Some(run.listen("app_rw"));
    run.record("app_rw", "ok", "session renewed");
    app.supervisor = None;
    not_serving("d: ended, recorded ok", gone("ok"));
    run.record("app_rw", "restarting", restarting);
    not_serving(
        "e: ended, recorded restarting now",
        format!("DEGRADED: {restarting} (since unix "),
    );
    run.record("app_rw", "degraded", retrying);
    not_serving("f: ended, recorded degraded", gone("degraded"));
    // A restart may take 15 seconds.
    run.record_aged("app_rw", "restarting", restarting, 20);
    not_serving("g: ended, recorded restarting long ago", gone("restarting"));

    // A supervisor that runs and has not reported for longer than a session lasts, 60 seconds.
    app.supervisor = Some(run.supervise("app_rw"));
    run.record_aged("app_rw", "degraded", retrying, 90);
    not_serving(
        "h: silent supervisor",
        format!(
            "FAILED: the session supervisor (pid {}) has not reported for ",
            pid(&app)
        ),
    );

    // Recovery: the broker listens again, and the supervisor records ok.
    app.broker = None;
    run.record("app_rw", "ok", "session renewed");
    not_serving(
        "i: before the broker listens again",
        "FAILED: the broker does not listen at ".to_owned(),
    );
    app.broker = Some(run.listen("app_rw"));
    run.record(
        "app_rw",
        "ok",
        "rebound a new session and restarted the broker",
    );
    let (code, line) = asked("i: recovered");
    assert_eq!(code, Some(0), "{line}");
    assert!(
        line.starts_with("pg_rotation app_rw: broker serving, session renewed at unix "),
        "{line}"
    );
}

// ---- TARGET_DIGEST ------------------------------------------------------------------------------

/// The digest whose last two characters are `end`, as the typical app writes its images: `a1` is the api's and the
/// worker's, and `b2` Postgres's.
fn digest(end: &str) -> String {
    format!("sha256:{end:0>64}")
}

/// The typical app with `..c3` pinned by the seed job alone, and `..d4` only as text: an env value of the api and a
/// comment.
fn target_spec() -> String {
    let seed = |image: &str| format!("  - name: seed\n    image: registry.example/app:1@{image}\n");
    let spec = swap(TYPICAL, &seed(&digest("a1")), &seed(&digest("c3")));
    let spec = swap(
        &spec,
        "DATABASE_USER: app_api}",
        &format!("DATABASE_USER: app_api, NOTE: \"{}\"}}", digest("d4")),
    );
    format!("# {}\n{spec}", digest("d4"))
}

/// Values of `TARGET_DIGEST` that no service of [`target_spec`] pins: a job's digest, one the spec holds only as
/// text, another one, and values that are no digest, some of them part of a pinned one or holding it.
fn unpinned() -> Vec<String> {
    let api = digest("a1");
    vec![
        digest("c3"),
        digest("d4"),
        digest("e5"),
        String::new(),
        api.to_uppercase(),
        api.replace("sha256:", ""),
        api[..api.len() - 1].to_owned(),
        format!("{api}0"),
        format!("{api} "),
        format!("registry.example/app:1@{api}"),
        "a1".to_owned(),
    ]
}

/// `melt dev <mode>` of [`target_spec`] with `TARGET_DIGEST` as given, and a launcher that is not there, so a spec
/// that passes the digest is refused for the launcher next.
fn asked_of_target(home: &Dir, mode: &str, target: Option<&str>) -> Ran {
    let spec = home.write("typical-app.yaml", &target_spec());
    let relay = home.write("relay.json", TYPICAL_RELAY);
    let mut cmd = melt();
    cmd.args(["dev", mode])
        .arg(spec)
        .arg("--relay")
        .arg(relay)
        .env("HOME", &home.0)
        .env("FASTENV_THROWAWAY_NS", home.0.join("no-launcher"));
    if mode == "up" {
        cmd.arg("--root").arg(home.0.join("up-root"));
    }
    if let Some(target) = target {
        cmd.env("TARGET_DIGEST", target);
    }
    bounded(&mut cmd, Duration::from_secs(60))
}

/// A refusal of the launcher, the one after the digest's.
fn refused_for_the_launcher(ran: &Ran) {
    assert_eq!(ran.status.code(), Some(2), "{ran:?}");
    assert!(ran.stderr.contains("(launcher-unreadable)"), "{ran:?}");
    assert!(!ran.stderr.contains("TARGET_DIGEST"), "{ran:?}");
}

#[test]
fn target_digest_check_passes_a_digest_a_service_pins_and_no_target() {
    let home = Dir::new("mdt");
    for target in [Some(digest("a1")), Some(digest("b2")), None] {
        refused_for_the_launcher(&asked_of_target(&home, "check", target.as_deref()));
    }
}

#[test]
fn target_digest_check_refuses_a_digest_no_service_pins() {
    let home = Dir::new("mdt");
    for target in unpinned() {
        let ran = asked_of_target(&home, "check", Some(&target));
        assert_eq!(ran.status.code(), Some(2), "{target:?}: {ran:?}");
        assert_eq!(
            ran.stderr,
            format!("error: digest: no service of the spec pins TARGET_DIGEST {target:?}\n")
        );
        assert!(ran.stdout.is_empty(), "{ran:?}");
        assert!(entries(&home.0.join("tmp")).is_empty(), "{ran:?}");
    }
    // `up` asks nothing of the variable.
    refused_for_the_launcher(&asked_of_target(&home, "up", Some(&digest("e5"))));
}

/// `melt dev status`, with `TARGET_DIGEST` as given, of a run this test holds, whose rendered spec is `spec` and
/// whose holder answers `ready`. Returns the exit code, what the command printed, and whether the holder was asked.
fn status_of_target(spec: Option<&str>, target: Option<&str>) -> (Option<i32>, String, bool) {
    let home = Dir::new("mdt");
    let (root, socket) = held_run(&home);
    if let Some(spec) = spec {
        let spec = spec.replace("@ROOT@", &root.display().to_string());
        std::fs::write(root.join("dev.yaml"), spec).unwrap();
    }
    socket.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let holder = std::thread::spawn({
        let done = done.clone();
        move || {
            let mut asked = false;
            while !done.load(Ordering::SeqCst) {
                match socket.accept() {
                    Ok((mut client, _)) => {
                        asked = true;
                        client.write_all(b"ready\n").unwrap();
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            asked
        }
    });
    let mut cmd = melt();
    cmd.args(["dev", "status"]).arg(&root);
    if let Some(target) = target {
        cmd.env("TARGET_DIGEST", target);
    }
    let ran = bounded(&mut cmd, Duration::from_secs(60));
    done.store(true, Ordering::SeqCst);
    let asked = holder.join().unwrap();
    assert!(ran.stdout.is_empty(), "{ran:?}");
    (ran.status.code(), ran.stderr, asked)
}

#[test]
fn target_digest_status_asks_the_holder_for_a_pinned_digest_and_for_no_target() {
    let spec = target_spec();
    let ready = (Some(0), "dev status: ready\n".to_owned(), true);
    for target in [digest("a1"), digest("b2")] {
        assert_eq!(status_of_target(Some(&spec), Some(&target)), ready);
    }
    // With no target the rendered spec is not read.
    assert_eq!(status_of_target(Some(&spec), None), ready);
    assert_eq!(status_of_target(None, None), ready);
}

#[test]
fn target_digest_status_exits_1_unless_a_service_of_the_rendered_spec_pins_it() {
    let spec = target_spec();
    for target in unpinned() {
        let said = format!("dev status: no service of the spec pins TARGET_DIGEST {target:?}\n");
        assert_eq!(
            status_of_target(Some(&spec), Some(&target)),
            (Some(1), said, false)
        );
    }
    // A rendered spec that is not there or does not parse pins nothing.
    for (spec, why) in [
        (None, "dev status: cannot read the rendered spec "),
        (Some("release: ["), "dev status: "),
    ] {
        let (code, said, asked) = status_of_target(spec, Some(&digest("a1")));
        assert_eq!((code, asked), (Some(1), false), "{said}");
        assert!(
            said.starts_with(why) && said.matches('\n').count() == 1,
            "{said}"
        );
    }
}

// ---- teardown under a stand-in launcher ---------------------------------------------------------

/// The cgroup subtree delegated to this uid, when the host has one.
fn delegated() -> Option<PathBuf> {
    let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    fastenv::run_cgroup::delegation_root(&mine, Path::new("/sys/fs/cgroup"))
}

/// Say `not run:` for a test this host cannot run, in the skip log too. With the prerequisites required, it fails instead.
fn not_run(needs: &str) {
    let test = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_owned();
    let line = format!("not run: dev_run::{test}: needs {needs}");
    assert!(
        std::env::var("FORGE_TEST_REQUIRE_PREREQS").as_deref() != Ok("1"),
        "{line}"
    );
    fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("needs {needs}"));
}

/// The server cgroups the melt process `pid` made and did not remove.
fn cgroups_of(pid: &str) -> Vec<String> {
    let prefix = format!("fastenv-throwaway-{pid}-");
    entries(&delegated().expect("a delegated cgroup"))
        .into_iter()
        .filter(|n| n.starts_with(&prefix))
        .collect()
}

/// Build `source` as one static binary under `dir`.
fn static_binary(dir: &Path, name: &str, source: &str) -> PathBuf {
    let src = dir.join(format!("{name}.rs"));
    std::fs::write(&src, source).unwrap();
    let bin = dir.join(name);
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let status = Command::new(rustc)
        .args([
            "--edition",
            "2021",
            "-C",
            "target-feature=+crt-static",
            "-o",
        ])
        .arg(&bin)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success(), "building {name} failed");
    bin
}

/// A fastenv-ns that lists the installed launcher's features and says its probe passed, and starts nothing.
const STAND_IN: &str = r#"
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("features") => println!(
            "barrier map-user nest-scope nest-narrow relay pinned-root relay-datagram release-env \
             relay-probe-reuse relay-datagram-ingress relay-pair-reuse"
        ),
        Some("probe") => println!("ok"),
        _ => std::process::exit(2),
    }
}
"#;

/// [`STAND_IN`] answering `features` after two seconds, so a signal reaches `melt dev up`'s supervisor while it
/// still makes its refusals.
const SLOW_STAND_IN: &str = r#"
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("features") => {
            std::thread::sleep(std::time::Duration::from_secs(2));
            println!("barrier relay pinned-root");
        }
        Some("probe") => println!("ok"),
        _ => std::process::exit(2),
    }
}
"#;

/// A spec whose deploy fails: its layout does not exist. It names a volume, so the run registers one first.
const FAILING: &str = r#"release: r1
provider: fastenv
tier: grant
fastenv: {socket: "@ROOT@/fastenv.sock", token_file: "@ROOT@/fastenv.token", deployment: teardown}
runtime: {root: "@ROOT@/melt", cgroup: /sys/fs/cgroup/melt}
services:
  - name: web
    image: registry.example/web:1@sha256:0000000000000000000000000000000000000000000000000000000000000001
    layout: "@ROOT@/no-such-layout"
    entrypoint: [/web]
    profile: native-worker
    volumes: {data: /var/lib/data}
    health: {kind: tcp, port: 8080}
    limits: {memory_mb: 64, pids: 16, cpu_millis: 500, disk_mb: 64}
"#;

/// The relay table of [`FAILING`]: the health endpoint its service needs.
const FAILING_RELAY: &str = r#"[{"name": "web-health", "class": "health",
    "to": {"kind": "job_port", "port": 8080}, "slots": 8, "max_buffer_bytes": 4096}]"#;

/// The position of the first line of `text` that starts with `start`.
fn line_at(text: &str, start: &str) -> usize {
    text.lines()
        .position(|l| l.starts_with(start))
        .unwrap_or_else(|| panic!("no line starts {start:?} in:\n{text}"))
}

/// What a failed bring-up says, in order: the deploy was reached and failed, the stop ran, the registry ended
/// before the server, and the root went last.
fn assert_torn_down_in_order(stderr: &str, root: &Path) {
    let order = [
        "dev: registered the volume data for melt-deploy",
        "dev: deploying ",
        "dev: error: ",
        "dev: tearing down",
        // `melt deploy stop` ran, while the server still did.
        "dev: no process of the spec runs",
        "dev: stopped the node registry (pid ",
        "dev: stopped the fastenv server",
        "dev: removed ",
    ]
    .map(|start| line_at(stderr, start));
    assert!(
        order.windows(2).all(|w| w[0] < w[1]),
        "{order:?}:\n{stderr}"
    );
    assert!(!stderr.contains("started the scheduler"), "{stderr}");
    assert!(!stderr.contains("is still alive"), "{stderr}");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(root), "", "processes of the run remain");
}

/// The text after `start` on the first line that holds it.
fn after<'a>(text: &'a str, start: &str) -> &'a str {
    text.lines()
        .find_map(|l| l.strip_prefix(start))
        .unwrap_or_else(|| panic!("no line starts {start:?} in:\n{text}"))
}

#[test]
fn teardown_a_run_whose_deploy_fails_stops_newest_first_with_the_server_last() {
    if delegated().is_none() {
        return not_run("a cgroup v2 subtree delegated to this uid");
    }
    let home = Dir::new("mdt");
    let spec = home.write("failing.yaml", FAILING);
    let relay = home.write("relay.json", FAILING_RELAY);
    let launcher = static_binary(&home.0, "stand-in-ns", STAND_IN);
    let marker = home.0.join("check-ran");
    let ran = bounded(
        melt()
            .args(["dev", "run"])
            .arg(&spec)
            .arg("--relay")
            .arg(&relay)
            .arg("--")
            .arg("touch")
            .arg(&marker)
            .env("HOME", &home.0)
            .env("FASTENV_THROWAWAY_NS", &launcher),
        Duration::from_secs(300),
    );
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    let root = PathBuf::from(after(&ran.stderr, "dev: runtime root "));
    assert!(root.starts_with(home.0.join("tmp")), "{}", root.display());
    assert_torn_down_in_order(&ran.stderr, &root);
    assert!(!marker.exists(), "the check ran after a failed deploy");
    assert!(entries(&home.0.join("tmp")).is_empty());
    assert_eq!(cgroups_of(&ran.pid.to_string()), Vec::<String>::new());
}

#[test]
fn teardown_up_whose_deploy_fails_leaves_no_root_cgroup_or_supervisor() {
    if delegated().is_none() {
        return not_run("a cgroup v2 subtree delegated to this uid");
    }
    let home = Dir::new("mdt");
    let spec = home.write("failing.yaml", FAILING);
    let relay = home.write("relay.json", FAILING_RELAY);
    let launcher = static_binary(&home.0, "stand-in-ns", STAND_IN);
    let root = home.0.join("up-root");
    let ran = bounded(
        melt()
            .args(["dev", "up"])
            .arg(&spec)
            .arg("--root")
            .arg(&root)
            .arg("--relay")
            .arg(&relay)
            .env("HOME", &home.0)
            .env("FASTENV_THROWAWAY_NS", &launcher),
        Duration::from_secs(300),
    );
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    assert_eq!(ran.stdout, "", "no root is printed");
    assert_torn_down_in_order(&ran.stderr, &root);
    // The supervisor's server socket is `<root>/fe-<pid>-<n>/v1.sock`, which names the supervisor's pid.
    let socket = after(&ran.stderr, "dev: started the fastenv server on ");
    let server = socket.split("/fe-").nth(1).expect("a server root");
    let supervisor = server.split('-').next().expect("a pid");
    assert_eq!(cgroups_of(supervisor), Vec::<String>::new());
    assert!(
        !Path::new(&format!("/proc/{supervisor}")).exists(),
        "the supervisor {supervisor} remains"
    );
}

/// A spec whose deploy succeeds with no job to launch, and whose scheduler cannot start: its worker CA key is not a
/// key. `@HOST@` is the directory of the queue PKI, `@IMAGE@` and `@LAYOUT@` the built image.
const UNREADY: &str = r#"release: r1
provider: fastenv
tier: grant
fastenv: {socket: "@ROOT@/fastenv.sock", token_file: "@ROOT@/fastenv.token", deployment: unready}
queue_api: {address: "127.0.0.1:9", server_name: api.internal, tenant: unready,
            ca_file: "@HOST@/ca.pem", cert_file: "@HOST@/ctl.pem", key_file: "@HOST@/ctl.key",
            worker_ca_file: "@HOST@/ca.pem", worker_ca_key_file: "@HOST@/not-a-key"}
runtime: {root: "@ROOT@/melt", cgroup: /sys/fs/cgroup/melt}
services:
  - name: worker
    image: registry.example/app:1@@IMAGE@
    layout: @LAYOUT@
    entrypoint: [/app/app]
    profile: native-worker
    egress: [queue-api]
    scale: {max: 1}
    lease_volume: {volume: lease, volume_dir: "@ROOT@/lease", path: /srv/melt-lease}
    limits: {memory_mb: 64, pids: 16, cpu_millis: 500, disk_mb: 64}
"#;

const UNREADY_RELAY: &str = r#"[{"name": "queue-api", "class": "queue", "listen_port": 7443,
    "to": {"kind": "addr", "addr": "127.0.0.1", "port": 9}, "slots": 1, "max_buffer_bytes": 4096}]"#;

#[test]
fn teardown_up_whose_scheduler_cannot_start_exits_1_and_leaves_nothing() {
    if delegated().is_none() {
        return not_run("a cgroup v2 subtree delegated to this uid");
    }
    let home = Dir::new("mdt");
    let launcher = static_binary(&home.0, "stand-in-ns", STAND_IN);
    queue_pki(&home.0);
    home.write("not-a-key", "not a key");
    let spec = |image: &str, layout: &Path| {
        UNREADY
            .replace("@HOST@", &home.0.display().to_string())
            .replace("@IMAGE@", image)
            .replace("@LAYOUT@", &layout.display().to_string())
    };
    let layout = home.0.join("layout");
    // The spec the image points are read from: it parses with stand-ins for the run's root, registry and digest.
    let draft = spec(
        "sha256:0000000000000000000000000000000000000000000000000000000000000001",
        &layout,
    );
    let draft = swap(&draft, "@ROOT@", "/srv/run");
    let draft = swap(
        &draft,
        "deployment: unready}",
        "deployment: unready, registry: 'http://127.0.0.1:1'}",
    );
    let draft = home.write("draft.yaml", &draft);
    let built = bounded(
        melt()
            .args(["image", "build", "--binary"])
            .arg(&launcher)
            .arg("--out")
            .arg(&layout)
            .arg("--points-from")
            .arg(&draft)
            .args(["--repository", "registry.example/app"]),
        Duration::from_secs(300),
    );
    assert!(built.status.success(), "{built:?}");
    // `melt image build` names the binary after its file.
    let text =
        spec(after(&built.stdout, "digest: "), &layout).replace("[/app/app]", "[/app/stand-in-ns]");
    let spec = home.write("unready.yaml", &text);
    let relay = home.write("relay.json", UNREADY_RELAY);
    let root = home.0.join("up-root");
    let ran = bounded(
        melt()
            .args(["dev", "up"])
            .arg(&spec)
            .arg("--root")
            .arg(&root)
            .arg("--relay")
            .arg(&relay)
            .env("HOME", &home.0)
            .env("FASTENV_THROWAWAY_NS", &launcher),
        Duration::from_secs(300),
    );
    // Stopped first, so a run that wrongly reports up is not left behind.
    let reported_up = ran.status.success();
    if reported_up {
        bounded(melt().args(["dev", "stop"]).arg(&root), LIVE_BOUND);
    }
    assert!(!reported_up, "up reported a deployment up: {ran:?}");
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    assert_eq!(ran.stdout, "", "no root is printed");
    let order = [
        // The deploy succeeded: it left the scaled service to the scheduler.
        "dev: worker: scaled, its replicas are kept",
        "dev: started the scheduler (pid ",
        "dev: error: the scheduler ended before it was ready",
        "dev: tearing down",
        "dev: stopped the scheduler (pid ",
        "dev: stopped the fastenv server",
        "dev: removed ",
    ]
    .map(|start| line_at(&ran.stderr, start));
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    assert!(!ran.stderr.contains("dev: up."), "{ran:?}");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes of the run remain");
}

#[test]
fn teardown_an_interrupt_while_the_supervisor_starts_leaves_no_root() {
    if delegated().is_none() {
        return not_run("a cgroup v2 subtree delegated to this uid");
    }
    let home = Dir::new("mdt");
    let spec = home.write("failing.yaml", FAILING);
    let relay = home.write("relay.json", FAILING_RELAY);
    let launcher = static_binary(&home.0, "slow-ns", SLOW_STAND_IN);
    let root = home.0.join("up-root");
    let mut up = melt()
        .args(["dev", "up"])
        .arg(&spec)
        .arg("--root")
        .arg(&root)
        .arg("--relay")
        .arg(&relay)
        .env("HOME", &home.0)
        .env("FASTENV_THROWAWAY_NS", &launcher)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let errors = drain(up.stderr.take().unwrap());
    let out = drain(up.stdout.take().unwrap());
    // `up` makes the log as it starts the supervisor, which then asks the launcher for its features.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !root.join("dev.log").exists() && up.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "no supervisor started");
        std::thread::sleep(Duration::from_millis(10));
    }
    signal(up.id() as libc::pid_t, libc::SIGTERM);
    let status = wait_within(&mut up, Duration::from_secs(300), "melt dev up");
    let (stdout, stderr) = (out.join().unwrap(), errors.join().unwrap());
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_eq!(stdout, "", "no root is printed");
    assert!(!root.exists(), "{} remains:\n{stderr}", root.display());
    line_at(&stderr, "dev: error: interrupted by signal 15");
    assert!(!stderr.contains("dev: deploying "), "{stderr}");
    assert_eq!(pgrep(&root), "", "processes of the run remain");
}

#[test]
fn teardown_reports_a_process_that_names_a_root_given_with_a_trailing_slash_and_leaves_it() {
    if delegated().is_none() {
        return not_run("a cgroup v2 subtree delegated to this uid");
    }
    let home = Dir::new("mdt");
    let spec = home.write("failing.yaml", FAILING);
    let relay = home.write("relay.json", FAILING_RELAY);
    let launcher = static_binary(&home.0, "stand-in-ns", STAND_IN);
    let root = home.0.join("up-root");
    // Not a process of the run: a shell whose arguments name a file under the root. The `true` keeps the shell
    // from becoming `sleep`.
    let mut bystander = Command::new("/bin/sh")
        .args(["-c", "sleep 600; true"])
        .arg(root.join("bystander"))
        .process_group(0)
        .spawn()
        .unwrap();
    let ran = bounded(
        melt()
            .args(["dev", "up"])
            .arg(&spec)
            .arg("--root")
            .arg(format!("{}/", root.display()))
            .arg("--relay")
            .arg(&relay)
            .env("HOME", &home.0)
            .env("FASTENV_THROWAWAY_NS", &launcher),
        Duration::from_secs(300),
    );
    let left_running = bystander.try_wait().unwrap().is_none();
    signal(-(bystander.id() as libc::pid_t), libc::SIGKILL);
    let _ = bystander.wait();
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    line_at(
        &ran.stderr,
        &format!("dev: runtime root {}", root.display()),
    );
    assert!(!ran.stderr.contains("up-root/\n"), "{ran:?}");
    line_at(
        &ran.stderr,
        &format!("dev: error: process {} is still alive: ", bystander.id()),
    );
    assert!(left_running, "a process the run did not start was ended");
    assert!(!root.exists(), "{} remains", root.display());
}

// ---- the live runs ------------------------------------------------------------------------------

/// One live run at a time: each records the profile run and deploys the whole application.
static LIVE: Mutex<()> = Mutex::new(());

/// The application of the live runs, as one static binary: what each workload of the typical profile does, as small
/// as the run needs.
const APP: &str = r#"
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

const DATA: &str = "/var/lib/postgresql/data/PG_VERSION";

fn secret(name: &str) {
    assert!(!std::fs::read(format!("/run/secrets/{name}")).expect("a secret file").is_empty());
}

fn serve(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("listen");
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let _ = conn.read(&mut [0u8; 1024]);
        let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    }
}

/// Whether an HTTP server on loopback `port` answers `/healthz` with 200.
fn answers(port: u16) -> bool {
    let Ok(mut conn) = TcpStream::connect(("127.0.0.1", port)) else { return false };
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = conn.write_all(b"GET /healthz HTTP/1.1\r\nHost: api\r\nConnection: close\r\n\r\n");
    let mut reply = String::new();
    let _ = conn.read_to_string(&mut reply);
    reply.starts_with("HTTP/1.1 200")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args[1].as_str() {
        "initdb" => {
            secret("db_admin_password");
            std::fs::write(DATA, "16").expect("write the volume");
        }
        "postgres" => {
            std::fs::read(DATA).expect("the initdb job wrote the volume");
            serve(6543);
        }
        "seed" => {
            secret("db_admin_password");
            // The egress listener of the relay, on the job's own loopback.
            for _ in 0..60 {
                if TcpStream::connect(("127.0.0.1", 6432)).is_ok() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            panic!("seed: postgres unreachable");
        }
        "serve" => {
            secret("db_password");
            secret("session_key");
            serve(8080);
        }
        "worker" => std::thread::sleep(Duration::from_secs(1 << 30)),
        // The live CCSD run: initdb gets CCSD's verifier of the admin password, and the api the rotated role's broker.
        "ccsd-initdb" => {
            let verifier = std::env::var("MELT_PG_ADMIN_VERIFIER").expect("the verifier");
            assert!(verifier.starts_with("SCRAM-SHA-256$"));
            std::fs::write(DATA, "16").expect("write the volume");
        }
        "ccsd-api" => {
            assert_eq!(std::env::var("MELT_DB_USER").as_deref(), Ok("app_rw"));
            serve(8080);
        }
        // The live first deploy run: the api has the key file `melt init-host` made, and the rotated role's broker.
        "first-api" => {
            secret("master.keys");
            assert_eq!(std::env::var("MELT_DB_USER").as_deref(), Ok("app_rw"));
            serve(8080);
        }
        // The check on the host: the api answers through the relay, then exit with the code asked for.
        "check" => {
            let port: u16 = args[2].parse().expect("a port");
            let code: i32 = args[3].parse().expect("a code");
            std::process::exit(if answers(port) { code } else { 99 });
        }
        other => panic!("unknown mode {other}"),
    }
}
"#;

/// The typical profile with real images, its secrets and queue PKI, and a relay file on free host ports.
struct App {
    dir: Dir,
    binary: PathBuf,
    spec: PathBuf,
    relay: PathBuf,
    /// The host port the relay serves the api's ingress on.
    api: u16,
}

fn free_ports<const N: usize>() -> [u16; N] {
    let held: Vec<TcpListener> = (0..N)
        .map(|_| TcpListener::bind(("127.0.0.1", 0)).unwrap())
        .collect();
    std::array::from_fn(|i| held[i].local_addr().unwrap().port())
}

/// A CA and the scheduler's controller identity, which `melt deploy scheduler` reads before its first pass.
fn queue_pki(dir: &Path) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let cert = ca.self_signed(&ca_key).unwrap();
    std::fs::write(dir.join("ca.pem"), cert.pem()).unwrap();
    std::fs::write(dir.join("ca.key"), ca_key.serialize_pem()).unwrap();
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let ctl = rcgen::CertificateParams::new(vec!["ctl".to_owned()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    std::fs::write(dir.join("ctl.pem"), ctl.pem()).unwrap();
    std::fs::write(dir.join("ctl.key"), key.serialize_pem()).unwrap();
}

/// `text` with every `from` replaced, which the fixture must hold.
fn swap(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "the fixture no longer holds {from:?}");
    text.replace(from, to)
}

/// The directory of the layout built for `repository`.
fn layout_dir(repository: &str) -> String {
    format!(
        "layout-{}",
        repository.rsplit('/').next().unwrap_or_default()
    )
}

impl App {
    fn build() -> App {
        let dir = Dir::new("mdl");
        let binary = static_binary(&dir.0, "app", APP);
        let host = dir.0.join("host");
        std::fs::create_dir_all(host.join("secrets")).unwrap();
        for name in ["db_admin_password", "db_password", "session_key"] {
            std::fs::write(host.join("secrets").join(name), format!("{name}-value")).unwrap();
        }
        queue_pki(&host);
        let h = host.display().to_string();
        let mut text = TYPICAL.to_owned();
        for file in ["ca.pem", "ctl.pem", "ctl.key", "ca.key"] {
            text = swap(
                &text,
                &format!("\"@ROOT@/{file}\""),
                &format!("\"{h}/{file}\""),
            );
        }
        text = swap(&text, "\"@ROOT@/secrets/", &format!("\"{h}/secrets/"));
        for (from, mode) in [
            (
                "[/usr/lib/postgresql/16/bin/initdb, -D, /var/lib/postgresql/data, -U, app_admin, --auth=scram-sha-256, --pwfile=/run/secrets/db_admin_password]",
                "initdb]",
            ),
            ("[/app, seed]", "seed]"),
            (
                "[/usr/local/bin/postgres, -p, \"6543\", -D, /var/lib/postgresql/data]",
                "postgres]\n    ingress: [pg]",
            ),
            ("[/app, serve]", "serve]"),
            ("[/app, worker]", "worker]"),
        ] {
            text = swap(&text, from, &format!("[/app/app, {mode}"));
        }
        // Each image is a layout this test builds, with the mount points the spec names.
        let images = [
            (
                "registry.example/postgres",
                "registry.example/postgres:16@sha256:00000000000000000000000000000000000000000000000000000000000000b2",
            ),
            (
                "registry.example/app",
                "registry.example/app:1@sha256:00000000000000000000000000000000000000000000000000000000000000a1",
            ),
        ];
        // The spec the image points are read from: it parses with stand-ins for the run's root and registry.
        let mut draft = text.clone();
        for (repository, reference) in images {
            let layout = dir.0.join(layout_dir(repository));
            draft = swap(
                &draft,
                &format!("image: {reference}\n"),
                &format!("image: {reference}\n    layout: {}\n", layout.display()),
            );
        }
        let draft = swap(&draft, "@ROOT@", "/srv/run");
        let draft = swap(
            &draft,
            "deployment: typical}",
            "deployment: typical, registry: 'http://127.0.0.1:1'}",
        );
        let draft = dir.write("draft.yaml", &draft);
        for (repository, reference) in images {
            let layout = dir.0.join(layout_dir(repository));
            let built = bounded(
                melt()
                    .args(["image", "build", "--binary"])
                    .arg(&binary)
                    .arg("--out")
                    .arg(&layout)
                    .arg("--points-from")
                    .arg(&draft)
                    .args(["--repository", repository]),
                Duration::from_secs(300),
            );
            assert!(built.status.success(), "{built:?}");
            let digest = after(&built.stdout, "digest: ").to_owned();
            let name = reference.split('@').next().unwrap();
            text = swap(
                &text,
                &format!("image: {reference}\n"),
                &format!("image: {name}@{digest}\n    layout: {}\n", layout.display()),
            );
        }
        let spec = dir.write("typical-app.yaml", &text);
        // The committed relay table, its host ports moved to free ones, and the ingress postgres is reached by.
        let [pg, api, queue] = free_ports();
        let mut relay: Vec<Value> = serde_json::from_str(TYPICAL_RELAY).unwrap();
        for e in &mut relay {
            match e["name"].as_str() {
                Some("postgres") => e["to"]["port"] = json!(pg),
                Some("api") => e["listen_port"] = json!(api),
                Some("queue-api") => e["to"]["port"] = json!(queue),
                _ => {}
            }
        }
        relay.push(
            json!({"name": "pg", "class": "ingress", "to": {"kind": "job_port", "port": 6543},
                          "listen_port": pg, "slots": 8, "max_buffer_bytes": 65536}),
        );
        let relay = dir.write("relay.json", &Value::from(relay).to_string());
        App {
            dir,
            binary,
            spec,
            relay,
            api,
        }
    }

    fn dev(&self, mode: &str) -> Command {
        let mut cmd = melt();
        cmd.args(["dev", mode])
            .arg(&self.spec)
            .arg("--relay")
            .arg(&self.relay);
        cmd
    }

    /// Whether the api answers through the relay now.
    fn api_answers(&self) -> bool {
        Command::new(&self.binary)
            .args(["check", &self.api.to_string(), "0"])
            .status()
            .unwrap()
            .success()
    }
}

/// Whether this host runs the live tests: the launcher is named and a cgroup is delegated. Elsewhere the test prints
/// `not run:` with what is missing. With both present it runs, and anything that goes wrong fails it.
fn live() -> bool {
    if std::env::var_os("FASTENV_THROWAWAY_NS").is_none() {
        not_run("FASTENV_THROWAWAY_NS naming a fastenv-ns the host grants, and a delegated cgroup");
        return false;
    }
    if delegated().is_none() {
        not_run("a cgroup v2 subtree delegated to this uid");
        return false;
    }
    true
}

/// The deploy, in the order the run printed it.
fn assert_deployed(stderr: &str) {
    for line in [
        "dev: job initdb: ran to exit 0",
        "dev: postgres: healthy",
        "dev: job seed: ran to exit 0",
        "dev: api: healthy",
        "dev: started the scheduler (pid ",
    ] {
        line_at(stderr, line);
    }
}

const LIVE_BOUND: Duration = Duration::from_secs(1200);

#[test]
fn live_run_exits_with_the_checks_code_after_the_api_answers_and_leaves_nothing() {
    if !live() {
        return;
    }
    let _one = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    let app = App::build();
    let ran = bounded(
        app.dev("run")
            .arg("--")
            .arg(&app.binary)
            .args(["check", &app.api.to_string(), "7"]),
        LIVE_BOUND,
    );
    println!("{}", ran.stderr);
    assert_eq!(ran.status.code(), Some(7), "{ran:?}");
    assert_deployed(&ran.stderr);
    let root = PathBuf::from(after(&ran.stderr, "dev: runtime root "));
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    assert_eq!(cgroups_of(&ran.pid.to_string()), Vec::<String>::new());
    let order = [
        "dev: the check ended",
        "dev: tearing down",
        // `melt deploy stop` ended the api while it still ran, before any process of the run was ended.
        "dev: api: stopped ",
        "dev: stopped the check",
        "dev: stopped the scheduler",
        "dev: stopped the node registry",
        "dev: stopped the fastenv server",
        "dev: removed ",
    ]
    .map(|start| line_at(&ran.stderr, start));
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    drop(app.dir);
}

/// A `melt dev hold` of the app that has printed its root, in a process group of its own.
struct Held {
    child: std::process::Child,
    errors: std::thread::JoinHandle<String>,
    root: PathBuf,
}

impl Held {
    fn start(app: &App) -> Held {
        let mut child = app
            .dev("hold")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let errors = drain(child.stderr.take().unwrap());
        let out = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut out = BufReader::new(out);
            let mut line = String::new();
            let _ = out.read_line(&mut line);
            let _ = tx.send(line);
        });
        let Ok(line) = rx.recv_timeout(LIVE_BOUND) else {
            wait_within(&mut child, Duration::ZERO, "melt dev hold without a root");
            unreachable!();
        };
        if !line.ends_with('\n') {
            let status = wait_within(&mut child, LIVE_BOUND, "melt dev hold");
            panic!("melt dev hold ended {status}: {}", errors.join().unwrap());
        }
        Held {
            child,
            errors,
            root: PathBuf::from(line.trim_end()),
        }
    }
}

/// `melt dev status <root>`, asked as a runbook step asks it: with `PATH`, and no `HOME`.
fn asked_status(root: &Path) -> Ran {
    let mut cmd = melt();
    cmd.args(["dev", "status"])
        .arg(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap());
    bounded(&mut cmd, Duration::from_secs(120))
}

/// The processes below the one the run record in `root` names whose arguments, as `/proc` has them, `wanted` takes.
fn jobs_below(root: &Path, wanted: impl Fn(&[u8]) -> bool) -> Vec<u32> {
    let record = std::fs::read_to_string(root.join(".melt-dev-run")).unwrap_or_default();
    let record: Value = serde_json::from_str(&record).unwrap_or_default();
    let Some(holder) = record["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) else {
        return Vec::new();
    };
    let all = processes();
    let mut below = BTreeSet::from([holder]);
    loop {
        let found: Vec<u32> = all
            .iter()
            .filter(|p| below.contains(&p.1) && !below.contains(&p.0))
            .map(|p| p.0)
            .collect();
        if found.is_empty() {
            break;
        }
        below.extend(found);
    }
    below
        .into_iter()
        .filter(|pid| std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|args| wanted(&args)))
        .collect()
}

/// The root processes of the held run's api jobs: those whose arguments are the app's `serve`.
fn api_jobs(root: &Path) -> Vec<u32> {
    jobs_below(root, |args| args == b"/app/app\0serve\0")
}

#[test]
fn live_hold_prints_the_root_and_stop_ends_it() {
    if !live() {
        return;
    }
    let _one = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    let app = App::build();
    let mut hold = Held::start(&app);
    let (pid, root) = (hold.child.id(), hold.root.clone());
    let held = root.is_dir();
    let answered = app.api_answers();
    let ready = asked_status(&root);
    let running = hold.child.try_wait().unwrap();
    let stopped = bounded(melt().args(["dev", "stop"]).arg(&root), LIVE_BOUND);
    let status = wait_within(&mut hold.child, LIVE_BOUND, "melt dev hold after the stop");
    let stderr = hold.errors.join().unwrap();
    println!("{stderr}\n{}", stopped.stderr);
    assert!(held && answered, "held {held}, answered {answered}");
    assert_eq!(ready.status.code(), Some(0), "{ready:?}");
    assert_eq!(ready.stderr, "dev status: ready\n");
    assert_eq!(running, None, "hold ended before the stop");
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_deployed(&stderr);
    line_at(&stderr, "dev: api: stopped ");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    assert_eq!(cgroups_of(&pid.to_string()), Vec::<String>::new());
}

/// Every live process with the process group and parent `/proc/<pid>/stat` names: `(pid, parent, group)`.
fn processes() -> Vec<(u32, u32, u32)> {
    entries(Path::new("/proc"))
        .into_iter()
        .filter_map(|name| name.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // After the command name: state, parent, process group.
            let mut after = stat.rsplit_once(')')?.1.split_whitespace();
            if after.next()? == "Z" {
                return None;
            }
            Some((
                pid,
                after.next()?.parse().ok()?,
                after.next()?.parse().ok()?,
            ))
        })
        .collect()
}

#[test]
fn live_a_terminal_interrupt_reaches_the_run_alone_and_the_deployment_is_stopped() {
    if !live() {
        return;
    }
    let _one = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    let app = App::build();
    let mut hold = Held::start(&app);
    let (group, root) = (hold.child.id(), hold.root.clone());
    // What runs below the run, and what a terminal's signal to the run's group would reach.
    let all = processes();
    let mut below = BTreeSet::from([group]);
    loop {
        let found: Vec<u32> = all
            .iter()
            .filter(|p| below.contains(&p.1) && !below.contains(&p.0))
            .map(|p| p.0)
            .collect();
        if found.is_empty() {
            break;
        }
        below.extend(found);
    }
    let reached: Vec<u32> = all.iter().filter(|p| p.2 == group).map(|p| p.0).collect();
    // What Ctrl-C does: the signal goes to every process of the foreground group.
    signal(-(group as libc::pid_t), libc::SIGINT);
    let status = wait_within(&mut hold.child, LIVE_BOUND, "melt dev hold after Ctrl-C");
    let stderr = hold.errors.join().unwrap();
    println!("{stderr}");
    assert_eq!(status.code(), Some(0), "{stderr}");
    // The deployment still ran when it was stopped.
    let order = [
        "dev: tearing down",
        "dev: api: stopped ",
        "dev: postgres: stopped ",
        "dev: no process of the spec runs",
        "dev: stopped the scheduler",
        "dev: stopped the fastenv server",
    ]
    .map(|start| line_at(&stderr, start));
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    assert!(!stderr.contains("could not stop"), "{stderr}");
    // The registry, the scheduler, the watchdog and the jobs ran below it, each outside its group.
    assert!(below.len() > 5, "{below:?}");
    assert_eq!(reached, [group], "processes a terminal's signal reaches");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    assert_eq!(cgroups_of(&group.to_string()), Vec::<String>::new());
}

#[test]
fn live_up_returns_with_the_deployment_up_and_stop_removes_it() {
    if !live() {
        return;
    }
    let _one = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    let app = App::build();
    let runs = Dir::new("mdu");
    let root = runs.0.join("root");
    // `check` is asked as a runbook step asks it: with `PATH`, and no `HOME`.
    let checked = bounded(
        app.dev("check")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env(
                "FASTENV_THROWAWAY_NS",
                std::env::var_os("FASTENV_THROWAWAY_NS").unwrap(),
            ),
        LIVE_BOUND,
    );
    let up = bounded(app.dev("up").arg("--root").arg(&root), LIVE_BOUND);
    println!("{}", up.stderr);
    let answered = app.api_answers();
    let naming = pgrep(&root);
    let log = std::fs::read_to_string(root.join("dev.log")).unwrap_or_default();
    let ready = asked_status(&root);
    // The api dies under the run, which still holds: it is then not ready.
    let jobs = api_jobs(&root);
    for job in &jobs {
        signal(*job as libc::pid_t, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut unready = asked_status(&root);
    while unready.status.code() == Some(0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        unready = asked_status(&root);
    }
    let stopped = bounded(melt().args(["dev", "stop"]).arg(&root), LIVE_BOUND);
    println!("{}", stopped.stderr);
    let gone = asked_status(&root);
    assert_eq!(checked.status.code(), Some(0), "{checked:?}");
    assert_eq!(checked.stderr, "dev check: ready\n");
    assert_eq!(ready.status.code(), Some(0), "{ready:?}");
    assert_eq!(ready.stderr, "dev status: ready\n");
    assert_eq!(jobs.len(), 1, "the api's job: {jobs:?}");
    println!("{}", unready.stderr);
    assert_eq!(unready.status.code(), Some(1), "{unready:?}");
    assert!(
        unready.stderr.starts_with("dev status: not ready: api ("),
        "{unready:?}"
    );
    assert_eq!(gone.status.code(), Some(1), "{gone:?}");
    assert_eq!(
        gone.stderr,
        format!("dev status: no run at {}\n", root.display())
    );
    assert_eq!(up.status.code(), Some(0), "{up:?}");
    assert_eq!(up.stdout, format!("{}\n", root.display()));
    assert!(answered, "the api did not answer through the relay");
    assert!(
        !naming.is_empty(),
        "nothing holds the run after up returned"
    );
    assert_deployed(&log);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    assert!(!app.api_answers(), "the api still answers after the stop");
}

// ---- the live run with CCSD ---------------------------------------------------------------------

/// A spec whose `initdb` gets CCSD's verifier of the admin password and whose api reaches Postgres through the broker
/// of a rotated role. `@PG@` is the port of the database server, which is outside the spec: `melt deploy` provisions a
/// `pg_rotation` entry before it starts any workload, so that server runs before the run.
const CCSD_APP: &str = r#"release: ccsd-1
provider: fastenv
tier: grant
fastenv: {socket: "@ROOT@/fastenv.sock", token_file: "@ROOT@/fastenv.token", deployment: ccsddev}
runtime: {root: "@ROOT@/melt", cgroup: /sys/fs/cgroup/melt}
jobs:
  - name: initdb
    image: registry.example/app:1@sha256:00000000000000000000000000000000000000000000000000000000000000a1
    entrypoint: [/app/app, ccsd-initdb]
    profile: native-service
    volumes: {pgdata: /var/lib/postgresql/data}
    run_once: true
    scram_verifier: {ccsd_socket: "@ROOT@/ccsd.sock", path: /melt/db/postgres, destination: "127.0.0.1:@PG@"}
    timeout_secs: 120
    limits: {memory_mb: 256, pids: 64, cpu_millis: 500, disk_mb: 256}
services:
  - name: api
    image: registry.example/app:1@sha256:00000000000000000000000000000000000000000000000000000000000000a1
    entrypoint: [/app/app, ccsd-api]
    profile: native-service
    database: {role: app_rw, name: app, endpoint: "@ROOT@/volumes/data/pg-app", socket: 6571, volume: pg-app}
    health: {kind: http, port: 8080, path: /healthz}
    after: [initdb]
    limits: {memory_mb: 256, pids: 64, cpu_millis: 1000, disk_mb: 256}
pg_rotation:
  - role: app_rw
    database: app
    broker: {endpoint: "@ROOT@/volumes/data/pg-app", socket: 6571}
    admin: {role: postgres, endpoint: "@ROOT@/pg-admin", socket: 6572}
    ccsd_socket: "@ROOT@/ccsd.sock"
    upstream: "127.0.0.1:@PG@"
"#;

const CCSD_RELAY: &str = r#"[{"name": "api-health", "class": "health",
    "to": {"kind": "job_port", "port": 8080}, "slots": 8, "max_buffer_bytes": 65536,
    "health_paths": ["/healthz"]}]"#;

/// The role a command line of `melt cred --no-settings ROLE` names, when its program is the `melt` under test.
fn ccsd_role(raw: &[u8]) -> Option<String> {
    let melt =
        std::fs::canonicalize(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak()).unwrap();
    let mut words = raw.split(|b| *b == 0);
    let is_melt = words.next()? == melt.as_os_str().as_bytes();
    (is_melt && words.next()? == b"cred" && words.next()? == b"--no-settings")
        .then(|| words.next())
        .flatten()
        .map(|role| String::from_utf8_lossy(role).into_owned())
}

/// Every live core or Postgres broker whose arguments name a path under `root`, by role.
fn ccsd_processes(root: &Path) -> Vec<String> {
    let under = format!("{}/", root.display());
    let mut found: Vec<String> = entries(Path::new("/proc"))
        .into_iter()
        .filter_map(|pid| std::fs::read(format!("/proc/{pid}/cmdline")).ok())
        .filter_map(|raw| {
            let line = String::from_utf8_lossy(&raw).into_owned();
            let role = ccsd_role(&raw)?;
            (["core", "pg-broker"].contains(&role.as_str()) && line.contains(&under))
                .then_some(role)
        })
        .collect();
    found.sort();
    found
}

/// A relay in front of the test Postgres, at the address the spec names as its database. Before it passes the first
/// connection, the admin broker's, it gives the admin role CCSD's verifier of the run's admin password, as `initdb`
/// would give a server of the run. Returns its port.
fn postgres_with_the_runs_admin(pg: &melt_runtime::testpg::TestPg, root: &Path) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (server, socket) = (pg.port, root.join("ccsd.sock"));
    let superuser = melt_pg::ConnectOptions {
        host: "127.0.0.1".into(),
        port: server,
        user: "postgres".into(),
        password: melt_core::Redacted::new(pg.password.clone()),
        database: "postgres".into(),
        timeout: Some(Duration::from_secs(60)),
        statement_timeout: None,
    };
    std::thread::spawn(move || {
        let mut given = false;
        for client in listener.incoming() {
            let Ok(client) = client else { continue };
            if !given {
                let (verifier, _) =
                    melt_cred::ccsd::CcsdClient::connect(&socket, Duration::from_secs(30))
                        .and_then(|mut c| c.scram_verifier_release("/melt/db/postgres"))
                        .expect("CCSD's verifier of the admin password");
                melt_pg::Connection::connect(&superuser)
                    .and_then(|mut c| {
                        c.batch_execute(&format!("alter role postgres password '{}'", *verifier))
                            .map(|_| ())
                    })
                    .expect("give the admin role the verifier");
                given = true;
            }
            let upstream = std::net::TcpStream::connect(("127.0.0.1", server)).unwrap();
            for (mut from, mut to) in [
                (client.try_clone().unwrap(), upstream.try_clone().unwrap()),
                (upstream, client),
            ] {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(std::net::Shutdown::Write);
                });
            }
        }
    });
    port
}

/// [`CCSD_APP`] with a real image of [`APP`] and its relay file, in `dir`.
fn ccsd_app(dir: &Dir, pg: u16) -> (PathBuf, PathBuf) {
    let binary = static_binary(&dir.0, "app", APP);
    let layout = dir.0.join("layout-app");
    let placeholder = "image: registry.example/app:1@sha256:00000000000000000000000000000000000000000000000000000000000000a1\n";
    let text = CCSD_APP.replace("@PG@", &pg.to_string());
    let draft = swap(
        &text,
        placeholder,
        &format!("{placeholder}    layout: {}\n", layout.display()),
    );
    let draft = swap(
        &swap(&draft, "@ROOT@", "/srv/run"),
        "deployment: ccsddev}",
        "deployment: ccsddev, registry: 'http://127.0.0.1:1'}",
    );
    let draft = dir.write("draft.yaml", &draft);
    let built = bounded(
        melt()
            .args(["image", "build", "--binary"])
            .arg(&binary)
            .arg("--out")
            .arg(&layout)
            .arg("--points-from")
            .arg(&draft)
            .args(["--repository", "registry.example/app"]),
        Duration::from_secs(300),
    );
    assert!(built.status.success(), "{built:?}");
    let image = format!(
        "image: registry.example/app:1@{}\n    layout: {}\n",
        after(&built.stdout, "digest: "),
        layout.display()
    );
    let spec = dir.write("ccsd-app.yaml", &swap(&text, placeholder, &image));
    (spec, dir.write("ccsd-relay.json", CCSD_RELAY))
}

#[test]
fn live_ccsd_up_and_stop() {
    if !live() {
        return;
    }
    let _one = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    let pg = melt_runtime::testpg::start();
    pg.psql("create database app").unwrap();
    let dir = Dir::new("mdc");
    let runs = Dir::new("mdu");
    // Named as a dev run's root, so `melt dev check-clean` finds what it leaves even after it is gone.
    let root = runs.0.join("melt-dev-ccsd");
    let database = postgres_with_the_runs_admin(&pg, &root);
    let (spec, relay) = ccsd_app(&dir, database);
    let dev_up = |root: &Path| {
        let mut cmd = melt();
        cmd.args(["dev", "up"])
            .arg(&spec)
            .arg("--root")
            .arg(root)
            .arg("--relay")
            .arg(&relay)
            .env("PATH", std::env::var_os("PATH").unwrap());
        cmd
    };
    let up = bounded(&mut dev_up(&root), LIVE_BOUND);
    println!("{}", up.stderr);
    let running = ccsd_processes(&root);
    let log = std::fs::read_to_string(root.join("dev.log")).unwrap_or_default();
    let ccsd_log = std::fs::read_to_string(root.join("ccsd/ccsd.log")).unwrap_or_default();
    // The lines of `melt dev check-clean` that name something under the runs' directory.
    let left_under_runs = || {
        let ran = bounded(
            melt().args(["dev", "check-clean", "--base"]).arg(&runs.0),
            LIVE_BOUND,
        );
        let under = format!("{}/", runs.0.display());
        ran.stderr
            .lines()
            .filter(|l| l.contains(&under))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let held_up = left_under_runs();
    // Held open, so the log of the teardown is read after the root is removed.
    let mut dev_log = std::fs::File::open(root.join("dev.log")).ok();
    let stopped = bounded(melt().args(["dev", "stop"]).arg(&root), LIVE_BOUND);
    println!("{}", stopped.stderr);
    let mut held = String::new();
    if let Some(file) = dev_log.as_mut() {
        file.read_to_string(&mut held).unwrap();
    }
    println!("{held}");
    assert_eq!(up.status.code(), Some(0), "{up:?}");
    assert_eq!(up.stdout, format!("{}\n", root.display()));
    assert!(
        ccsd_log.contains("--fastenv: adopted the new watcher token"),
        "{ccsd_log}"
    );
    let order = [
        "dev: started ccsd (pid ",
        "dev: applied policy epoch 1, sha256 ",
        "dev: started the admin broker ",
        "dev: ccsd adopted its watcher token",
        "dev: ccsd ready store_id=",
        "dev: deploying ",
        "dev: pg_rotation app_rw: provisioned rotation admin app_rw_rotadm",
        "dev: job initdb: ran to exit 0",
        "dev: api: healthy",
    ]
    .map(|start| line_at(&log, start));
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}:\n{log}");
    // ccsd, the admin broker and the rotation broker.
    assert_eq!(running, ["core", "pg-broker", "pg-broker"]);
    // While the run holds, the check names its root, its processes and the CCSD sockets.
    for what in [
        "leftover runtime root ",
        " names the run root ",
        "/ccsd.sock",
    ] {
        assert!(
            held_up.iter().any(|l| l.contains(what)),
            "{what}: {held_up:?}"
        );
    }
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    assert_eq!(ccsd_processes(&root), Vec::<String>::new());
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    // The stage went after the deployment stopped and before the server, and ccsd closed its store.
    let order = [
        "dev: tearing down",
        "dev: no process of the spec runs",
        "dev: stopped the admin broker ",
        "dev: stopped ccsd (pid ",
        // `<root>/ccsd`, then the server.
        "dev: removed ",
        "dev: stopped the fastenv server",
    ]
    .map(|start| line_at(&held[held.find("dev: tearing down").unwrap_or(0)..], start));
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}:\n{held}");
    assert!(held.contains("its store closed cleanly"), "{held}");
    assert!(!held.contains("is still alive"), "{held}");
    assert_eq!(left_under_runs(), Vec::<String>::new());

    // A `--ccsd-policy` file reaches the supervisor, and a stage that fails tears the run down. This one raises the
    // epoch, which a dev run does not take.
    let root = runs.0.join("melt-dev-again");
    let policy = dir.write(
        "epoch-two.json",
        r#"{"store_id": "STORE_ID", "policy_epoch": 2, "roster_epoch": 1, "rules": [
            {"id": "r", "kind": "allow", "actions": ["rotate"], "uids": [1], "paths": ["/p"], "tiers": [1]}]}"#,
    );
    let failed = bounded(dev_up(&root).arg("--ccsd-policy").arg(&policy), LIVE_BOUND);
    println!("{}", failed.stderr);
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let order = [
        "dev: started ccsd (pid ",
        "dev: stopped ccsd (pid ",
        "dev: error: policy apply: ccsd-ctl did not apply policy epoch 1: applied policy epoch 2,",
        "dev: tearing down",
        "dev: stopped the fastenv server",
        "dev: removed ",
    ];
    for start in order {
        assert!(
            failed.stderr.lines().any(|l| l.starts_with(start)),
            "no line starts {start:?}: {failed:?}"
        );
    }
    assert!(!failed.stderr.contains("dev: deploying "), "{failed:?}");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(ccsd_processes(&root), Vec::<String>::new());
    assert_eq!(left_under_runs(), Vec::<String>::new());
}

// ---- the live first deploy ----------------------------------------------------------------------

/// A spec with a database server of its own, as a Melt app's dev spec has: `initdb` gets CCSD's verifier of the admin
/// password, the api names the key file `melt init-host` writes, and its role is rotated, as a member of the role
/// `melt init-host` makes. `@PG@` is the database's port, in its job and on the relay. `@PGIMAGE@` is the pinned
/// Postgres image of the layout `@STORE@`, and `@HOST@` the directory of `--init-host`.
const FIRST_APP: &str = r#"release: first-1
provider: fastenv
tier: grant
fastenv: {socket: "@ROOT@/fastenv.sock", token_file: "@ROOT@/fastenv.token", deployment: firstdeploy}
runtime: {root: "@ROOT@/melt", cgroup: /sys/fs/cgroup/melt}
jobs:
  - name: initdb
    image: "@PGIMAGE@"
    layout: "@STORE@"
    user: postgres
    entrypoint: [/bin/sh, -c]
    args:
      - |
        v="$MELT_PG_ADMIN_VERIFIER"; unset MELT_PG_ADMIN_VERIFIER
        printf %s "$v" | /usr/lib/postgresql/16/bin/initdb -D /var/lib/postgresql/data -U postgres --auth=scram-sha-256 -E UTF8 --locale=C --pwfile=/dev/stdin
    profile: native-service
    scram_verifier: {ccsd_socket: "@ROOT@/ccsd.sock", path: /melt/db/postgres, destination: "127.0.0.1:@PG@"}
    volumes: {pgdata: /var/lib/postgresql/data}
    run_once: true
    timeout_secs: 300
    limits: {memory_mb: 512, pids: 64, cpu_millis: 1000, disk_mb: 256}
services:
  - name: postgres
    after: [initdb]
    image: "@PGIMAGE@"
    layout: "@STORE@"
    user: postgres
    entrypoint: [/bin/sh, -c]
    args:
      - |
        exec /usr/lib/postgresql/16/bin/postgres -D /var/lib/postgresql/data -c listen_addresses=127.0.0.1 -p @PG@ -c unix_socket_directories= -c dynamic_shared_memory_type=mmap
    profile: native-service
    ingress: [postgres]
    volumes: {pgdata: /var/lib/postgresql/data}
    health: {kind: tcp, port: @PG@, deadline_secs: 120}
    limits: {memory_mb: 1024, pids: 256, cpu_millis: 2000, disk_mb: 4096}
  - name: api
    after: [postgres]
    image: registry.example/app:1@sha256:00000000000000000000000000000000000000000000000000000000000000a1
    entrypoint: [/app/app, first-api]
    profile: native-service
    database: {role: app_rw, name: superfield_app, endpoint: "@ROOT@/volumes/data/pg-app", socket: 6571, volume: pg-app}
    secrets: {master.keys: "@HOST@/kms/master.keys"}
    health: {kind: http, port: 8080, path: /healthz}
    limits: {memory_mb: 256, pids: 64, cpu_millis: 1000, disk_mb: 256}
pg_rotation:
  - role: app_rw
    database: superfield_app
    broker: {endpoint: "@ROOT@/volumes/data/pg-app", socket: 6571}
    admin: {role: postgres, endpoint: "@ROOT@/pg-admin", socket: 6572}
    ccsd_socket: "@ROOT@/ccsd.sock"
    upstream: "127.0.0.1:@PG@"
    path: /melt/db/app_rw-rotation
    admin_path: /melt/db/app_rw-rotation-admin
    member_of: [app_rw]
"#;

/// The CCSD path of the first administrator's password.
const FIRST_ADMIN: &str = "/carbonext/admin/first";

/// The pinned Postgres image as this host's platform of it, which `store` holds. A deploy pushes a whole layout image,
/// and the store holds one platform of the pinned index.
fn postgres_of_this_host(store: &Path) -> String {
    let (name, digest) = melt_runtime::testpg::IMAGE.split_once('@').unwrap();
    let blob = store
        .join("blobs/sha256")
        .join(digest.trim_start_matches("sha256:"));
    let index: Value = serde_json::from_slice(&std::fs::read(blob).unwrap()).unwrap();
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let platform = index["manifests"]
        .as_array()
        .expect("the pinned image is an index")
        .iter()
        .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == arch)
        .and_then(|m| m["digest"].as_str())
        .expect("an image of this host's platform");
    format!("{name}@{platform}")
}

/// [`FIRST_APP`] but for `@HOST@`, with the database on a free port and a real image of [`APP`], and its relay file.
fn first_app(dir: &Dir) -> (String, PathBuf) {
    let binary = static_binary(&dir.0, "app", APP);
    let layout = dir.0.join("layout-app");
    let store = melt_runtime::testpg::ensure_image().expect("the pinned Postgres image");
    let [pg] = free_ports();
    let text = FIRST_APP
        .replace("@PG@", &pg.to_string())
        .replace("@PGIMAGE@", &postgres_of_this_host(&store))
        .replace("@STORE@", &store.display().to_string());
    let placeholder = "image: registry.example/app:1@sha256:00000000000000000000000000000000000000000000000000000000000000a1\n";
    let draft = swap(
        &text,
        placeholder,
        &format!("{placeholder}    layout: {}\n", layout.display()),
    );
    let draft = swap(
        &swap(&swap(&draft, "@ROOT@", "/srv/run"), "@HOST@", "/srv/host"),
        "deployment: firstdeploy}",
        "deployment: firstdeploy, registry: 'http://127.0.0.1:1'}",
    );
    let draft = dir.write("draft.yaml", &draft);
    let built = bounded(
        melt()
            .args(["image", "build", "--binary"])
            .arg(&binary)
            .arg("--out")
            .arg(&layout)
            .arg("--points-from")
            .arg(&draft)
            .args(["--repository", "registry.example/app"]),
        Duration::from_secs(300),
    );
    assert!(built.status.success(), "{built:?}");
    let image = format!(
        "image: registry.example/app:1@{}\n    layout: {}\n",
        after(&built.stdout, "digest: "),
        layout.display()
    );
    let relay = json!([
        {"name": "postgres", "class": "ingress", "to": {"kind": "job_port", "port": pg},
         "listen_port": pg, "slots": 24, "max_buffer_bytes": 65536},
        {"name": "pg-health", "class": "health", "to": {"kind": "job_port", "port": pg},
         "slots": 16, "max_buffer_bytes": 65536},
        {"name": "api-health", "class": "health", "to": {"kind": "job_port", "port": 8080},
         "slots": 8, "max_buffer_bytes": 65536, "health_paths": ["/healthz"]}
    ]);
    let relay = dir.write("first-relay.json", &relay.to_string());
    (swap(&text, placeholder, &image), relay)
}

/// The files under `dir` that hold `needle`. One this user cannot read is passed over.
fn files_holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => found.extend(files_holding(&entry.path(), needle)),
            Ok(kind) if kind.is_file() => {
                let holds = std::fs::read(entry.path())
                    .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle));
                if holds {
                    found.push(entry.path());
                }
            }
            _ => {}
        }
    }
    found
}

/// The live rotation brokers of the run in `root`: each `melt cred pg-broker` in rotation mode that listens in the api's
/// broker volume under that root.
fn rotation_brokers(root: &Path) -> Vec<u32> {
    let socket_dir = root.join("volumes/data/pg-app");
    let socket_dir = socket_dir.as_os_str().as_bytes();
    processes()
        .into_iter()
        .map(|p| p.0)
        .filter(|pid| {
            let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let args: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
            ccsd_role(&raw).as_deref() == Some("pg-broker")
                && args.contains(&&b"--rotation-admin-path"[..])
                && args
                    .windows(2)
                    .any(|w| w[0] == b"--socket-dir" && w[1] == socket_dir)
        })
        .collect()
}

#[test]
fn live_first_deploy_order_deploys_the_database_then_init_host_then_the_whole_spec() {
    if !live() {
        return;
    }
    let _one = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    let dir = Dir::new("mdf");
    let runs = Dir::new("mdu");
    let (template, relay) = first_app(&dir);
    let password = melt_cred::policy::random_password().unwrap();
    let password_file = dir.write("first.password", &format!("{password}\nnot the password\n"));
    // The directory of the first run's `--init-host`, whose key file the spec names.
    let host = dir.0.join("host");
    let spec = dir.write(
        "first-app.yaml",
        &template.replace("@HOST@", &host.display().to_string()),
    );
    // `melt dev up` of the spec into `root`, with `out` as the directory of `--init-host`.
    let dev_up = |root: &Path, out: &Path| {
        let mut cmd = melt();
        cmd.args(["dev", "up"])
            .arg(&spec)
            .arg("--root")
            .arg(root)
            .arg("--relay")
            .arg(&relay)
            .arg("--init-host")
            .arg(out)
            .arg("--first-admin")
            .arg(format!("{FIRST_ADMIN}={}", password_file.display()))
            .env("PATH", std::env::var_os("PATH").unwrap());
        cmd
    };
    let root = runs.0.join("melt-dev-first");
    // No output of a run is printed or asserted with before it is known not to hold the first administrator's password.
    let leaks = |text: &str| text.contains(&password);
    let shown = |text: &str| {
        if leaks(text) {
            "[withheld: it holds the first administrator's password]".to_owned()
        } else {
            text.to_owned()
        }
    };
    let up = bounded(&mut dev_up(&root, &host), LIVE_BOUND);
    let upped = Instant::now();
    println!("{}", shown(&up.stderr));

    // Everything is looked at before the first assertion, and the run is stopped before it too.
    let log = std::fs::read_to_string(root.join("dev.log")).unwrap_or_default();
    let key_mode = std::fs::metadata(host.join("kms/master.keys"))
        .map(|m| m.permissions().mode() & 0o777)
        .ok();
    let database: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("database.yaml")).unwrap_or_default(),
    )
    .unwrap_or_default();
    let hash =
        melt_cred::ccsd::CcsdClient::connect(&root.join("ccsd.sock"), Duration::from_secs(60))
            .and_then(|mut ccsd| ccsd.password_hash_release(FIRST_ADMIN))
            .map(|(phc, _)| phc.to_string())
            .map_err(|e| e.to_string());
    // The user the database answers to a new login of `user` through the broker whose socket `dir` holds.
    let login = |dir: &str, port: u16, user: &str| {
        melt_pg::Connection::connect(&melt_pg::ConnectOptions {
            host: root.join(dir).display().to_string(),
            port,
            user: user.into(),
            password: melt_core::Redacted::new(String::new()),
            database: "superfield_app".into(),
            timeout: Some(Duration::from_secs(60)),
            statement_timeout: None,
        })
        .and_then(|mut c| c.query("select current_user::text", &[]))
        .map(|rows| rows.rows.first().and_then(|r| r.first().cloned().flatten()))
        .map_err(|e| e.to_string())
    };
    let rotated = login("volumes/data/pg-app", 6571, "app_rw");
    let brokers = ccsd_processes(&root);
    // Past the 60 seconds of a broker's session, so the renewals are what keep both brokers serving.
    std::thread::sleep(Duration::from_secs(75).saturating_sub(upped.elapsed()));
    let waited = upped.elapsed();
    let rotated_later = login("volumes/data/pg-app", 6571, "app_rw");
    let admin_later = login("pg-admin", 6572, "postgres");
    let ready = asked_status(&root);
    // The rotation broker of this run, found by the run's root, dies. Its session supervisor starts another.
    let killed = rotation_brokers(&root);
    for broker in &killed {
        signal(*broker as libc::pid_t, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    // Each `status` asked since: its exit code, what it printed, and the rotation brokers that ran before it.
    let mut asked = Vec::new();
    loop {
        let running = rotation_brokers(&root);
        let status = asked_status(&root);
        let replaced = running.len() == 1 && !killed.contains(&running[0]);
        let serving = status.status.code() == Some(0)
            && status
                .stderr
                .contains("\npg_rotation app_rw: broker serving, ");
        asked.push((status.status.code(), status.stderr, running));
        if (replaced && serving) || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let (again, again_said, restarted) = asked.last().cloned().expect("a status was asked");
    let parent_of_restarted = processes()
        .into_iter()
        .find(|p| restarted.first() == Some(&p.0))
        .map(|p| p.1);
    // The database server dies under the run, which still holds.
    let servers = jobs_below(&root, |args| {
        args.starts_with(b"/usr/lib/postgresql/16/bin/postgres\0-D\0")
    });
    for server in &servers {
        signal(*server as libc::pid_t, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut down = asked_status(&root);
    while down.status.code() == Some(0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        down = asked_status(&root);
    }
    let holding = files_holding(&root, password.as_bytes());
    // Held open, so the log of the teardown is read after the root is removed.
    let mut dev_log = std::fs::File::open(root.join("dev.log")).ok();
    let stopped = bounded(melt().args(["dev", "stop"]).arg(&root), LIVE_BOUND);
    let mut held = String::new();
    if let Some(file) = dev_log.as_mut() {
        let _ = file.read_to_string(&mut held);
    }
    println!("{}", shown(&stopped.stderr));
    println!(
        "new logins {} s after up: app_rw is {rotated_later:?}, postgres is {admin_later:?}",
        waited.as_secs()
    );
    println!("status 75 s after up:\n{}", shown(&ready.stderr));
    println!("the rotation broker {killed:?} was killed. Each different status since:");
    let mut last = None;
    for (code, said, running) in &asked {
        if last != Some((code, said)) {
            println!(
                "exit {code:?}, rotation brokers {running:?}:\n{}",
                shown(said)
            );
            last = Some((code, said));
        }
    }
    println!(
        "a status that did not exit 0 was seen before the restart: {}",
        asked.iter().any(|(code, ..)| *code != Some(0))
    );
    println!(
        "status with the database server killed:\n{}",
        shown(&down.stderr)
    );

    // The password first: no output and no file of the root holds it. Neither assertion prints a text.
    assert_eq!(holding, Vec::<PathBuf>::new(), "files hold the password");
    let texts = [
        &up.stdout,
        &up.stderr,
        &log,
        &held,
        &ready.stderr,
        &down.stderr,
    ]
    .into_iter()
    .chain([&stopped.stdout, &stopped.stderr])
    .chain(asked.iter().map(|(_, said, _)| said));
    assert!(
        !texts.into_iter().any(|text| leaks(text)),
        "an output of the run holds the first administrator's password"
    );
    assert_eq!(up.status.code(), Some(0), "{up:?}");
    assert_eq!(up.stdout, format!("{}\n", root.display()));
    assert_eq!(key_mode, Some(0o600), "{}/kms/master.keys", host.display());
    // The first phase was the database alone.
    let names = |section: &str| -> Vec<String> {
        database[section]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w["name"].as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(
        (names("jobs"), names("services")),
        (vec!["initdb".to_owned()], vec!["postgres".to_owned()])
    );
    assert!(database.get("pg_rotation").is_none(), "{database}");
    let (first_spec, whole_spec) = (
        format!("dev: deploying {}", root.join("database.yaml").display()),
        format!("dev: deploying {}", root.join("dev.yaml").display()),
    );
    let order = [
        "dev: imported the first administrator's password to /carbonext/admin/first",
        "dev: ccsd ready store_id=",
        &first_spec,
        "dev: job initdb: ran to exit 0",
        "dev: postgres: healthy",
        "dev: started the init broker ",
        "dev: init-host: made the roles app_rw, analytics_w, audit_w and stored their passwords in CCSD",
        "dev: init-host: wrote ",
        "dev: stopped the init broker ",
        &whole_spec,
        "dev: pg_rotation app_rw: provisioned rotation admin app_rw_rotadm",
        "dev: postgres: adopted, nothing to change",
        "dev: api: healthy",
    ]
    .map(|start| line_at(&log, start));
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}:\n{log}");
    let count = |start: &str| log.lines().filter(|l| l.starts_with(start)).count();
    assert_eq!(count("dev: started the init broker "), 4, "{log}");
    assert_eq!(count("dev: stopped the init broker "), 4, "{log}");
    // ccsd, the stage's admin broker and the rotation broker: the init brokers are gone.
    assert_eq!(brokers, ["core", "pg-broker", "pg-broker"]);
    // CCSD releases a hash of the first administrator's password, the first line of the file alone.
    let phc = hash.expect("the hash of the first administrator's password");
    assert!(phc.starts_with("$argon2id$"), "not an Argon2id hash");
    let parsed = PasswordHash::new(&phc).expect("a PHC string");
    assert!(Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok());
    // The rotation broker reaches the database as a login of the rotated pair.
    assert_eq!(rotated, Ok(Some("app_rw_blue".to_owned())));
    // So does a new login past the session's 60 seconds, and one through the stage's own admin broker.
    assert!(waited >= Duration::from_secs(75), "{waited:?}");
    assert_eq!(rotated_later, Ok(Some("app_rw_blue".to_owned())));
    assert_eq!(admin_later, Ok(Some("postgres".to_owned())));
    assert_eq!(ready.status.code(), Some(0), "{ready:?}");
    let lines: Vec<&str> = ready.stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{ready:?}");
    assert_eq!(lines[0], "dev status: ready");
    let serving = "pg_rotation app_rw: broker serving, session renewed at unix ";
    assert!(lines[1].starts_with(serving), "{ready:?}");
    // The session supervisor that served before the broker died started another broker, and serves again.
    assert_eq!(killed.len(), 1, "the rotation broker: {killed:?}");
    assert_eq!(again, Some(0), "{again_said}");
    let supervisor = |said: &str| -> Option<u32> {
        let after = said.split_once(" by supervisor pid ")?.1;
        after.split_whitespace().next()?.parse().ok()
    };
    assert!(
        again_said.lines().any(|l| l.starts_with(serving)),
        "{again_said}"
    );
    assert_eq!(restarted.len(), 1, "the rotation broker: {restarted:?}");
    assert_ne!(restarted, killed);
    assert_eq!(supervisor(&again_said), supervisor(&ready.stderr));
    assert_eq!(parent_of_restarted, supervisor(&ready.stderr));
    assert_eq!(servers.len(), 1, "the database's job: {servers:?}");
    assert_eq!(down.status.code(), Some(1), "{down:?}");
    assert!(
        down.stderr.contains("dev status: not ready: postgres ("),
        "{down:?}"
    );
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    assert_eq!(ccsd_processes(&root), Vec::<String>::new());
    // The directory of --init-host is the caller's.
    assert!(host.join("kms/master.keys").is_file());

    // The defeat run, of the same spec, whose key file the first run left: with the first phase skipped, the deploy of
    // the whole spec finds no database to provision.
    let root = runs.0.join("melt-dev-onephase");
    let unused = dir.0.join("host-onephase");
    let failed = bounded(
        dev_up(&root, &unused).env("MELT_DEV_TEST_ONE_PHASE", "1"),
        LIVE_BOUND,
    );
    println!("{}", shown(&failed.stderr));
    assert!(
        !leaks(&failed.stdout) && !leaks(&failed.stderr),
        "an output of the run holds the first administrator's password"
    );
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let refused = line_at(
        &failed.stderr,
        "dev: refused: pg_rotation app_rw: the administrator's broker at ",
    );
    assert!(
        failed
            .stderr
            .lines()
            .nth(refused)
            .is_some_and(|l| l.contains(" cannot reach its Postgres ")),
        "{failed:?}"
    );
    line_at(&failed.stderr, "dev: error: melt deploy exited 2");
    let first_spec = format!("dev: deploying {}", root.join("database.yaml").display());
    assert!(!failed.stderr.contains(&first_spec), "{failed:?}");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    assert_eq!(ccsd_processes(&root), Vec::<String>::new());
    assert!(!unused.exists(), "init-host ran");

    // A run that fails between the two phases: init-host cannot make its directory in one that is read-only. Teardown
    // stops the database the first phase started.
    let root = runs.0.join("melt-dev-nowrite");
    let sealed = dir.0.join("sealed");
    std::fs::create_dir(&sealed).unwrap();
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o500)).unwrap();
    let failed = bounded(&mut dev_up(&root, &sealed.join("host")), LIVE_BOUND);
    // Writable again before the first assertion, so the directory can be removed.
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).unwrap();
    println!("{}", shown(&failed.stderr));
    assert!(
        !leaks(&failed.stdout) && !leaks(&failed.stderr),
        "an output of the run holds the first administrator's password"
    );
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let first_spec = format!("dev: deploying {}", root.join("database.yaml").display());
    let order = [
        first_spec.as_str(),
        "dev: postgres: healthy",
        "dev: error: init-host: ",
        "dev: tearing down",
        "dev: postgres: stopped ",
    ]
    .map(|start| line_at(&failed.stderr, start));
    assert!(
        order.windows(2).all(|w| w[0] < w[1]),
        "{order:?}:\n{failed:?}"
    );
    let whole_spec = format!("dev: deploying {}", root.join("dev.yaml").display());
    assert!(!failed.stderr.contains(&whole_spec), "{failed:?}");
    assert!(!root.exists(), "{} remains", root.display());
    assert_eq!(pgrep(&root), "", "processes name the root");
    assert_eq!(ccsd_processes(&root), Vec::<String>::new());
    assert!(
        entries(&sealed).is_empty(),
        "init-host wrote in the directory"
    );
}
