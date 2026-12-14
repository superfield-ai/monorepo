//! `accounts: separate` with `provider: fastenv` through `fastenv.accounts`, one fastenv server per workload account
//! (feature `melt-fastenv-separate-accounts`, "Separate accounts" in `melt/docs/design/deploy.md`). The shipped
//! binary deploys, plans, reports and stops a spec of three accounts, each served by a fixture provider of its own,
//! and each account's client sends only to its account's socket and only its account's workloads.
//!
//! Evidence class: ADVISORY (fixture). Each server is `native_job_fixture::FixtureProvider`, served on a unix
//! socket, so the real wire client, the real `Deployer` and the real per-account child process run. No fastenv
//! server ran. The CI host has one account (`melt/docs/decisions.md`, 25 November 2026), so the accounts are UIDs of
//! one process: the debug-only seam `MELT_TEST_ACCOUNTS_AS_SELF` makes each account's client become this test's own
//! UID and GID through the same `as_account` step a real account takes. That real accounts get their own UID is the
//! hand run, `tests/native_separate_accounts_hand_run.rs`.
//!
//! Each fixture server enforces the binding of a real fastenv token: only the process enrolled for a token may
//! present it. melt runs each account's client under `fastenv run-enrolled`. Here a stand-in script on `PATH` plays
//! it: it writes a token bound to the pid it execs the client in. A token file written before the client started is
//! refused, as the real server refused it on the first real run (`token-audience-mismatch`, 13 December 2026).

use std::collections::BTreeSet;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use melt_runtime::native_job_fixture::{serve_checked, FixtureProvider, LineCheck};

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
const BOUNDS: &str = "    limits: {cpu_millis: 500, disk_mb: 256}\n";

/// A stand-in for `fastenv run-enrolled`, found first on `PATH`: it records how it was called and as which UID in
/// `<wire_config>.calls`, writes a token bound to the pid it then execs in to `--out`, prints the one line the real
/// command prints, and execs the client. The real command is fastenv's own (`crates/fastenv/tests/enroll_controller.rs`).
const RUN_ENROLLED: &str = r#"#!/bin/sh
[ "$1" = run-enrolled ] || { echo "fastenv stand-in: $1 is not run-enrolled" >&2; exit 64; }
shift
while [ "$1" != "--" ]; do
  case "$1" in
    --wire-config) wc="$2"; shift 2 ;;
    --principal) pr="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --renew) shift ;;
    *) echo "fastenv stand-in: unknown $1" >&2; exit 64 ;;
  esac
done
shift
echo "$(id -u) $pr $out" >> "$wc.calls"
printf 'pid-%s\n' "$$" > "$out"
echo "token_id stand-in expires_ms 0"
exec "$@"
"#;

/// One account's server: the fixture, and the peer of every connection made to it, as `SO_PEERCRED` gives it.
struct Server {
    provider: FixtureProvider,
    peers: Arc<Mutex<Vec<(u32, i32)>>>,
    requests: Arc<Mutex<u32>>,
}

impl Server {
    fn start(socket: &Path) -> Server {
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let provider = FixtureProvider::new();
        provider.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
        let peers: Arc<Mutex<Vec<(u32, i32)>>> = Arc::default();
        let requests: Arc<Mutex<u32>> = Arc::default();
        let (p, r) = (peers.clone(), requests.clone());
        serve_checked(socket, Arc::new(provider.clone()), move |conn| {
            let (_, pid) = peer(conn);
            p.lock().unwrap().push(peer(conn));
            let r = r.clone();
            // The binding of a real fastenv token: only the process enrolled for it may present it. The stand-in
            // `fastenv run-enrolled` writes `pid-<the pid it execs in>`, so a token enrolled for any other process,
            // such as a token file written before the client started, is refused as the real gate refuses it.
            let check: LineCheck = Box::new(move |line| {
                *r.lock().unwrap() += 1;
                let v: serde_json::Value = serde_json::from_str(line).ok()?;
                if v.get("hello").is_some() {
                    return None;
                }
                let token = v["token"].as_str().unwrap_or_default();
                (token != format!("pid-{pid}")).then(|| {
                    serde_json::json!({"ok": false, "error": {
                        "kind": "refused", "message": "token-audience-mismatch"}})
                    .to_string()
                })
            });
            check
        })
        .unwrap();
        Server {
            provider,
            peers,
            requests,
        }
    }

    fn requests(&self) -> u32 {
        *self.requests.lock().unwrap()
    }

    /// The services named in every mutation this server took.
    fn touched(&self) -> BTreeSet<String> {
        self.provider
            .effects()
            .iter()
            .map(|e| e.split_once(':').unwrap().1.to_string())
            .collect()
    }
}

/// The UID and process of the other end of `conn`.
fn peer(conn: &UnixStream) -> (u32, i32) {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes into `cred`.
    let r = unsafe {
        libc::getsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    assert_eq!(r, 0, "SO_PEERCRED");
    (cred.uid, cred.pid)
}

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// Three workload accounts, each with a server of its own: db (5101), the job seed (5102) after it, and api (5103)
/// after the job.
struct Accounts {
    dir: PathBuf,
    db: Server,
    seed: Server,
    api: Server,
}

impl Accounts {
    fn new(tag: &str) -> Accounts {
        let dir =
            std::env::temp_dir().join(format!("melt-native-accounts-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for t in ["a", "b", "c"] {
            // A token enrolled for no process of this run: the client must be enrolled itself.
            fs::write(dir.join(format!("{t}.token")), "job-token\n").unwrap();
        }
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("fastenv"), RUN_ENROLLED).unwrap();
        fs::set_permissions(bin.join("fastenv"), fs::Permissions::from_mode(0o755)).unwrap();
        Accounts {
            db: Server::start(&dir.join("a/fastenv.sock")),
            seed: Server::start(&dir.join("b/fastenv.sock")),
            api: Server::start(&dir.join("c/fastenv.sock")),
            dir,
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.join("melt")
    }

    fn servers(&self) -> [(&str, &Server); 3] {
        [("db", &self.db), ("seed", &self.seed), ("api", &self.api)]
    }

    fn spec(&self) -> PathBuf {
        let d = self.dir.display();
        let text = format!(
            "release: r1\nprovider: fastenv\ntier: grant\naccounts: separate\nfastenv:\n  accounts:\n    - {{uid: 5101, socket: {d}/a/fastenv.sock, token_file: {d}/a.token, deployment: db, wire_config: {d}/a/op.json, principal: melt-deploy}}\n    - {{uid: 5102, socket: {d}/b/fastenv.sock, token_file: {d}/b.token, deployment: seed, wire_config: {d}/b/op.json, principal: melt-deploy}}\n    - {{uid: 5103, socket: {d}/c/fastenv.sock, token_file: {d}/c.token, deployment: api, wire_config: {d}/c/op.json, principal: melt-deploy}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/task, exit, '0']\n    profile: native-service\n{BOUNDS}    after: [db]\n    account: 5102\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    account: 5101\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/app, serve]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    after: [seed]\n    account: 5103\n"
        );
        let file = self.dir.join("spec.yaml");
        fs::write(&file, text).unwrap();
        file
    }

    /// `melt deploy [sub] <spec>` with `env`: its exit code, its output, and its process id.
    fn melt(&self, sub: Option<&str>, env: &[(&str, String)]) -> (i32, String, i32) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_melt"));
        cmd.arg("deploy");
        cmd.args(sub);
        cmd.arg(self.spec());
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("PATH", format!("{}:{path}", self.dir.join("bin").display()));
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.code().unwrap_or(-1), text, pid)
    }

    fn as_self(&self, sub: Option<&str>) -> (i32, String, i32) {
        self.melt(sub, &[("MELT_TEST_ACCOUNTS_AS_SELF", "1".into())])
    }
}

impl Drop for Accounts {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn each_account_client_sends_only_its_own_workloads_to_only_its_own_server() {
    let a = Accounts::new("route");
    let (code, out, admin) = a.as_self(None);
    assert_eq!(code, 0, "{out}");

    // Each server took prepare, create and activate for its account's workload, and nothing for another's.
    for (name, server) in a.servers() {
        let effects = server.provider.effects();
        for op in ["create", "prepare", "activate"] {
            assert!(
                effects.contains(&format!("{op}:{name}")),
                "{name}: no {op} in {effects:?}"
            );
        }
        assert_eq!(
            server.touched(),
            BTreeSet::from([name.to_string()]),
            "{name}'s server was sent another account's workload: {effects:?}"
        );
        // Every connection came from an account's client, never from the administrator's process. The client
        // runs as the account's UID, which this seam makes the test's own.
        let peers = server.peers.lock().unwrap().clone();
        assert!(!peers.is_empty(), "{name}: no connection");
        for (uid, pid) in peers {
            assert_eq!(uid, me(), "{name}");
            assert_ne!(
                pid, admin,
                "{name}: the administrator's process dialled the server"
            );
        }
    }
    // The accounts deployed one at a time in the run order: db, then the job, then api. The job ran because a
    // service of another account changed.
    let at = |s: &str| out.find(s).unwrap_or_else(|| panic!("no {s:?} in {out}"));
    assert!(at("account 5101 (fastenv.accounts[0], deployment db):") < at("account 5102"));
    assert!(at("account 5102 (fastenv.accounts[1], deployment seed):") < at("account 5103"));
    assert!(
        a.seed
            .provider
            .effects()
            .contains(&"activate:seed".to_string()),
        "the job did not run: {out}"
    );

    // Each account's record is in its own directory, mode 0700, and holds only its own deployment.
    for (uid, deployment) in [(5101, "db"), (5102, "seed"), (5103, "api")] {
        let dir = a.root().join(format!("native/accounts/{uid}"));
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{}", dir.display());
        let names: BTreeSet<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".json"))
            .collect();
        assert_eq!(
            names,
            BTreeSet::from([format!("{deployment}.json")]),
            "{uid}"
        );
    }
    assert!(
        !a.root().join("native/db.json").exists(),
        "a record was written at the one-account path"
    );
    // Each account's client was enrolled through its own account's operator file, as the account, with its token
    // written to its own token file, and the enrollment line is not part of the report.
    for t in ["a", "b", "c"] {
        let calls = fs::read_to_string(a.dir.join(format!("{t}/op.json.calls"))).unwrap();
        let want = format!(
            "{} melt-deploy {}",
            me(),
            a.dir.join(format!("{t}.token")).display()
        );
        assert!(
            !calls.is_empty() && calls.lines().all(|l| l == want),
            "{t}: {calls}"
        );
    }
    assert!(!out.contains("token_id"), "{out}");

    // The same release again: every account keeps its workload, so the job does not run.
    let before: Vec<usize> = a
        .servers()
        .iter()
        .map(|(_, s)| s.provider.effects().len())
        .collect();
    let (code, plan, _) = a.as_self(Some("plan"));
    assert_eq!(code, 0, "{plan}");
    assert!(plan.contains("db: keep (it runs as desired)"), "{plan}");
    assert!(
        plan.contains("job seed: keep (not run, no service changed)"),
        "{plan}"
    );
    let (code, again, _) = a.as_self(None);
    assert_eq!(code, 0, "{again}");
    let after: Vec<usize> = a
        .servers()
        .iter()
        .map(|(_, s)| s.provider.effects().len())
        .collect();
    assert_eq!(before, after, "a repeat deploy changed something: {again}");

    // Status reads each account's server. Stop stops each account's workloads through that account's client.
    let (code, status, _) = a.as_self(Some("status"));
    assert_eq!(code, 0, "{status}");
    assert!(
        status.contains("account 5103 (fastenv.accounts[2], deployment api):"),
        "{status}"
    );
    let (code, stopped, _) = a.as_self(Some("stop"));
    assert_eq!(code, 0, "{stopped}");
    for (name, server) in a.servers() {
        assert!(
            server.provider.live().is_empty(),
            "{name} still runs: {stopped}"
        );
        assert_eq!(
            server.touched(),
            BTreeSet::from([name.to_string()]),
            "{name}"
        );
    }
}

/// Exit 2, `line` in the output, and no request to any server.
fn assert_refused_before_any_request(a: &Accounts, out: (i32, String, i32), line: &str) {
    let (code, text, _) = out;
    assert_eq!(code, 2, "{text}");
    assert!(text.contains(line), "wanted {line:?} in:\n{text}");
    assert!(text.contains("nothing was changed"), "{text}");
    for (name, server) in a.servers() {
        assert_eq!(server.requests(), 0, "{name} was sent a request: {text}");
    }
    assert!(!a.root().join("native").exists(), "{text}");
}

#[test]
fn a_socket_another_uid_owns_is_refused_by_name_before_any_request() {
    let a = Accounts::new("owner");
    let other = me() + 1;
    let out = a.melt(
        None,
        &[
            ("MELT_TEST_ACCOUNTS_AS_SELF", "1".into()),
            ("MELT_TEST_SOCKET_OWNER", other.to_string()),
        ],
    );
    let line = format!(
        "refused: fastenv.accounts[0].socket: {}/a/fastenv.sock is owned by UID {other}, not by UID {}, the account's",
        a.dir.display(),
        me()
    );
    assert_refused_before_any_request(&a, out, &line);
}

#[test]
fn a_socket_directory_another_uid_owns_is_refused_by_name_before_any_request() {
    let a = Accounts::new("dir-owner");
    let other = me() + 1;
    let out = a.melt(
        None,
        &[
            ("MELT_TEST_ACCOUNTS_AS_SELF", "1".into()),
            ("MELT_TEST_SOCKET_DIR_OWNER", other.to_string()),
        ],
    );
    let line = format!(
        "refused: fastenv.accounts[1].socket: its directory {}/b is owned by UID {other}",
        a.dir.display()
    );
    assert_refused_before_any_request(&a, out, &line);
}

/// With no seam the accounts are 5101, 5102 and 5103, and the sockets this test's servers made are the test's own.
/// So no account's server is proven to be its own, and the deploy says so.
#[test]
fn sockets_that_are_not_the_accounts_are_refused_with_no_seam() {
    let a = Accounts::new("real-owner");
    let out = a.melt(None, &[]);
    let line = format!(
        "refused: fastenv.accounts[2].socket: {}/c/fastenv.sock is owned by UID {}, not by UID 5103, the account's",
        a.dir.display(),
        me()
    );
    assert_refused_before_any_request(&a, out, &line);
}

/// Every account's preflight runs before any account's change: one server that refuses its workload's profile
/// leaves the other accounts untouched.
#[test]
fn one_account_refused_at_preflight_changes_no_account() {
    let a = Accounts::new("preflight");
    a.api.provider.set_profiles(&["native-worker"]);
    let (code, out, _) = a.as_self(None);
    assert_eq!(code, 2, "{out}");
    assert!(
        out.contains("account 5103 (fastenv.accounts[2], deployment api):"),
        "{out}"
    );
    assert!(out.contains("nothing was changed"), "{out}");
    for (name, server) in a.servers() {
        assert!(
            server.provider.effects().is_empty(),
            "{name} changed: {:?}",
            server.provider.effects()
        );
    }
}

/// Each account's client sets `no_new_privs`, holds no capability and runs as the UID it became, read from its own
/// `/proc/self/status` (the debug hook `MELT_TEST_ACCOUNT_CREDENTIALS`). Here that UID is the test's own. That a real
/// account's client has the account's UID and no supplementary group is the hand run.
#[test]
fn each_account_client_holds_no_capability_and_sets_no_new_privs() {
    let a = Accounts::new("creds");
    let (code, out, _) = a.melt(
        Some("plan"),
        &[
            ("MELT_TEST_ACCOUNTS_AS_SELF", "1".into()),
            ("MELT_TEST_ACCOUNT_CREDENTIALS", "1".into()),
        ],
    );
    assert_eq!(code, 0, "{out}");
    for uid in [5101, 5102, 5103] {
        let line = |key: &str| {
            let at = format!("account {uid} credentials: {key}:");
            out.lines()
                .find_map(|l| l.strip_prefix(&at).map(|v| v.trim().to_string()))
                .unwrap_or_else(|| panic!("no {at:?} in {out}"))
        };
        let uids: Vec<u32> = line("Uid")
            .split_whitespace()
            .map(|u| u.parse().unwrap())
            .collect();
        assert_eq!(uids, vec![me(); 4], "{uid}");
        for cap in ["CapEff", "CapPrm", "CapAmb"] {
            assert_eq!(
                u64::from_str_radix(&line(cap), 16).unwrap(),
                0,
                "{uid}: {cap}"
            );
        }
        assert_eq!(line("NoNewPrivs"), "1", "{uid}");
    }
    for (name, server) in a.servers() {
        assert!(
            server.provider.effects().is_empty(),
            "the plan changed {name}"
        );
    }
}
