//! CI profiles (`ci-docs-only-profile`): an ordered list of lighter CI
//! commands, each gated on *every* changed path of the candidate falling
//! under its `when_only` globs. The first profile that covers the whole diff
//! runs instead of `ci.command`; a diff that no profile covers — a mixed
//! change, an empty diff, a repository with no profiles — runs the full
//! command exactly as before.
//!
//! This is a forgectl CI-config concept, not a flow trigger: the flow parser
//! rejects event/path filters on purpose (`forge_flow::parse_triggers`), and
//! which profile ran is recorded on the CI result as a fact
//! (`crate::plan::results::StepResultFile::profile`), never inferred later.
//! Like `ci.groups`, the list is read from `.forgectl.yaml` at the trunk ref,
//! so a candidate cannot lighten its own gate by editing the file it ships.

use serde::{Deserialize, Serialize};

/// One `ci.profiles` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiProfile {
    /// Recorded on the CI result and shown by `show-feature` and
    /// `check-merge-ready`.
    pub name: String,
    /// Globs (`crate::ownership::glob_covers`) every changed path must match.
    /// Empty for a triggered profile, which runs by `schedule` or `on_tag`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub when_only: Vec<String>,
    /// The command that replaces `ci.command` when the profile applies. It
    /// still has to write the `FORGECTL_CI_REPORT` file with a nonzero
    /// executed count, or the zero-tests merge rule refuses the result.
    pub command: String,
    /// A clock schedule that starts this profile without a person:
    /// `every <N>m` or `daily HH:MM` ([`crate::ci_trigger::Schedule`]). A
    /// scheduled profile is never chosen for a diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// A release tag glob ([`crate::ci_trigger::tag_matches`]) that starts
    /// this profile when a matching tag is pushed. A tagged profile is never
    /// chosen for a diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_tag: Option<String>,
    /// Names of flowd `secret_grants` a triggered run is handed. Names only:
    /// the value comes from flowd's secrets file, is mounted read-only under
    /// `/run/secrets`, and is scrubbed from the recorded log. A diff profile
    /// has no secrets, so setting this without a trigger is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Capabilities a triggered run asks flowd for (`network`, ...), granted
    /// or refused by flowd's `capability_grants` like any other step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

impl CiProfile {
    /// Whether this profile starts by a clock or a tag rather than by a diff.
    pub fn is_triggered(&self) -> bool {
        self.schedule.is_some() || self.on_tag.is_some()
    }
}

/// Refuse a profile whose trigger cannot run, naming the profile and the
/// part that is wrong. A trigger and `when_only` are two answers to "when does
/// this run", so they cannot both be set.
pub fn validate_triggers(profile: &CiProfile, file: &str) -> Result<(), String> {
    let name = &profile.name;
    if let Some(spec) = &profile.schedule {
        crate::ci_trigger::Schedule::parse(spec)
            .map_err(|why| format!("{file} ci.profiles '{name}': {why}"))?;
    }
    if let Some(pattern) = &profile.on_tag {
        if pattern.trim().is_empty() || pattern.chars().any(char::is_whitespace) {
            return Err(format!(
                "{file} ci.profiles '{name}': on_tag {pattern:?} must be a tag glob with no spaces"
            ));
        }
    }
    if !profile.is_triggered() && (!profile.secrets.is_empty() || !profile.capabilities.is_empty())
    {
        return Err(format!(
            "{file} ci.profiles '{name}' sets 'secrets' or 'capabilities' without 'schedule' or \
             'on_tag'. Only a triggered profile runs inside flowd with its own grants."
        ));
    }
    if profile.is_triggered() && !profile.when_only.is_empty() {
        return Err(format!(
            "{file} ci.profiles '{name}' sets 'when_only' with 'schedule' or 'on_tag'. \
             A profile runs by a diff or by a trigger, not both: remove one of them."
        ));
    }
    Ok(())
}

/// The first profile whose `when_only` covers every changed path, or `None`
/// for the full command: no profiles, an empty diff, or a diff touching
/// anything outside every profile.
pub fn select_ci_profile<'a>(
    profiles: &'a [CiProfile],
    changed: &[String],
) -> Option<&'a CiProfile> {
    if changed.is_empty() {
        return None;
    }
    profiles.iter().find(|p| {
        !p.is_triggered()
            && !p.when_only.is_empty()
            && changed.iter().all(|path| {
                p.when_only
                    .iter()
                    .any(|glob| crate::ownership::glob_covers(glob, path))
            })
    })
}

/// The profile whose paths count as no code (`ci-green-survives-docs-only-trunk-merge`):
/// the `ci.profiles` entry with this name. A trunk merge that changes only
/// its paths keeps an earlier green, and runs only this profile on the
/// merged head. The `ctl` and `blueprint` lanes are code: a trunk delta
/// [`select_ci_profile`] gives to either of them is not carried.
pub const NO_CODE_PROFILE: &str = "docs";

/// One commit on the first-parent line from a branch head back to the sha
/// of its green CI verdict, as git describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanCommit {
    pub sha: String,
    /// In git's order: the first parent is the branch's own line.
    pub parents: Vec<String>,
    /// Whether the second parent is on trunk.
    pub merges_trunk: bool,
    /// Whether git's own merge of the two parents, with no help, gives this
    /// commit's tree exactly. A resolved conflict or an edit inside the
    /// merge commit makes it false.
    pub clean: bool,
}

/// Whether the green verdict at `green` still covers the code at the branch
/// head (`ci-green-survives-docs-only-trunk-merge`, owner decision of 24
/// October 2026: a trunk change that touches no code does not void a green
/// run).
///
/// `span` is the first-parent line from the head back to `green`, newest
/// first, `green` itself excluded. `changed` is every path whose content
/// differs between `green` and the head. The verdict carries only when every
/// commit in the span is a clean merge of trunk and [`select_ci_profile`]
/// gives the whole delta to [`NO_CODE_PROFILE`]. `Ok` is that profile, which
/// is what runs on the merged head. `Err` says why a new full run is needed.
pub fn carried_green_profile<'a>(
    green: &str,
    span: &[SpanCommit],
    changed: &[String],
    profiles: &'a [CiProfile],
) -> Result<&'a CiProfile, String> {
    clean_trunk_merges(green, span)?;
    no_code_profile(changed, profiles)
}

/// Whether every commit of `span` is a clean merge of trunk on the
/// first-parent line above `green`: the precondition the docs-only carry and
/// the per-check carry (`ci-per-check-evidence-carry-forward`) share. `Err`
/// names the first commit that breaks it, or why the line is not one.
pub fn clean_trunk_merges(green: &str, span: &[SpanCommit]) -> Result<(), String> {
    let Some(last) = span.last() else {
        return Err(format!("the branch head is {green} itself"));
    };
    for pair in span.windows(2) {
        if pair[0].parents.first() != Some(&pair[1].sha) {
            return Err(format!(
                "{} is not on the first-parent line above {}",
                pair[1].sha, pair[0].sha
            ));
        }
    }
    if last.parents.first().map(String::as_str) != Some(green) {
        return Err(format!("{green} is not on the branch's first-parent line"));
    }
    for commit in span {
        if commit.parents.len() != 2 {
            return Err(format!("{} is not a merge of trunk", commit.sha));
        }
        if !commit.merges_trunk {
            return Err(format!("{} merges a branch that is not trunk", commit.sha));
        }
        if !commit.clean {
            return Err(format!(
                "{} is not a clean merge: its tree differs from git's own merge of its parents",
                commit.sha
            ));
        }
    }
    Ok(())
}

/// The [`NO_CODE_PROFILE`] entry when it is the profile [`select_ci_profile`]
/// gives the whole of `changed`, so that none of it counts as code. An empty
/// `changed` means the tree is the one tested, which is no code either. `Err`
/// names the paths that are code.
pub fn no_code_profile<'a>(
    changed: &[String],
    profiles: &'a [CiProfile],
) -> Result<&'a CiProfile, String> {
    let Some(docs) = profiles
        .iter()
        .find(|p| p.name == NO_CODE_PROFILE && !p.is_triggered())
    else {
        return Err(format!("no ci profile is named '{NO_CODE_PROFILE}'"));
    };
    if changed.is_empty() {
        return Ok(docs);
    }
    match select_ci_profile(profiles, changed) {
        Some(p) if p.name == NO_CODE_PROFILE => Ok(p),
        Some(p) => Err(format!(
            "trunk changed paths of the '{}' profile, which count as code",
            p.name
        )),
        None => {
            let code: Vec<&str> = changed
                .iter()
                .filter(|path| {
                    !docs
                        .when_only
                        .iter()
                        .any(|glob| crate::ownership::glob_covers(glob, path))
                })
                .map(String::as_str)
                .collect();
            Err(format!(
                "trunk changed paths outside the '{NO_CODE_PROFILE}' profile: {}",
                code.join(", ")
            ))
        }
    }
}

/// Whether every path of `changed` matches the globs of the profile named
/// [`NO_CODE_PROFILE`] (`forgectl-landing-accepts-lane-proof`). It looks the
/// profile up by name, never by first match: an earlier profile that covers
/// the same documents does not make them code here. `Err` is the paths that do
/// not match: all of them when no such profile exists, and none for an empty
/// `changed`, which is no docs change either.
pub fn docs_profile_covers(profiles: &[CiProfile], changed: &[String]) -> Result<(), Vec<String>> {
    let globs = profiles
        .iter()
        .find(|p| p.name == NO_CODE_PROFILE && !p.is_triggered())
        .map_or(&[][..], |p| &p.when_only);
    let outside: Vec<String> = changed
        .iter()
        .filter(|path| {
            !globs
                .iter()
                .any(|glob| crate::ownership::glob_covers(glob, path))
        })
        .cloned()
        .collect();
    if changed.is_empty() || !outside.is_empty() {
        return Err(outside);
    }
    Ok(())
}

/// The line `show-feature` and `merge-feature` print for a carried green
/// (`ci-green-survives-docs-only-trunk-merge`): which run covers the code and
/// which covers the merged head. `None` when one run covers both.
pub fn carried_green_line(f: &crate::Feature) -> Option<String> {
    let code = f.ci_code_sha.as_deref()?;
    let head = f.ci_head_sha.as_deref().unwrap_or("none");
    if head == code {
        return Some(format!(
            "code covered by the green run at {code}; the merged head still needs its \
             {NO_CODE_PROFILE} run (docs-ci-needed)"
        ));
    }
    Some(format!(
        "code covered by the green run at {code}; merged head covered by the {NO_CODE_PROFILE} \
         run at {head}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docs() -> CiProfile {
        CiProfile {
            name: "docs".into(),
            when_only: vec!["docs/**".into()],
            command: "light".into(),
            schedule: None,
            on_tag: None,
            secrets: vec![],
            capabilities: vec![],
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_all_docs_diff_selects_the_docs_profile() {
        let profiles = vec![docs()];
        let changed = strings(&["docs/technical/daemon.md", "docs/README.md"]);
        assert_eq!(
            select_ci_profile(&profiles, &changed).map(|p| p.name.as_str()),
            Some("docs")
        );
    }

    #[test]
    fn the_docs_profile_is_found_by_name_and_names_the_paths_outside_it() {
        let first = CiProfile {
            name: "ctl".into(),
            when_only: vec!["**".into()],
            ..docs()
        };
        let profiles = vec![first.clone(), docs()];
        let docs_only = strings(&["docs/a.md", "docs/b/c.md"]);
        assert_eq!(docs_profile_covers(&profiles, &docs_only), Ok(()));
        let mixed = strings(&["docs/a.md", "src/lib.rs"]);
        assert_eq!(
            docs_profile_covers(&profiles, &mixed),
            Err(strings(&["src/lib.rs"]))
        );
        assert_eq!(docs_profile_covers(&profiles, &[]), Err(vec![]));
        assert_eq!(
            docs_profile_covers(&[first], &docs_only),
            Err(docs_only.clone())
        );
    }

    #[test]
    fn a_mixed_diff_runs_the_full_command() {
        let profiles = vec![docs()];
        let changed = strings(&["docs/README.md", "crates/core/src/lib.rs"]);
        assert!(select_ci_profile(&profiles, &changed).is_none());
    }

    #[test]
    fn an_empty_diff_and_no_profiles_both_run_the_full_command() {
        assert!(select_ci_profile(&[docs()], &[]).is_none());
        assert!(select_ci_profile(&[], &strings(&["docs/a.md"])).is_none());
        let empty_globs = CiProfile {
            when_only: vec![],
            ..docs()
        };
        assert!(
            select_ci_profile(&[empty_globs], &strings(&["docs/a.md"])).is_none(),
            "a profile with no globs covers nothing"
        );
    }

    #[test]
    fn profiles_parse_from_the_project_file_and_absent_means_none() {
        let with = crate::config::ProjectConfig::parse(
            "ci:\n  command: full\n  profiles:\n    - name: docs\n      when_only: ['docs/**']\n      command: light\n",
        )
        .unwrap();
        assert_eq!(with.ci.profiles, vec![docs_named("docs", "light")]);
        let without = crate::config::ProjectConfig::parse("ci:\n  command: full\n").unwrap();
        assert!(without.ci.profiles.is_empty());
        assert_eq!(without.ci.command, "full");
        let unknown = crate::config::ProjectConfig::parse(
            "ci:\n  command: full\n  profiles:\n    - name: docs\n      paths: ['docs/**']\n      command: light\n",
        );
        assert!(unknown.is_err(), "a misspelt key is refused, not ignored");
    }

    fn docs_named(name: &str, command: &str) -> CiProfile {
        CiProfile {
            name: name.into(),
            when_only: vec!["docs/**".into()],
            command: command.into(),
            schedule: None,
            on_tag: None,
            secrets: vec![],
            capabilities: vec![],
        }
    }

    #[test]
    fn the_first_covering_profile_wins_in_list_order() {
        let narrow = CiProfile {
            name: "readme".into(),
            when_only: vec!["docs/README.md".into()],
            command: "readme".into(),
            schedule: None,
            on_tag: None,
            secrets: vec![],
            capabilities: vec![],
        };
        let profiles = vec![narrow, docs()];
        let only_readme = strings(&["docs/README.md"]);
        assert_eq!(
            select_ci_profile(&profiles, &only_readme).unwrap().name,
            "readme"
        );
        let other_doc = strings(&["docs/plan/x.md"]);
        assert_eq!(
            select_ci_profile(&profiles, &other_doc).unwrap().name,
            "docs"
        );
    }

    fn nightly(schedule: Option<&str>, on_tag: Option<&str>) -> CiProfile {
        CiProfile {
            name: "nightly".into(),
            when_only: vec![],
            command: "evals".into(),
            schedule: schedule.map(Into::into),
            on_tag: on_tag.map(Into::into),
            secrets: vec![],
            capabilities: vec![],
        }
    }

    #[test]
    fn a_triggered_profile_is_never_chosen_for_a_diff() {
        let mut tagged = docs_named("release", "publish");
        tagged.on_tag = Some("v*".into());
        let mut scheduled = docs_named("evals", "evals");
        scheduled.when_only = vec![];
        scheduled.schedule = Some("daily 02:00".into());
        let changed = strings(&["docs/README.md"]);
        assert!(select_ci_profile(&[tagged.clone(), scheduled.clone()], &changed).is_none());
        assert!(tagged.is_triggered() && scheduled.is_triggered());
        assert!(!docs().is_triggered());
    }

    #[test]
    fn a_valid_trigger_is_accepted_and_a_bad_one_is_refused_by_name() {
        assert!(validate_triggers(&nightly(Some("every 1m"), None), "f").is_ok());
        assert!(validate_triggers(&nightly(None, Some("v*")), "f").is_ok());
        let bad_schedule = validate_triggers(&nightly(Some("daily 24:00"), None), "f").unwrap_err();
        assert!(
            bad_schedule.contains("nightly") && bad_schedule.contains("daily 24:00"),
            "{bad_schedule}"
        );
        let bad_tag = validate_triggers(&nightly(None, Some("v 1")), "f").unwrap_err();
        assert!(
            bad_tag.contains("nightly") && bad_tag.contains("no spaces"),
            "{bad_tag}"
        );
    }

    #[test]
    fn a_trigger_with_when_only_is_refused() {
        let mut both = nightly(Some("daily 02:00"), None);
        both.when_only = vec!["docs/**".into()];
        let err = validate_triggers(&both, "f").unwrap_err();
        assert!(err.contains("remove one of them"), "{err}");
    }

    #[test]
    fn secrets_are_refused_on_a_diff_profile_and_accepted_on_a_triggered_one() {
        let mut diff = docs();
        diff.secrets = vec!["EVAL_KEY".into()];
        let err = validate_triggers(&diff, "f").unwrap_err();
        assert!(err.contains("'secrets'"), "{err}");
        let mut nightly = nightly(Some("daily 02:00"), None);
        nightly.secrets = vec!["EVAL_KEY".into()];
        assert!(validate_triggers(&nightly, "f").is_ok());
    }

    #[test]
    fn a_schedule_and_tag_parse_from_the_project_file() {
        let with = crate::config::ProjectConfig::parse(
            "ci:\n  command: full\n  profiles:\n    - name: nightly\n      schedule: 'daily 02:00'\n      command: evals\n    - name: release\n      on_tag: 'v*'\n      command: publish\n",
        )
        .unwrap();
        assert_eq!(with.ci.profiles[0].schedule.as_deref(), Some("daily 02:00"));
        assert_eq!(with.ci.profiles[1].on_tag.as_deref(), Some("v*"));
        let bad = crate::config::ProjectConfig::parse(
            "ci:\n  command: full\n  profiles:\n    - name: nightly\n      schedule: 'weekly 02:00'\n      command: evals\n",
        );
        assert!(bad.unwrap_err().contains("weekly 02:00"));
    }

    #[test]
    fn the_no_code_rule_names_the_paths_that_are_code() {
        let profiles = vec![docs()];
        assert_eq!(
            no_code_profile(&strings(&["docs/a.md"]), &profiles)
                .unwrap()
                .name,
            "docs"
        );
        assert_eq!(no_code_profile(&[], &profiles).unwrap().name, "docs");
        let err = no_code_profile(&strings(&["docs/a.md", "src/x.rs"]), &profiles).unwrap_err();
        assert!(
            err.contains("src/x.rs") && !err.contains("docs/a.md"),
            "{err}"
        );
        let err =
            no_code_profile(&strings(&["docs/a.md"]), &[docs_named("light", "x")]).unwrap_err();
        assert!(err.contains("no ci profile is named 'docs'"), "{err}");
    }

    #[test]
    fn the_carried_green_line_names_both_runs() {
        let mut f = crate::Feature::archived_stub("a", 0);
        assert_eq!(carried_green_line(&f), None);
        f.ci_code_sha = Some("full".into());
        f.ci_head_sha = Some("full".into());
        assert!(carried_green_line(&f).unwrap().contains("docs-ci-needed"));
        f.ci_head_sha = Some("merged".into());
        let line = carried_green_line(&f).unwrap();
        assert!(
            line.contains("green run at full") && line.contains("docs run at merged"),
            "{line}"
        );
    }
}
