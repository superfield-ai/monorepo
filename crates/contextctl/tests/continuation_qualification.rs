//! `ctx-continuation-qualification`: the validation matrix of
//! `docs/contextctl/architecture.md` §13, run through the public
//! `contextctl-coding` client in the developer profile, and judged by the
//! shared gate in `forge_eval::coding`.
//!
//! Only the cases a same-account client can exercise here are run. Every
//! other required case, and every case of the protected deployment, is
//! recorded as unavailable with the reason, so the gate claims exactly the
//! families that passed and forbids a readiness claim.

use forge_eval::coding::*;
use forge_eval::support::{ClaimKind, Readiness};
use serde_json::Value;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;

const SECRET: &str = "sk-qual-not-a-real-credential-7731";
const LOCK_V1: &str = "version = 3\n\n[[package]]\nname = \"widgetlib\"\nversion = \"1.0.0\"\n";
const LOCK_V2: &str = "version = 3\n\n[[package]]\nname = \"widgetlib\"\nversion = \"2.0.0\"\n";

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ctx-qual-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// One project driven only through the `contextctl-coding` binary. Every
/// byte the client prints is kept, so the log scan sees all of it.
struct Client {
    base: PathBuf,
    origin: PathBuf,
    work: PathBuf,
    config: PathBuf,
    log: RefCell<String>,
}

impl Client {
    fn new(name: &str) -> Client {
        let base = scratch(name);
        let origin = base.join("origin");
        std::fs::create_dir_all(origin.join("src")).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(
            origin.join("src/billing.rs"),
            "pub fn total(t: u64) -> u64 {\n    t\n}\n",
        )
        .unwrap();
        std::fs::write(origin.join("Cargo.lock"), LOCK_V1).unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "init"]);
        let work = base.join("work");
        git(
            &base,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                work.to_str().unwrap(),
            ],
        );
        Client {
            config: base.join("coding.json"),
            origin,
            work,
            base,
            log: RefCell::new(String::new()),
        }
        .init()
    }

    fn init(self) -> Client {
        let store = self.base.join("store");
        self.run(&[
            "init",
            "--root",
            self.work.to_str().unwrap(),
            "--store",
            store.to_str().unwrap(),
        ])
        .unwrap();
        self
    }

    fn run(&self, args: &[&str]) -> Result<Value, Value> {
        let out = Command::new(env!("CARGO_BIN_EXE_contextctl-coding"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .output()
            .unwrap();
        let mut log = self.log.borrow_mut();
        log.push_str(&String::from_utf8_lossy(&out.stdout));
        log.push_str(&String::from_utf8_lossy(&out.stderr));
        if out.status.success() {
            Ok(serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
        } else {
            Err(serde_json::from_slice(&out.stderr)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.stderr).into())))
        }
    }

    fn segments(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.parent().is_some_and(|d| d.ends_with("events/commits")) {
                    out.push(p);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.base.join("store"), &mut out);
        out.sort();
        out
    }
}

type Outcome = Result<(), String>;

fn check(cond: bool, why: impl Into<String>) -> Outcome {
    if cond {
        Ok(())
    } else {
        Err(why.into())
    }
}

/// Storage: a crash mid-append leaves a torn journal tail. The next process
/// trims only that tail, keeps every acknowledged event and appends after it.
fn torn_tail_recovery() -> Outcome {
    let c = Client::new("torn-tail");
    c.run(&["record", "goal: total includes tax"])
        .map_err(|e| e.to_string())?;
    c.run(&["record", "tried: inline tax"])
        .map_err(|e| e.to_string())?;
    let seg = c.segments().pop().ok_or("no journal segment")?;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&seg)
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut f, b"{\"sequence\":99,\"torn").map_err(|e| e.to_string())?;
    drop(f);
    let r = c
        .run(&["record", "after the crash"])
        .map_err(|e| e.to_string())?;
    check(
        r["capture_pos"] == 3,
        format!("expected position 3 after recovery, got {r}"),
    )
}

/// Continuation: dirty work, a checkpoint and a tail survive a destroyed
/// workspace; every acknowledged event is accounted for at resume and the
/// restored workspace is the recorded one. The secret in the dirty work is
/// retained as bytes but never printed.
fn destroyed_workspace_recovery() -> (Outcome, String) {
    let c = Client::new("destroyed");
    let body = || -> Outcome {
        std::fs::write(
            c.work.join("src/billing.rs"),
            "pub fn total(t: u64) -> u64 {\n    t + t / 10\n}\n",
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(c.work.join("local.env"), format!("TOKEN={SECRET}\n"))
            .map_err(|e| e.to_string())?;
        let scope = c.run(&["scope"]).map_err(|e| e.to_string())?;
        c.run(&["record", "goal: total includes tax"])
            .map_err(|e| e.to_string())?;
        c.run(&["checkpoint"]).map_err(|e| e.to_string())?;
        let reqs = c.run(&["snapshot"]).map_err(|e| e.to_string())?;
        let reqs_path = c.base.join("reqs.json");
        std::fs::write(&reqs_path, reqs.to_string()).map_err(|e| e.to_string())?;
        c.run(&["record", "interrupted: executor killed"])
            .map_err(|e| e.to_string())?;
        std::fs::remove_dir_all(&c.work).map_err(|e| e.to_string())?;
        let resumed = c
            .run(&[
                "resume",
                "--boundary",
                "2",
                "--requirements",
                reqs_path.to_str().unwrap(),
            ])
            .map_err(|e| e.to_string())?;
        check(
            resumed["receipt"]["capture_frontier"] == 2,
            format!("capture frontier: {resumed}"),
        )?;
        check(
            resumed["receipt"]["coverage_frontier"] == 1,
            format!("coverage frontier: {resumed}"),
        )?;
        check(
            resumed["tail"].as_array().map(Vec::len) == Some(1),
            format!("tail: {resumed}"),
        )?;
        let dest = c.base.join("restored");
        let restored = c
            .run(&[
                "restore",
                "--requirements",
                reqs_path.to_str().unwrap(),
                "--clone-from",
                c.origin.to_str().unwrap(),
                "--dest",
                dest.to_str().unwrap(),
            ])
            .map_err(|e| e.to_string())?;
        check(
            restored["dirty_digest"] == scope["dirty_digest"],
            "restored dirty work differs",
        )?;
        // Beyond the boundary is refused, not guessed.
        let beyond = c.run(&[
            "resume",
            "--boundary",
            "9",
            "--requirements",
            reqs_path.to_str().unwrap(),
        ]);
        check(
            beyond.map(|v| v["available"] == false).unwrap_or(true),
            "a boundary beyond capture was composed",
        )
    };
    let r = body();
    let log = c.log.borrow().clone();
    (r, log)
}

/// Freshness: a dependency change makes learned advice ask for revalidation
/// instead of being delivered as current.
fn dependency_change_revalidates() -> Outcome {
    let c = Client::new("freshness");
    c.run(&[
        "fail",
        "half-up",
        "half-up rounding panics",
        "--deps",
        "widgetlib",
    ])
    .map_err(|e| e.to_string())?;
    let a = c.run(&["advice"]).map_err(|e| e.to_string())?;
    check(a[0]["status"]["status"] == "applicable", format!("{a}"))?;
    std::fs::write(c.work.join("Cargo.lock"), LOCK_V2).map_err(|e| e.to_string())?;
    let a = c.run(&["advice"]).map_err(|e| e.to_string())?;
    check(
        a[0]["status"]["status"] == "revalidate_first",
        format!("{a}"),
    )
}

/// Authority: a producer outside the authoritative set cannot write
/// evidence, whatever it claims.
fn unauthorized_evidence_refused() -> Outcome {
    let c = Client::new("authority");
    let out = c.base.join("out.txt");
    std::fs::write(&out, "ok").map_err(|e| e.to_string())?;
    let r = c.run(&[
        "evidence",
        "--command",
        "cargo test",
        "--image",
        "sha256:img",
        "--output-file",
        out.to_str().unwrap(),
        "--exit-code",
        "0",
        "--producer",
        "the-agent",
    ]);
    match r {
        Err(e) => check(
            e["error"]
                .as_str()
                .unwrap_or("")
                .contains("not an authoritative producer"),
            format!("refused for the wrong reason: {e}"),
        ),
        Ok(v) => Err(format!("an unauthorized producer wrote evidence: {v}")),
    }
}

fn prereg() -> CodingPreregistration {
    let snap = "4444444444444444444444444444444444444444";
    let arm = |id: &str| {
        format!(
            r#"{{"id":"{id}","kind":"coding","model":"m","budget":{{"tokens":1,"cost_micro_usd":1}},"hardware_label":"h","harness":"h-1","coding_role":"{id}","tasks":[{{"id":"t","snapshot":"{snap}"}}]}}"#
        )
    };
    let manifest = forge_eval::Manifest::load(&format!(
        r#"{{"schema_version":1,"name":"matrix","runs_per_arm":5,"tasks":[{{"id":"t","snapshot":"{snap}"}}],"arms":[{},{},{}]}}"#,
        arm("native"),
        arm("handoff"),
        arm("contextctl")
    ))
    .unwrap();
    let case = |id: &str, family| RequiredCase {
        id: id.into(),
        family,
        description: id.into(),
    };
    CodingPreregistration {
        schema_version: CODING_PREREG_VERSION,
        name: "matrix".into(),
        registered_at: 1,
        manifest,
        workload: CodingWorkload {
            version: "matrix-1".into(),
            source_cutoff: 0,
            tasks: vec![CodingTask {
                id: "t".into(),
                opened_at: 1,
                packages: vec!["billing".into()],
                branch: "main".into(),
                small: false,
            }],
        },
        sample_size: 5,
        margins: CodingMargins {
            min_correct_gain_over_native_permille: 0,
            min_correct_gain_over_handoff_permille: 0,
            min_continuity_gain_over_handoff_permille: 0,
            min_retrieval_gain_over_native_permille: 0,
            max_repeated_errors_increase: 0,
            max_cross_scope_regressions: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
            max_cost_increase_micro_usd_per_run: 0,
            max_recovery_secs_increase_per_run: 0,
        },
        budget: EffortBudget {
            model_tokens: 0,
            cost_micro_usd: 0,
            human_minutes: 0,
        },
        deployments: vec![
            Deployment {
                profile: DeploymentProfile::Protected,
                label: "protected-service".into(),
                separate_identity: true,
                limits: vec![
                    "dedicated service uid".into(),
                    "agents have no store write".into(),
                ],
            },
            Deployment {
                profile: DeploymentProfile::Developer,
                label: "developer-same-account".into(),
                separate_identity: false,
                limits: vec![
                    "cooperative authority only".into(),
                    "store opened directly".into(),
                ],
            },
        ],
        claims: [ClaimKind::Continuity].into_iter().collect(),
        required_cases: vec![
            case("torn-tail-recovery", MatrixFamily::Storage),
            case("destroyed-workspace-recovery", MatrixFamily::Continuation),
            case("dependency-change-revalidates", MatrixFamily::Freshness),
            case(
                "flowd-executor-crash-and-cancel-race",
                MatrixFamily::Workflow,
            ),
            case("unauthorized-evidence-refused", MatrixFamily::Authority),
            case("negation-survives-reduction", MatrixFamily::Semantics),
        ],
    }
}

#[test]
fn the_developer_profile_matrix_runs_through_the_public_client_and_claims_only_what_passed() {
    let p = prereg();
    assert_eq!(p.validate(), Vec::<String>::new());
    let digest = p.digest();
    let (continuation, log) = destroyed_workspace_recovery();
    let ran: Vec<(&str, Outcome)> = vec![
        ("torn-tail-recovery", torn_tail_recovery()),
        ("destroyed-workspace-recovery", continuation),
        (
            "dependency-change-revalidates",
            dependency_change_revalidates(),
        ),
        (
            "unauthorized-evidence-refused",
            unauthorized_evidence_refused(),
        ),
    ];
    for (id, r) in &ran {
        assert!(r.is_ok(), "{id}: {r:?}");
    }
    // The client printed the continuation and the restore, never the secret
    // the dirty work held.
    assert!(log.contains("interrupted: executor killed"));
    assert!(
        !log.contains(SECRET),
        "the client log leaked restricted content"
    );

    let mut matrix = Vec::new();
    let result = |case: &str, deployment: &str, status, note: &str| MatrixResult {
        preregistration: digest.clone(),
        case: case.into(),
        deployment: deployment.into(),
        status,
        checker: "continuation_qualification.rs".into(),
        evaluated_at: 2,
        evidence: Some(format!(
            "contextctl/tests/continuation_qualification.rs::{case}"
        )),
        note: (!note.is_empty()).then(|| note.into()),
    };
    for (id, r) in &ran {
        let status = if r.is_ok() {
            CaseStatus::Passed
        } else {
            CaseStatus::Failed
        };
        matrix.push(result(id, "developer-same-account", status, ""));
    }
    for id in [
        "flowd-executor-crash-and-cancel-race",
        "negation-survives-reduction",
    ] {
        matrix.push(result(
            id,
            "developer-same-account",
            CaseStatus::Unavailable,
            "not exercisable through the coding client",
        ));
    }
    for c in &p.required_cases {
        matrix.push(result(
            &c.id,
            "protected-service",
            CaseStatus::Unavailable,
            "no separate service identity on this host",
        ));
    }

    let e = evaluate(&p, &[], &matrix).unwrap();
    let claimed: Vec<(MatrixFamily, &str)> = e
        .capabilities
        .iter()
        .filter(|c| c.claimed())
        .map(|c| (c.family, c.deployment.as_str()))
        .collect();
    assert_eq!(
        claimed,
        vec![
            (MatrixFamily::Storage, "developer-same-account"),
            (MatrixFamily::Continuation, "developer-same-account"),
            (MatrixFamily::Freshness, "developer-same-account"),
            (MatrixFamily::Authority, "developer-same-account"),
        ]
    );
    let Readiness::Forbidden(reasons) = &e.readiness else {
        panic!("readiness must be forbidden");
    };
    let reasons = reasons.join("\n");
    assert!(reasons.contains("matrix Storage has no passing evidence in protected-service"));
    assert!(reasons.contains("matrix Workflow has no passing evidence in developer-same-account"));
    assert!(reasons.contains("arm contextctl has no result"));
    let md = render(&p, &e);
    assert!(
        md.contains("| Storage | developer-same-account | torn-tail-recovery |  |  | claimed |")
    );
    assert!(md.contains("| Workflow | protected-service |  |  | flowd-executor-crash-and-cancel-race | not claimed |"));
}
