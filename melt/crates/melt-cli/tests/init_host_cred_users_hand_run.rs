//! `melt init-host` starts core and the seal service each as an account of its own, on a host that has them (feature
//! `melt-init-host-starts-ccsd-roles-as-their-own-users`; "The CCSD roles under their own users" in
//! `docs/design/deploy.md`). Advisory, and never run in CI: the CI host has one account, by owner decision of
//! 25 November 2026.
//!
//! REAL: the `melt` program in every part, three real Unix accounts, and the kernel's answer about each process
//! (`/proc/<pid>/status`).
//!
//! NOT COVERED: the audit roles, the hardened profile and a host restart.
//!
//! The tests are `#[ignore]` and are declared in `ci/not-run-in-ci.tsv`. `init_host_cred_users_hand_run.sh` makes the
//! throwaway container, the accounts CALLER, CORE and SEAL, and the site, and runs them as CALLER with the ambient
//! capabilities `CAP_SETUID`, `CAP_SETGID` and `CAP_KILL`:
//!
//! - `CRED_USERS_UIDS=CALLER,CORE,SEAL`. The group of each account has its number.
//! - `CRED_USERS_SITE`, a directory with the settings file `f.yaml`, which root owns, and every directory it names.
//!
//! They fail, never skip, when an account, a variable or a capability is missing. They share the site, so they run on
//! one thread.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

static MELT: std::sync::LazyLock<&str> =
    std::sync::LazyLock::new(|| std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());

struct Site {
    dir: PathBuf,
    caller: u32,
    core: u32,
    seal: u32,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = self.init("--cred-stop").output();
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// The value of `name` in `/proc/PID/status`.
fn status_of(pid: u32, name: &str) -> String {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix(name)).unwrap();
    line.trim_start_matches(':').trim().to_string()
}

fn ids(pid: u32, name: &str) -> Vec<u32> {
    let ids = status_of(pid, name);
    ids.split_whitespace().map(|i| i.parse().unwrap()).collect()
}

fn capabilities(pid: u32, set: &str) -> u64 {
    u64::from_str_radix(&status_of(pid, set), 16).unwrap()
}

impl Site {
    fn new() -> Site {
        let uids = std::env::var("CRED_USERS_UIDS").expect("CRED_USERS_UIDS=CALLER,CORE,SEAL");
        let uids: Vec<u32> = uids.split(',').map(|u| u.parse().unwrap()).collect();
        let [caller, core, seal] = uids[..] else {
            panic!("CRED_USERS_UIDS needs three UIDs: {uids:?}");
        };
        assert!(caller != core && core != seal && caller != seal, "{uids:?}");
        let me = std::process::id();
        assert_eq!(ids(me, "Uid"), [caller; 4], "this runs as CALLER");
        // CAP_KILL 5, CAP_SETGID 6, CAP_SETUID 7.
        assert_eq!(
            capabilities(me, "CapAmb"),
            0xe0,
            "CALLER's ambient capabilities"
        );
        let dir = std::env::var("CRED_USERS_SITE").expect("CRED_USERS_SITE");
        Site {
            dir: dir.into(),
            caller,
            core,
            seal,
        }
    }

    fn init(&self, word: &str) -> Command {
        let mut cmd = Command::new(*MELT);
        cmd.args(["init-host", word, "--settings"])
            .arg(self.dir.join("f.yaml"))
            .stdin(Stdio::null());
        cmd
    }

    fn init_ok(&self, word: &str) -> String {
        let o = self.init(word).output().unwrap();
        assert_eq!(o.status.code(), Some(0), "{word}: {}", text(&o));
        text(&o)
    }

    fn state(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join("caller/state").join(name)).unwrap_or_default()
    }

    fn pid(&self, role: &str) -> u32 {
        self.state(&format!("{role}.pid")).trim().parse().unwrap()
    }
}

#[test]
#[ignore = "needs three real Unix accounts and CAP_SETUID, CAP_SETGID and CAP_KILL on a disposable host (a hand run)"]
fn init_host_cred_users_hand_run_each_role_has_its_own_account_and_core_refuses_another() {
    let site = Site::new();
    site.init_ok("--cred-only");
    let status = site.init_ok("--cred-status");
    println!("{status}");
    for (role, uid) in [("seal-service", site.seal), ("core", site.core)] {
        let pid = site.pid(role);
        let line = format!("{role} running (pid {pid}, UID {uid})");
        assert!(status.lines().any(|l| l == line), "{status}");
        assert_eq!(ids(pid, "Uid"), [uid; 4], "{role}");
        // Both have core's group, so core reaches the seal service's socket.
        assert_eq!(ids(pid, "Gid"), [site.core; 4], "{role}");
        assert_eq!(status_of(pid, "Groups"), "", "{role}");
        for set in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
            assert_eq!(capabilities(pid, set), 0, "{role} {set}");
        }
        assert_eq!(status_of(pid, "NoNewPrivs"), "1", "{role}");
    }

    // Core's account opens its socket to every account, so who is let in is core's answer and not the file mode's.
    let socket = site.dir.join("run/core.sock");
    let mut chmod = Command::new("chmod");
    chmod.arg("0666").arg(&socket).current_dir("/");
    melt_runtime::as_account(&mut chmod, site.core, site.core);
    assert!(chmod.status().unwrap().success());
    let policy = site.dir.join("caller/policy.json");
    let rules = format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{}],"paths":["/melt/db/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["connect"],"destinations":["127.0.0.1:9"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
        site.state("store-id").trim(),
        site.caller
    );
    std::fs::write(&policy, rules).unwrap();
    let ctl = |args: &[&str]| {
        let mut cmd = Command::new(*MELT);
        cmd.args(["cred", "--no-settings", "ctl", "--socket"])
            .arg(&socket)
            .args(args)
            .current_dir("/")
            .stdin(Stdio::null());
        cmd
    };
    let refusals = || {
        let line = "refused connection: ";
        site.state("core.log").matches(line).count()
    };
    let before = refusals();
    let o = ctl(&["policy", "apply", policy.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(o.status.success(), "the caller: {}", text(&o));
    assert_eq!(refusals(), before);

    let mut other = ctl(&["rotation", "exhausted"]);
    melt_runtime::as_account(&mut other, site.seal, site.seal);
    let o = other.output().unwrap();
    println!("{}", text(&o));
    assert!(!o.status.success(), "{}", text(&o));
    assert!(refusals() > before, "{}", site.state("core.log"));
    let log = site.state("core.log");
    let line = log
        .lines()
        .rfind(|l| l.contains("refused connection: "))
        .unwrap();
    assert!(line.contains(&site.seal.to_string()), "{line}");
}

#[test]
#[ignore = "needs three real Unix accounts and CAP_SETUID, CAP_SETGID and CAP_KILL on a disposable host (a hand run)"]
fn init_host_cred_users_hand_run_a_stop_without_cap_kill_ends_nothing() {
    let site = Site::new();
    site.init_ok("--cred-only");
    let pids = ["keeper", "seal-service", "core"].map(|r| site.pid(r));
    let stop = site.init("--cred-stop");
    let mut without = Command::new("setpriv");
    without
        .args(["--inh-caps", "-kill", "--ambient-caps", "-kill"])
        .arg(stop.get_program())
        .args(stop.get_args());
    let o = without.output().unwrap();
    let said = text(&o);
    println!("{said}");
    assert_eq!(o.status.code(), Some(2), "{said}");
    for part in ["core (pid ", "seal-service (pid ", "CAP_KILL"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    site.init_ok("--cred-status");
    assert_eq!(
        ["keeper", "seal-service", "core"].map(|r| site.pid(r)),
        pids
    );

    let stopped = site.init_ok("--cred-stop");
    assert!(stopped.contains("core stopped (pid "), "{stopped}");
    assert!(stopped.contains("seal-service stopped (pid "), "{stopped}");
}
