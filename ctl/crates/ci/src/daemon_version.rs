//! `flowd-stale-executor-refused`: a promoted flowd binary on disk is not
//! the executor until the daemon is restarted, and nothing used to say so.
//! On 2026-10-09 a daemon started seven hours before `ci-stable-workspace-path`
//! merged could not read that feature's cache key, sanitized it into one
//! partition shared by every checkout, and the next run failed to compile
//! against a stale library build — with no diagnostic naming the stale
//! daemon. So the client asks the daemon for its build commit before a slot,
//! a worktree or a log exists, and refuses by name when the daemon is older
//! than the client.
//!
//! "Older" is a git fact, not a string comparison: the daemon's commit is an
//! ancestor of the client's and not equal to it. Equal is fine. A daemon this
//! client cannot place (a newer one, an unrelated one, a stamp with no
//! commit) proceeds with a note rather than a refusal — the one case this
//! module is sure about is the one that bit.
//!
//! `flowd-stale-check-by-input-hash`: commits are only a proxy for code. A
//! client built after a client-only change (1fda0eb touched only
//! `crates/workflow`) has a newer commit than a daemon running identical
//! flowd code, and used to be refused until a pointless restart. Both builds
//! now carry [`forge_core::FLOWD_INPUTS`], a fingerprint of flowd's own
//! inputs; equal fingerprints are the same daemon code whatever the commits
//! say. A fingerprint missing on either side falls back to ancestry.

use std::path::Path;

/// What the comparison concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Staleness {
    /// Same build commit (ignoring `-dirty`/`-unknown` suffixes).
    Same,
    /// Different commits, same flowd inputs: the daemon runs the code this
    /// client would start.
    SameInputs { daemon: String, client: String },
    /// The daemon's commit is a strict ancestor of the client's.
    Older { daemon: String, client: String },
    /// The daemon predates the field entirely: it reported no commit.
    Unreported { client: String },
    /// Different commits, and the daemon is not an ancestor of the client
    /// (newer, unrelated, or unknown to this checkout). Not a refusal.
    Unplaced { daemon: String, client: String },
}

/// Strip the `-dirty` / `-unknown` suffixes the build stamp adds.
pub fn bare_commit(stamp: &str) -> &str {
    stamp
        .trim()
        .trim_end_matches("-dirty")
        .trim_end_matches("-unknown")
}

/// One build's identity as the stale check reads it.
#[derive(Debug, Clone, Copy)]
pub struct Build<'a> {
    /// The build commit stamp, `-dirty`/`-unknown` allowed.
    pub commit: &'a str,
    /// [`forge_core::FLOWD_INPUTS`], empty when unknown.
    pub flowd_inputs: &'a str,
}

/// Compare the client's own build with what the daemon reported.
/// `is_ancestor(a, b)` answers "is `a` an ancestor of `b`" for this checkout.
pub fn staleness(
    client: Build<'_>,
    daemon: Build<'_>,
    is_ancestor: impl Fn(&str, &str) -> bool,
) -> Staleness {
    let c = bare_commit(client.commit);
    let d = bare_commit(daemon.commit);
    if d.is_empty() {
        return Staleness::Unreported {
            client: c.to_string(),
        };
    }
    if c == d || c.starts_with(d) || d.starts_with(c) {
        return Staleness::Same;
    }
    if !client.flowd_inputs.is_empty() && client.flowd_inputs == daemon.flowd_inputs {
        return Staleness::SameInputs {
            daemon: d.to_string(),
            client: c.to_string(),
        };
    }
    if is_ancestor(d, c) {
        Staleness::Older {
            daemon: d.to_string(),
            client: c.to_string(),
        }
    } else {
        Staleness::Unplaced {
            daemon: d.to_string(),
            client: c.to_string(),
        }
    }
}

/// The refusal text, or `None` when the run may proceed. `command` names the
/// caller (`forgectl sync-all`, `forgectl ci-exec`) for the message.
pub fn refusal(verdict: &Staleness, command: &str) -> Option<String> {
    match verdict {
        Staleness::Same | Staleness::SameInputs { .. } | Staleness::Unplaced { .. } => None,
        Staleness::Older { daemon, client } => Some(format!(
            "{command}: the running flowd is build {daemon}, older than this client's build \
             {client}; it would execute this run with code trunk has already moved past. \
             Restart it onto the promoted binary: systemctl --user restart flowd"
        )),
        Staleness::Unreported { client } => Some(format!(
            "{command}: the running flowd reports no build commit, so it predates this \
             client's build {client}. Restart it onto the promoted binary: \
             systemctl --user restart flowd"
        )),
    }
}

/// `git merge-base --is-ancestor <a> <b>` in `repo`.
pub fn git_is_ancestor(repo: &Path, a: &str, b: &str) -> bool {
    let dir = repo.to_str();
    forge_git::run_in("git", &["merge-base", "--is-ancestor", a, b], dir).exit_ok
}

/// Ask the daemon on `socket` which build it is and refuse by name when it
/// is older than this client. Called before a slot, a worktree or a log
/// exists. A daemon that does not know the request predates the field and
/// is refused as [`Staleness::Unreported`].
pub fn refuse_if_daemon_stale(
    socket: &Path,
    repo: &Path,
    command: &str,
) -> Result<Staleness, String> {
    let reported = forge_core::bound::server_info(socket, command).map_err(|e| e.to_string())?;
    let (daemon_commit, daemon_inputs) = reported
        .map(|r| (r.build_commit, r.flowd_inputs))
        .unwrap_or_default();
    let verdict = staleness(
        Build {
            commit: forge_core::GIT_COMMIT,
            flowd_inputs: forge_core::FLOWD_INPUTS,
        },
        Build {
            commit: &daemon_commit,
            flowd_inputs: &daemon_inputs,
        },
        |a, b| git_is_ancestor(repo, a, b),
    );
    match refusal(&verdict, command) {
        Some(why) => Err(why),
        None => Ok(verdict),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use forge_core::bound::wire;

    /// A one-shot legacy daemon on a scratch socket that answers
    /// `server_info` with `commit`, or with the pre-field "unknown kind"
    /// error when `commit` is `None`.
    pub(crate) fn fake_daemon(commit: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-ci-daemon-version-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("flowd.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let answer = commit.map(str::to_string);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                // `refuse_if_unreachable` probes with a bare connect and closes.
                let Ok(frame) = wire::read_frame(&mut stream) else {
                    continue;
                };
                let env: wire::RequestEnvelope = serde_json::from_slice(&frame).unwrap();
                assert_eq!(env.kind, wire::SERVER_INFO_KIND);
                let payload = match &answer {
                    Some(commit) => serde_json::to_vec(&wire::ServerInfoResponse {
                        build_version: "0.0.0".into(),
                        build_commit: commit.clone(),
                        flowd_inputs: String::new(),
                    })
                    .unwrap(),
                    None => serde_json::to_vec(&wire::RunStepResponse::Error {
                        error_kind: "protocol".into(),
                        message: "unknown request kind 'server_info' (this flowd implements: \
                              run_step, gate, grants_list)"
                            .into(),
                    })
                    .unwrap(),
                };
                let _ = wire::write_frame(&mut stream, &payload);
            }
        });
        socket
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::fake_daemon;
    use super::*;

    /// A build with no inputs fingerprint: the ancestry-only case.
    fn b(commit: &str) -> Build<'_> {
        Build {
            commit,
            flowd_inputs: "",
        }
    }

    fn with_inputs<'a>(commit: &'a str, flowd_inputs: &'a str) -> Build<'a> {
        Build {
            commit,
            flowd_inputs,
        }
    }

    /// The case that halted work: a client-only promotion moves the client's
    /// commit past the daemon's while flowd's inputs stay put.
    #[test]
    fn an_older_commit_with_the_same_flowd_inputs_is_not_refused() {
        let v = staleness(
            with_inputs("bbbbbbb", "f1f1f1"),
            with_inputs("aaaaaaa", "f1f1f1"),
            |a, b| a == "aaaaaaa" && b == "bbbbbbb",
        );
        assert_eq!(
            v,
            Staleness::SameInputs {
                daemon: "aaaaaaa".into(),
                client: "bbbbbbb".into()
            }
        );
        assert_eq!(refusal(&v, "forgectl sync-all"), None);
    }

    /// Defeat run for the above: change flowd's inputs and the same two
    /// commits are refused again.
    #[test]
    fn different_flowd_inputs_on_an_older_commit_are_refused() {
        let v = staleness(
            with_inputs("bbbbbbb", "f2f2f2"),
            with_inputs("aaaaaaa", "f1f1f1"),
            |a, b| a == "aaaaaaa" && b == "bbbbbbb",
        );
        assert!(matches!(v, Staleness::Older { .. }), "{v:?}");
        assert!(refusal(&v, "forgectl sync-all").is_some());
    }

    /// An unknown fingerprint on either side is not evidence of anything:
    /// the ancestry check decides, as before the field existed.
    #[test]
    fn a_missing_fingerprint_on_either_side_falls_back_to_ancestry() {
        let older = |a: &str, b: &str| a == "aaaaaaa" && b == "bbbbbbb";
        for (client, daemon) in [("f1", ""), ("", "f1"), ("", "")] {
            let v = staleness(
                with_inputs("bbbbbbb", client),
                with_inputs("aaaaaaa", daemon),
                older,
            );
            assert!(
                matches!(v, Staleness::Older { .. }),
                "{client:?}/{daemon:?}: {v:?}"
            );
        }
    }

    #[test]
    fn an_older_daemon_is_refused_naming_both_shas_and_the_restart_command() {
        let v = staleness(b("bbbbbbb"), b("aaaaaaa"), |a, b| {
            a == "aaaaaaa" && b == "bbbbbbb"
        });
        assert_eq!(
            v,
            Staleness::Older {
                daemon: "aaaaaaa".into(),
                client: "bbbbbbb".into()
            }
        );
        let why = refusal(&v, "forgectl sync-all").unwrap();
        assert!(why.contains("aaaaaaa") && why.contains("bbbbbbb"), "{why}");
        assert!(why.contains("systemctl --user restart flowd"), "{why}");
    }

    #[test]
    fn the_same_commit_proceeds_whatever_the_dirty_suffix_says() {
        let never = |_: &str, _: &str| panic!("ancestry is not consulted for equal commits");
        assert_eq!(
            staleness(b("abc1234-dirty"), b("abc1234"), never),
            Staleness::Same
        );
        assert_eq!(
            staleness(b("abc1234"), b("abc1234-unknown"), never),
            Staleness::Same
        );
        assert_eq!(
            staleness(b("abc1234"), b("abc1234def"), never),
            Staleness::Same
        );
        assert!(refusal(&Staleness::Same, "x").is_none());
    }

    #[test]
    fn a_daemon_that_reports_no_commit_predates_the_field_and_is_refused() {
        let v = staleness(b("abc1234"), b(""), |_, _| false);
        assert_eq!(
            v,
            Staleness::Unreported {
                client: "abc1234".into()
            }
        );
        assert!(refusal(&v, "forgectl run-ci")
            .unwrap()
            .contains("reports no build commit"));
    }

    #[test]
    fn a_newer_or_unrelated_daemon_is_not_refused() {
        let v = staleness(b("aaaaaaa"), b("bbbbbbb"), |_, _| false);
        assert!(matches!(v, Staleness::Unplaced { .. }));
        assert!(refusal(&v, "x").is_none());
    }

    /// Against a real repository: HEAD~1 is older than HEAD, HEAD is not
    /// older than HEAD~1.
    #[test]
    fn ancestry_is_read_from_git() {
        let repo = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("..")
            .join("..");
        let head = forge_git::run_in("git", &["rev-parse", "--short", "HEAD"], repo.to_str())
            .stdout
            .trim()
            .to_string();
        let prev = forge_git::run_in("git", &["rev-parse", "--short", "HEAD~1"], repo.to_str())
            .stdout
            .trim()
            .to_string();
        if head.is_empty() || prev.is_empty() {
            return; // not a git checkout (a source tarball): nothing to assert
        }
        assert!(matches!(
            staleness(b(&head), b(&prev), |a, b| git_is_ancestor(&repo, a, b)),
            Staleness::Older { .. }
        ));
        assert!(matches!(
            staleness(b(&prev), b(&head), |a, b| git_is_ancestor(&repo, a, b)),
            Staleness::Unplaced { .. }
        ));
    }

    fn repo_root() -> std::path::PathBuf {
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("..")
            .join("..")
    }

    fn short(rev: &str) -> String {
        forge_git::run_in("git", &["rev-parse", "--short", rev], repo_root().to_str())
            .stdout
            .trim()
            .to_string()
    }

    #[test]
    fn a_daemon_one_commit_behind_this_build_is_refused_over_the_socket() {
        let prev = short("HEAD~1");
        if prev.is_empty() {
            return;
        }
        let socket = fake_daemon(Some(&prev));
        let err = refuse_if_daemon_stale(&socket, &repo_root(), "forgectl sync-all").unwrap_err();
        assert!(err.contains(&prev), "{err}");
        assert!(err.contains("systemctl --user restart flowd"), "{err}");
    }

    #[test]
    fn a_daemon_on_this_build_proceeds_over_the_socket() {
        let socket = fake_daemon(Some(forge_core::GIT_COMMIT));
        assert_eq!(
            refuse_if_daemon_stale(&socket, &repo_root(), "forgectl sync-all").unwrap(),
            Staleness::Same
        );
    }

    #[test]
    fn a_daemon_that_does_not_know_the_request_is_refused_as_predating_it() {
        let socket = fake_daemon(None);
        let err = refuse_if_daemon_stale(&socket, &repo_root(), "forgectl run-ci").unwrap_err();
        assert!(err.contains("reports no build commit"), "{err}");
    }
}
