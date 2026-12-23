//! `forgectl-remove-capabilities`: forgectl gates no plan edit.
//!
//! Owner decision, 4 November 2026 (`docs/engineering-strategy.md`,
//! "Capabilities"): the `spec`, `plan` and `replan` families came from an
//! environment variable any caller could set for itself, so they protected
//! nothing. They are gone, `show-capabilities` is gone, and a stale
//! `FORGECTL_CAPS` only earns a one-line note on stderr. flowd's gate family
//! is untouched and is proved in `gate_authority.rs`.
//!
//! Every test here drives the real binary except the static guard, which
//! reads `src/` and fails if the old gate code comes back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::support;

/// The retired variable's name, spelled once.
const CAPS: &str = "FORGECTL_CAPS";

/// The text the stale-variable note carries.
const NOTE: &str = "FORGECTL_CAPS is ignored";

/// A receipt `ci/flake-grade.py` wrote that grades the test flaky.
const FLAKY_RECEIPT: &str = include_str!("fixtures/flake_grade_receipt.json");
const FLAKY_TEST: &str = "binary::store_lock::two_writers_take_turns";

/// How the retired variable is set for one run: unset, or set to a value.
#[derive(Clone, Copy, Debug)]
enum Caps {
    Unset,
    Set(&'static str),
}

struct Plan {
    root: PathBuf,
    repo: PathBuf,
    store: PathBuf,
}

impl Plan {
    fn new(name: &str) -> Plan {
        let root = std::env::temp_dir().join(format!(
            "forgectl-capability-removed-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".forgectl.yaml"), "ci:\n  command: 'true'\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "manifest"]);
        Plan {
            store: root.join("proj.plan"),
            root,
            repo,
        }
    }

    fn command(&self, caps: Caps, args: &[&str]) -> Command {
        let mut cmd = support::forgectl();
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args)
            .env_remove(CAPS)
            .env_remove("FORGECTL_AGENT")
            .env_remove("FORGECTL_CI_COMMAND")
            .env_remove("FORGECTL_DB")
            .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key());
        if let Caps::Set(value) = caps {
            cmd.env(CAPS, value);
        }
        support::lib_helpers::allow_force_close(&mut cmd, args);
        cmd
    }

    fn run(&self, caps: Caps, args: &[&str]) -> Output {
        self.command(caps, args).output().unwrap()
    }

    fn file(&self, name: &str, text: &str) -> String {
        let path = self.root.join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    }

    /// Every file under the plan store, by relative path, so a test can tell
    /// whether a command changed the store.
    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        walk(&self.store, &self.store, &mut out);
        out
    }
}

impl Drop for Plan {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, out);
        } else if let Ok(bytes) = std::fs::read(&path) {
            out.insert(path.strip_prefix(root).unwrap().to_path_buf(), bytes);
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let o = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {o:?}");
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// The eight commands the removed families gated, each run under an unset,
/// an empty and a `spec` value: every one exits 0 and changes the store.
///
/// Failures are collected rather than asserted one at a time, so a defeat run
/// against the old gate names every refusal at once.
#[test]
fn plan_edit_commands_run_under_every_caps_value() {
    let mut failures = Vec::new();
    for caps in [Caps::Unset, Caps::Set(""), Caps::Set("spec")] {
        let plan = Plan::new(match caps {
            Caps::Unset => "edits-unset",
            Caps::Set("") => "edits-empty",
            Caps::Set(_) => "edits-spec",
        });
        let receipt = plan.file("grade.json", FLAKY_RECEIPT);
        // `true` marks a step the criterion names; the rest build its fixture.
        let steps: Vec<(bool, Vec<&str>)> = vec![
            (true, vec!["add-feature", "a", "work a", "feature/a"]),
            (false, vec!["add-feature", "b", "work b", "feature/b"]),
            (false, vec!["add-feature", "c", "work c", "feature/c"]),
            (true, vec!["set-criteria", "a", "--criterion", "it works"]),
            (true, vec!["add-dependency", "a", "--depends-on", "b"]),
            (true, vec!["bump-now", "a"]),
            (
                false,
                vec!["force-close", "b", "--wontfix", "--reason", "test"],
            ),
            (true, vec!["reopen", "b"]),
            (
                false,
                vec!["add-group", "g", "--name", "G", "--goal", "goal"],
            ),
            (false, vec!["group-add-feature", "g", "a"]),
            (true, vec!["group-remove-feature", "g", "a"]),
            (true, vec!["remove-feature", "c"]),
            (
                false,
                vec![
                    "flake-audit",
                    "open",
                    "store-lock",
                    "--test",
                    FLAKY_TEST,
                    "--package",
                    "forgectl",
                    "--feature",
                    "a",
                    "--candidate",
                    "b",
                    "--outcome",
                    "pass",
                    "--outcome",
                    "fail",
                    "--trunk-outcome",
                    "pass",
                ],
            ),
            (
                false,
                vec!["flake-audit", "grade", "store-lock", "--receipt", &receipt],
            ),
            (
                true,
                vec![
                    "flake-audit",
                    "renew",
                    "store-lock",
                    "--receipt",
                    &receipt,
                    "--expires",
                    "2099-01-01",
                ],
            ),
        ];
        for (named, args) in steps {
            let before = plan.snapshot();
            let o = plan.run(caps, &args);
            if o.status.code() != Some(0) {
                failures.push(format!(
                    "{caps:?} {args:?} exited {:?}: {}",
                    o.status.code(),
                    text(&o)
                ));
                continue;
            }
            if named && plan.snapshot() == before {
                failures.push(format!("{caps:?} {args:?} left the store unchanged"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `show-capabilities` is gone: clap rejects it as an unknown subcommand,
/// and neither `--help` nor the shell's `help` names it.
#[test]
fn show_capabilities_is_an_unknown_subcommand() {
    let plan = Plan::new("show-capabilities");
    let o = plan.run(Caps::Unset, &["show-capabilities"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("unrecognized subcommand"), "{}", text(&o));

    let o = plan.run(Caps::Unset, &["--help"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!text(&o).contains("show-capabilities"), "{}", text(&o));

    let mut child = plan
        .command(Caps::Unset, &["shell"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(b"help\nshow-capabilities\nexit\n").unwrap();
    }
    let o = child.wait_with_output().unwrap();
    let said = text(&o);
    assert!(
        said.contains("Commands:"),
        "the shell printed no help: {said}"
    );
    let help = said
        .split("Commands:")
        .nth(1)
        .and_then(|rest| rest.split("'exit' or 'quit'").next())
        .unwrap_or_default();
    assert!(!help.contains("show-capabilities"), "{said}");
    assert!(
        !said.contains("capability covers"),
        "the shell help still describes a capability: {said}"
    );
}

/// `show-plan` prints no capability footer and no grant markers.
#[test]
fn show_plan_has_no_capability_footer() {
    let plan = Plan::new("show-plan");
    let o = plan.run(Caps::Unset, &["add-feature", "a", "work a", "feature/a"]);
    assert!(o.status.success(), "{}", text(&o));
    for caps in [Caps::Unset, Caps::Set("spec,plan,replan")] {
        let o = plan.run(caps, &["show-plan"]);
        assert!(o.status.success(), "{}", text(&o));
        let stdout = String::from_utf8_lossy(&o.stdout);
        for banned in ["CAPABILITIES", "[yes]", "[NO ]", "[pol]"] {
            assert!(
                !stdout.contains(banned),
                "{caps:?}: show-plan still prints {banned}:\n{stdout}"
            );
        }
    }
}

/// A set, non-empty value changes no exit code and earns exactly one stderr
/// line saying it is ignored. Unset or empty earns no line at all.
#[test]
fn stale_forgectl_caps_prints_one_note_and_changes_nothing() {
    use support::lib_helpers::stale_caps_note;

    assert_eq!(stale_caps_note(None), None);
    assert_eq!(stale_caps_note(Some("")), None);
    assert!(stale_caps_note(Some("gate")).unwrap().contains(NOTE));

    let plan = Plan::new("stale-note");
    let o = plan.run(Caps::Unset, &["add-feature", "a", "work a", "feature/a"]);
    assert!(o.status.success(), "{}", text(&o));

    // One command that succeeds, one that edits the plan, and one that
    // refuses: the code each gives must not depend on the variable.
    let commands: Vec<Vec<&str>> = vec![
        vec!["show-plan"],
        vec!["set-risk", "a", "4"],
        vec!["show-feature", "no-such-feature"],
    ];
    let values = [
        Caps::Unset,
        Caps::Set(""),
        Caps::Set("spec"),
        Caps::Set("all"),
        Caps::Set("gate"),
        Caps::Set("re-plan"),
    ];
    for args in &commands {
        let baseline = plan.run(Caps::Unset, args).status.code();
        for caps in values {
            let o = plan.run(caps, args);
            assert_eq!(
                o.status.code(),
                baseline,
                "{caps:?} changed the exit code of {args:?}: {}",
                text(&o)
            );
            let stderr = String::from_utf8_lossy(&o.stderr);
            let notes = stderr.lines().filter(|l| l.contains(NOTE)).count();
            let expected = match caps {
                Caps::Unset | Caps::Set("") => 0,
                Caps::Set(_) => 1,
            };
            assert_eq!(
                notes, expected,
                "{caps:?} {args:?}: expected {expected} note line(s):\n{stderr}"
            );
        }
    }
}

/// Static guard: the old gate's entry points never come back under `src/`.
#[test]
fn no_capability_gate_code_remains_in_src() {
    let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src");
    let mut files = BTreeMap::new();
    walk(&src, &src, &mut files);
    assert!(!files.is_empty(), "read nothing under {}", src.display());
    let mut hits = Vec::new();
    for (path, bytes) in &files {
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let body = String::from_utf8_lossy(bytes);
        for banned in ["parse_caps", "check_capability", "DEFAULT_CAPS", "ALL_CAPS"] {
            for (n, line) in body.lines().enumerate() {
                if line.contains(banned) {
                    hits.push(format!("src/{}:{}: {}", path.display(), n + 1, banned));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "the capability gate is back:\n{}",
        hits.join("\n")
    );
}
