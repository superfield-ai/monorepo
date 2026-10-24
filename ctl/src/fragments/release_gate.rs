// `release-hygiene-gate`: starting work while the running flowd predates the
// client is how ctl ran a stale daemon for seven hours. The claim commands
// (`claim`, `select-next --claim`, `select-batch --claim`) call
// [`release_gate_refusals`] and refuse by name unless `--allow-stale-release`
// is passed, which is then recorded on the claim.
//
// A due release tag is not a refusal (`ctl-release-due-not-a-claim-gate`,
// owner decision 23 October 2026). It blocked every claim while any complete
// group was untagged, so every claim needed the override and the gate said
// nothing. `show-plan` and `merge-feature` still name due tags.
//
// It does not compare any binary with trunk (`path-binaries-only-code`). It
// used to refuse while `target/release` differed from trunk's sha, which
// halted every claim after every merge until someone built in place. Only
// the install drives work, it moves only by a release, and it need not match
// trunk between releases: a version is checked when it is installed
// (`scripts/check-release.sh`), never at claim time.

/// The refusal lines: a stale daemon. Empty means the claim may proceed.
pub fn release_gate_refusals(
    project_root: Option<&std::path::Path>,
    flowd_socket: &std::path::Path,
) -> Vec<String> {
    let mut refusals = Vec::new();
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
        let refusals = vec!["flowd is build 0ldsha0, older than this client's build abc1234".to_string()];
        assert_eq!(release_gate_allows(&[], false), (true, None));
        assert_eq!(release_gate_allows(&refusals, false), (false, None));
        let (ok, note) = release_gate_allows(&refusals, true);
        assert!(ok);
        assert_eq!(note.unwrap(), "flowd is build 0ldsha0, older than this client's build abc1234");
    }

    /// `ctl-release-due-not-a-claim-gate`: with no flowd to ask, nothing refuses, whatever the
    /// plan's release tags say. The gate no longer reads the plan at all.
    #[test]
    fn a_due_release_tag_never_refuses_a_claim() {
        let missing = std::path::Path::new("/nonexistent/flowd.sock");
        assert!(release_gate_refusals(None, missing).is_empty());
        assert!(release_gate_refusals(Some(std::path::Path::new(".")), missing).is_empty());
    }
}
