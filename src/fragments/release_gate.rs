// `release-hygiene-gate`: the release cycle's three unenforced steps, made
// into refusals at the moment the next feature starts. Starting work while a
// group's tag is due, or while the running flowd predates the client, is how
// ctl went a week without tags and ran a stale daemon for seven hours; AGENTS.md's "The release cycle"
// said so in prose, and prose here has never held. The claim commands
// (`claim`, `select-next --claim`, `select-batch --claim`) call
// [`release_gate_refusals`] and refuse by name unless `--allow-stale-release`
// is passed, which is then recorded on the claim.
//
// It does not compare any binary with trunk (`path-binaries-only-code`). It
// used to refuse while `target/release` differed from trunk's sha, which
// halted every claim after every merge until someone built in place. Only
// the install drives work, it moves only by a release, and it need not match
// trunk between releases: a version is checked when it is installed
// (`scripts/check-release.sh`), never at claim time.

/// The refusal lines, one group per entry: due release tags and a stale
/// daemon. Empty means the claim may proceed.
pub fn release_gate_refusals(
    db: &mut Database,
    trunk: &str,
    project_root: Option<&std::path::Path>,
    flowd_socket: &std::path::Path,
    now: u64,
) -> Vec<String> {
    let mut refusals = Vec::new();
    let due = release_due_groups(db, trunk);
    if !due.is_empty() {
        let mut lines = vec![format!(
            "release due: {} complete group(s) without a tag on {trunk}",
            due.len()
        )];
        lines.extend(release_reminder_lines(db, trunk, &due, now).into_iter().map(|l| format!("  {l}")));
        refusals.push(lines.join("\n"));
    }
    if let Some(root) = project_root {
        if forge_uds::connect(flowd_socket).is_ok() {
            if let Err(why) =
                forge_ci::daemon_version::refuse_if_daemon_stale(flowd_socket, root, "forgectl claim")
            {
                refusals.push(why);
            }
        }
    }
    refusals
}

/// Print the refusals and the one override. `true` when the claim may go on
/// (nothing refused, or the override was passed — in which case the caller
/// records `override_note` on the claim).
pub fn release_gate_allows(refusals: &[String], allow: bool) -> (bool, Option<String>) {
    if refusals.is_empty() {
        return (true, None);
    }
    for r in refusals {
        println!("{r}");
    }
    if allow {
        let note = refusals
            .iter()
            .map(|r| r.lines().next().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        println!("Claiming anyway (--allow-stale-release); recorded on the claim: {note}");
        (true, Some(note))
    } else {
        println!(
            "Refusing to claim until the release is caught up. Pass --allow-stale-release to \
             claim anyway; the override is recorded on the claim."
        );
        (false, None)
    }
}

#[cfg(test)]
mod release_gate_tests {
    use super::*;

    #[test]
    fn the_override_is_recorded_and_the_refusal_names_the_flag() {
        let refusals = vec![
            "release due: 1 complete group(s) without a tag on main\n  forgectl release-tag g 2026.10.10".to_string(),
            "flowd is build 0ldsha0, older than this client's build abc1234".to_string(),
        ];
        assert_eq!(release_gate_allows(&[], false), (true, None));
        assert_eq!(release_gate_allows(&refusals, false), (false, None));
        let (ok, note) = release_gate_allows(&refusals, true);
        assert!(ok);
        let note = note.unwrap();
        assert!(note.starts_with("release due: 1 complete group(s)"), "{note}");
        assert!(note.contains("; flowd is build 0ldsha0"), "{note}");
    }
}
