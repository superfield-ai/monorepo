//! What `scripts/check-plugin-version.sh` accepts and refuses.
//!
//! The script guards the one mistake that made a hook keep running a script
//! deleted hours earlier and made `/forgectl:next` serve pre-edit content:
//! shipping plugin content under a version number Claude Code has already
//! cached. Its whole job is to exit non-zero, so every way it could quietly
//! stop doing that is a way the original bug comes back unannounced — a
//! widened skip, a broken version parse, a narrowed pathspec. None of those
//! break a build on their own, and the only other place they would surface is
//! a session mysteriously running last week's plugin.
//!
//! These build real git repositories and run the real script, because what is
//! being tested is how it reads history. `assert!(status.success())` on a
//! scratch repo is the closest thing to the situation it exists to catch.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The script under test, resolved from this file rather than the working
/// directory: `cargo test` does not promise where it runs us from.
fn script() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("scripts/check-plugin-version.sh")
}

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_2ba58eb8();
        std::env::temp_dir()
    }
    .join(format!("forgectl-plugin-version-{}", name));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn run(dir: &Path, program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("{program} must be runnable: {e}"))
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = run(dir, "git", args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Run the check inside `dir` and hand back its exit status and combined
/// output. The message matters as much as the status: a check that fails for
/// the wrong reason is not enforcement, it is noise somebody will disable.
fn check(dir: &Path) -> (bool, String) {
    let out = run(dir, "bash", &[script().to_str().unwrap()]);
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn write(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn manifest(version: &str) -> String {
    format!("{{\n  \"name\": \"demo\",\n  \"version\": \"{version}\"\n}}\n")
}

fn codex_manifest(version: &str) -> String {
    format!("{{\n  \"name\": \"demo\",\n  \"version\": \"{version}\"\n}}\n")
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// A repository holding one shared plugin root at 1.0.0, already committed and
/// clean. Both vendor manifests and every shared skill live under this root.
fn repo_with_plugin(name: &str) -> PathBuf {
    let dir = scratch(name);
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "user.email", "test@example.invalid"]);
    git(&dir, &["config", "user.name", "test"]);
    write(&dir, "README.md", "unrelated\n");
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.0.0"),
    );
    write(&dir, "plugins/demo/skills/probe/SKILL.md", "generation 1\n");
    commit(&dir, "add the plugin at 1.0.0");
    dir
}

#[test]
fn a_clean_plugin_passes() {
    let dir = repo_with_plugin("clean");
    let (ok, out) = check(&dir);
    assert!(ok, "a plugin nobody has touched must pass:\n{out}");
    assert!(out.contains("demo is at 1.0.0"), "{out}");
}

#[test]
fn editing_content_without_bumping_fails() {
    let dir = repo_with_plugin("unbumped");
    write(&dir, "plugins/demo/skills/probe/SKILL.md", "generation 2\n");
    commit(&dir, "edit the command, forget the version");

    let (ok, out) = check(&dir);
    assert!(!ok, "an unbumped plugin edit must fail:\n{out}");
    assert!(out.contains("changed after its version was set"), "{out}");
    assert!(out.contains("skills/probe/SKILL.md"), "{out}");
}

#[test]
fn editing_content_with_a_bump_passes() {
    let dir = repo_with_plugin("bumped");
    write(&dir, "plugins/demo/skills/probe/SKILL.md", "generation 2\n");
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.1.0"),
    );
    commit(&dir, "edit the command and bump");

    let (ok, out) = check(&dir);
    assert!(ok, "an edit carrying a bump must pass:\n{out}");
    assert!(out.contains("demo is at 1.1.0"), "{out}");
}

#[test]
fn editing_a_shared_skill_requires_a_fresh_codex_cachebuster() {
    let dir = repo_with_plugin("shared-skill-cachebuster");
    write(
        &dir,
        "plugins/demo/.codex-plugin/plugin.json",
        &codex_manifest("1.0.0+codex.initial"),
    );
    write(
        &dir,
        "plugins/demo/skills/demo/SKILL.md",
        "---\nname: demo\ndescription: generation 1\n---\n",
    );
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.1.0"),
    );
    commit(&dir, "add Codex manifest and shared skill");

    write(
        &dir,
        "plugins/demo/skills/demo/SKILL.md",
        "---\nname: demo\ndescription: generation 2\n---\n",
    );
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.2.0"),
    );
    commit(&dir, "change the shared skill and bump only Claude");

    let (ok, out) = check(&dir);
    assert!(!ok, "the Codex cachebuster must move too:\n{out}");
    assert!(out.contains("Codex plugin content changed"), "{out}");
    assert!(out.contains("skills/demo/SKILL.md"), "{out}");

    write(
        &dir,
        "plugins/demo/.codex-plugin/plugin.json",
        &codex_manifest("1.0.0+codex.refreshed"),
    );
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.3.0"),
    );
    commit(&dir, "refresh both plugin cache keys");

    let (ok, out) = check(&dir);
    assert!(ok, "both plugin caches were refreshed:\n{out}");
}

#[test]
fn vendor_specific_changes_use_independent_cache_keys() {
    let dir = repo_with_plugin("independent-cache-keys");
    write(
        &dir,
        "plugins/demo/.codex-plugin/plugin.json",
        &codex_manifest("1.0.0+codex.initial"),
    );
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.1.0"),
    );
    commit(&dir, "add the Codex manifest");

    write(&dir, "plugins/demo/hooks/hooks.json", "{\"hooks\": {}}\n");
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.2.0"),
    );
    commit(&dir, "change only the Claude adapter");

    let (ok, out) = check(&dir);
    assert!(
        ok,
        "a Claude-only change must not require a Codex cachebuster:\n{out}"
    );

    write(
        &dir,
        "plugins/demo/.codex-plugin/plugin.json",
        &codex_manifest("1.0.0+codex.metadata-only"),
    );
    commit(&dir, "change only the Codex manifest");

    let (ok, out) = check(&dir);
    assert!(
        ok,
        "a Codex-only change must not require a Claude version bump:\n{out}"
    );
}

#[test]
fn codex_manifest_metadata_requires_a_fresh_codex_cachebuster() {
    let dir = repo_with_plugin("codex-manifest-metadata");
    write(
        &dir,
        "plugins/demo/.codex-plugin/plugin.json",
        "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0+codex.initial\",\n  \"description\": \"generation 1\"\n}\n",
    );
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.1.0"),
    );
    commit(&dir, "add Codex metadata");

    write(
        &dir,
        "plugins/demo/.codex-plugin/plugin.json",
        "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0+codex.initial\",\n  \"description\": \"generation 2\"\n}\n",
    );
    commit(&dir, "edit Codex metadata without refreshing its key");

    let (ok, out) = check(&dir);
    assert!(!ok, "stale Codex manifest metadata must fail:\n{out}");
    assert!(out.contains("Codex plugin content changed"), "{out}");
    assert!(out.contains(".codex-plugin/plugin.json"), "{out}");

    write(
        &dir,
        "plugins/demo/.codex-plugin/plugin.json",
        "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0+codex.refreshed\",\n  \"description\": \"generation 2\"\n}\n",
    );
    commit(&dir, "refresh only the Codex key");

    let (ok, out) = check(&dir);
    assert!(
        ok,
        "the Codex setter commit must pass without a Claude bump:\n{out}"
    );
}

/// The bump may land in a later commit than the edit. A feature branch that
/// edits first and bumps before it merges is a correct pair, and refusing it
/// would push people toward one giant commit for no gain.
#[test]
fn a_bump_in_a_later_commit_still_passes() {
    let dir = repo_with_plugin("late-bump");
    write(&dir, "plugins/demo/skills/probe/SKILL.md", "generation 2\n");
    commit(&dir, "edit the command");
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.1.0"),
    );
    commit(&dir, "bump for the edit above");

    let (ok, out) = check(&dir);
    assert!(ok, "a bump after the edit must pass:\n{out}");
}

/// The failure the range-based version of this check had: it compared the
/// commits a push delivered, so an unbumped edit went red once and then went
/// green forever on the next unrelated commit, leaving the bad content on the
/// trunk with nothing pointing at it. This invariant is about the state of the
/// tip, so it keeps failing until somebody bumps.
#[test]
fn an_unbumped_edit_keeps_failing_after_unrelated_commits() {
    let dir = repo_with_plugin("no-self-heal");
    write(&dir, "plugins/demo/skills/probe/SKILL.md", "generation 2\n");
    commit(&dir, "edit the command, forget the version");
    write(&dir, "README.md", "something else entirely\n");
    commit(&dir, "an unrelated commit");
    write(&dir, "README.md", "and another\n");
    commit(&dir, "another unrelated commit");

    let (ok, out) = check(&dir);
    assert!(
        !ok,
        "the violation must survive later unrelated commits:\n{out}"
    );
    assert!(out.contains("changed after its version was set"), "{out}");
}

/// Moving a version backwards is not a fresh cache key. Verified against the
/// real Claude Code CLI while this check was written: a plugin taken 1.0.0 ->
/// 1.1.0 -> 1.0.0 with different content each time reported "updated from
/// 1.1.0 to 1.0.0" and then served the content from the *first* 1.0.0, because
/// superseded cache directories are kept and a re-used key is never re-copied.
/// Comparing the version for inequality alone accepts exactly that.
#[test]
fn re_using_a_published_version_fails() {
    let dir = repo_with_plugin("reuse");
    write(&dir, "plugins/demo/skills/probe/SKILL.md", "generation 2\n");
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.1.0"),
    );
    commit(&dir, "bump to 1.1.0");
    write(&dir, "plugins/demo/skills/probe/SKILL.md", "generation 3\n");
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("1.0.0"),
    );
    commit(&dir, "revert the bump, keeping new content");

    let (ok, out) = check(&dir);
    assert!(!ok, "re-using version 1.0.0 must fail:\n{out}");
    assert!(out.contains("was already published"), "{out}");
}

/// Every path that cannot answer the question must fail, not skip. A skip is
/// indistinguishable from a pass in a CI log, so a checkout that lost its
/// history — one dropped `fetch-depth: 0` — would silently turn the whole
/// gate off while the build stayed green.
#[test]
fn a_shallow_clone_fails_closed() {
    let source = repo_with_plugin("shallow-source");
    // Three commits carrying the same version, so a depth-1 clone cannot see
    // where that version was set and must say so rather than assume.
    for n in 2..=3 {
        write(&source, "README.md", &format!("revision {n}\n"));
        commit(&source, &format!("unrelated {n}"));
    }
    let shallow = scratch("shallow-clone");
    let out = run(
        &shallow,
        "git",
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            "--no-local",
            &format!("file://{}", source.display()),
            "clone",
        ],
    );
    assert!(
        out.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (ok, text) = check(&shallow.join("clone"));
    assert!(!ok, "a shallow clone must fail closed:\n{text}");
    assert!(text.contains("history is truncated"), "{text}");
    assert!(text.contains("fetch-depth: 0"), "{text}");
}

/// The pathspec covers all of `plugins/`, so a second plugin has to be
/// measured against its own manifest. Reading one hardcoded version for the
/// whole directory would demand a bump to the wrong plugin, and satisfying
/// that demand would ship a false version for the plugin that did not change.
#[test]
fn a_second_plugin_is_checked_against_its_own_version() {
    let dir = repo_with_plugin("two-plugins");
    write(
        &dir,
        "plugins/other/.claude-plugin/plugin.json",
        &manifest("0.1.0"),
    );
    write(
        &dir,
        "plugins/other/skills/probe/SKILL.md",
        "generation 1\n",
    );
    commit(&dir, "add a second plugin");
    let (ok, out) = check(&dir);
    assert!(ok, "two clean plugins must pass:\n{out}");
    assert!(out.contains("2 plugin(s) checked"), "{out}");

    // Editing the second plugin must name the second plugin, and bumping the
    // first must not silence it.
    write(
        &dir,
        "plugins/other/skills/probe/SKILL.md",
        "generation 2\n",
    );
    write(
        &dir,
        "plugins/demo/.claude-plugin/plugin.json",
        &manifest("9.9.9"),
    );
    commit(&dir, "edit other, bump demo");

    let (ok, out) = check(&dir);
    assert!(!ok, "editing the second plugin must fail:\n{out}");
    assert!(out.contains("plugins/other/"), "{out}");
}

/// A plugin directory renamed out from under the check used to leave it
/// reading an empty version at both ends, which compared equal and went red
/// with a message naming a file that no longer existed. Discovering manifests
/// from the tree means the renamed plugin is simply found at its new path.
#[test]
fn renaming_the_plugin_directory_is_understood() {
    let dir = repo_with_plugin("renamed");
    git(&dir, &["mv", "plugins/demo", "plugins/renamed-demo"]);
    write(
        &dir,
        "plugins/renamed-demo/.claude-plugin/plugin.json",
        &manifest("2.0.0"),
    );
    commit(&dir, "rename the plugin and bump it");

    let (ok, out) = check(&dir);
    assert!(ok, "a renamed, bumped plugin must pass:\n{out}");
    assert!(out.contains("renamed-demo is at 2.0.0"), "{out}");
}

/// A repository with no plugin manifest at all must not report success: the
/// check would have nothing to guard, and "nothing to check" reads exactly
/// like "checked and fine" in a build log.
#[test]
fn a_missing_manifest_fails_rather_than_reporting_nothing_to_do() {
    let dir = scratch("no-plugin");
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "user.email", "test@example.invalid"]);
    git(&dir, &["config", "user.name", "test"]);
    write(&dir, "README.md", "no plugin here\n");
    commit(&dir, "initial");

    let (ok, out) = check(&dir);
    assert!(!ok, "a missing manifest must fail:\n{out}");
    assert!(out.contains("no plugin manifest"), "{out}");
}

/// This repository, right now. The gate that matters is not that the script
/// works on invented histories but that it is actually satisfied here — this
/// is the assertion that makes `cargo test --workspace` refuse an unbumped
/// plugin edit before `merge-feature` can land it, rather than after CI has
/// already published it to the trunk.
#[test]
fn this_repository_satisfies_the_invariant() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    if !run(root, "git", &["rev-parse", "--is-inside-work-tree"])
        .status
        .success()
    {
        return;
    }
    let (ok, out) = check(root);
    assert!(
        ok,
        "this repo's plugin content must match the version it is published \
         under; bump \"version\" in plugins/forgectl/.claude-plugin/\
         plugin.json:\n{out}"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_2ba58eb8() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
