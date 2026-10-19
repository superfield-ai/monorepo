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
}
