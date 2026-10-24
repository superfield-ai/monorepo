//! What a failed CI run said, cut down to what the next agent round needs:
//! the failing test names and the first assertion lines under each
//! (`workctl-round-outcomes-honest`).
//!
//! `Feature::ci_output` keeps the first 4000 characters of what CI printed.
//! For a cargo run that is compile and selftest noise, and the failures are at
//! the end, so on 23 October 2026 a plugin-version failure never reached the
//! agent that caused it. The run's own log has every line. It lives under the
//! node's CI log root, named by `Feature::ci_run_id`.

use forge_core::{Database, Feature};
use std::path::{Path, PathBuf};

/// How many failing tests one digest names, and how many assertion lines it
/// keeps under each. A prompt is not a log viewer.
const MAX_TESTS: usize = 10;
const MAX_ASSERTION_LINES: usize = 4;
/// Lines of the log's end kept when no test name was found, such as a failed
/// lint step.
const TAIL_LINES: usize = 15;
const MAX_LINE_CHARS: usize = 300;

/// One failing test and the first lines of what it panicked with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedTest {
    pub name: String,
    pub lines: Vec<String>,
}

/// What a failed run said. `tests` is empty when the output named no failing
/// test, and then `tail` holds the end of the output instead.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CiDigest {
    pub tests: Vec<FailedTest>,
    pub tail: Vec<String>,
}

impl CiDigest {
    pub fn is_empty(&self) -> bool {
        self.tests.is_empty() && self.tail.is_empty()
    }

    /// The digest as prompt lines, indented under a bullet.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if self.tests.is_empty() {
            out.push_str("  No failing test name was found. The output ends:\n");
            for line in &self.tail {
                out.push_str(&format!("    {}\n", line));
            }
            return out;
        }
        out.push_str("  Failing tests:\n");
        for test in &self.tests {
            out.push_str(&format!("  - {}\n", test.name));
            for line in &test.lines {
                out.push_str(&format!("      {}\n", line));
            }
        }
        out
    }
}

fn clip(line: &str) -> String {
    let line = line.trim_end();
    if line.chars().count() > MAX_LINE_CHARS {
        format!("{}…", line.chars().take(MAX_LINE_CHARS).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The name in `test <name> ... FAILED`, libtest's per-test result line.
fn failed_test_name(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("test ")?;
    let name = rest.strip_suffix("... FAILED")?.trim();
    (!name.is_empty() && !name.contains(' ')).then_some(name)
}

/// The name in `---- <name> stdout ----`, where libtest prints a failing
/// test's captured output.
fn section_name(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("---- ")?;
    let name = rest.strip_suffix(" ----")?;
    Some(
        name.strip_suffix(" stdout")
            .or_else(|| name.strip_suffix(" stderr"))
            .unwrap_or(name),
    )
}

/// Read CI output, line by line, for its failing tests.
pub fn digest_lines<I, S>(lines: I) -> CiDigest
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut digest = CiDigest::default();
    let mut tail: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    // The test whose captured output is being read, and whether its panic
    // line has been seen yet: the lines before it are the test's own prints.
    let mut section: Option<(usize, bool)> = None;
    for line in lines {
        let line = line.as_ref();
        if !line.trim().is_empty() {
            tail.push_back(clip(line));
            if tail.len() > TAIL_LINES {
                tail.pop_front();
            }
        }
        if let Some(name) = failed_test_name(line) {
            if !digest.tests.iter().any(|t| t.name == name) && digest.tests.len() < MAX_TESTS {
                digest.tests.push(FailedTest {
                    name: name.to_string(),
                    lines: Vec::new(),
                });
            }
            continue;
        }
        if let Some(name) = section_name(line) {
            section = match digest.tests.iter().position(|t| t.name == name) {
                Some(index) => Some((index, false)),
                None if digest.tests.len() < MAX_TESTS => {
                    digest.tests.push(FailedTest {
                        name: name.to_string(),
                        lines: Vec::new(),
                    });
                    Some((digest.tests.len() - 1, false))
                }
                None => None,
            };
            continue;
        }
        let trimmed = line.trim();
        if trimmed == "failures:" || trimmed.starts_with("test result:") {
            section = None;
            continue;
        }
        let Some((index, seen_panic)) = section.as_mut() else {
            continue;
        };
        if !*seen_panic {
            if trimmed.contains("panicked at") {
                *seen_panic = true;
            } else {
                continue;
            }
        }
        let kept = &mut digest.tests[*index].lines;
        if trimmed.is_empty() || trimmed.starts_with("note: run with `RUST_BACKTRACE") {
            continue;
        }
        if kept.len() < MAX_ASSERTION_LINES {
            kept.push(clip(trimmed));
        }
    }
    if digest.tests.is_empty() {
        digest.tail = tail.into_iter().collect();
    }
    digest
}

/// The output lines of a CI run log: the `line` of every `stdout` and
/// `stderr` event, in order.
pub fn log_lines(path: &Path) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {}", path.display(), e))?;
    Ok(text
        .lines()
        .filter_map(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .filter(|event| {
            matches!(
                event.get("kind").and_then(|k| k.as_str()),
                Some("stdout" | "stderr")
            )
        })
        .filter_map(|event| {
            event
                .get("line")
                .and_then(|l| l.as_str())
                .map(str::to_string)
        })
        .collect())
}

/// The plain-text log of `run_id` under `log_root`, when this node still has
/// it. A compressed log is not read: workctl links no decompressor.
pub fn retained_log(log_root: &Path, run_id: &str) -> Option<PathBuf> {
    forge_ci::capacity::retained_log_file(log_root, run_id)
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
}

/// True when the feature's last CI verdict is a failure: a run that finished
/// red, not one that was interrupted or never ran.
pub fn ci_failed(feature: &Feature) -> bool {
    !feature.ci_checks_green
        && !feature.ci_interrupted
        && (feature.ci_run_id.is_some() || feature.ci_head_sha.is_some())
}

/// The digest of the feature's last failed CI run, from its log when the node
/// still has it and from `ci_output` otherwise, with where it was read from.
pub fn for_feature(db: &Database, feature: &Feature) -> Option<(CiDigest, String)> {
    if !ci_failed(feature) {
        return None;
    }
    let log_root = forge_ci::log::log_root(db.config());
    if let Some(path) = feature
        .ci_run_id
        .as_deref()
        .and_then(|run| retained_log(&log_root, run))
    {
        if let Ok(lines) = log_lines(&path) {
            let digest = digest_lines(&lines);
            if !digest.is_empty() {
                return Some((digest, path.display().to_string()));
            }
        }
    }
    let output = feature.ci_output.as_deref()?;
    let digest = digest_lines(output.lines());
    (!digest.is_empty()).then(|| {
        (
            digest,
            "the recorded CI output (its first 4000 characters)".to_string(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARGO_FAILURE: &str = "\
running 431 tests
test plugin_version_check::other_case ... ok
test plugin_version_check::this_repository_satisfies_the_invariant ... FAILED

failures:

---- plugin_version_check::this_repository_satisfies_the_invariant stdout ----
a line the test printed before it failed

thread 'plugin_version_check::this_repository_satisfies_the_invariant' (102017) panicked at ctl/tests/plugin_version_check.rs:477:5:
this repo's plugin content must match the version it is published under
plugin-version: FAIL — ctl/plugins/forgectl/ changed after its version was set to 0.33.28.

Changed since 9c8744a9:
  ctl/plugins/forgectl/skills/demo-loop/SKILL.md
Bump \"version\" in the same change.
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    plugin_version_check::this_repository_satisfies_the_invariant

test result: FAILED. 430 passed; 1 failed; 0 ignored
";

    #[test]
    fn a_cargo_failure_names_the_test_and_its_first_assertion_lines() {
        let digest = digest_lines(CARGO_FAILURE.lines());
        assert_eq!(digest.tests.len(), 1, "{digest:?}");
        let test = &digest.tests[0];
        assert_eq!(
            test.name,
            "plugin_version_check::this_repository_satisfies_the_invariant"
        );
        assert_eq!(test.lines.len(), MAX_ASSERTION_LINES);
        assert!(test.lines[0].contains("panicked at ctl/tests/plugin_version_check.rs:477:5"));
        assert!(test.lines[1].starts_with("this repo's plugin content must match"));
        assert!(test.lines[2].contains("plugin-version: FAIL"));
        assert!(!test
            .lines
            .iter()
            .any(|l| l.contains("printed before it failed")));
        assert!(digest.tail.is_empty());
        let rendered = digest.render();
        assert!(
            rendered.contains("- plugin_version_check::this_repository_satisfies_the_invariant")
        );
    }

    #[test]
    fn output_with_no_test_name_keeps_its_end() {
        let lines: Vec<String> = (0..40)
            .map(|n| format!("lint line {n}"))
            .chain(["FAIL  docs check".to_string()])
            .collect();
        let digest = digest_lines(&lines);
        assert!(digest.tests.is_empty());
        assert_eq!(digest.tail.len(), TAIL_LINES);
        assert_eq!(digest.tail.last().unwrap(), "FAIL  docs check");
        assert!(digest.render().contains("No failing test name was found"));
    }

    #[test]
    fn a_run_log_is_read_from_its_stdout_and_stderr_events() {
        let root =
            std::env::temp_dir().join(format!("workctl-unit-ci-digest-{}", std::process::id()));
        let day = root.join("2026").join("10").join("23");
        std::fs::create_dir_all(&day).unwrap();
        let run = "20261023T220505Z-feat";
        let mut body = String::from("{\"kind\":\"run_start\",\"run\":\"x\"}\n");
        for line in CARGO_FAILURE.lines() {
            body.push_str(&serde_json::json!({"kind": "stdout", "line": line}).to_string());
            body.push('\n');
        }
        body.push_str("{\"kind\":\"run_end\",\"green\":false}\n");
        std::fs::write(day.join(format!("{run}.jsonl")), body).unwrap();

        let path = retained_log(&root, run).expect("the log is found by its run id");
        let digest = digest_lines(log_lines(&path).unwrap());
        assert_eq!(
            digest.tests[0].name,
            "plugin_version_check::this_repository_satisfies_the_invariant"
        );
        assert!(retained_log(&root, "20261023T000000Z-other").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
