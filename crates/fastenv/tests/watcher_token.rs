// The operator issues CCSD's lifecycle watcher its token (feature `fastenv-issues-token-to-ccsd`).
//
// Canonical docs: "The watcher token, as implemented" in crates/fastenv/docs/service-seam.md, and
// runtime chapter 9, "Socket access and principal assignment".
//
// REAL: a `wire_server::Server` on a real journal, serving its real version 1 socket behind the real
// socket grant gate; the real operator socket (`watcher_token::bind`, `watcher_token::serve`) answering
// over a real Unix socket; the shipped `fastenv issue-watcher-token` binary as its own process; real
// processes as token holders, pinned through `/proc` and a pidfd.
//
// FIXTURE: the cgroup host (`wire_server::fixture::Host`) and the receipt issuer key
// (`activation::fixture::FixtureSigner`). The server runs in this process. Advisory, development host.
//
// - `an_operator_issues_a_watcher_token_that_reads_attest_and_nothing_else`
// - `a_wider_scope_is_refused_and_no_token_is_issued`
// - `a_capabilities_token_cannot_run_attest_by_adding_a_query`
// - `defeat_run_without_the_scope_check_a_wider_token_admits_a_request_beyond_attest`
// - `a_token_issued_to_another_process_is_refused`
// - `an_unrecorded_principal_or_a_daemon_with_no_receipt_issuer_issues_nothing`
// - `a_workload_of_the_job_cgroup_root_neither_asks_for_nor_receives_a_token`
// - `the_fastenv_command_writes_the_token_private_and_refuses_a_wider_scope`

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use fastenv::activation::{fixture::FixtureSigner, ActivationConfig, Enrollment};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{WATCHER_OPS, WATCHER_SCOPE_REFUSED};
use fastenv::watcher_token::{self, IssueRequest};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

#[path = "support/not_run.rs"]
mod not_run;

const WATCHER: &str = "ccsd-watcher";
const ISSUER: [u8; 16] = [7; 16];
const AUDIENCE: &str = "fastenv-dom";
const DOMAIN: &str = "dom";

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A fresh directory under `~/tmp`, mode 0700. Unix socket paths stay short there.
fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("fe-wt-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn watcher_ops() -> Vec<String> {
    WATCHER_OPS.iter().map(|s| s.to_string()).collect()
}

fn watchers() -> BTreeSet<String> {
    BTreeSet::from([WATCHER.to_owned()])
}

/// A server, its version 1 socket and its operator socket, both served.
struct Rig {
    root: tempfile::TempDir,
    signer: FixtureSigner,
    server: Arc<wire_server::Server>,
    v1: PathBuf,
    operator: PathBuf,
}

fn rig(tag: &str, with_activation: bool, tweak: impl FnOnce(&mut wire_server::Config)) -> Rig {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let root = private_dir(tag);
    let signer = FixtureSigner::generate();
    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    if with_activation {
        cfg.activation = Some(ActivationConfig {
            enrollment: Enrollment {
                issuer_id: ISSUER,
                key_epoch: 3,
                audience: AUDIENCE.into(),
                domain: DOMAIN.into(),
                public_key: signer.public_key(),
            },
            policy_epoch: 1,
            slots: vec![],
            resources: Default::default(),
            prepare_ttl_ms: 60_000,
        });
    }
    tweak(&mut cfg);
    let server = wire_server::Server::open(
        cfg,
        Arc::new(PlainHold {
            dir: job,
            defeat: None,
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

    // Where `wire_serve::operator_socket` puts it for a `state_dir` of `<root>/op`.
    let operator = root
        .path()
        .join("op")
        .join("operator")
        .join("operator.sock");
    let listener = watcher_token::bind(&operator).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = watcher_token::serve(listener, serving, watchers());
    });
    Rig {
        root,
        signer,
        server,
        v1,
        operator,
    }
}

impl Rig {
    /// One request line on the version 1 socket from this process, presenting `token`.
    fn call(&self, token: &str, mut line: Value) -> Value {
        let s = UnixStream::connect(&self.v1).unwrap();
        line["protocol"] = json!(1);
        line["token"] = json!(token);
        let mut w = s.try_clone().unwrap();
        writeln!(w, "{line}").unwrap();
        let mut out = String::new();
        BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap()
    }

    fn issue(&self, pid: u32, ops: Vec<String>) -> Result<watcher_token::IssuedToken, String> {
        watcher_token::request(
            &self.operator,
            &IssueRequest {
                principal: WATCHER.into(),
                pid,
                ops,
                ttl_secs: None,
            },
        )
    }

    fn usable_tokens(&self) -> usize {
        self.server.authority().usable_tokens_of_job(WATCHER).len()
    }
}

fn snapshot() -> Value {
    json!({"query": "attest_snapshot"})
}

/// A read outside the watcher's three: the journal's `operation` query.
fn operation_query() -> Value {
    json!({"query": "operation", "request": "00000000-0000-4000-8000-000000000001"})
}

fn text(v: &Value) -> String {
    v.to_string()
}

#[test]
fn an_operator_issues_a_watcher_token_that_reads_attest_and_nothing_else() {
    let r = rig("ok", true, |_| {});
    let t = r.issue(std::process::id(), watcher_ops()).expect("issued");
    assert!(
        !format!("{t:?}").contains(t.token.expose()),
        "Debug never prints the token"
    );

    let snap = r.call(t.token.expose(), snapshot());
    assert_eq!(
        snap["ok"],
        json!(true),
        "attest_snapshot is admitted: {snap}"
    );

    let op = r.call(t.token.expose(), operation_query());
    assert_ne!(op["ok"], json!(true));
    assert!(text(&op).contains("operation-not-granted"), "{op}");

    let create = r.call(
        t.token.expose(),
        json!({
            "session": "00000000-0000-4000-8000-000000000001",
            "request": "00000000-0000-4000-8000-000000000002",
            "scope": {"deployment_id": "dep", "service_id": "svc"},
            "body": {"op": "create", "spec": {}},
        }),
    );
    assert_ne!(create["ok"], json!(true));
    assert!(
        text(&create).contains("operation-not-granted") || text(&create).contains("scope"),
        "a launch is never admitted under a watcher token: {create}"
    );
}

#[test]
fn a_wider_scope_is_refused_and_no_token_is_issued() {
    let r = rig("wide", true, |_| {});
    let me = std::process::id();
    let wider = |extra: &str| {
        let mut ops = watcher_ops();
        ops.push(extra.to_owned());
        ops
    };
    for ops in [
        wider("exec"),
        wider("create"),
        wider("replace"),
        wider("operation"),
        vec![],
        vec!["attest".to_owned(), "attest".to_owned()],
    ] {
        let why = r.issue(me, ops.clone()).expect_err("refused");
        assert!(why.contains(WATCHER_SCOPE_REFUSED), "{ops:?}: {why}");
    }
    assert_eq!(r.usable_tokens(), 0, "a refused scope issues nothing");

    // A narrower scope inside the three is the operator's choice and is issued as asked.
    let t = r.issue(me, vec!["attest_snapshot".into()]).expect("issued");
    assert_eq!(r.call(t.token.expose(), snapshot())["ok"], json!(true));
    let attest = r.call(
        t.token.expose(),
        json!({"query": "attest", "incarnation": "00000000-0000-4000-8000-000000000009"}),
    );
    assert!(text(&attest).contains("operation-not-granted"), "{attest}");
}

/// FENV-N-1. The gate read `body.op` and the server read `query`, so a token that granted only
/// `capabilities` ran `attest`, `attest_snapshot` and `present_receipt`. One reader names the verb now
/// and a line that carries both is refused, over the real socket, with no attest reply.
#[test]
fn a_capabilities_token_cannot_run_attest_by_adding_a_query() {
    let r = rig("onev", true, |_| {});
    let req = IssueRequest {
        principal: WATCHER.into(),
        pid: std::process::id(),
        ops: vec!["capabilities".to_owned()],
        ttl_secs: None,
    };
    // The operator's scope check keeps a watcher token to the three frames, so the capabilities-only
    // token comes from the defeated issuer. It is the narrow token the finding describes.
    let t = watcher_token::issue_with_defeat(
        &r.server,
        &watchers(),
        &req,
        watcher_token::Defeat::SkipScopeCheck,
    )
    .expect("a capabilities-only token");
    for query in ["attest", "attest_snapshot", "present_receipt"] {
        let reply = r.call(
            t.token.expose(),
            json!({
                "body": {"op": "capabilities"},
                "query": query,
                "incarnation": "00000000-0000-4000-8000-000000000009",
            }),
        );
        assert_ne!(reply["ok"], json!(true), "{query}: {reply}");
        assert!(
            reply.get("result").is_none(),
            "{query} ran under a capabilities token: {reply}"
        );
        assert_eq!(
            reply["error"]["message"],
            json!("token-invalid"),
            "{query}: a line naming a body op and a query is refused as one line: {reply}"
        );
        // The same query alone is another verb, which the token does not grant.
        let alone = r.call(
            t.token.expose(),
            json!({"query": query, "incarnation": "00000000-0000-4000-8000-000000000009"}),
        );
        assert!(
            text(&alone).contains("operation-not-granted"),
            "{query}: {alone}"
        );
    }
}

#[test]
fn defeat_run_without_the_scope_check_a_wider_token_admits_a_request_beyond_attest() {
    let r = rig("defeat", true, |_| {});
    let ops = vec!["attest_snapshot".to_owned(), "operation".to_owned()];
    let req = IssueRequest {
        principal: WATCHER.into(),
        pid: std::process::id(),
        ops,
        ttl_secs: None,
    };

    // Undefeated: refused, nothing issued.
    let why = watcher_token::issue(&r.server, &watchers(), &req).expect_err("refused");
    assert_eq!(why.reason, WATCHER_SCOPE_REFUSED);
    assert_eq!(r.usable_tokens(), 0);

    // Defeated: the wider token is issued, and the gate admits the `operation` read it carries.
    let t = watcher_token::issue_with_defeat(
        &r.server,
        &watchers(),
        &req,
        watcher_token::Defeat::SkipScopeCheck,
    )
    .expect("the defeated issuer issues the wider token");
    let op = r.call(t.token.expose(), operation_query());
    assert!(
        !text(&op).contains("operation-not-granted"),
        "the scope check is what keeps the watcher to its three frames: {op}"
    );
}

#[test]
fn a_token_issued_to_another_process_is_refused() {
    let r = rig("other", true, |_| {});
    let mut other = Command::new("/bin/sleep")
        .arg("60")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let t = r.issue(other.id(), watcher_ops());
    let reply = t.as_ref().map(|t| r.call(t.token.expose(), snapshot()));
    let _ = other.kill();
    let _ = other.wait();
    let reply = reply.expect("issued to the other process");
    assert_ne!(reply["ok"], json!(true));
    assert!(
        text(&reply).contains("token-audience-mismatch"),
        "this process is not the one the token names: {reply}"
    );

    // A pid that is gone gets nothing.
    let why = r.issue(other.id(), watcher_ops()).expect_err("refused");
    assert!(
        why.contains(watcher_token::WATCHER_PROCESS_REFUSED),
        "{why}"
    );
}

#[test]
fn an_unrecorded_principal_or_a_daemon_with_no_receipt_issuer_issues_nothing() {
    let r = rig("rec", true, |_| {});
    let why = watcher_token::request(
        &r.operator,
        &IssueRequest {
            principal: "someone-else".into(),
            pid: std::process::id(),
            ops: watcher_ops(),
            ttl_secs: None,
        },
    )
    .expect_err("refused");
    assert!(why.contains(watcher_token::WATCHER_NOT_RECORDED), "{why}");

    let bare = rig("bare", false, |_| {});
    let why = bare
        .issue(std::process::id(), watcher_ops())
        .expect_err("refused");
    assert!(why.contains(watcher_token::NO_RECEIPT_ISSUER), "{why}");
    assert_eq!(bare.usable_tokens(), 0);

    // A lifetime past the socket grant's 60 minutes is refused, not clamped.
    let why = watcher_token::request(
        &r.operator,
        &IssueRequest {
            principal: WATCHER.into(),
            pid: std::process::id(),
            ops: watcher_ops(),
            ttl_secs: Some(3601),
        },
    )
    .expect_err("refused");
    assert!(why.contains("ttl-invalid"), "{why}");
}

/// What a test needs that puts the job cgroup root at its own cgroup: the root `/` names no job root.
const NEEDS_OWN_CGROUP: &str =
    "the test process in a cgroup below the root: /proc/self/cgroup reads \
     `0::/` here, as in a container with its own cgroup namespace";

fn my_cgroup() -> String {
    let text = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .expect("a cgroup v2 line")
        .to_owned()
}

#[test]
fn a_workload_of_the_job_cgroup_root_neither_asks_for_nor_receives_a_token() {
    // The server's job root is the cgroup this test process runs in, so this process stands where a
    // workload of the daemon would.
    let mine = my_cgroup();
    crate::not_run_without!(mine != "/", NEEDS_OWN_CGROUP);
    let r = rig("job", true, |c| c.reported_cgroup_root = mine.clone());
    let why = r
        .issue(std::process::id(), watcher_ops())
        .expect_err("refused");
    assert!(why.contains(watcher_token::OPERATOR_PEER_REFUSED), "{why}");

    // Asked for in process, past the operator check, the target is still a workload.
    let why = watcher_token::issue(
        &r.server,
        &watchers(),
        &IssueRequest {
            principal: WATCHER.into(),
            pid: std::process::id(),
            ops: watcher_ops(),
            ttl_secs: None,
        },
    )
    .expect_err("refused");
    assert_eq!(why.reason, watcher_token::WATCHER_PROCESS_REFUSED);
    assert_eq!(r.usable_tokens(), 0);
}

fn operator_file(r: &Rig) -> PathBuf {
    let f = r.root.path().join("operator.json");
    std::fs::write(
        &f,
        json!({
            "state_dir": r.root.path().join("op"),
            "ccsd": {
                "issuer_id": hex(&ISSUER),
                "key_epoch": 3,
                "audience": AUDIENCE,
                "domain": DOMAIN,
                "public_key": hex(&r.signer.public_key()),
                "policy_epoch": 1,
                "prepare_ttl_ms": 60_000,
                "watchers": [WATCHER],
            },
        })
        .to_string(),
    )
    .unwrap();
    f
}

fn run_cli(cfg: &Path, out: &Path, ops: &[&str]) -> std::process::Output {
    let mut c = Command::new(fastenv_bin::path());
    c.arg("issue-watcher-token")
        .arg("--wire-config")
        .arg(cfg)
        .args(["--principal", WATCHER])
        .args(["--pid", &std::process::id().to_string()])
        .arg("--out")
        .arg(out);
    for op in ops {
        c.args(["--op", op]);
    }
    c.output().unwrap()
}

#[test]
fn the_fastenv_command_writes_the_token_private_and_refuses_a_wider_scope() {
    let r = rig("cli", true, |_| {});
    let cfg = operator_file(&r);
    assert_eq!(
        fastenv::wire_serve::operator_socket(
            &fastenv::wire_serve::OperatorConfig::parse(&std::fs::read_to_string(&cfg).unwrap())
                .unwrap()
        ),
        r.operator
    );

    let out = r.root.path().join("fastenv.token");
    let o = run_cli(&cfg, &out, &[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let token = std::fs::read_to_string(&out).unwrap();
    let token = token.trim_end();
    let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let stdout = String::from_utf8_lossy(&o.stdout);
    assert!(stdout.starts_with("token_id "), "{stdout}");
    assert!(
        !stdout.contains(token) && !String::from_utf8_lossy(&o.stderr).contains(token),
        "the token goes only to the file"
    );
    // Bound to this process, the one the command named: it reads the snapshot.
    assert_eq!(r.call(token, snapshot())["ok"], json!(true));

    // A wider scope: refused by name, exit 1, no file.
    let wide = r.root.path().join("wide.token");
    let o = run_cli(
        &cfg,
        &wide,
        &["attest", "attest_snapshot", "present_receipt", "exec"],
    );
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains(WATCHER_SCOPE_REFUSED),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!wide.exists(), "a refused scope writes nothing");
}
