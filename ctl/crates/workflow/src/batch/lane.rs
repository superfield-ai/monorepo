//! A `gate-lane` line as batch evidence (`forgectl-landing-accepts-lane-proof`).
//!
//! `docs/technical/ci-strategy.md`, "Landing evidence", fixes the line:
//! `gate-lane <pass|fail> lane=<docs|code> sha=<sha> tree=<tree> time=<time>`.
//! A `lane=code` pass clears any change. A `lane=docs` pass clears only a
//! change that needs no more, and forgectl works that out itself: from the
//! globs of the profile named `docs` and from the lane picker, both read from
//! the trunk commit the batch was composed on, never from the branch. Any
//! doubt needs `code`.

use super::{checkout_at, repo_dir, GateLine};
use crate::package_scope::{put, show, Scratch};
use forge_core::batches::BatchRecord;
use forge_core::Database;

/// The lane picker's path on trunk.
const PICKER: &str = "scripts/ci-scope.sh";

/// How many paths a mismatch names.
const NAMED_PATHS: usize = 5;

/// The longest path list one diff may give. A longer one is doubt: git's
/// answer is capped where it is captured, and a cut list could hide a path.
const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;

/// The last gate line of `text` when it is a `gate-lane` line. `Ok(None)` when
/// it is a `gate-packages` line or there is none. A line that is not exactly
/// the fixed format is refused: a lane proof is all the evidence a landing has.
pub(super) fn last_lane_line(text: &str) -> Result<Option<GateLine>, String> {
    let last = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("gate-packages ") || l.starts_with("gate-lane "));
    let Some(rest) = last.and_then(|l| l.strip_prefix("gate-lane ")) else {
        return Ok(None);
    };
    let malformed = |why: String| format!("malformed `gate-lane` line: {why}");
    let mut words = rest.split_whitespace();
    let verdict = words.next().unwrap_or_default();
    if verdict != "pass" && verdict != "fail" {
        return Err(malformed(format!(
            "it reads {verdict:?}, not `pass` or `fail`"
        )));
    }
    let keys = ["lane", "sha", "tree", "time"];
    let mut values = [None; 4];
    for word in words {
        let (key, value) = word.split_once('=').unwrap_or((word, ""));
        let Some(at) = keys.iter().position(|k| *k == key) else {
            return Err(malformed(format!("{key:?} is no key of it")));
        };
        if values[at].replace(value).is_some() {
            return Err(malformed(format!("it names {key} twice")));
        }
    }
    let [lane, sha, tree, time] = values.map(Option::unwrap_or_default);
    if lane != "docs" && lane != "code" {
        return Err(format!(
            "batch-lane-unknown: the line names lane {lane:?}, not `docs` or `code`"
        ));
    }
    if time.is_empty() {
        return Err(malformed("it names no time".to_string()));
    }
    Ok(Some(GateLine {
        verdict: verdict.to_string(),
        sha: sha.to_string(),
        tree: tree.to_string(),
        packages: Vec::new(),
        not_run: Vec::new(),
        lane: Some(lane.to_string()),
    }))
}

/// Whether a pass of `lane` clears the change of `record`: the paths that
/// differ between its expected trunk and its tip.
pub(super) fn check_lane(db: &Database, record: &BatchRecord, lane: &str) -> Result<(), String> {
    if lane == "code" {
        return Ok(());
    }
    let dir = repo_dir(db);
    let dir = dir.as_deref();
    let trunk = record.expected_trunk.as_str();
    let has_picker = forge_git::run_in(
        "git",
        &["cat-file", "-e", &format!("{trunk}:{PICKER}")],
        dir,
    );
    if !has_picker.exit_ok {
        return Err(format!(
            "batch-lane-no-scope: trunk at {trunk} holds no {PICKER}, so no lane=docs pass can be checked: run the code lane"
        ));
    }
    let mismatch = |why: String| {
        format!(
            "batch-lane-mismatch: the line reads lane=docs, and the change needs lane=code: {why}"
        )
    };
    let changed = changed_paths(dir, trunk, &record.tip_commit).map_err(mismatch)?;
    if changed.is_empty() {
        return Err(mismatch("it changes no path".to_string()));
    }
    let config = show(dir.unwrap_or("."), trunk, ".forgectl.yaml").map_err(mismatch)?;
    let config = forge_core::config::ProjectConfig::parse(&config)
        .map_err(|why| mismatch(format!("trunk's .forgectl.yaml cannot be read: {why}")))?;
    forge_core::ci_profile::docs_profile_covers(&config.ci.profiles, &changed)
        .map_err(|outside| mismatch(named(&outside)))?;
    let Some(checkout) = checkout_at(&record.tip_commit, dir) else {
        return Err(format!(
            "no checkout is at the batch tip {}, so trunk's lane picker cannot be rerun: check out {} and record again",
            record.tip_commit,
            record.branch()
        ));
    };
    run_picker(&checkout, trunk, &changed).map_err(mismatch)
}

/// Every path that differs between `trunk` and `tip`. Both names of a rename
/// count, so code moved to a document's name is still code.
fn changed_paths(dir: Option<&str>, trunk: &str, tip: &str) -> Result<Vec<String>, String> {
    let diff = forge_git::run_in(
        "git",
        &[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            trunk,
            tip,
        ],
        dir,
    );
    if !diff.exit_ok {
        return Err(format!(
            "git diff-tree {trunk} {tip} failed: {}",
            diff.stderr.trim()
        ));
    }
    if diff.stdout.len() > MAX_DIFF_BYTES {
        return Err("it changes too many paths to check".to_string());
    }
    let paths: Vec<String> = diff
        .stdout
        .split_terminator('\0')
        .map(str::to_string)
        .collect();
    // The picker reads one path per line, so a path it cannot be told is doubt.
    match paths
        .iter()
        .find(|p| p.contains(|c: char| c.is_control() || c == char::REPLACEMENT_CHARACTER))
    {
        Some(odd) => Err(format!("{odd:?} is a path the lane picker cannot be given")),
        None => Ok(paths),
    }
}

/// Run trunk's picker on `changed` in `checkout`. `Ok` only when it exits 0
/// and its first line is `lane=docs`. Otherwise the paths its answer names.
fn run_picker(checkout: &str, trunk: &str, changed: &[String]) -> Result<(), String> {
    let scratch = Scratch::new()?;
    let picker = put(&scratch.0, "ci-scope.sh", &show(checkout, trunk, PICKER)?)?;
    let list = put(&scratch.0, "changed", &format!("{}\n", changed.join("\n")))?;
    let answer = forge_git::run_in_env(
        "bash",
        &[&picker, "--changed", &list],
        Some(checkout),
        &[("CI_TRUNK".to_string(), trunk.to_string())],
    );
    if !answer.exit_ok {
        return Err(format!("trunk's {PICKER} failed: {}", answer.stderr.trim()));
    }
    let first = answer.stdout.lines().next().unwrap_or_default();
    if first == "lane=docs" {
        return Ok(());
    }
    let blamed: Vec<String> = changed
        .iter()
        .filter(|path| answer.stdout.contains(path.as_str()))
        .cloned()
        .collect();
    let paths = if blamed.is_empty() { changed } else { &blamed };
    Err(format!(
        "{} (trunk's {PICKER} answers {first:?})",
        named(paths)
    ))
}

/// Up to [`NAMED_PATHS`] of `paths`, and how many more there are.
fn named(paths: &[String]) -> String {
    let shown = paths
        .iter()
        .take(NAMED_PATHS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(NAMED_PATHS) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "gate-lane pass lane=docs sha=a tree=b time=t";

    fn refusal(line: &str) -> String {
        last_lane_line(line).expect_err(line)
    }

    #[test]
    fn the_last_gate_line_decides_which_kind_counts() {
        let line = last_lane_line(&format!("gate-packages fail sha=x\n{LINE}\nnoise\n"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (line.verdict.as_str(), line.sha.as_str(), line.tree.as_str()),
            ("pass", "a", "b")
        );
        assert_eq!(line.lane.as_deref(), Some("docs"));
        assert!(line.packages.is_empty());
        for text in ["", "noise", &format!("{LINE}\ngate-packages pass sha=x\n")] {
            assert_eq!(last_lane_line(text), Ok(None), "{text}");
        }
        // An older good line never stands in for a bad last one.
        refusal(&format!("{LINE}\ngate-lane pass lane=docs sha=a tree=b\n"));
    }

    #[test]
    fn a_line_out_of_the_fixed_format_is_refused() {
        for (from, to, why) in [
            ("pass", "refused", "malformed"),
            ("pass ", "", "malformed"),
            ("time=t", "time=t not_run=x", "malformed"),
            ("time=t", "time=t extra", "malformed"),
            ("time=t", "time=t sha=c", "malformed"),
            ("time=t", "", "malformed"),
            ("lane=docs", "lane=Docs", "batch-lane-unknown"),
            ("lane=docs", "", "batch-lane-unknown"),
        ] {
            let said = refusal(&LINE.replace(from, to));
            assert!(said.contains(why), "{from} -> {to}: {said}");
        }
    }

    #[test]
    fn a_mismatch_names_five_paths_and_counts_the_rest() {
        let paths: Vec<String> = (1..=7).map(|n| format!("p{n}")).collect();
        assert_eq!(named(&paths), "p1, p2, p3, p4, p5 and 2 more");
        assert_eq!(named(&paths[..2]), "p1, p2");
    }
}
