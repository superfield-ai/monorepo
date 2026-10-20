//! `melt doctor`: check that a repository has the process machinery the blueprint asks for (PROCESS-C-003 to C-006,
//! C-020 to C-024, C-028 to C-031). It reads files. It cannot see GitHub, so whether the ruleset is applied and whether
//! each check name has run once (C-022, C-024, C-031) is reported as a reminder, never as a pass.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The nine checks the blueprint names plus the three process checks. Each is a job in its own workflow file.
pub const CHECKS: &[(&str, &str)] = &[
    ("build", "rust-build.yml"),
    ("lint", "rust-lint.yml"),
    ("format", "rust-format.yml"),
    ("unit", "rust-unit.yml"),
    ("integration", "rust-integration.yml"),
    ("e2e", "rust-e2e.yml"),
    ("coverage", "rust-coverage.yml"),
    ("checklist", "pr-checklist.yml"),
    ("depends-on", "pr-depends-on.yml"),
    ("issue-checklist", "pr-issue-checklist.yml"),
    ("conflicts", "pr-conflicts.yml"),
    ("single-issue", "pr-single-issue.yml"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Error,
    Warn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub message: String,
}

struct Out(Vec<Finding>);

impl Out {
    fn error(&mut self, m: impl Into<String>) {
        self.0.push(Finding {
            level: Level::Error,
            message: m.into(),
        });
    }
    fn warn(&mut self, m: impl Into<String>) {
        self.0.push(Finding {
            level: Level::Warn,
            message: m.into(),
        });
    }
}

fn read(root: &Path, rel: &str) -> Option<String> {
    fs::read_to_string(root.join(rel)).ok()
}

fn has_tool(name: &str, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|d| d.join(name).is_file())
}

fn yaml(text: &str) -> Option<Value> {
    serde_saphyr::from_str::<Value>(text).ok()
}

/// Does the `on` block of a workflow name this event?
fn triggers(flow: &Value, event: &str) -> bool {
    match flow.get("on") {
        Some(Value::String(s)) => s == event,
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(event)),
        Some(Value::Object(m)) => m.contains_key(event),
        _ => false,
    }
}

fn check_workflow(root: &Path, check: &str, file: &str, out: &mut Out) {
    let rel = format!(".github/workflows/{file}");
    let Some(text) = read(root, &rel) else {
        out.error(format!("{rel} is missing, so the {check} check cannot run"));
        return;
    };
    let Some(flow) = yaml(&text) else {
        out.error(format!("{rel} is not valid YAML"));
        return;
    };
    match flow.get("jobs").and_then(|j| j.get(check)) {
        None => out.error(format!(
            "{rel} has no job {check:?}, so nothing reports that check name"
        )),
        Some(job) => {
            if job.get("name").and_then(Value::as_str) != Some(check) {
                out.error(format!("{rel}: job {check:?} must set name: {check}, because the ruleset matches on the name"));
            }
        }
    }
    if !triggers(&flow, "pull_request") {
        out.error(format!("{rel} does not run on pull_request"));
    }
    if !triggers(&flow, "merge_group") {
        out.error(format!(
            "{rel} does not run on merge_group, so the merge queue would wait on {check} forever"
        ));
    }
    if text.contains("PLACEHOLDER") {
        out.warn(format!(
            "{rel} is a placeholder. The {check} check passes without testing anything"
        ));
    }
    if check == "conflicts" {
        let cron = flow
            .get("on")
            .and_then(|o| o.get("schedule"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|s| s.get("cron").and_then(Value::as_str) == Some("*/30 * * * *"));
        if !cron {
            out.error(format!("{rel} needs a schedule that runs every 30 minutes"));
        }
    }
}

fn check_ruleset(root: &Path, out: &mut Out) {
    let rel = ".github/ruleset.json";
    let Some(text) = read(root, rel) else {
        out.error(format!("{rel} is missing"));
        return;
    };
    let Ok(rs) = serde_json::from_str::<Value>(&text) else {
        out.error(format!("{rel} is not valid JSON"));
        return;
    };
    if rs
        .get("bypass_actors")
        .and_then(Value::as_array)
        .map(Vec::len)
        != Some(0)
    {
        out.error(format!(
            "{rel}: bypass_actors must be an empty list, so nobody can skip the checks"
        ));
    }
    if rs.get("enforcement").and_then(Value::as_str) != Some("active") {
        out.error(format!("{rel}: enforcement must be active"));
    }
    let targets_default = rs
        .pointer("/conditions/ref_name/include")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("~DEFAULT_BRANCH")));
    if !targets_default {
        out.error(format!("{rel}: it must target ~DEFAULT_BRANCH"));
    }
    let rules = rs
        .get("rules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rule = |t: &str| {
        rules
            .iter()
            .find(|r| r.get("type").and_then(Value::as_str) == Some(t))
    };
    let required: Vec<&str> = rule("required_status_checks")
        .and_then(|r| r.pointer("/parameters/required_status_checks"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("context").and_then(Value::as_str))
        .collect();
    for (check, _) in CHECKS {
        if !required.contains(check) {
            out.error(format!("{rel}: the {check} check is not required"));
        }
    }
    match rule("merge_queue")
        .and_then(|r| r.pointer("/parameters/grouping_strategy"))
        .and_then(Value::as_str)
    {
        Some("HEADGREEN") => {}
        Some(other) => out.error(format!(
            "{rel}: merge queue grouping_strategy is {other}, not HEADGREEN"
        )),
        None => out.error(format!("{rel}: there is no merge_queue rule")),
    }
}

fn check_hooks(root: &Path, out: &mut Out) {
    for rel in [".githooks/pre-commit", ".git/hooks/pre-commit"] {
        let Some(text) = read(root, rel) else {
            continue;
        };
        let lower = text.to_ascii_lowercase();
        for banned in ["next-prompt", "plan.md", "docs/plan", "engineering-plan"] {
            if lower.contains(banned) {
                out.error(format!(
                    "{rel} gates on {banned:?}. Hooks run build, lint, and format only"
                ));
            }
        }
    }
}

fn check_next_prompt(root: &Path, out: &mut Out) {
    let ignored = read(root, ".gitignore").is_some_and(|g| {
        g.lines()
            .any(|l| l.trim() == "next-prompt.md" || l.trim() == "/next-prompt.md")
    });
    if !ignored {
        out.error(".gitignore does not list next-prompt.md, which must never be committed");
    }
    if root.join(".git").exists() {
        match Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["ls-files", "--", "next-prompt.md"])
            .output()
        {
            Ok(o) if o.status.success() => {
                if !o.stdout.is_empty() {
                    out.error("next-prompt.md is tracked by git. Remove it with git rm --cached");
                }
            }
            _ => out.warn("could not ask git whether next-prompt.md is tracked"),
        }
    }
    match read(root, "next-prompt.md") {
        None => out.warn("next-prompt.md does not exist locally. Write the next action there before ending a session"),
        Some(t) if t.trim().is_empty() => out.error("next-prompt.md is empty"),
        Some(_) => {}
    }
}

/// Check a repository at `root`. `path_dirs` are the directories searched for tools.
pub fn check(root: &Path, path_dirs: &[PathBuf]) -> Vec<Finding> {
    let mut out = Out(Vec::new());
    for tool in ["git", "cargo", "docker"] {
        if !has_tool(tool, path_dirs) {
            out.error(format!("{tool} is not on the PATH"));
        }
    }
    for (check, file) in CHECKS {
        check_workflow(root, check, file, &mut out);
    }
    let rel = ".github/workflows/merge-queue.yml";
    match read(root, rel).as_deref().and_then(yaml) {
        Some(f) if triggers(&f, "merge_group") => {}
        Some(_) => out.error(format!("{rel} does not run on merge_group")),
        None => out.error(format!("{rel} is missing or not valid YAML")),
    }
    check_ruleset(root, &mut out);
    match read(root, ".github/PULL_REQUEST_TEMPLATE.md") {
        None => out.error(".github/PULL_REQUEST_TEMPLATE.md is missing"),
        Some(t) => {
            if !t.contains("Depends-on") {
                out.error("the pull request template does not explain the Depends-on line");
            }
            if !t.contains("- [ ]") {
                out.error("the pull request template has no task list");
            }
        }
    }
    check_hooks(root, &mut out);
    check_next_prompt(root, &mut out);
    out.warn("this cannot see GitHub: confirm the ruleset is applied and every check name has run once (PROCESS-C-022, C-024, C-031)");
    out.0
}

pub fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("melt-doctor-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// A fake bin directory holding empty files named like the tools.
    fn fake_bin(root: &Path) -> Vec<PathBuf> {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for t in ["git", "cargo", "docker"] {
            fs::write(bin.join(t), "").unwrap();
        }
        vec![bin]
    }

    fn app(tag: &str) -> (PathBuf, Vec<PathBuf>) {
        let root = scratch(tag).join("demo");
        crate::new::generate(&root, "demo", &crate::new::MeltSource::default()).unwrap();
        fs::write(root.join("next-prompt.md"), "Do the next thing.\n").unwrap();
        let bin = fake_bin(&root);
        (root, bin)
    }

    fn errors(f: &[Finding]) -> Vec<String> {
        f.iter()
            .filter(|x| x.level == Level::Error)
            .map(|x| x.message.clone())
            .collect()
    }

    fn cleanup(root: &Path) {
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn a_new_app_passes_with_only_the_expected_warnings() {
        let (root, bin) = app("clean");
        let found = check(&root, &bin);
        assert_eq!(errors(&found), Vec::<String>::new());
        let warns: Vec<&str> = found
            .iter()
            .filter(|f| f.level == Level::Warn)
            .map(|f| f.message.as_str())
            .collect();
        assert!(
            warns
                .iter()
                .any(|w| w.contains("rust-e2e.yml is a placeholder")),
            "{warns:?}"
        );
        assert!(warns
            .iter()
            .any(|w| w.contains("rust-coverage.yml is a placeholder")));
        assert!(warns.iter().any(|w| w.contains("cannot see GitHub")));
        assert_eq!(warns.len(), 3, "{warns:?}");
        cleanup(&root);
    }

    fn breaks(tag: &str, edit: impl Fn(&Path), want: &str) {
        let (root, bin) = app(tag);
        edit(&root);
        let e = errors(&check(&root, &bin));
        assert!(
            e.iter().any(|m| m.contains(want)),
            "wanted {want:?} in {e:?}"
        );
        assert_eq!(e.len(), 1, "one defect gives one error: {e:?}");
        cleanup(&root);
    }

    fn rewrite(root: &Path, rel: &str, from: &str, to: &str) {
        let text = fs::read_to_string(root.join(rel)).unwrap();
        assert!(text.contains(from), "{rel} has no {from:?}");
        fs::write(root.join(rel), text.replacen(from, to, 1)).unwrap();
    }

    #[test]
    fn each_defect_is_reported_once_and_by_name() {
        breaks(
            "nofile",
            |r| fs::remove_file(r.join(".github/workflows/rust-unit.yml")).unwrap(),
            "rust-unit.yml is missing",
        );
        breaks(
            "badyaml",
            |r| fs::write(r.join(".github/workflows/rust-unit.yml"), "a: [unclosed").unwrap(),
            "not valid YAML",
        );
        breaks(
            "jobname",
            |r| {
                rewrite(
                    r,
                    ".github/workflows/rust-lint.yml",
                    "    name: lint\n",
                    "    name: clippy\n",
                )
            },
            "must set name: lint",
        );
        breaks(
            "nojob",
            |r| {
                rewrite(
                    r,
                    ".github/workflows/rust-lint.yml",
                    "  lint:\n",
                    "  other:\n",
                )
            },
            "no job \"lint\"",
        );
        breaks(
            "notpr",
            |r| {
                rewrite(
                    r,
                    ".github/workflows/rust-build.yml",
                    "  pull_request:\n",
                    "  workflow_dispatch:\n",
                )
            },
            "does not run on pull_request",
        );
        breaks(
            "nomq",
            |r| {
                rewrite(
                    r,
                    ".github/workflows/rust-build.yml",
                    "  merge_group:\n",
                    "  workflow_dispatch:\n",
                )
            },
            "merge_group",
        );
        breaks(
            "nocron",
            |r| {
                rewrite(
                    r,
                    ".github/workflows/pr-conflicts.yml",
                    "*/30 * * * *",
                    "0 * * * *",
                )
            },
            "every 30 minutes",
        );
        breaks(
            "mqflow",
            |r| fs::remove_file(r.join(".github/workflows/merge-queue.yml")).unwrap(),
            "merge-queue.yml is missing",
        );
        breaks(
            "bypass",
            |r| {
                rewrite(
                    r,
                    ".github/ruleset.json",
                    "\"bypass_actors\": []",
                    "\"bypass_actors\": [{\"actor_id\": 1}]",
                )
            },
            "bypass_actors",
        );
        breaks(
            "inactive",
            |r| rewrite(r, ".github/ruleset.json", "\"active\"", "\"evaluate\""),
            "enforcement",
        );
        breaks(
            "branch",
            |r| rewrite(r, ".github/ruleset.json", "~DEFAULT_BRANCH", "main"),
            "~DEFAULT_BRANCH",
        );
        breaks(
            "dropcheck",
            |r| rewrite(r, ".github/ruleset.json", "\"coverage\"", "\"other\""),
            "coverage check is not required",
        );
        breaks(
            "grouping",
            |r| rewrite(r, ".github/ruleset.json", "HEADGREEN", "ALLGREEN"),
            "not HEADGREEN",
        );
        breaks(
            "noqueue",
            |r| {
                let path = r.join(".github/ruleset.json");
                let mut v: Value =
                    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
                v["rules"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|x| x["type"] != "merge_queue");
                fs::write(path, v.to_string()).unwrap();
            },
            "no merge_queue rule",
        );
        breaks(
            "queueflow",
            |r| {
                rewrite(
                    r,
                    ".github/workflows/merge-queue.yml",
                    "  merge_group:\n",
                    "  push:\n",
                )
            },
            "merge-queue.yml does not run on merge_group",
        );
        breaks(
            "badjson",
            |r| fs::write(r.join(".github/ruleset.json"), "{").unwrap(),
            "not valid JSON",
        );
        breaks(
            "notemplate",
            |r| fs::remove_file(r.join(".github/PULL_REQUEST_TEMPLATE.md")).unwrap(),
            "PULL_REQUEST_TEMPLATE.md is missing",
        );
        breaks(
            "nodeps",
            |r| {
                fs::write(
                    r.join(".github/PULL_REQUEST_TEMPLATE.md"),
                    "## Summary\n- [ ] done\n",
                )
                .unwrap()
            },
            "Depends-on",
        );
        breaks(
            "notasks",
            |r| {
                fs::write(
                    r.join(".github/PULL_REQUEST_TEMPLATE.md"),
                    "Depends-on: #1\n",
                )
                .unwrap()
            },
            "task list",
        );
        breaks(
            "ignore",
            |r| fs::write(r.join(".gitignore"), "/target\n").unwrap(),
            ".gitignore does not list next-prompt.md",
        );
        breaks(
            "emptyprompt",
            |r| fs::write(r.join("next-prompt.md"), "  \n").unwrap(),
            "next-prompt.md is empty",
        );
    }

    #[test]
    fn hooks_that_gate_on_planning_files_are_refused() {
        for (tag, banned) in [
            ("h1", "next-prompt"),
            ("h2", "docs/plan"),
            ("h3", "PLAN.md"),
            ("h4", "engineering-plan"),
        ] {
            breaks(
                tag,
                |r| {
                    fs::create_dir_all(r.join(".githooks")).unwrap();
                    fs::write(
                        r.join(".githooks/pre-commit"),
                        format!("#!/bin/sh\ngrep -q x {banned}\n"),
                    )
                    .unwrap();
                },
                "gates on",
            );
        }
        // A hook that runs quality checks only is fine.
        let (root, bin) = app("hookok");
        fs::create_dir_all(root.join(".githooks")).unwrap();
        fs::write(
            root.join(".githooks/pre-commit"),
            "#!/bin/sh\ncargo fmt --check\ncargo clippy\n",
        )
        .unwrap();
        assert_eq!(errors(&check(&root, &bin)), Vec::<String>::new());
        cleanup(&root);
    }

    #[test]
    fn missing_tools_are_named() {
        let (root, _) = app("tools");
        let none: Vec<PathBuf> = vec![root.join("empty")];
        let e = errors(&check(&root, &none));
        for t in ["git", "cargo", "docker"] {
            assert!(
                e.iter()
                    .any(|m| m.contains(&format!("{t} is not on the PATH"))),
                "{e:?}"
            );
        }
        assert_eq!(e.len(), 3);
        cleanup(&root);
    }

    #[test]
    fn a_tracked_next_prompt_is_an_error_and_an_untracked_one_is_not() {
        let (root, bin) = app("tracked");
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        assert_eq!(
            errors(&check(&root, &bin)),
            Vec::<String>::new(),
            "untracked is fine"
        );
        git(&["add", "-f", "next-prompt.md"]);
        let e = errors(&check(&root, &bin));
        assert!(e.iter().any(|m| m.contains("tracked by git")), "{e:?}");
        cleanup(&root);
    }

    #[test]
    fn a_missing_next_prompt_only_warns() {
        let (root, bin) = app("noprompt");
        fs::remove_file(root.join("next-prompt.md")).unwrap();
        let found = check(&root, &bin);
        assert_eq!(errors(&found), Vec::<String>::new());
        assert!(
            found
                .iter()
                .any(|f| f.level == Level::Warn
                    && f.message.contains("next-prompt.md does not exist"))
        );
        cleanup(&root);
    }

    #[test]
    fn the_trigger_reader_accepts_every_yaml_shape_for_on() {
        let f = |s: &str| yaml(s).unwrap();
        assert!(triggers(&f("on: pull_request\n"), "pull_request"));
        assert!(triggers(&f("on: [push, pull_request]\n"), "pull_request"));
        assert!(triggers(
            &f("on:\n  pull_request:\n    types: [opened]\n"),
            "pull_request"
        ));
        assert!(!triggers(&f("on: push\n"), "pull_request"));
        assert!(!triggers(&f("name: x\n"), "pull_request"));
    }
}
