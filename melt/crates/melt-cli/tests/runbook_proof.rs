//! `melt runbook proof`: the signed operator proof `melt runbook attest` needs for one non-prod gate, made on a
//! terminal by a person who types the step id (feature `melt-runbook-gate-proof-command`). The tests run the built
//! `melt` binary with file state and the `app-upgrade` exemplar, whose commands are `true`. A pseudo-terminal stands
//! in for the person's terminal. The key file is the authority and the name is declared: nothing here proves identity.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_runbook::{exemplar, to_yaml};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const DIGEST_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Rig {
    dir: PathBuf,
}

impl Rig {
    /// `edit` changes the exemplar before it is written.
    fn new(tag: &str, edit: impl FnOnce(&mut melt_runbook::Flow)) -> Rig {
        let dir =
            std::env::temp_dir().join(format!("melt-runbook-proof-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("app/crates")).unwrap();
        std::fs::write(dir.join("app/crates/a.txt"), "one").unwrap();
        std::fs::write(dir.join("app/Cargo.lock"), "lock").unwrap();
        let mut f = exemplar("app-upgrade");
        for s in &mut f.steps {
            if s.env.contains_key("MELT_CMD") {
                s.env.insert("MELT_CMD".into(), "true".into());
            }
        }
        edit(&mut f);
        std::fs::write(dir.join("rb.yaml"), to_yaml(&f).unwrap()).unwrap();
        melt_cred::keyfile::generate(&dir.join("keys"), 1).unwrap();
        Rig { dir }
    }

    fn command(&self, env: &str, digest: &str, args: &[&str]) -> Command {
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
        c.env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("MELT_ENV", env)
            .env("MELT_RUNBOOK", self.dir.join("rb.yaml"))
            .env("MELT_DIGEST", digest)
            .env("MELT_KEYFILE", self.dir.join("keys"))
            .env("MELT_STATE_DIR", self.dir.join("state"))
            .env(
                "MELT_REPOS",
                format!("app={}", self.dir.join("app").display()),
            )
            .arg("runbook")
            .args(args);
        c
    }

    fn run(&self, env: &str, digest: &str, args: &[&str]) -> Output {
        self.command(env, digest, args).output().unwrap()
    }

    /// Passes every step before `stage:report`, so the gate is the only thing left on the stage node.
    fn pass_steps(&self) {
        for (env, ids) in [
            (
                "ci",
                &[
                    "ci:code-readiness",
                    "ci:image-provenance",
                    "ci:migration-review",
                    "ci:compat-fixtures",
                    "ci:rehearse",
                ][..],
            ),
            (
                "stage",
                &[
                    "stage:baseline",
                    "stage:backup-restore-proof",
                    "stage:preflight-live",
                    "stage:rehearse-twin",
                    "stage:rehearse-rollback",
                ][..],
            ),
        ] {
            for id in ids {
                let o = self.run(env, DIGEST_A, &["step", id]);
                assert!(o.status.success(), "{id}: {}", text(&o.stderr));
            }
        }
    }

    /// Runs `melt runbook proof` with a pseudo-terminal as standard input and types `typed` and a newline.
    fn proof_on_terminal(&self, env: &str, args: &[&str], typed: &str) -> Output {
        let (mut controller, terminal) = pty();
        let mut c = self.command(env, DIGEST_A, args);
        c.stdin(Stdio::from(terminal))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = c.spawn().unwrap();
        // The terminal driver holds the line until the process reads it.
        writeln!(controller, "{typed}").unwrap();
        let out = wait(child);
        drop(controller);
        out
    }

    /// Runs `melt runbook proof` with a pipe as standard input that carries `typed` and a newline.
    fn proof_on_pipe(&self, env: &str, args: &[&str], typed: &str) -> Output {
        let mut c = self.command(env, DIGEST_A, args);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let _ = writeln!(stdin, "{typed}");
        drop(stdin);
        wait(child)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait(child: std::process::Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(60);
    let pid = child.id();
    let watchdog = std::thread::spawn(move || {
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            // SAFETY: signal 0 only asks whether the process still exists.
            if unsafe { libc::kill(pid as i32, 0) } != 0 {
                return;
            }
        }
        // SAFETY: the child outlived its 60 second limit.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    });
    let out = child.wait_with_output().unwrap();
    let _ = watchdog.join();
    out
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A new pseudo-terminal: the controller, and the other end as a `Stdio`-ready file.
fn pty() -> (File, File) {
    // SAFETY: plain libc calls on descriptors this function owns.
    unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0, "posix_openpt");
        assert_eq!(libc::grantpt(fd), 0);
        assert_eq!(libc::unlockpt(fd), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(fd, name.as_mut_ptr(), name.len()), 0);
        let path = std::ffi::CStr::from_ptr(name.as_ptr())
            .to_string_lossy()
            .into_owned();
        let controller = File::from_raw_fd(fd);
        let terminal = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(Path::new(&path))
            .unwrap();
        assert_eq!(libc::isatty(terminal.as_raw_fd()), 1);
        (controller, terminal)
    }
}

/// The proof line from standard output: exactly one line, no other output.
fn proof_line(o: &Output) -> String {
    let out = text(&o.stdout);
    assert!(o.status.success(), "proof failed: {}", text(&o.stderr));
    assert_eq!(
        out.lines().count(),
        1,
        "standard output holds one line: {out:?}"
    );
    assert!(out.ends_with('\n'));
    out.trim_end().to_string()
}

/// `(token claims, approval claims)` of a proof: `header.payload.signature.approval.signature`.
fn claims(proof: &str) -> (serde_json::Value, serde_json::Value) {
    let parts: Vec<&str> = proof.split('.').collect();
    assert_eq!(
        parts.len(),
        5,
        "token (3 parts), approval claims, signature"
    );
    let decode = |p: &str| -> serde_json::Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).unwrap()).unwrap()
    };
    (decode(parts[1]), decode(parts[3]))
}

fn attest(rig: &Rig, env: &str, digest: &str, id: &str, proof: &str) -> Output {
    rig.run(
        env,
        digest,
        &["attest", id, "--note", "reviewed", "--proof", proof],
    )
}

#[test]
fn runbook_proof_made_on_a_terminal_lets_attest_pass_the_stage_gate() {
    let rig = Rig::new("flow", |_| {});
    rig.pass_steps();
    let o = rig.proof_on_terminal(
        "stage",
        &["proof", "stage:report", "--as", "alice"],
        "stage:report",
    );
    let proof = proof_line(&o);
    let gate = rig.run("stage", DIGEST_A, &["gate", "stage:report"]);
    assert_eq!(gate.status.code(), Some(75), "parked before the attest");
    let a = attest(&rig, "stage", DIGEST_A, "stage:report", &proof);
    assert_eq!(a.status.code(), Some(0), "{}", text(&a.stderr));
    let status = rig.run("stage", DIGEST_A, &["status"]);
    assert!(
        text(&status.stdout)
            .lines()
            .any(|l| l.starts_with("stage:report") && l.ends_with("attested by alice")),
        "{}",
        text(&status.stdout)
    );
}

#[test]
fn runbook_proof_on_the_terminal_writes_only_the_proof_to_stdout_and_the_target_to_stderr() {
    let rig = Rig::new("streams", |_| {});
    let o = rig.proof_on_terminal(
        "stage",
        &["proof", "stage:report", "--as", "alice"],
        "stage:report",
    );
    let proof = proof_line(&o);
    assert!(!proof.contains(' '), "{proof}");
    let err = text(&o.stderr);
    for want in [
        "app-upgrade",
        DIGEST_A,
        "stage:report",
        "stage",
        "alice",
        "expires",
    ] {
        assert!(err.contains(want), "stderr names {want}: {err}");
    }
    assert!(!err.contains(&proof), "the proof is not written to stderr");
}

#[test]
fn runbook_proof_with_a_pipe_for_standard_input_is_refused_even_with_the_right_step_id() {
    let rig = Rig::new("pipe", |_| {});
    let o = rig.proof_on_pipe(
        "stage",
        &["proof", "stage:report", "--as", "alice"],
        "stage:report",
    );
    assert!(!o.status.success());
    assert_eq!(text(&o.stdout), "", "nothing on standard output");
    assert!(text(&o.stderr).contains("terminal"), "{}", text(&o.stderr));
}

#[test]
fn runbook_proof_refuses_each_of_these_with_empty_standard_output() {
    // A runbook whose stage gate also runs on role:cutover.
    let cutover = Rig::new("cutover", |f| {
        let gate = f.steps.iter_mut().find(|s| s.id == "stage:report").unwrap();
        gate.runs_on.push("role:cutover".into());
    });
    let plain = Rig::new("refusals", |_| {});
    type Case<'a> = (&'a str, &'a Rig, &'a str, Vec<&'a str>, &'a str, &'a str);
    let long = "x".repeat(257);
    let wide = "\u{e9}".repeat(129); // 129 characters, 258 bytes
    let cases: Vec<Case> = vec![
        (
            "an empty typed line",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as", "alice"],
            "",
            "not the step id",
        ),
        (
            "a typed step id with a trailing space",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as", "alice"],
            "stage:report ",
            "not the step id",
        ),
        (
            "a name of 129 characters and 258 bytes",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as", &wide],
            "stage:report",
            "256 bytes",
        ),
        (
            "a control character in the name",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as", "al\u{1b}ice"],
            "stage:report",
            "control",
        ),
        (
            "--as with no value",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as"],
            "stage:report",
            "--as",
        ),
        (
            "a wrong typed step id",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as", "alice"],
            "stage:repor",
            "not the step id",
        ),
        (
            "a non-gate step",
            &plain,
            "stage",
            vec!["proof", "stage:baseline", "--as", "alice"],
            "stage:baseline",
            "not a gate",
        ),
        (
            "a step the runbook does not have",
            &plain,
            "stage",
            vec!["proof", "stage:nothing", "--as", "alice"],
            "stage:nothing",
            "not a step",
        ),
        (
            "MELT_ENV=prod",
            &plain,
            "prod",
            vec!["proof", "prod:authorize-cutover", "--as", "alice"],
            "prod:authorize-cutover",
            "no proof is made for prod:",
        ),
        (
            "MELT_ENV=prod on a stage gate",
            &plain,
            "prod",
            vec!["proof", "stage:report", "--as", "alice"],
            "stage:report",
            "no proof is made for prod:",
        ),
        (
            "a gate of another environment",
            &plain,
            "ci",
            vec!["proof", "stage:report", "--as", "alice"],
            "stage:report",
            "belongs to stage",
        ),
        (
            "a prod gate on a stage node",
            &plain,
            "stage",
            vec!["proof", "prod:report", "--as", "alice"],
            "prod:report",
            "no proof is made for a prod gate",
        ),
        (
            "a non-prod gate on role:cutover",
            &cutover,
            "stage",
            vec!["proof", "stage:report", "--as", "alice"],
            "stage:report",
            "role:cutover",
        ),
        (
            "no --as",
            &plain,
            "stage",
            vec!["proof", "stage:report"],
            "stage:report",
            "--as",
        ),
        (
            "a blank --as",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as", "  "],
            "stage:report",
            "--as",
        ),
        (
            "an --as of 257 characters",
            &plain,
            "stage",
            vec!["proof", "stage:report", "--as", &long],
            "stage:report",
            "256 bytes",
        ),
    ];
    for (what, rig, env, args, typed, why) in cases {
        let o = rig.proof_on_terminal(env, &args, typed);
        assert!(!o.status.success(), "{what} is refused");
        assert_eq!(text(&o.stdout), "", "{what}: nothing on standard output");
        assert!(text(&o.stderr).contains(why), "{what}: {}", text(&o.stderr));
    }
    // The longest name is accepted.
    let o = plain.proof_on_terminal(
        "stage",
        &["proof", "stage:report", "--as", &"x".repeat(256)],
        "stage:report",
    );
    proof_line(&o);
}

#[test]
fn runbook_proof_is_bound_to_its_gate_and_digest_and_is_a_short_scopeless_user_token() {
    let rig = Rig::new("binding", |_| {});
    rig.pass_steps();
    let make = || {
        proof_line(&rig.proof_on_terminal(
            "stage",
            &["proof", "stage:report", "--as", "alice"],
            "stage:report",
        ))
    };
    let proof = make();
    // Another step.
    let o = attest(&rig, "stage", DIGEST_A, "stage:rehearse-rollback", &proof);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o.stderr));
    // Another digest.
    let o = attest(&rig, "stage", DIGEST_B, "stage:report", &proof);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o.stderr));
    let status = rig.run("stage", DIGEST_A, &["status"]);
    assert!(
        !text(&status.stdout).contains("attested by"),
        "{}",
        text(&status.stdout)
    );
    // The claims.
    let (token, approval) = claims(&proof);
    assert_eq!(
        token["kind"].as_str().map(str::to_lowercase),
        Some("user".into()),
        "{token}"
    );
    assert_eq!(token["scopes"], serde_json::json!([]));
    assert_eq!(approval["scopes"], serde_json::json!([]));
    assert_eq!(token["sub"], "alice");
    let (t_iat, t_exp) = (
        token["iat"].as_u64().unwrap(),
        token["exp"].as_u64().unwrap(),
    );
    let (a_iat, a_exp) = (
        approval["iat"].as_u64().unwrap(),
        approval["exp"].as_u64().unwrap(),
    );
    assert!(t_exp > t_iat && t_exp - t_iat <= 600, "{t_iat} {t_exp}");
    assert!(a_exp > a_iat && a_exp - a_iat <= 600, "{a_iat} {a_exp}");
    // Two proofs carry different approval ids.
    let (_, second) = claims(&make());
    assert_ne!(approval["approval_id"], second["approval_id"]);
    assert!(!approval["approval_id"].as_str().unwrap().is_empty());
    // The proof still works for its own target, once.
    let o = attest(&rig, "stage", DIGEST_A, "stage:report", &proof);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // Once: the same proof is refused the second time.
    let o = attest(&rig, "stage", DIGEST_A, "stage:report", &proof);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o.stderr));
}

/// `attest stage:report` by the built binary with the test-only bypass variable set, plus `extra` arguments.
fn attest_with_bypass(rig: &Rig, extra: &[&str]) -> Output {
    let mut args = vec!["attest", "stage:report", "--note", "x"];
    args.extend_from_slice(extra);
    rig.command("stage", DIGEST_A, &args)
        .env("MELT_RUNBOOK_DEFEAT_INSECURE_AUTH", "1")
        .env("MELT_OPERATOR", "mallory")
        .env("MELT_OPERATOR_SCOPES", "cutover")
        .output()
        .unwrap()
}

fn assert_refused_and_unattested(rig: &Rig, o: &Output) {
    assert_eq!(o.status.code(), Some(3), "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("MELT_RUNBOOK_DEFEAT_INSECURE_AUTH"),
        "{}",
        text(&o.stderr)
    );
    let status = rig.run("stage", DIGEST_A, &["status"]);
    assert!(
        text(&status.stdout)
            .lines()
            .any(|l| l.starts_with("stage:report") && l.ends_with("waiting")),
        "{}",
        text(&status.stdout)
    );
}

#[test]
fn runbook_attest_of_a_release_build_refuses_the_insecure_auth_variable() {
    let rig = Rig::new("bypass", |_| {});
    rig.pass_steps();
    let o = attest_with_bypass(&rig, &[]);
    assert_refused_and_unattested(&rig, &o);
}

#[test]
fn runbook_attest_refuses_the_insecure_auth_variable_even_with_a_valid_proof() {
    let rig = Rig::new("bypassproof", |_| {});
    rig.pass_steps();
    let proof = proof_line(&rig.proof_on_terminal(
        "stage",
        &["proof", "stage:report", "--as", "alice"],
        "stage:report",
    ));
    let o = attest_with_bypass(&rig, &["--proof", &proof]);
    assert_refused_and_unattested(&rig, &o);
    // The same proof attests once the variable is unset, so the variable alone refused it.
    let o = attest(&rig, "stage", DIGEST_A, "stage:report", &proof);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
}

#[test]
fn runbook_design_doc_lists_the_proof_command_and_its_limits() {
    let doc = std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("../../docs/design/runbooks.md"),
    )
    .unwrap();
    assert!(
        doc.contains("melt runbook proof"),
        "the Commands table lists the command"
    );
    assert!(doc.contains("The key file is the authority"));
    assert!(doc.contains("The name is not verified"));
    assert!(doc.contains("`prod` is refused"));
}
