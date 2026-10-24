//! `/etc/flowd/policy.yaml` (`docs/technical/daemon.md` §5.2) — one entry per
//! `(uid, project, command-set, feature-set)` grant an operator wrote by
//! hand, and the matching rule §5.2 states: "A request matches an entry when
//! uid, project, command and feature all match and `expires_at` (if present)
//! is in the future. No match → `refused` with a `fix` that prints the exact
//! entry to add. An expired entry is named as expired in the reason, not
//! treated as absent."
//! This is the legacy v1 gate authority path (`flowd-gate-authority`).
//! Per `docs/flowd-transports.md` §3 and §10:
//! Ambient UID authority is retired in v2. The SO_PEERCRED policy path no longer
//! grants authority in v2; all v2 operations require a valid opaque scoped session
//! credential. Any retained v1 endpoint is explicit, bounded, visibly legacy,
//! and cannot share protected credentials or effects that exceed the v2 session path.

use serde::Deserialize;
use std::path::Path;

/// Re-affirm that ambient UID / SO_PEERCRED authority is retired in v2.
pub fn is_uid_authority_retired_for_v2() -> bool {
    true
}

/// One `gate:` entry — §5.2's exact fields.
#[derive(Debug, Clone, Deserialize)]
pub struct PolicyEntry {
    pub uid: u32,
    /// `"*"` matches every project. No `#[serde(default)]`: an entry that
    /// omits `project` entirely is a parse error, the same "no free
    /// wildcard by omission" rule `secrets::SecretGrant.project` enforces —
    /// an operator who means "any project" writes `"*"` and sees that
    /// choice in their own file.
    pub project: String,
    /// The subset of the gate family this entry grants: `set-ci`,
    /// `set-review`, `merge-feature`, `set-default-branch`, `import`.
    pub commands: Vec<String>,
    /// RFC3339, e.g. `2026-09-05T18:00:00Z`. Absent means the grant never
    /// expires.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// `["*"]` (the default when omitted) matches every feature; a request
    /// naming no feature at all (`import`, whose `feature_id` is always
    /// empty) matches only an entry whose list is exactly `["*"]` or
    /// contains `""` — never a list of specific, non-empty feature ids,
    /// since there is no specific feature for those to name.
    #[serde(default = "default_features")]
    pub features: Vec<String>,
}

fn default_features() -> Vec<String> {
    vec!["*".to_string()]
}

/// Why a request did not match any (non-expired) policy entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRefusal {
    pub reason: String,
    pub fix: String,
}

/// The result of matching a gate request against `policy.yaml`'s entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyOutcome {
    /// Matched entry's index into the file's `gate:` list — carried only
    /// for the audit line (`policy_entry`, §7.2).
    Allowed(usize),
    Refused(PolicyRefusal),
}

/// Match `(uid, project, command, feature_id)` against `entries`, per §5.2's
/// rule, at time `now` (unix seconds).
///
/// An entry that matches uid/project/command/features but has *expired* is
/// tracked separately from "no match at all": if the request matches no
/// live entry anywhere, but did match an expired one, the refusal names that
/// entry's `expires_at` explicitly, per §5.2's "An expired entry is named as
/// expired in the reason, not treated as absent." The first live match wins
/// (§5.2 does not specify an ordering beyond "a request matches an entry
/// when ..." — first-match is the same rule `capability::resolve` and
/// `secrets::resolve` already use for their own grant lists).
pub fn match_policy(
    entries: &[PolicyEntry],
    uid: u32,
    project: &str,
    command: &str,
    feature_id: &str,
    now: u64,
) -> PolicyOutcome {
    match_policy_at(
        entries,
        Path::new(DEFAULT_POLICY_PATH),
        uid,
        project,
        command,
        feature_id,
        now,
    )
}

/// What a refusal names when the caller did not say which policy file the
/// running daemon loaded (an in-process context; the daemon always says).
/// A name, not a path: no install layout is assumed
/// (`ctl-unprivileged-by-default`).
pub const DEFAULT_POLICY_PATH: &str = "flowd's policy.yaml";

/// [`match_policy`], with every refusal and fix naming `policy_path`: the
/// file this daemon actually read (`flowd-refusal-names-real-policy-path`).
/// A `--user` flowd reads the `policy.yaml` beside its `--config`, and a
/// refusal naming the system path sends the operator to edit a file the
/// running daemon never reads.
pub fn match_policy_at(
    entries: &[PolicyEntry],
    policy_path: &Path,
    uid: u32,
    project: &str,
    command: &str,
    feature_id: &str,
    now: u64,
) -> PolicyOutcome {
    let mut expired: Option<(usize, &str)> = None;
    for (idx, entry) in entries.iter().enumerate() {
        if entry.uid != uid {
            continue;
        }
        if entry.project != "*" && entry.project != project {
            continue;
        }
        if !entry.commands.iter().any(|c| c == command) {
            continue;
        }
        if !feature_matches(&entry.features, feature_id) {
            continue;
        }
        match entry.expires_at.as_deref() {
            None => return PolicyOutcome::Allowed(idx),
            Some(expires_at) => match parse_rfc3339_to_unix(expires_at) {
                Ok(expiry) if expiry > now => return PolicyOutcome::Allowed(idx),
                Ok(_) => {
                    if expired.is_none() {
                        expired = Some((idx, expires_at));
                    }
                }
                // An unparseable expires_at is treated the same as expired —
                // fail closed rather than granting on a date this code could
                // not even read.
                Err(_) => {
                    if expired.is_none() {
                        expired = Some((idx, expires_at));
                    }
                }
            },
        }
    }
    match expired {
        Some((idx, expires_at)) => PolicyOutcome::Refused(PolicyRefusal {
            reason: format!(
                "policy entry #{idx} for uid {uid} (project {project:?}, command \
                 '{command}') expired at {expires_at} — add a fresh entry to \
                 {}",
                policy_path.display()
            ),
            fix: fix_stanza(policy_path, uid, project, command, feature_id),
        }),
        None => PolicyOutcome::Refused(PolicyRefusal {
            reason: format!(
                "no {} entry allows uid {uid} to run '{command}' in \
                 project {project:?}{}",
                policy_path.display(),
                if feature_id.is_empty() {
                    String::new()
                } else {
                    format!(" for feature '{feature_id}'")
                }
            ),
            fix: fix_stanza(policy_path, uid, project, command, feature_id),
        }),
    }
}

fn feature_matches(features: &[String], feature_id: &str) -> bool {
    if feature_id.is_empty() {
        // No specific feature to name (`import`): only a wildcard entry
        // covers it.
        return features.iter().any(|f| f == "*" || f.is_empty());
    }
    features.iter().any(|f| f == "*" || f == feature_id)
}

/// The exact stanza the response's `fix` field prints — §5.2's own example
/// shape.
fn fix_stanza(
    policy_path: &Path,
    uid: u32,
    project: &str,
    command: &str,
    feature_id: &str,
) -> String {
    let features = if feature_id.is_empty() {
        "[\"*\"]".to_string()
    } else {
        format!("[\"{feature_id}\"]")
    };
    format!(
        "add to {}:\n  gate:\n    - uid: {uid}\n      project: {project}\n      \
         commands: [{command}]\n      features: {features}\n",
        policy_path.display()
    )
}

/// Whether a grant with this optional `expires_at` is still live at `now`
/// (unix seconds). No expiry never expires; an unparseable one fails closed,
/// the same as `match_policy`.
pub fn not_expired(expires_at: Option<&str>, now: u64) -> bool {
    match expires_at {
        None => true,
        Some(s) => matches!(parse_rfc3339_to_unix(s), Ok(expiry) if expiry > now),
    }
}

/// Parse an RFC3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`, optionally with
/// fractional seconds) into unix seconds. No external date/time crate is a
/// dependency of this crate (or the workspace) — this repo's own
/// `crates/flowd/src/ledger.rs` already avoids one for the same reason — so
/// this is a small, purpose-built parser for exactly the shape §5.2's own
/// example writes, not a general ISO-8601 parser.
pub fn parse_rfc3339_to_unix(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let bytes = s.as_bytes();
    // "YYYY-MM-DDTHH:MM:SS" is 19 bytes; anything after (fractional seconds,
    // 'Z', or a numeric offset) is accepted but only 'Z'/'+00:00'-shaped UTC
    // is actually correct — this operator-authored file is not expected to
    // carry a non-UTC offset, and a wrong answer here fails closed (treated
    // as expired, see `match_policy`), never open.
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return Err(format!("not RFC3339: {s}"));
    }
    let year: i64 = s[0..4].parse().map_err(|_| format!("bad year: {s}"))?;
    let month: u32 = s[5..7].parse().map_err(|_| format!("bad month: {s}"))?;
    let day: u32 = s[8..10].parse().map_err(|_| format!("bad day: {s}"))?;
    let hour: i64 = s[11..13].parse().map_err(|_| format!("bad hour: {s}"))?;
    let minute: i64 = s[14..16].parse().map_err(|_| format!("bad minute: {s}"))?;
    let second: i64 = s[17..19].parse().map_err(|_| format!("bad second: {s}"))?;
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    u64::try_from(secs).map_err(|_| format!("timestamp before the epoch: {s}"))
}

/// Howard Hinnant's `days_from_civil` — days since the unix epoch
/// (1970-01-01) for a proleptic-Gregorian civil date. Pure integer math, no
/// dependency, valid for any year this file will ever see.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (m as i64 + 9) % 12; // [0, 11], Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        uid: u32,
        project: &str,
        commands: &[&str],
        expires_at: Option<&str>,
        features: &[&str],
    ) -> PolicyEntry {
        PolicyEntry {
            uid,
            project: project.to_string(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            expires_at: expires_at.map(|s| s.to_string()),
            features: features.iter().map(|f| f.to_string()).collect(),
        }
    }

    #[test]
    fn parses_the_docs_own_example_timestamp() {
        // `docs/technical/daemon.md` §5.2's own example: 2026-09-05T18:00:00Z.
        let secs = parse_rfc3339_to_unix("2026-09-05T18:00:00Z").unwrap();
        // Cross-checked against `date -u -d '2026-09-05T18:00:00Z' +%s`.
        assert_eq!(secs, 1_788_631_200);
    }

    #[test]
    fn parses_a_handful_of_known_dates() {
        assert_eq!(parse_rfc3339_to_unix("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(
            parse_rfc3339_to_unix("2000-01-01T00:00:00Z").unwrap(),
            946_684_800
        );
        assert_eq!(
            parse_rfc3339_to_unix("2026-09-03T19:14:58Z").unwrap(),
            1_788_462_898
        );
    }

    #[test]
    fn rejects_a_malformed_timestamp() {
        assert!(parse_rfc3339_to_unix("not-a-date").is_err());
        assert!(parse_rfc3339_to_unix("2026-09-05").is_err());
    }

    #[test]
    fn a_live_matching_entry_is_allowed() {
        let entries = vec![entry(
            1000,
            "ctl",
            &["merge-feature", "set-ci"],
            None,
            &["*"],
        )];
        assert_eq!(
            match_policy(&entries, 1000, "ctl", "merge-feature", "f1", 0),
            PolicyOutcome::Allowed(0)
        );
    }

    #[test]
    fn an_entry_with_a_future_expiry_still_allows() {
        let entries = vec![entry(
            1000,
            "ctl",
            &["merge-feature"],
            Some("2026-09-05T18:00:00Z"),
            &["*"],
        )];
        let before = 1_788_631_200 - 10;
        assert_eq!(
            match_policy(&entries, 1000, "ctl", "merge-feature", "f1", before),
            PolicyOutcome::Allowed(0)
        );
    }

    #[test]
    fn a_wrong_uid_does_not_match() {
        let entries = vec![entry(1000, "ctl", &["merge-feature"], None, &["*"])];
        let outcome = match_policy(&entries, 1001, "ctl", "merge-feature", "f1", 0);
        match outcome {
            PolicyOutcome::Refused(r) => assert!(r.reason.contains("1001")),
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn a_wildcard_project_matches_any_project() {
        let entries = vec![entry(1000, "*", &["merge-feature"], None, &["*"])];
        assert_eq!(
            match_policy(&entries, 1000, "ctl", "merge-feature", "f1", 0),
            PolicyOutcome::Allowed(0)
        );
    }

    #[test]
    fn a_command_not_in_the_list_does_not_match() {
        let entries = vec![entry(1000, "ctl", &["set-ci"], None, &["*"])];
        let outcome = match_policy(&entries, 1000, "ctl", "merge-feature", "f1", 0);
        assert!(matches!(outcome, PolicyOutcome::Refused(_)));
    }

    #[test]
    fn a_feature_specific_entry_only_matches_that_feature() {
        let entries = vec![entry(
            1000,
            "ctl",
            &["merge-feature"],
            None,
            &["flowd-gate-authority"],
        )];
        assert_eq!(
            match_policy(
                &entries,
                1000,
                "ctl",
                "merge-feature",
                "flowd-gate-authority",
                0
            ),
            PolicyOutcome::Allowed(0)
        );
        assert!(matches!(
            match_policy(&entries, 1000, "ctl", "merge-feature", "other-feature", 0),
            PolicyOutcome::Refused(_)
        ));
    }

    /// `import`'s empty `feature_id` only matches a wildcard entry, never one
    /// naming specific feature ids — there is no specific feature `import`
    /// could even be scoped to.
    #[test]
    fn an_empty_feature_id_only_matches_a_wildcard_features_entry() {
        let specific = vec![entry(1000, "ctl", &["import"], None, &["some-feature"])];
        assert!(matches!(
            match_policy(&specific, 1000, "ctl", "import", "", 0),
            PolicyOutcome::Refused(_)
        ));
        let wildcard = vec![entry(1000, "ctl", &["import"], None, &["*"])];
        assert_eq!(
            match_policy(&wildcard, 1000, "ctl", "import", "", 0),
            PolicyOutcome::Allowed(0)
        );
    }

    /// This module's own criterion 7: an *expired* entry is named as expired
    /// in the reason, not folded into the generic "no match" text — an
    /// operator debugging "why was this refused" must see the date.
    #[test]
    fn an_expired_entry_is_named_as_expired_not_treated_as_absent() {
        let entries = vec![entry(
            1000,
            "ctl",
            &["merge-feature"],
            Some("2026-09-05T18:00:00Z"),
            &["*"],
        )];
        let after = 1_788_631_200 + 10;
        let outcome = match_policy(&entries, 1000, "ctl", "merge-feature", "f1", after);
        match outcome {
            PolicyOutcome::Refused(r) => {
                assert!(r.reason.contains("expired"), "{}", r.reason);
                assert!(
                    r.reason.contains("2026-09-05T18:00:00Z"),
                    "the reason must name the expiry date: {}",
                    r.reason
                );
                assert!(
                    !r.reason.contains("no /etc/flowd/policy.yaml entry"),
                    "must not read like a plain missing-entry refusal: {}",
                    r.reason
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    /// A live entry elsewhere in the list still wins over an expired one that
    /// would otherwise have matched — expiry is per-entry, not "the whole
    /// file is stale."
    #[test]
    fn a_live_entry_wins_even_when_an_earlier_expired_one_also_matches() {
        let entries = vec![
            entry(
                1000,
                "ctl",
                &["merge-feature"],
                Some("2020-01-01T00:00:00Z"),
                &["*"],
            ),
            entry(1000, "ctl", &["merge-feature"], None, &["*"]),
        ];
        assert_eq!(
            match_policy(&entries, 1000, "ctl", "merge-feature", "f1", 1_788_631_200),
            PolicyOutcome::Allowed(1)
        );
    }

    #[test]
    fn the_fix_names_the_exact_policy_yaml_stanza_to_add() {
        let outcome = match_policy(&[], 1000, "ctl", "merge-feature", "f1", 0);
        match outcome {
            PolicyOutcome::Refused(r) => {
                assert!(r.fix.contains(DEFAULT_POLICY_PATH), "{}", r.fix);
                assert!(!r.fix.contains("/etc/"), "{}", r.fix);
                assert!(r.fix.contains("uid: 1000"), "{}", r.fix);
                assert!(r.fix.contains("project: ctl"), "{}", r.fix);
                assert!(r.fix.contains("merge-feature"), "{}", r.fix);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn a_user_daemon_refusal_names_the_policy_file_it_loaded() {
        let loaded = Path::new("/home/op/.config/flowd/policy.yaml");
        let outcome = match_policy_at(&[], loaded, 1000, "ctl", "merge-feature", "f1", 0);
        match outcome {
            PolicyOutcome::Refused(r) => {
                assert!(
                    r.reason.contains(&loaded.display().to_string()),
                    "{}",
                    r.reason
                );
                assert!(
                    r.fix.starts_with(&format!("add to {}:", loaded.display())),
                    "{}",
                    r.fix
                );
                assert!(!r.reason.contains(DEFAULT_POLICY_PATH), "{}", r.reason);
                assert!(!r.fix.contains(DEFAULT_POLICY_PATH), "{}", r.fix);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }
}
