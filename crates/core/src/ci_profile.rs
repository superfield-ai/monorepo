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
    pub when_only: Vec<String>,
    /// The command that replaces `ci.command` when the profile applies. It
    /// still has to write the `FORGECTL_CI_REPORT` file with a nonzero
    /// executed count, or the zero-tests merge rule refuses the result.
    pub command: String,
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
        !p.when_only.is_empty()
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
        }
    }

    #[test]
    fn the_first_covering_profile_wins_in_list_order() {
        let narrow = CiProfile {
            name: "readme".into(),
            when_only: vec!["docs/README.md".into()],
            command: "readme".into(),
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
}
