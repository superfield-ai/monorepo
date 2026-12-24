//! The approver command (`ccsd-approver`) against a runtime, end to end.
//!
//! Honest scope: the approver keys are SOFTWARE keys in files under this
//! test's temp directory. The approver binary, the test and the runtime run
//! as one host UID, so no separate-device ceremony is shown. The runtime is
//! in this process (library), not a `ccsd` daemon: the wire is proven
//! by `team_process.rs`. What is shown: the real command writes keys, builds a
//! roster, signs after verifying the payload, joins a bundle, and core
//! accepts exactly what the command produced and refuses what it should.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ccsd_core::approval::ApprovalFault;
use ccsd_core::policy::{Mode, Policy};
use ccsd_core::runtime::{Config, Refusal, Runtime, TeamRequestSpec};

const STORE: [u8; 16] = [7; 16];
const ADMIN: u32 = 4242;

fn approver() -> Command {
    Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-approver").unwrap().leak())
}

fn ok(mut c: Command) -> String {
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{:?}: {}",
        c,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn fails(mut c: Command) -> String {
    let out = c.output().unwrap();
    assert!(!out.status.success(), "{c:?} should have failed");
    String::from_utf8(out.stderr).unwrap()
}

struct Team {
    dir: tempfile::TempDir,
    pubkeys: BTreeMap<String, String>,
}

impl Team {
    fn p(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn keygen(&mut self, id: &str) {
        let mut c = approver();
        c.args(["keygen", "--id", id, "--key"])
            .arg(self.p(&format!("{id}.key")));
        let out = ok(c);
        let line = out.lines().next().unwrap();
        let (_, pk) = line.split_once(':').unwrap();
        assert_eq!(pk.len(), 130);
        assert!(out.contains("tier=software"));
        self.pubkeys.insert(id.to_string(), pk.to_string());
    }

    fn sign(&self, id: &str, request: &Path, payload: &Path, out: &str) -> Command {
        let mut c = approver();
        c.args(["sign", "--id", id, "--key"])
            .arg(self.p(&format!("{id}.key")))
            .arg("--request")
            .arg(request)
            .arg("--payload")
            .arg(payload)
            .arg("--out")
            .arg(self.p(out))
            .arg("--yes");
        c
    }

    fn bundle(&self, request: &Path, payload: &Path, sigs: &[&str], out: &str) -> Vec<u8> {
        let mut c = approver();
        c.arg("bundle")
            .arg("--request")
            .arg(request)
            .arg("--payload")
            .arg(payload);
        for s in sigs {
            c.arg("--sig").arg(self.p(s));
        }
        c.arg("--out").arg(self.p(out));
        ok(c);
        std::fs::read(self.p(out)).unwrap()
    }
}

fn team_policy(roster_epoch: u64) -> Policy {
    Policy {
        store_id: STORE,
        policy_epoch: 2,
        roster_epoch,
        mode: Mode::Team,
        rules: Vec::new(),
        sources: BTreeMap::new(),
    }
}

fn spec(action: ccsd_core::approval::ApprovalAction, payload: Vec<u8>) -> TeamRequestSpec {
    TeamRequestSpec {
        action,
        target: String::new(),
        payload,
        recipient_key_hash: None,
        validity_secs: 300,
    }
}

#[test]
fn the_approver_command_drives_a_roster_and_a_team_policy() {
    use ccsd_core::approval::ApprovalAction::{PolicyApply, RosterChange};
    let mut t = Team {
        dir: tempfile::tempdir().unwrap(),
        pubkeys: BTreeMap::new(),
    };
    for id in ["alice", "bob", "carol"] {
        t.keygen(id);
    }
    // A key file is never overwritten.
    let mut again = approver();
    again
        .args(["keygen", "--id", "alice", "--key"])
        .arg(t.p("alice.key"));
    assert!(fails(again).contains("cannot create"));

    // Roster enrollment: 2 of 3, software entries only.
    let mut c = approver();
    c.args([
        "roster",
        "--store",
        &hex::encode(STORE),
        "--epoch",
        "1",
        "--threshold",
        "2",
    ]);
    for (id, pk) in &t.pubkeys {
        c.arg("--entry").arg(format!("{id}:{pk}"));
    }
    c.arg("--out").arg(t.p("roster.bin"));
    ok(c);
    let roster = std::fs::read(t.p("roster.bin")).unwrap();

    let rdir = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(rdir.path(), STORE);
    cfg.admins = [ADMIN].into_iter().collect();
    let rt = Runtime::bootstrap(cfg).unwrap();
    let mut dev = team_policy(1);
    dev.mode = Mode::Development;
    dev.policy_epoch = 1;
    rt.apply_policy(ADMIN, &dev.encode()).unwrap();

    // Bootstrap: every approver signs.
    let req = rt
        .approval_request(ADMIN, &spec(RosterChange, roster.clone()))
        .unwrap();
    std::fs::write(t.p("req1.bin"), &req).unwrap();
    std::fs::write(t.p("roster.payload"), &roster).unwrap();
    let (r1, p1) = (t.p("req1.bin"), t.p("roster.payload"));
    for id in ["alice", "bob", "carol"] {
        ok(t.sign(id, &r1, &p1, &format!("{id}.r1.sig")));
    }
    let b = t.bundle(
        &r1,
        &p1,
        &["alice.r1.sig", "bob.r1.sig", "carol.r1.sig"],
        "r1.bundle",
    );
    let out = rt.approval_execute(ADMIN, &b).unwrap();
    assert_eq!(out.roster_epoch, 1);

    // A team policy: the approver sees the rules and signs.
    let payload = team_policy(1).encode();
    let req = rt
        .approval_request(ADMIN, &spec(PolicyApply, payload.clone()))
        .unwrap();
    std::fs::write(t.p("req2.bin"), &req).unwrap();
    std::fs::write(t.p("policy.payload"), &payload).unwrap();
    let (r2, p2) = (t.p("req2.bin"), t.p("policy.payload"));
    let mut show = approver();
    show.arg("show")
        .arg("--request")
        .arg(&r2)
        .arg("--payload")
        .arg(&p2);
    let shown = ok(show);
    for field in [
        "action: PolicyApply",
        "target: policy",
        "expected_base_hash:",
        "roster_epoch: 1",
        "policy: epoch 2 roster_epoch 1 mode team",
    ] {
        assert!(shown.contains(field), "missing {field}\n{shown}");
    }

    // Defeat: a payload that does not hash to the signed digest is refused
    // by the approver itself, and nothing is signed.
    let tampered = team_policy(9).encode();
    std::fs::write(t.p("tampered.payload"), &tampered).unwrap();
    let err = fails(t.sign("alice", &r2, &t.p("tampered.payload"), "evil.sig"));
    assert!(err.contains("PayloadMismatch"), "{err}");
    assert!(!t.p("evil.sig").exists());

    // Defeat: answering anything but yes signs nothing.
    let mut c = t.sign("alice", &r2, &p2, "no.sig");
    c.args(["--id", "alice"]); // harmless duplicate flag is refused
    assert!(!fails(c).is_empty());
    let mut prompt = approver();
    prompt
        .args(["sign", "--id", "alice", "--key"])
        .arg(t.p("alice.key"))
        .arg("--request")
        .arg(&r2)
        .arg("--payload")
        .arg(&p2)
        .arg("--out")
        .arg(t.p("no.sig"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = prompt.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"no\n").unwrap();
    assert!(!child.wait_with_output().unwrap().status.success());
    assert!(!t.p("no.sig").exists());

    // Defeat: one share missing. The bundle of one signature is refused.
    ok(t.sign("alice", &r2, &p2, "alice.r2.sig"));
    let short = t.bundle(&r2, &p2, &["alice.r2.sig"], "short.bundle");
    assert_eq!(
        rt.approval_execute(ADMIN, &short).unwrap_err(),
        Refusal::Approval(ApprovalFault::BelowQuorum)
    );

    // Two of three: applied.
    ok(t.sign("carol", &r2, &p2, "carol.r2.sig"));
    let full = t.bundle(&r2, &p2, &["alice.r2.sig", "carol.r2.sig"], "full.bundle");
    let out = rt.approval_execute(ADMIN, &full).unwrap();
    assert_eq!(out.policy_epoch, 2);
    assert_eq!(out.signers, vec!["alice".to_string(), "carol".to_string()]);
}

/// `show` of a sync Export request (ADR 0041) prints the target store, its
/// incarnation, the recipient key hash and every path and version. `sign`
/// refuses a sync Export payload that does not decode, and signs nothing.
#[test]
fn show_prints_a_sync_export_and_sign_refuses_a_payload_that_does_not_decode() {
    use ccsd_core::approval::{hash, ApprovalAction, ApprovalRequest};
    let mut t = Team {
        dir: tempfile::tempdir().unwrap(),
        pubkeys: BTreeMap::new(),
    };
    t.keygen("alice");
    let target_store = [0xab; 16];
    let rows = vec![
        ("/x/staging/db-password".to_string(), 3),
        ("/x/staging/api-key".to_string(), 7),
    ];
    let payload = ccsd_core::runtime::sync_approval_payload(&target_store, 5, &rows);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let request = |payload: &[u8]| ApprovalRequest {
        store_id: STORE,
        store_incarnation: 1,
        operation_id: [1; 16],
        nonce: [2; 32],
        action: ApprovalAction::Export,
        target: "/x/staging".into(),
        target_version: 0,
        expected_base_hash: hash(payload),
        payload_hash: hash(payload),
        requester_id: format!("uid:{ADMIN}"),
        requester_assurance: 0,
        policy_epoch: 1,
        roster_epoch: 1,
        issued_at: now,
        expires_at: now + 300,
        recipient_key_hash: Some([0xcd; 32]),
    };
    let (rq, py) = (t.p("sync.request"), t.p("sync.payload"));
    std::fs::write(&rq, request(&payload).encode()).unwrap();
    std::fs::write(&py, &payload).unwrap();
    let mut c = approver();
    c.arg("show")
        .arg("--request")
        .arg(&rq)
        .arg("--payload")
        .arg(&py);
    let shown = ok(c);
    for line in [
        format!(
            "sync export: target store {} incarnation 5 recipient_key_hash {}",
            "ab".repeat(16),
            "cd".repeat(32)
        ),
        "sync export: 2 paths".to_string(),
        "  path /x/staging/api-key version 7".to_string(),
        "  path /x/staging/db-password version 3".to_string(),
    ] {
        assert!(shown.contains(&line), "missing {line}\n{shown}");
    }
    // The well-formed payload signs.
    ok(t.sign("alice", &rq, &py, "good.sig"));
    assert!(t.p("good.sig").exists());

    // A payload that hashes right but is not a sync Export payload: shown as
    // refused, and never signed.
    let garbage = b"not a sync export payload".to_vec();
    let (rq, py) = (t.p("bad.request"), t.p("bad.payload"));
    std::fs::write(&rq, request(&garbage).encode()).unwrap();
    std::fs::write(&py, &garbage).unwrap();
    let mut c = approver();
    c.arg("show")
        .arg("--request")
        .arg(&rq)
        .arg("--payload")
        .arg(&py);
    assert!(ok(c).contains("sync export: refused, the payload does not decode"));
    let err = fails(t.sign("alice", &rq, &py, "bad.sig"));
    assert!(err.contains("BadPayload"), "{err}");
    assert!(!t.p("bad.sig").exists());
}
