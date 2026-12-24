//! Drift between melt release tags and `melt/CHANGELOG.md`. Every git tag matching `melt/v*` has a `## <tag>` section,
//! and every section names a tag that exists. A missing git or a checkout that cannot list tags fails, never passes.
//!
//! Tag forms (`docs/design/new.md`, Pinning): a release tag is `melt/vX.Y.Z`, where X.Y.Z equals the melt crate version
//! at the tagged commit. The three date tags `melt/v2026.11.03`, `.05` and `.06` are legacy and stay as history. Any
//! other `melt/v*` tag is drift.
//!
//! The pending release: the newest section may name a semver tag that does not exist yet, because the tag is pushed
//! after the section lands. It must name a commit on the trunk whose melt crate version is its X.Y.Z. Once the tag
//! exists it must sit on that commit. A date section, or an older section, with no tag is drift.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The legacy date tags. No new date tag is accepted.
const LEGACY_DATE_TAGS: [&str; 3] = ["melt/v2026.11.03", "melt/v2026.11.05", "melt/v2026.11.06"];

fn melt_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../..")
}

fn git(args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(melt_root())
        .args(args)
        .output()
        .expect("git is required to read melt release tags")
}

fn git_ok(args: &[&str]) -> Result<String, String> {
    let out = git(args);
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Every `melt/v*` tag with the commit it names.
fn tags() -> Vec<(String, String)> {
    let names = git_ok(&["tag", "-l", "melt/v*"]).unwrap();
    names
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|t| {
            let commit = git_ok(&[
                "rev-parse",
                "--verify",
                &format!("refs/tags/{t}^{{commit}}"),
            ])
            .unwrap_or_else(|e| panic!("tag {t}: {e}"));
            (t.to_string(), commit.trim().to_string())
        })
        .collect()
}

/// X.Y.Z of a `melt/vX.Y.Z` tag: three decimal numbers with no leading zero and no suffix. None for any other form.
fn semver_of(tag: &str) -> Option<String> {
    let v = tag.strip_prefix("melt/v")?;
    let parts: Vec<&str> = v.split('.').collect();
    let ok = parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (*p == "0" || !p.starts_with('0'))
        });
    ok.then(|| v.to_string())
}

/// The `## melt/v...` sections of a changelog, newest first: tag name and body.
fn sections(changelog: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in changelog.lines() {
        if let Some(head) = line.strip_prefix("## ") {
            out.push((head.trim().to_string(), String::new()));
        } else if let Some((_, body)) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    out.retain(|(h, _)| h.starts_with("melt/v"));
    out
}

/// The full commit sha a section names on its `- Commit:` line.
fn section_commit(body: &str) -> Option<String> {
    let line = body
        .lines()
        .find_map(|l| l.trim().strip_prefix("- Commit: `"))?;
    let sha: String = line.chars().take_while(|c| *c != '`').collect();
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

/// What the repository says about one commit.
struct CommitFacts {
    /// The melt crate version at the commit.
    melt_version: String,
    /// The commit is an ancestor of origin/main or main.
    on_trunk: bool,
}

/// Every problem between the tag list and the changelog. Empty when they agree. `facts` reads one commit.
fn drift(
    tags: &[(String, String)],
    changelog: &str,
    facts: &dyn Fn(&str) -> Result<CommitFacts, String>,
) -> Vec<String> {
    let secs = sections(changelog);
    let mut problems = Vec::new();
    for (t, _) in tags {
        if !LEGACY_DATE_TAGS.contains(&t.as_str()) && semver_of(t).is_none() {
            problems.push(format!(
                "tag {t} is neither melt/vX.Y.Z nor a legacy date tag"
            ));
        }
        if !secs.iter().any(|(h, _)| h == t) {
            problems.push(format!("tag {t} has no section in melt/CHANGELOG.md"));
        }
    }
    for (i, (h, body)) in secs.iter().enumerate() {
        let tagged = tags.iter().find(|(t, _)| t == h).map(|(_, c)| c.as_str());
        let Some(version) = semver_of(h) else {
            if tagged.is_none() {
                problems.push(format!("section {h} names a tag that does not exist"));
            }
            continue;
        };
        let Some(commit) = section_commit(body) else {
            problems.push(format!("section {h} names no full commit sha"));
            continue;
        };
        match tagged {
            Some(c) if c != commit => problems.push(format!(
                "tag {h} sits on {c}, but its section names {commit}"
            )),
            Some(_) => {}
            // The pending release: only the newest section, only on the trunk.
            None if i != 0 => problems.push(format!(
                "section {h} names a tag that does not exist, and only the newest section may wait for its tag"
            )),
            None => {}
        }
        match facts(&commit) {
            Err(e) => problems.push(format!("section {h}: {e}")),
            Ok(f) => {
                if f.melt_version != version {
                    problems.push(format!(
                        "tag {h} says {version}, but the melt crate version at {commit} is {}",
                        f.melt_version
                    ));
                }
                if tagged.is_none() && !f.on_trunk {
                    problems.push(format!(
                        "section {h} waits for its tag, but {commit} is not on the trunk"
                    ));
                }
            }
        }
    }
    problems
}

/// The value of `version = "..."` in one `[table]` of a Cargo manifest.
fn manifest_version(manifest: &str, table: &str) -> Option<String> {
    let mut inside = false;
    for line in manifest.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            inside = l == table;
        } else if inside {
            if let Some(rest) = l.strip_prefix("version") {
                let rest = rest.trim_start().strip_prefix('=')?.trim();
                return Some(rest.trim_matches('"').to_string());
            }
        }
    }
    None
}

/// The melt crate version at a commit: melt-cli's own `version`, or the workspace version it inherits.
fn melt_version_at(commit: &str) -> Result<String, String> {
    let crate_toml = git_ok(&["show", &format!("{commit}:melt/crates/melt-cli/Cargo.toml")])?;
    if crate_toml
        .lines()
        .any(|l| l.trim() == "version.workspace = true")
    {
        let root = git_ok(&["show", &format!("{commit}:Cargo.toml")])?;
        manifest_version(&root, "[workspace.package]")
            .ok_or_else(|| format!("no [workspace.package] version at {commit}"))
    } else {
        manifest_version(&crate_toml, "[package]")
            .ok_or_else(|| format!("no melt-cli version at {commit}"))
    }
}

fn repo_facts(commit: &str) -> Result<CommitFacts, String> {
    let melt_version = melt_version_at(commit)?;
    let on_trunk = ["origin/main", "main"].iter().any(|trunk| {
        git(&["merge-base", "--is-ancestor", commit, trunk])
            .status
            .success()
    });
    Ok(CommitFacts {
        melt_version,
        on_trunk,
    })
}

fn changelog() -> String {
    std::fs::read_to_string(melt_root().join("CHANGELOG.md")).expect("melt/CHANGELOG.md must exist")
}

#[test]
fn every_melt_tag_has_a_changelog_section_and_every_section_a_tag() {
    let tags = tags();
    assert!(
        !tags.is_empty(),
        "no melt/v* tag is visible; fetch tags before running this test"
    );
    let problems = drift(&tags, &changelog(), &repo_facts);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The first tag was cut by hand without the sandboxed gate. Its section says so.
#[test]
fn the_hand_cut_tag_names_its_advisory_evidence_tier() {
    let secs = sections(&changelog());
    let (_, body) = secs
        .iter()
        .find(|(h, _)| h == "melt/v2026.11.03")
        .expect("melt/CHANGELOG.md has no section for melt/v2026.11.03");
    assert!(body.contains("Evidence tier: advisory"), "{body}");
    assert!(body.contains("hand-cut"), "{body}");
}

/// The first semver release names the commit the owner chose, 13 December 2026, and its advisory tier.
#[test]
fn the_first_semver_release_names_its_commit_and_tier() {
    let secs = sections(&changelog());
    let (_, body) = secs
        .iter()
        .find(|(h, _)| h == "melt/v0.1.0")
        .expect("melt/CHANGELOG.md has no section for melt/v0.1.0");
    assert_eq!(
        section_commit(body).as_deref(),
        Some("a234bfc60de3588b7caff486f3f94583b0959935")
    );
    assert!(body.contains("Evidence tier: advisory"), "{body}");
    assert!(body.contains("since `melt/v2026.11.06`"), "{body}");
}

#[test]
fn semver_tags_are_three_plain_numbers() {
    assert_eq!(semver_of("melt/v0.1.0").as_deref(), Some("0.1.0"));
    assert_eq!(semver_of("melt/v10.20.300").as_deref(), Some("10.20.300"));
    for bad in [
        "melt/v2026.11.03",
        "melt/v0.1",
        "melt/v0.1.0.1",
        "melt/v01.2.3",
        "melt/v0.1.0-rc1",
        "melt/v0..1",
        "v0.1.0",
    ] {
        assert_eq!(semver_of(bad), None, "{bad}");
    }
}

#[test]
fn manifest_version_reads_the_named_table_only() {
    let m =
        "[package]\nname = \"x\"\nversion = \"0.2.0\"\n[workspace.package]\nversion = \"0.9.0\"\n";
    assert_eq!(manifest_version(m, "[package]").as_deref(), Some("0.2.0"));
    assert_eq!(
        manifest_version(m, "[workspace.package]").as_deref(),
        Some("0.9.0")
    );
    assert_eq!(manifest_version(m, "[dependencies]"), None);
}

/// Defeat: a tag with no section, and a section with no tag, are both reported.
#[test]
fn drift_reports_a_missing_section_and_an_unknown_tag() {
    let log = changelog();
    let without = log.replace("## melt/v2026.11.03", "## removed");
    let tags = vec![("melt/v2026.11.03".to_string(), "0".repeat(40))];
    let any = |_: &str| -> Result<CommitFacts, String> {
        Ok(CommitFacts {
            melt_version: "0.1.0".into(),
            on_trunk: true,
        })
    };
    assert!(drift(&tags, &without, &any)
        .iter()
        .any(|p| p.contains("tag melt/v2026.11.03 has no section")));
    assert!(drift(&[], &log, &any)
        .iter()
        .any(|p| p.contains("section melt/v2026.11.03")));
}

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn log_of(sections: &[(&str, &str)]) -> String {
    let mut s = String::from("# Melt changelog\n\n");
    for (tag, commit) in sections {
        s.push_str(&format!(
            "## {tag}\n\n- Commit: `{commit}` (merge: x), on the trunk.\n- Evidence tier: advisory.\n\n"
        ));
    }
    s
}

/// Commit A is on the trunk at melt 0.1.0. Commit B is off the trunk at melt 0.2.0.
fn fake(commit: &str) -> Result<CommitFacts, String> {
    match commit {
        A => Ok(CommitFacts {
            melt_version: "0.1.0".into(),
            on_trunk: true,
        }),
        B => Ok(CommitFacts {
            melt_version: "0.2.0".into(),
            on_trunk: false,
        }),
        other => Err(format!("no commit {other}")),
    }
}

fn t(name: &str, commit: &str) -> (String, String) {
    (name.to_string(), commit.to_string())
}

/// Both forms pass: the legacy date tags and a semver tag whose X.Y.Z is the crate version at its commit.
#[test]
fn legacy_date_tags_and_semver_tags_both_pass() {
    let log = log_of(&[
        ("melt/v0.1.0", A),
        ("melt/v2026.11.06", B),
        ("melt/v2026.11.05", B),
    ]);
    let tags = [
        t("melt/v0.1.0", A),
        t("melt/v2026.11.06", B),
        t("melt/v2026.11.05", B),
    ];
    assert_eq!(drift(&tags, &log, &fake), Vec::<String>::new());
}

/// The pending release: the newest semver section on a trunk commit passes before its tag exists.
#[test]
fn the_newest_semver_section_may_wait_for_its_tag() {
    let log = log_of(&[("melt/v0.1.0", A), ("melt/v2026.11.06", B)]);
    assert_eq!(
        drift(&[t("melt/v2026.11.06", B)], &log, &fake),
        Vec::<String>::new()
    );
}

/// Defeat: a semver tag whose X.Y.Z differs from the melt crate version at its commit fails, tagged or pending.
#[test]
fn a_semver_tag_that_disagrees_with_the_crate_version_fails() {
    let log = log_of(&[("melt/v0.3.0", A)]);
    for tags in [vec![t("melt/v0.3.0", A)], vec![]] {
        let p = drift(&tags, &log, &fake);
        assert!(
            p.iter()
                .any(|p| p.contains("says 0.3.0, but the melt crate version at")
                    && p.ends_with("is 0.1.0")),
            "{p:?}"
        );
    }
}

/// Defeat: the pending allowance does not weaken the check for tags that exist or for older sections.
#[test]
fn the_pending_allowance_stays_narrow() {
    // A tag that exists must sit on the commit its section names.
    let p = drift(
        &[t("melt/v0.1.0", B)],
        &log_of(&[("melt/v0.1.0", A)]),
        &fake,
    );
    assert!(p.iter().any(|p| p.contains("sits on")), "{p:?}");
    // Only the newest section may wait.
    let p = drift(
        &[t("melt/v0.2.0", B)],
        &log_of(&[("melt/v0.2.0", B), ("melt/v0.1.0", A)]),
        &fake,
    );
    assert!(
        p.iter().any(|p| p.contains("only the newest section")),
        "{p:?}"
    );
    // A pending commit must be on the trunk.
    let p = drift(&[], &log_of(&[("melt/v0.2.0", B)]), &fake);
    assert!(p.iter().any(|p| p.contains("is not on the trunk")), "{p:?}");
    // A date section never waits.
    let p = drift(&[], &log_of(&[("melt/v2026.11.06", A)]), &fake);
    assert!(
        p.iter()
            .any(|p| p.contains("names a tag that does not exist")),
        "{p:?}"
    );
    // A semver section must name a full sha.
    let p = drift(&[], "## melt/v0.1.0\n\n- Commit: `a234bfc60`\n", &fake);
    assert!(
        p.iter().any(|p| p.contains("names no full commit sha")),
        "{p:?}"
    );
}

/// Defeat: a new date tag, or any other form, is drift.
#[test]
fn a_tag_of_another_form_fails() {
    let log = log_of(&[("melt/v2099.01.01", A)]);
    let p = drift(&[t("melt/v2099.01.01", A)], &log, &fake);
    assert!(
        p.iter()
            .any(|p| p.contains("neither melt/vX.Y.Z nor a legacy date tag")),
        "{p:?}"
    );
}
