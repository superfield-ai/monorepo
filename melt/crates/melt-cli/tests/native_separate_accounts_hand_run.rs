//! `accounts: separate` with `provider: fastenv`, on a disposable host with real accounts and one real
//! `fastenv serve` per workload account (feature `melt-fastenv-separate-accounts`, "Separate accounts on the fastenv
//! provider" in `docs/design/deploy.md`). Advisory, and never run in CI: the CI host has one account, by owner
//! decision of 25 November 2026. CI proves the routing with the accounts as UIDs of one process
//! (`tests/native_separate_accounts.rs`).
//!
//! REAL: the shipped `melt` binary (a debug build, for its test hooks) as the administrator with `CAP_SETUID`,
//! `CAP_SETGID`, `CAP_CHOWN` and `CAP_KILL`; one real `fastenv serve` per workload account, each started by the
//! operator as that account with the fastenv host grant, a delegated cgroup subtree, a socket directory the account
//! owns and an endpoint table of its own; real `ccsd` and `ccsd-pg-broker` started as "Operator order" in
//! `docs/design/deploy.md` says, with the broker as BROKER for WA's session; a Postgres the broker reaches; and a
//! local TLS server the endpoint tables declare as an outside egress endpoint. The kernel's answer about each
//! process comes from `/proc/<pid>/status`, and CCSD's audit from its journal.
//!
//! NOT REAL / NOT COVERED: nothing here starts the servers, CCSD or Postgres. The operator does, and names them in
//! the variables below. The test has not run yet (`ci/not-run-in-ci.tsv`).
//!
//! Run as the administrator, with the four capabilities in the effective and ambient sets:
//!
//! ```text
//! setpriv --reuid ADMIN --regid ADMIN --clear-groups --inh-caps +setuid,+setgid,+chown,+kill \
//!   --ambient-caps +setuid,+setgid,+chown,+kill env \
//!   FASTENV_ACCOUNTS_UIDS=ADMIN,BROKER,WA,WB \
//!   FASTENV_ACCOUNTS_SOCKETS=<WA's fastenv socket>,<WB's fastenv socket> \
//!   FASTENV_ACCOUNTS_TOKENS=<WA's token file>,<WB's token file> \
//!   FASTENV_ACCOUNTS_WIRE_CONFIGS=<WA's fastenv operator file>,<WB's> \
//!   FASTENV_ACCOUNTS_CGROUPS=<WA's delegated cgroup subtree>,<WB's> \
//!   FASTENV_ACCOUNTS_WORK=<a writable directory every account can walk> \
//!   FASTENV_ACCOUNTS_REGISTRY=http://127.0.0.1:<port> \
//!   FASTENV_ACCOUNTS_PROBE=<image ref with digest> FASTENV_ACCOUNTS_PROBE_LAYOUT=<its OCI layout> \
//!   FASTENV_ACCOUNTS_EGRESS=<declared outside endpoint host:port>,<undeclared host:port> \
//!   FASTENV_ACCOUNTS_BROKER=<WA's broker endpoint directory>,<provider volume over it>,<socket number>,<role>,<database> \
//!   FASTENV_ACCOUNTS_CCSD_JOURNAL=<ccsd's journal.log> \
//!   <test binary> --ignored --test-threads=1
//! ```
//!
//! `fastenv` must be on `PATH`: `melt deploy` runs each account's client under `fastenv run-enrolled`, as the
//! account, which enrolls the client as the principal `melt-deploy` of the account's operator file and writes its
//! token to the account's token file. Each token file's directory must be the account's to write.
//!
//! The probe image's entrypoint `/probe` serves three commands: `sleep` runs until stopped, `pg` logs in through the
//! broker socket its `MELT_DB_*` settings name, with no password, and exits 0 on success, and `connect <host:port>`
//! opens a TLS connection through the job's egress relay and exits 0 on success. Both servers' endpoint tables
//! register WA's broker directory as the provider volume named in `FASTENV_ACCOUNTS_BROKER`, read-only, so job B can
//! try A's socket.
//!
//! The tests fail, never skip, when an account, a variable or a capability is missing.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug)]
struct Accounts {
    admin: u32,
    broker: u32,
    wa: u32,
    wb: u32,
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is required (see the header)"))
}

fn pair(name: &str) -> (String, String) {
    let v = var(name);
    let (a, b) = v
        .split_once(',')
        .unwrap_or_else(|| panic!("{name} names two values, got {v:?}"));
    (a.to_string(), b.to_string())
}

fn gid_of(uid: u32) -> Option<u32> {
    // SAFETY: getpwuid returns null or a pointer into libc's static buffer, read at once.
    unsafe {
        let pw = libc::getpwuid(uid);
        (!pw.is_null()).then(|| (*pw).pw_gid)
    }
}

/// One `Name:\t...` line of `/proc/<pid>/status`.
fn status_line(pid: i32, key: &str) -> String {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            l.strip_prefix(&format!("{key}:"))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_default()
}

fn ids(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .map(|u| u.parse().unwrap())
        .collect()
}

/// The accounts of this host, and this process as the administrator with the four capabilities.
fn accounts() -> Accounts {
    let v = var("FASTENV_ACCOUNTS_UIDS");
    let u: Vec<u32> = v.split(',').map(|s| s.parse().expect("a UID")).collect();
    let [admin, broker, wa, wb] = u[..] else {
        panic!("FASTENV_ACCOUNTS_UIDS needs four UIDs, got {v:?}");
    };
    let all = [admin, broker, wa, wb];
    for (i, a) in all.iter().enumerate() {
        assert!(*a != 0 && gid_of(*a).is_some(), "UID {a} has no account");
        assert!(!all[..i].contains(a), "UID {a} is named twice");
    }
    let me = std::process::id() as i32;
    assert_eq!(ids(&status_line(me, "Uid")), vec![admin; 4], "run as ADMIN");
    let want = (1u64 << 0) | (1 << 5) | (1 << 6) | (1 << 7);
    for set in ["CapEff", "CapAmb"] {
        let held = u64::from_str_radix(&status_line(me, set), 16).unwrap();
        assert_eq!(
            held & want,
            want,
            "{set} lacks one of the four capabilities"
        );
    }
    Accounts {
        admin,
        broker,
        wa,
        wb,
    }
}

fn work(tag: &str) -> PathBuf {
    let d = PathBuf::from(var("FASTENV_ACCOUNTS_WORK"))
        .join(format!("fastenv-accounts-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
    d
}

/// The two-account spec: `wa_workloads` under WA's server and `wb_workloads` under WB's.
fn spec(dir: &Path, a: Accounts, sockets: (&str, &str), workloads: &str) -> PathBuf {
    let (ta, tb) = pair("FASTENV_ACCOUNTS_TOKENS");
    let (wa_cfg, wb_cfg) = pair("FASTENV_ACCOUNTS_WIRE_CONFIGS");
    let (cg, _) = pair("FASTENV_ACCOUNTS_CGROUPS");
    let registry = var("FASTENV_ACCOUNTS_REGISTRY");
    let text = format!(
        "release: r1\nprovider: fastenv\ntier: grant\naccounts: separate\nfastenv:\n  registry: '{registry}'\n  accounts:\n    - {{uid: {wa}, socket: {sa}, token_file: {ta}, deployment: wa, wire_config: {wa_cfg}, principal: melt-deploy}}\n    - {{uid: {wb}, socket: {sb}, token_file: {tb}, deployment: wb, wire_config: {wb_cfg}, principal: melt-deploy}}\nruntime:\n  root: {d}/melt\n  cgroup: {cg}\n{workloads}",
        wa = a.wa,
        wb = a.wb,
        sa = sockets.0,
        sb = sockets.1,
        d = dir.display(),
    );
    let file = dir.join("spec.yaml");
    fs::write(&file, text).unwrap();
    file
}

/// One probe workload on `account`.
fn probe(kind: &str, name: &str, account: u32, args: &str, extra: &str) -> String {
    let image = var("FASTENV_ACCOUNTS_PROBE");
    let layout = var("FASTENV_ACCOUNTS_PROBE_LAYOUT");
    let health = if kind == "services" {
        "    health: {kind: tcp, port: 9100}\n"
    } else {
        ""
    };
    format!(
        "{kind}:\n  - name: {name}\n    image: {image}\n    layout: {layout}\n    entrypoint: [/probe, {args}]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 64}}\n{health}    account: {account}\n{extra}"
    )
}

fn melt(args: &[&str], spec: &Path, env: &[(&str, &str)]) -> (i32, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_melt"));
    cmd.arg("deploy").args(args).arg(spec);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("melt deploy {args:?}:\n{text}");
    (out.status.code().unwrap_or(-1), text)
}

/// Every pid in a cgroup subtree.
fn pids_under(cgroup: &Path) -> Vec<i32> {
    let mut out = Vec::new();
    if let Ok(text) = fs::read_to_string(cgroup.join("cgroup.procs")) {
        out.extend(text.lines().filter_map(|l| l.parse::<i32>().ok()));
    }
    if let Ok(entries) = fs::read_dir(cgroup) {
        for e in entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                out.extend(pids_under(&e.path()));
            }
        }
    }
    out
}

fn sockets() -> (String, String) {
    pair("FASTENV_ACCOUNTS_SOCKETS")
}

/// Criterion: each account's client holds only its account's credentials, read from `/proc/self/status` inside the
/// client (the debug hook `MELT_TEST_ACCOUNT_CREDENTIALS` of `melt deploy plan`).
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn each_account_client_runs_with_only_its_account_credentials() {
    let a = accounts();
    let dir = work("creds");
    let (sa, sb) = sockets();
    let workloads = probe("services", "wa", a.wa, "sleep", "")
        + &probe("services", "wb", a.wb, "sleep", "").replace("services:\n", "");
    let file = spec(&dir, a, (&sa, &sb), &workloads);
    let (code, out) = melt(&["plan"], &file, &[("MELT_TEST_ACCOUNT_CREDENTIALS", "1")]);
    assert_eq!(code, 0, "{out}");
    for uid in [a.wa, a.wb] {
        let gid = gid_of(uid).unwrap();
        let line = |key: &str| {
            let at = format!("account {uid} credentials: {key}:");
            out.lines()
                .find_map(|l| l.strip_prefix(&at).map(|v| v.trim().to_string()))
                .unwrap_or_else(|| panic!("no {at:?} in {out}"))
        };
        assert_eq!(ids(&line("Uid")), vec![uid; 4], "{uid}");
        assert_eq!(ids(&line("Gid")), vec![gid; 4], "{uid}");
        assert_eq!(line("Groups"), "", "{uid}: supplementary groups");
        for cap in ["CapEff", "CapPrm", "CapAmb"] {
            assert_eq!(
                u64::from_str_radix(&line(cap), 16).unwrap(),
                0,
                "{uid}: {cap}"
            );
        }
        assert_eq!(line("NoNewPrivs"), "1", "{uid}");
    }
}

/// Criterion: a socket directory a real other account owns is refused by name before any request.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn a_socket_directory_another_real_account_owns_is_refused() {
    let a = accounts();
    let dir = work("dir-owner");
    let (_, sb) = sockets();
    // A socket the administrator binds in a directory it then gives to BROKER: neither is WA's.
    let foreign = dir.join("foreign");
    fs::create_dir_all(&foreign).unwrap();
    let socket = foreign.join("fastenv.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::os::unix::fs::chown(&foreign, Some(a.broker), gid_of(a.broker)).unwrap();
    // Both accounts serve a workload: an entry that serves none is refused first, by name.
    let file = spec(
        &dir,
        a,
        (socket.to_str().unwrap(), &sb),
        &(probe("services", "wa", a.wa, "sleep", "")
            + &probe("services", "wb", a.wb, "sleep", "").replace("services:\n", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 2, "{out}");
    assert!(
        out.contains(&format!(
            "fastenv.accounts[0].socket: its directory {} is owned by UID {}",
            foreign.display(),
            a.broker
        )),
        "{out}"
    );
    assert!(out.contains("nothing was changed"), "{out}");
}

/// Criteria: each job's host UID is its own account's, no two jobs share one, no process of the administrator runs
/// a job's program, each job reaches the declared outside endpoint through its own server's relay and an undeclared
/// host is refused, and `melt deploy stop` stops every account's services through that account's client.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn each_job_runs_as_its_own_account_reaches_egress_and_stops() {
    let a = accounts();
    let dir = work("jobs");
    let (sa, sb) = sockets();
    let (declared, undeclared) = pair("FASTENV_ACCOUNTS_EGRESS");
    let (cga, cgb) = pair("FASTENV_ACCOUNTS_CGROUPS");
    let file = spec(
        &dir,
        a,
        (&sa, &sb),
        &(probe("services", "wa", a.wa, "sleep", "")
            + &probe("services", "wb", a.wb, "sleep", "").replace("services:\n", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 0, "{out}");
    let mut seen: Vec<u32> = Vec::new();
    for (uid, cg) in [(a.wa, &cga), (a.wb, &cgb)] {
        let pids = pids_under(Path::new(cg));
        assert!(!pids.is_empty(), "no job process under {cg}");
        for pid in pids {
            let uids = ids(&status_line(pid, "Uid"));
            assert_eq!(uids, vec![uid; 4], "pid {pid} under {cg}");
            assert_ne!(uids[0], a.admin, "pid {pid} runs as the administrator");
        }
        assert!(!seen.contains(&uid));
        seen.push(uid);
    }
    let (code, out) = melt(&["stop"], &file, &[]);
    assert_eq!(code, 0, "{out}");
    for cg in [&cga, &cgb] {
        assert!(
            pids_under(Path::new(cg)).is_empty(),
            "a job still runs under {cg}: {out}"
        );
    }
    let (code, out) = melt(&["status"], &file, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains(" healthy"), "{out}");

    // Egress: a job on WA's server reaches the declared endpoint through its relay; one on WB's server that names an
    // undeclared host is refused.
    let file = spec(
        &dir,
        a,
        (&sa, &sb),
        &(probe(
            "jobs",
            "egress-a",
            a.wa,
            &format!("connect, '{declared}'"),
            &format!("    egress: ['{declared}']\n"),
        ) + &probe("services", "wb", a.wb, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 0, "{out}");
    let file = spec(
        &dir,
        a,
        (&sa, &sb),
        &(probe(
            "jobs",
            "egress-b",
            a.wb,
            &format!("connect, '{undeclared}'"),
            &format!("    egress: ['{undeclared}']\n"),
        ) + &probe("services", "wa", a.wa, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_ne!(code, 0, "an undeclared host was reached: {out}");
    let _ = melt(&["stop"], &file, &[]);
}

/// Criterion: job A logs in to Postgres through its own broker with no password, and job B's connection to A's
/// broker socket is refused by core and audited under B's UID.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn a_job_logs_in_through_its_own_broker_and_another_accounts_job_is_refused() {
    let a = accounts();
    let dir = work("broker");
    let (sa, sb) = sockets();
    let v = var("FASTENV_ACCOUNTS_BROKER");
    let [endpoint, volume, socket, role, database] = v.split(',').collect::<Vec<_>>()[..] else {
        panic!("FASTENV_ACCOUNTS_BROKER names endpoint,volume,socket,role,database, got {v:?}");
    };
    // Both jobs name A's broker. Only A's account is the session's owner.
    let db = format!("    database: {{role: {role}, name: {database}, endpoint: {endpoint}, socket: {socket}, volume: {volume}}}\n");
    let journal = PathBuf::from(var("FASTENV_ACCOUNTS_CCSD_JOURNAL"));
    let audits = || fs::read(&journal).map(|b| b.len()).unwrap_or(0);
    let before = audits();
    let file = spec(
        &dir,
        a,
        (&sa, &sb),
        &(probe("jobs", "pg-a", a.wa, "pg", &db) + &probe("services", "wb", a.wb, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 0, "job A did not log in through its broker: {out}");
    let file = spec(
        &dir,
        a,
        (&sa, &sb),
        &(probe("jobs", "pg-b", a.wb, "pg", &db) + &probe("services", "wa", a.wa, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_ne!(code, 0, "job B logged in through A's broker: {out}");
    assert!(
        audits() > before,
        "CCSD audited nothing for job B's attempt"
    );
    let _ = melt(&["stop"], &file, &[]);
}

/// Defeat run 2: WB's workloads pointed at WA's server, with the socket owner check off. Both jobs then show WA's
/// UID in /proc, so the UID-distinct assertion fails.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn defeat_run_wb_on_was_server_runs_both_jobs_as_wa() {
    let a = accounts();
    let dir = work("defeat-server");
    let (sa, _) = sockets();
    let (cga, _) = pair("FASTENV_ACCOUNTS_CGROUPS");
    let workloads = probe("services", "wa", a.wa, "sleep", "")
        + &probe("services", "wb", a.wb, "sleep", "").replace("services:\n", "");
    // Two entries may not share a socket: WB's entry names a link to WA's socket.
    let link = dir.join("wb-link.sock");
    std::os::unix::fs::symlink(&sa, &link).unwrap();
    let file = spec(&dir, a, (&sa, link.to_str().unwrap()), &workloads);
    let (code, out) = melt(&[], &file, &[("MELT_DEFEAT_SKIP_SOCKET_OWNER", "1")]);
    eprintln!("defeat deploy exit {code}");
    let uids: Vec<u32> = pids_under(Path::new(&cga))
        .into_iter()
        .map(|p| ids(&status_line(p, "Uid"))[0])
        .collect();
    assert!(
        uids.iter().all(|u| *u == a.wa) && !uids.contains(&a.wb),
        "the defeat run did not put both jobs on WA's UID: {uids:?}\n{out}"
    );
    let _ = melt(&["stop"], &file, &[("MELT_DEFEAT_SKIP_SOCKET_OWNER", "1")]);
}

/// Defeat run 3: WB's client run in the administrator's process. WB's server refuses a controller of another host
/// UID, and the deploy fails naming the account.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn defeat_run_a_client_in_the_administrators_process_is_refused_by_the_accounts_server() {
    let a = accounts();
    let dir = work("defeat-admin");
    let (sa, sb) = sockets();
    let file = spec(
        &dir,
        a,
        (&sa, &sb),
        &(probe("services", "wa", a.wa, "sleep", "")
            + &probe("services", "wb", a.wb, "sleep", "").replace("services:\n", "")),
    );
    let (code, out) = melt(&[], &file, &[("MELT_DEFEAT_ACCOUNT_CLIENT_IN_ADMIN", "1")]);
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains(&format!("account {} (fastenv.accounts[1]", a.wb)),
        "{out}"
    );
}
