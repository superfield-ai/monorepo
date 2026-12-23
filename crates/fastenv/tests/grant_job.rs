// The operator grants a token that names exactly one job (feature `fastenv-operator-grant-job-verb`).
//
// Canonical docs: "The job grant, as implemented" in crates/fastenv/docs/service-seam.md, and runtime
// chapter 9, "Socket access and principal assignment".
//
// REAL: a `wire_server::Server` on a real journal behind the real socket grant gate, its real version 1
// socket, the real operator socket (`watcher_token::bind`, `serve_record`) over a real Unix socket, the
// shipped `fastenv grant-job` binary, and the shipped `fastenv serve --wire-config` binary (where the
// host delegates a cgroup subtree). The enrolled controller is THIS test process, enrolled by pid through
// the real `enroll-controller` verb, and it starts real child processes (`/bin/sh`) through the server.
// The server's own refusals (`scope-denied`, `grant-revoked`, `grant-expired`) are what the assertions read.
//
// FIXTURE: the cgroup host (`wire_server::fixture::Host`) and the launcher (a forked child held at the
// barrier, no namespace, no isolation). Advisory, development host. No job runs under the installed
// grant-tier launcher here: that is not proven by this file.
//
// - `a_job_token_starts_its_job_and_is_scope_denied_for_any_other`
// - `each_refusal_names_its_reason_and_issues_nothing`
// - `a_second_job_token_leaves_the_first_valid_and_revoking_one_leaves_the_other`
// - `a_job_token_ends_at_its_deadline`
// - `revoke_job_ends_one_jobs_token_by_name_and_leaves_every_other`
// - `defeat_run_granting_the_recorded_name_list_lets_a_token_start_another_job`
// - `the_fastenv_command_writes_the_job_token_private_and_names_its_refusals`
// - `the_shipped_serve_grants_one_job_and_denies_another`
// - `a_job_token_holds_no_replica_family`

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::Grant;
use fastenv::watcher_token::{self, GrantJobRequest, JobPolicy, Record};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

#[path = "support/agent_rig.rs"]
mod agent_rig;
use agent_rig::{digest, uuid, CapturingHold};

const WORKER: &str = "platform-worker";
const OTHER: &str = "second-worker";
const NO_POLICY: &str = "no-policy-worker";
const DEPLOYMENT: &str = "monorepo";
const CAP: u64 = 60;

fn op(n: u64) -> String {
    format!("op-{}", uuid(n))
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("fe-gj-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// What WORKER's job tokens carry besides `services`: the lifecycle of one job, its deployment, one
/// image, one profile and ceilings. `services` is the recorded name list the defeat run exposes.
fn grant(services: &[&str]) -> Grant {
    Grant {
        ops: set(&[
            "create",
            "prepare",
            "activate",
            "stop",
            "remove",
            "status",
            "operation",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(services),
        images: set(&[&digest()]),
        profiles: set(&["native-agent"]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 8_000),
            ("pids", 4_096),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        ..Grant::default()
    }
}

fn record(recorded_services: &[&str]) -> Record {
    Record {
        volumes: BTreeMap::new(),
        watchers: BTreeSet::new(),
        controllers: BTreeMap::from([
            (WORKER.to_owned(), grant(recorded_services)),
            (OTHER.to_owned(), grant(&[])),
            (NO_POLICY.to_owned(), grant(&[])),
        ]),
        jobs: BTreeMap::from([
            (
                WORKER.to_owned(),
                JobPolicy {
                    prefix: "op-".into(),
                    max_ttl_secs: CAP,
                },
            ),
            (
                OTHER.to_owned(),
                JobPolicy {
                    prefix: "other-".into(),
                    max_ttl_secs: CAP,
                },
            ),
        ]),
    }
}

struct Rig {
    root: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    v1: PathBuf,
    operator: PathBuf,
    next: std::cell::Cell<u64>,
}

fn rig(tag: &str, rec: Record) -> Rig {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let root = private_dir(tag);
    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec!["native-agent".into()];
    let server = wire_server::Server::open(
        cfg,
        Arc::new(CapturingHold {
            dir: job,
            binds: Arc::new(Mutex::new(Vec::new())),
        }),
        Box::new(host.probe()),
    )
    .unwrap();
    let v1 = root.path().join("v1.sock");
    let listener = fastenv::service::bind(&v1).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    let operator = root
        .path()
        .join("op")
        .join("operator")
        .join("operator.sock");
    let listener = watcher_token::bind(&operator).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = watcher_token::serve_record(listener, serving, rec);
    });
    std::mem::forget(host);
    let r = Rig {
        root,
        server,
        v1,
        operator,
        next: std::cell::Cell::new(100),
    };
    // This process is the controller: enrolled by pid through the real verb.
    watcher_token::request_enroll(&r.operator, WORKER, std::process::id(), None)
        .expect("enroll the worker");
    r
}

fn call_on(v1: &Path, token: &str, mut line: Value) -> Value {
    let s = UnixStream::connect(v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    line["protocol"] = json!(1);
    line["token"] = json!(token);
    let mut w = s.try_clone().unwrap();
    writeln!(w, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
}

fn text(v: &Value) -> String {
    v.to_string()
}

impl Rig {
    fn grant(
        &self,
        principal: &str,
        job: &str,
        ttl: u64,
    ) -> Result<watcher_token::IssuedToken, String> {
        watcher_token::request_grant_job(&self.operator, principal, job, ttl)
    }

    fn spec(&self) -> Value {
        json!({
            "image": {"repository": "acme/agent", "digest": digest()},
            "command": ["/bin/sh", "-c", "sleep 30"],
            "env": {}, "network": {"egress": [], "ingress": []},
            "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                       "disk_bytes": 64u64 << 20, "wall_clock_secs": 0},
            "tier": "grant", "profile": "native-agent",
            "credentials": {"mode": "none"}, "volumes": [], "files": [], "readiness": null,
        })
    }

    /// One lifecycle mutation of `job`, presenting `token`. The raw reply.
    fn mutate(
        &self,
        token: &str,
        job: &str,
        generation: Option<u64>,
        incarnation: Option<&str>,
        body: Value,
    ) -> Value {
        let n = self.next.get();
        self.next.set(n + 1);
        call_on(
            &self.v1,
            token,
            json!({
                "session": uuid(1), "request": uuid(n),
                "scope": {"deployment_id": DEPLOYMENT, "service_id": job},
                "expected_generation": generation, "incarnation": incarnation, "body": body,
            }),
        )
    }

    /// create, prepare, activate `job` under `token`. The first reply that is not a success is returned.
    fn start(&self, token: &str, job: &str) -> Result<(String, u32), Value> {
        let ok = |v: &Value| v["ok"] == json!(true) && v["result"]["state"] == json!("succeeded");
        let c = self.mutate(
            token,
            job,
            None,
            None,
            json!({"op": "create", "spec": self.spec()}),
        );
        if !ok(&c) {
            return Err(c);
        }
        let p = self.mutate(token, job, Some(1), None, json!({"op": "prepare"}));
        if !ok(&p) {
            return Err(p);
        }
        let inc = p["result"]["result"]["incarnation"]
            .as_str()
            .unwrap()
            .to_owned();
        let a = self.mutate(token, job, Some(1), Some(&inc), json!({"op": "activate"}));
        if !ok(&a) {
            return Err(a);
        }
        let pid = a["result"]["result"]["pid"].as_u64().unwrap() as u32;
        Ok((inc, pid))
    }

    /// A scoped read of `job`'s snapshot row, presenting `token`.
    fn snap(&self, token: &str, job: &str) -> Value {
        call_on(
            &self.v1,
            token,
            json!({"query": "snapshot", "scope": {"deployment_id": DEPLOYMENT, "service_id": job}}),
        )
    }

    fn stop(&self, token: &str, job: &str, inc: &str) {
        let _ = self.mutate(token, job, Some(1), Some(inc), json!({"op": "stop"}));
        let _ = self.mutate(token, job, Some(1), Some(inc), json!({"op": "remove"}));
    }
}

fn scope_denied(v: &Value) -> bool {
    text(v).contains("scope-denied")
}

// ---- tests -----------------------------------------------------------------------------------

#[test]
fn a_job_token_starts_its_job_and_is_scope_denied_for_any_other() {
    let r = rig("ok", record(&[]));
    let (a, b) = (op(1), op(2));
    let ta = r.grant(WORKER, &a, 30).expect("grant job a");
    assert!(!format!("{ta:?}").contains(ta.token.expose()));

    // The token starts the job it names, a real process.
    let (inc, pid) = r
        .start(ta.token.expose(), &a)
        .unwrap_or_else(|v| panic!("job a did not start under its own token: {v}"));
    assert!(Path::new(&format!("/proc/{pid}")).exists(), "job a runs");

    // The same token is refused for another job, by name, at every step.
    let other = r.mutate(
        ta.token.expose(),
        &b,
        None,
        None,
        json!({"op": "create", "spec": r.spec()}),
    );
    assert!(scope_denied(&other), "{other}");
    // Its recorded grant names no service of its own: the token holds exactly the one.
    let held = r.server.authority().usable_tokens_of_job(&a);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].1.services, BTreeSet::from([a.clone()]));
    assert_eq!(held[0].1.deployments, set(&[DEPLOYMENT]));
    r.stop(ta.token.expose(), &a, &inc);
}

#[test]
fn each_refusal_names_its_reason_and_issues_nothing() {
    let r = rig("refuse", record(&[]));
    let good = op(1);
    let reason = |res: Result<watcher_token::IssuedToken, String>| -> String {
        res.expect_err("a token was granted that must be refused")
    };
    let before = r.server.authority().usable_tokens_of_job(&good).len();

    // Outside the recorded prefix.
    let e = reason(r.grant(WORKER, &format!("xx-{}", uuid(1)), 30));
    assert!(e.contains(watcher_token::JOB_PREFIX_MISMATCH), "{e}");
    // The right prefix, a name that is not the shape: a pattern, a list, short, upper case, a path.
    for bad in [
        "op-*".to_owned(),
        "op-".to_owned(),
        format!("op-{}", &uuid(1)[..35]),
        format!("op-{}G", &uuid(1)[..35]),
        format!("{good},{}", op(2)),
        format!("{good}/../x"),
        format!("{good} "),
        format!("op-{}", "?".repeat(36)),
    ] {
        let e = reason(r.grant(WORKER, &bad, 30));
        assert!(
            e.contains(watcher_token::JOB_NAME_MALFORMED),
            "{bad:?}: {e}"
        );
    }
    // A principal that is not recorded, one recorded but not enrolled, one enrolled with no job policy.
    let e = reason(r.grant("stranger", &good, 30));
    assert!(e.contains(watcher_token::CONTROLLER_NOT_RECORDED), "{e}");
    let e = reason(r.grant(OTHER, "other-00000000-0000-4000-8000-000000000001", 30));
    assert!(e.contains("not-enrolled"), "{e}");
    let (pid, _guard) = sleeper();
    watcher_token::request_enroll(&r.operator, NO_POLICY, pid, None).unwrap();
    let e = reason(r.grant(NO_POLICY, &good, 30));
    assert!(e.contains(watcher_token::JOB_POLICY_NOT_RECORDED), "{e}");
    // A ttl above the cap, a ttl of nothing.
    let e = reason(r.grant(WORKER, &good, CAP + 1));
    assert!(e.contains(watcher_token::TTL_ABOVE_CAP), "{e}");
    let e = reason(r.grant(WORKER, &good, 0));
    assert!(e.contains("ttl-invalid"), "{e}");
    let e = reason(r.grant(WORKER, &good, u64::MAX));
    assert!(e.contains(watcher_token::TTL_ABOVE_CAP), "{e}");
    // An unknown field or a missing ttl is a malformed request.
    let raw = |line: Value| -> String {
        let mut s = UnixStream::connect(&r.operator).unwrap();
        writeln!(s, "{line}").unwrap();
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).unwrap();
        out
    };
    let m = raw(json!({"verb": "grant-job", "principal": WORKER, "job": good}));
    assert!(m.contains("request-malformed"), "{m}");
    let m = raw(
        json!({"verb": "grant-job", "principal": WORKER, "job": good, "ttl_secs": 5, "services": ["*"]}),
    );
    assert!(m.contains("request-malformed"), "{m}");

    // Nothing above issued a token.
    assert_eq!(
        r.server.authority().usable_tokens_of_job(&good).len(),
        before
    );

    // A duplicate: the second ask for one name is refused, the first token is untouched.
    let first = r.grant(WORKER, &good, 30).expect("first grant");
    let e = reason(r.grant(WORKER, &good, 30));
    assert!(e.contains(watcher_token::JOB_ALREADY_GRANTED), "{e}");
    assert_eq!(r.server.authority().usable_tokens_of_job(&good).len(), 1);
    drop(first);
}

#[test]
fn a_second_job_token_leaves_the_first_valid_and_revoking_one_leaves_the_other() {
    let r = rig("two", record(&[]));
    let (a, b) = (op(1), op(2));
    let ta = r.grant(WORKER, &a, 30).unwrap();
    let (inc_a, _) = r.start(ta.token.expose(), &a).expect("a starts");
    // Granting B enrolls nothing again and un-enrolls nothing.
    let tb = r.grant(WORKER, &b, 30).unwrap();
    let (inc_b, _) = r.start(tb.token.expose(), &b).expect("b starts");
    // A's token still works after B's was issued.
    let status = r.snap(ta.token.expose(), &a);
    assert_eq!(status["ok"], json!(true), "{status}");
    // Each refuses the other's job.
    assert!(scope_denied(&r.snap(tb.token.expose(), &a)));
    // Revoke A: A is refused by name, B is untouched.
    r.server
        .authority()
        .revoke(&ta.token_id, "job-ended")
        .unwrap();
    let gone = r.snap(ta.token.expose(), &a);
    assert!(text(&gone).contains("grant-revoked"), "{gone}");
    let alive = r.snap(tb.token.expose(), &b);
    assert_eq!(alive["ok"], json!(true), "{alive}");
    r.stop(tb.token.expose(), &b, &inc_b);
    let _ = inc_a;
}

#[test]
fn revoke_job_ends_one_jobs_token_by_name_and_leaves_every_other() {
    let r = rig("revoke", record(&[]));
    let (a, b) = (op(1), op(2));
    let ta = r.grant(WORKER, &a, 30).unwrap();
    let tb = r.grant(WORKER, &b, 30).unwrap();
    assert_eq!(r.snap(ta.token.expose(), &a)["ok"], json!(true));
    // The wire verb revokes the named job's token. A is refused by name at once. B is untouched.
    let n = watcher_token::request_revoke_job(&r.operator, WORKER, &a).unwrap();
    assert_eq!(n, 1);
    let gone = r.snap(ta.token.expose(), &a);
    assert!(text(&gone).contains("grant-revoked"), "{gone}");
    assert_eq!(r.snap(tb.token.expose(), &b)["ok"], json!(true));
    // Revoking again is no error. A name with no token at all revokes nothing. The name stays spent.
    assert!(watcher_token::request_revoke_job(&r.operator, WORKER, &a).is_ok());
    assert_eq!(
        watcher_token::request_revoke_job(&r.operator, WORKER, &op(9)).unwrap(),
        0
    );
    let dup = r.grant(WORKER, &a, 30).unwrap_err();
    assert!(dup.contains(watcher_token::JOB_ALREADY_GRANTED), "{dup}");
    // The name is held to the shape `grant-job` accepts: a pattern reaches no job. An unrecorded principal
    // and another principal's prefix are refused by name.
    let e = watcher_token::request_revoke_job(&r.operator, WORKER, "op-*").unwrap_err();
    assert!(e.contains(watcher_token::JOB_NAME_MALFORMED), "{e}");
    let e = watcher_token::request_revoke_job(&r.operator, "nobody", &b).unwrap_err();
    assert!(e.contains(watcher_token::CONTROLLER_NOT_RECORDED), "{e}");
    let e = watcher_token::request_revoke_job(&r.operator, OTHER, &b).unwrap_err();
    assert!(e.contains(watcher_token::JOB_PREFIX_MISMATCH), "{e}");
    // B is still valid after every refusal.
    assert_eq!(r.snap(tb.token.expose(), &b)["ok"], json!(true));
}

#[test]
fn a_job_token_ends_at_its_deadline() {
    let r = rig("ttl", record(&[]));
    let a = op(1);
    let t = r.grant(WORKER, &a, 1).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(
        t.expires_ms <= now_ms + 1_000 + 2_000 && t.expires_ms >= now_ms.saturating_sub(2_000),
        "expiry {} is about one second from {now_ms}",
        t.expires_ms
    );
    let live = r.snap(t.token.expose(), &a);
    assert_eq!(live["ok"], json!(true), "{live}");
    std::thread::sleep(Duration::from_millis(1500));
    let late = r.snap(t.token.expose(), &a);
    assert!(text(&late).contains("grant-expired"), "{late}");
    assert!(r.server.authority().usable_tokens_of_job(&a).is_empty());
}

/// The protection: a token names the one job. Defeated by granting the principal's whole recorded name
/// list, the token for job A then starts job B, which the other tests assert is `scope-denied`.
#[cfg(debug_assertions)]
#[test]
fn defeat_run_granting_the_recorded_name_list_lets_a_token_start_another_job() {
    let (a, b) = (op(1), op(2));
    let r = rig("defeat", record(&[&a, &b]));
    let rec = record(&[&a, &b]);
    let req = GrantJobRequest {
        verb: watcher_token::GRANT_JOB.into(),
        principal: WORKER.into(),
        job: a.clone(),
        ttl_secs: 30,
        volumes: vec![],
    };
    // With the protection: one name, B is scope-denied even though the record lists B.
    let ok = watcher_token::grant_job(&r.server, &rec, &req).unwrap();
    let denied = r.mutate(
        ok.token.expose(),
        &b,
        None,
        None,
        json!({"op": "create", "spec": r.spec()}),
    );
    assert!(scope_denied(&denied), "{denied}");

    // Without it: the token for A names the whole list and B is admitted. The assertion above would fail.
    let req_a2 = GrantJobRequest {
        job: op(3),
        ..req.clone()
    };
    let wide = watcher_token::grant_job_with_defeat(
        &r.server,
        &rec,
        &req_a2,
        watcher_token::Defeat::GrantRecordedServices,
    )
    .unwrap();
    let held = r.server.authority().usable_tokens_of_job(&op(3));
    assert!(held[0].1.services.contains(&b), "{:?}", held[0].1.services);
    let admitted = r.mutate(
        wide.token.expose(),
        &b,
        None,
        None,
        json!({"op": "create", "spec": r.spec()}),
    );
    assert!(
        !scope_denied(&admitted),
        "with the defeat a token for one job starts another: {admitted}"
    );
}

/// A sleeping child to enroll as a second principal.
fn sleeper() -> (u32, SleepGuard) {
    let c = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    (c.id(), SleepGuard(c))
}

struct SleepGuard(std::process::Child);

impl Drop for SleepGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn operator_file(root: &Path) -> PathBuf {
    let f = root.join("operator.json");
    std::fs::write(
        &f,
        json!({
            "state_dir": root.join("op"),
            "controllers": {WORKER: {
                "ops": ["status", "snapshot"], "deployments": [DEPLOYMENT],
                "job_prefix": "op-", "job_max_ttl_secs": CAP,
            }},
        })
        .to_string(),
    )
    .unwrap();
    f
}

fn run_grant_cli(
    cfg: &Path,
    principal: &str,
    job: &str,
    ttl: u64,
    out: &Path,
) -> std::process::Output {
    Command::new(fastenv_bin::path())
        .arg("grant-job")
        .arg("--wire-config")
        .arg(cfg)
        .args(["--principal", principal])
        .args(["--job", job])
        .args(["--ttl-secs", &ttl.to_string()])
        .arg("--out")
        .arg(out)
        .output()
        .unwrap()
}

#[test]
fn the_fastenv_command_writes_the_job_token_private_and_names_its_refusals() {
    let r = rig("cli", record(&[]));
    let cfg = operator_file(r.root.path());
    let a = op(1);
    let out = r.root.path().join("a.token");
    let o = run_grant_cli(&cfg, WORKER, &a, 30, &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let token = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let stdout = String::from_utf8_lossy(&o.stdout);
    assert!(stdout.starts_with("token_id "), "{stdout}");
    assert!(!stdout.contains(token.trim()));
    let (inc, _) = r.start(token.trim(), &a).expect("the token starts its job");
    r.stop(token.trim(), &a, &inc);

    let bad = r.root.path().join("bad.token");
    let o = run_grant_cli(&cfg, WORKER, "op-*", 30, &bad);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains(watcher_token::JOB_NAME_MALFORMED),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!bad.exists(), "a refusal writes nothing");

    // The operator file refuses a job prefix with no ttl cap and a cap above the socket grant's.
    for controllers in [
        json!({WORKER: {"ops": ["status"], "job_prefix": "op-"}}),
        json!({WORKER: {"ops": ["status"], "job_prefix": "op-", "job_max_ttl_secs": 3601}}),
        json!({WORKER: {"ops": ["status"], "job_prefix": "op-*", "job_max_ttl_secs": 60}}),
    ] {
        let e = fastenv::wire_serve::OperatorConfig::parse(
            &json!({"state_dir": "/s", "controllers": controllers}).to_string(),
        )
        .unwrap_err();
        assert!(e.0.contains("controllers.platform-worker"), "{e}");
    }
}

#[test]
fn the_shipped_serve_grants_one_job_and_denies_another() {
    let dir = private_dir("serve");
    let cfg = operator_file(dir.path());
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&std::fs::read_to_string(&cfg).unwrap())
            .unwrap();
    if fastenv::wire_serve::delegated_placement().is_err() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "the_shipped_serve_grants_one_job_and_denies_another: needs a cgroup v2 subtree \
             delegated to this uid (user@UID.service), as `fastenv serve` does",
        );
        return;
    }
    let v1 = dir.path().join("v1.sock");
    let mut serve = Command::new(fastenv_bin::path())
        .arg("serve")
        .arg("--wire-config")
        .arg(&cfg)
        .arg("--wire-socket")
        .arg(&v1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let operator = fastenv::wire_serve::operator_socket(&parsed);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(operator.exists() && v1.exists()) {
        if let Some(st) = serve.try_wait().unwrap() {
            let mut err = String::new();
            let _ = serve.stderr.take().unwrap().read_to_string(&mut err);
            panic!("fastenv serve exited {st}: {err}");
        }
        assert!(
            Instant::now() < deadline,
            "fastenv serve did not open its sockets"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));

    let result = std::panic::catch_unwind(|| {
        let (a, b) = (op(1), op(2));
        // Not enrolled yet: refused by name.
        let early = watcher_token::request_grant_job(&operator, WORKER, &a, 30).unwrap_err();
        assert!(early.contains("not-enrolled"), "{early}");
        watcher_token::request_enroll(&operator, WORKER, std::process::id(), None).unwrap();
        let ta = watcher_token::request_grant_job(&operator, WORKER, &a, 30).unwrap();
        let tb = watcher_token::request_grant_job(&operator, WORKER, &b, 30).unwrap();
        let scoped = |tok: &str, job: &str| {
            call_on(
                &v1,
                tok,
                json!({"query": "snapshot", "scope": {"deployment_id": DEPLOYMENT, "service_id": job}}),
            )
        };
        let own = scoped(ta.token.expose(), &a);
        assert_eq!(own["ok"], json!(true), "{own}");
        let foreign = scoped(ta.token.expose(), &b);
        assert!(scope_denied(&foreign), "{foreign}");
        let own_b = scoped(tb.token.expose(), &b);
        assert_eq!(own_b["ok"], json!(true), "{own_b}");
        let dup = watcher_token::request_grant_job(&operator, WORKER, &a, 30).unwrap_err();
        assert!(dup.contains(watcher_token::JOB_ALREADY_GRANTED), "{dup}");
    });
    let _ = serve.kill();
    let _ = serve.wait();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// A recorded replica family reaches the controller's own token and no job token (feature
/// `fastenv-grant-token-fits-long-holds`).
#[test]
fn a_job_token_holds_no_replica_family() {
    let mut rec = record(&[]);
    rec.controllers.get_mut(WORKER).unwrap().replica_families = set(&["worker"]);
    let r = rig("family", rec);
    // The control: the principal's own token, of the same record, holds the family.
    let own = watcher_token::request_enroll(&r.operator, WORKER, std::process::id(), None)
        .expect("enroll the worker again");
    let v = r.snap(own.token.expose(), "worker-r1");
    assert_eq!(v["ok"], json!(true), "{v}");

    let job = op(1);
    let t = r.grant(WORKER, &job, 30).expect("grant the job");
    assert_eq!(r.snap(t.token.expose(), &job)["ok"], json!(true));
    let v = r.snap(t.token.expose(), "worker-r1");
    assert!(scope_denied(&v), "{v}");
    let held = r.server.authority().usable_tokens_of_job(&job);
    assert!(held[0].1.replica_families.is_empty());
}
