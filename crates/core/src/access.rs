//! The forced command: `authorized_keys` entries and `forgectl git-serve`.
//!
//! §7 again: "Bob adds alice's key to `authorized_keys` under a **forced
//! command** (`forgectl git-serve`: only `upload-pack`/`receive-pack` on
//! forge repos, and writes only to `refs/forge/<alice-id>/*`)." The handoff
//! note on this feature spells out what that buys: "the honest sense in
//! which forgectl is a git server — the same thing gitolite and soft-serve
//! are", and namespace ownership is "for correctness of multi-writer refs,
//! not out of suspicion; among admitted peers there is nothing else to
//! restrict."
//!
//! Two independent pieces live here:
//!
//! - [`forced_command_line`] builds the `command="…"` entry
//!   [`crate::roster`]'s admitted peers go into `authorized_keys` under, and
//!   [`reconcile`] keeps a managed block of them in sync with the roster.
//!   §7's "authorizes it without a second human step" and "revocation is
//!   removing the roster entry" describe the *roster* side only — the
//!   committed fact of admission or removal, which does spread with no
//!   human step beyond the one that ran `node pair`/`node join`/`node
//!   remove`. Turning that fact into a live `authorized_keys` line is a
//!   second, separate action ([`reconcile`]) that only runs automatically
//!   for the node that issued the pair/join/remove itself: `grep -rn
//!   'reconcile(' src crates` finds it called from those three commands and
//!   from the explicit `node reconcile-keys` command, never from any
//!   sync/pull path, git hook, or from [`decide`]/`run_git_serve` below —
//!   there is no sync daemon in this workspace yet (see
//!   `tests/support/multinode.rs`). So on every *other* node, admission or
//!   revocation takes effect on that node's own `authorized_keys` only once
//!   an operator there runs `node reconcile-keys` — one real human step per
//!   node, not zero. `tests/multinode_pairing.rs` exercises exactly that:
//!   carol calls `reconcile-keys` herself, twice, after each sync.
//! - [`decide`] is what that `command="…"` names: it reads
//!   `SSH_ORIGINAL_COMMAND` the way sshd sets it for a forced command,
//!   confirms the requested repository is both a forge repo
//!   ([`is_forge_repo`]) and the *one* this key was admitted for, and decides
//!   between running `git upload-pack` unrestricted (reads are not the thing
//!   being restricted — see the handoff note above) or `git receive-pack`
//!   with a `pre-receive` hook installed ([`install_pre_receive_hook`]) that
//!   enforces the ref-namespace restriction — the actual mechanism
//!   `crate::claim_ack`'s module docs say has "not landed" yet. `decide`
//!   itself spawns nothing — nothing in `access.rs` does — so
//!   [`ServeDecision::Run`] is a plan for `src/lib.rs`'s `git-serve`
//!   handler to execute with `forge_git::run_inherited_env`, the one
//!   function in this codebase that spawns a child with its stdio
//!   *inherited* rather than captured, which is what relaying a live git
//!   wire-protocol pipe needs.

use std::path::{Path, PathBuf};

use crate::plan::git as plan_git;

/// The env var `ServeDecision::Run` names before `git receive-pack` runs, and the
/// one the pre-receive hook this module installs reads back. Naming it once
/// here is what keeps the Rust side and the shell side from drifting.
pub const ALLOWED_REF_PREFIX_ENV: &str = "FORGECTL_ALLOWED_REF_PREFIX";

/// `refs/forge/<node_id>/` — the one prefix a peer's forced command lets it
/// write to. Trailing slash on purpose: a prefix match against
/// `refs/forge/<node_id>-other/...` (a different, longer node id sharing a
/// textual prefix) must not accidentally pass.
pub fn allowed_ref_prefix(node_id: &str) -> String {
    format!("{}/{node_id}/", crate::claim_ack::FORGE_REF_ROOT)
}

// --- authorized_keys ---

const BEGIN_PREFIX: &str = "# forgectl:begin ";
const END_PREFIX: &str = "# forgectl:end ";

/// The `command="…"` forced-command entry §7 asks for, restricted (by the
/// command string alone — see [`decide`] for enforcement) to `repo_bare` and
/// to `node_id`'s own ref namespace.
///
/// `no-agent-forwarding,no-port-forwarding,no-pty,no-user-rc,no-X11-forwarding`
/// are the standard git-hosting lockdown options (the same ones gitolite and
/// GitHub's own deploy-key entries carry): none of them are load-bearing for
/// the ref-namespace restriction — that is entirely `git-serve`'s job — but
/// an admitted key that somehow got a *different* command past the forced
/// one should still not get a pty or a forwarded port out of it.
pub fn forced_command_line(
    node_id: &str,
    repo_bare: &Path,
    pubkey_line: &str,
) -> Result<String, String> {
    let repo_arg = crate::node::utf8(repo_bare)?;
    Ok(format!(
        "command=\"forgectl git-serve --node {node_id} --repo {repo_arg}\",\
         no-agent-forwarding,no-port-forwarding,no-pty,no-user-rc,no-X11-forwarding {}",
        pubkey_line.trim()
    ))
}

/// What [`reconcile`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReconcileReport {
    pub admitted: usize,
    pub revoked: usize,
}

/// Rewrite the managed block for `repo_bare` in `authorized_keys_path` so it
/// holds exactly one [`forced_command_line`] per roster entry in `store`,
/// excluding `self_id` — a node never authorizes itself.
///
/// The block is bounded by `# forgectl:begin <repo>` / `# forgectl:end
/// <repo>` markers naming `repo_bare`, so one `authorized_keys` file can
/// carry a managed block per forge repo it serves without one repo's
/// reconcile clobbering another's, and anything outside the markers — an
/// operator's own keys, a different tool's block — is carried through
/// byte-for-byte. Idempotent: running this twice with an unchanged roster
/// rewrites the file to the same bytes.
///
/// This is `crate`'s answer to "every node drops the key on its next
/// sync" (§7) — there being no sync daemon in this workspace yet (see
/// `tests/support/multinode.rs`'s own module docs on that gap), "next sync"
/// is "the next time this node runs `reconcile`", which `node join`/`node
/// pair`/`node remove` all do for their own effect and which any node can
/// run on demand after pulling the roster.
pub fn reconcile(
    store: &Path,
    authorized_keys_path: &Path,
    repo_bare: &Path,
    self_id: &str,
) -> Result<ReconcileReport, String> {
    let repo_key = repo_bare
        .to_str()
        .ok_or_else(|| format!("repo path is not valid UTF-8: {}", repo_bare.display()))?;
    let begin = format!("{BEGIN_PREFIX}{repo_key}");
    let end = format!("{END_PREFIX}{repo_key}");

    let existing = std::fs::read_to_string(authorized_keys_path).unwrap_or_default();

    let mut peers: Vec<_> = crate::roster::list(store)
        .into_iter()
        .filter(|p| p.id != self_id)
        .collect();
    peers.sort_by(|a, b| a.id.cmp(&b.id));

    let mut managed_lines = Vec::with_capacity(peers.len() + 2);
    managed_lines.push(begin.clone());
    let mut admitted = 0usize;
    for peer in &peers {
        let line = forced_command_line(&peer.id, repo_bare, &peer.pubkey)?;
        managed_lines.push(line);
        admitted += 1;
    }
    managed_lines.push(end.clone());

    let mut out_lines: Vec<String> = Vec::new();
    let mut in_block = false;
    let mut revoked = 0usize;
    let mut replaced = false;
    for line in existing.lines() {
        if line == begin {
            in_block = true;
            out_lines.extend(managed_lines.iter().cloned());
            replaced = true;
            continue;
        }
        if line == end {
            in_block = false;
            continue;
        }
        if in_block {
            // A line that used to name an admitted peer and no longer does.
            revoked += 1;
            continue;
        }
        out_lines.push(line.to_string());
    }
    if !replaced {
        out_lines.extend(managed_lines);
    }

    let mut text = out_lines.join("\n");
    text.push('\n');
    if let Some(parent) = authorized_keys_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
    }
    write_authorized_keys(authorized_keys_path, &text)?;
    Ok(ReconcileReport { admitted, revoked })
}

/// A suffix unique within this process, not just to it: `std::process::id()`
/// alone collides when two calls on two threads of the *same* process race
/// to install a same-named tmp file next to each other (caught by
/// `install_pre_receive_hook_is_never_observed_partially_written_under_concurrent_installs`,
/// which drives `install_pre_receive_hook` from four threads at once), and
/// costs nothing extra to close off here too.
fn unique_tmp_suffix() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{n}", std::process::id())
}

/// Write `authorized_keys` the way sshd expects: `0600`, and atomically via
/// a same-directory rename, so a reader never observes a half-written file —
/// the file sshd consults on every connection, not a scratch artefact.
fn write_authorized_keys(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_file_name(format!(
        "{}.forgectl-tmp-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "authorized_keys".to_string()),
        unique_tmp_suffix()
    ));
    std::fs::write(&tmp, text).map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not put {} in place: {e}", path.display())
    })
}

// --- `forgectl git-serve` ---

/// What the client asked for, per `SSH_ORIGINAL_COMMAND`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedOperation {
    UploadPack(String),
    ReceivePack(String),
}

/// Parse sshd's `SSH_ORIGINAL_COMMAND` the way git's own ssh transport
/// writes it: `git-upload-pack '<path>'` / `git-receive-pack '<path>'`
/// (git-shell's quoting — a single layer of single quotes, no escaping of
/// embedded quotes, which is what every `git` client this codebase has ever
/// shipped a URL to actually sends).
pub fn parse_original_command(command: &str) -> Result<RequestedOperation, String> {
    let command = command.trim();
    for (verb, wrap) in [
        (
            "git-upload-pack ",
            RequestedOperation::UploadPack as fn(String) -> RequestedOperation,
        ),
        (
            "git-receive-pack ",
            RequestedOperation::ReceivePack as fn(String) -> RequestedOperation,
        ),
    ] {
        if let Some(rest) = command.strip_prefix(verb) {
            let rest = rest.trim();
            if let Some(inner) = rest.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                if !inner.is_empty() {
                    return Ok(wrap(inner.to_string()));
                }
            }
            return Err(format!(
                "could not parse a repository path out of: {command}"
            ));
        }
    }
    Err(format!(
        "refused: only git-upload-pack and git-receive-pack are served here, not {command:?}"
    ))
}

/// Whether `bare` is a bare repository forgectl itself bootstrapped — the
/// same two facts `crate::plan::bootstrap` establishes and nothing else
/// writes: a `HEAD` file (git's own smallest sign of a repository) and the
/// `plan` branch (`crate::plan::PLAN_BRANCH`) it always creates.
pub fn is_forge_repo(bare: &Path) -> bool {
    bare.join("HEAD").is_file()
        && plan_git::succeeds(
            bare,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", crate::plan::PLAN_BRANCH),
            ],
        )
}

/// Install (or refresh) the `pre-receive` hook that enforces
/// [`ALLOWED_REF_PREFIX_ENV`] — the mechanical half of "writes only to
/// `refs/forge/<id>/*`". Idempotent and cheap enough to call on every
/// `receive-pack`: [`decide`] asks for it fresh every time rather than trusting a hook
/// installed once at some earlier bootstrap to still be the current one.
///
/// A POSIX shell script rather than more Rust, because that is the interface
/// git's own hook mechanism defines: `pre-receive` must be an executable
/// git itself invokes, and reads `<old> <new> <ref>` triples on stdin,
/// rejecting the whole push (nonzero exit) if any ref update falls outside
/// the prefix its own environment names. When `ALLOWED_REF_PREFIX_ENV` is
/// unset entirely, the hook exits 0 and touches nothing — for an unrelated
/// push happening straight from an operator's own shell against a repo this
/// module manages, not through `git-serve`, which sets it deliberately.
pub fn install_pre_receive_hook(bare: &Path) -> Result<(), String> {
    let hooks_dir = bare.join("hooks");
    std::fs::create_dir_all(&hooks_dir)
        .map_err(|e| format!("could not create {}: {e}", hooks_dir.display()))?;
    let hook_path = hooks_dir.join("pre-receive");
    let script = format!(
        "#!/bin/sh\n\
         # Installed by forgectl ({env}). Do not edit by hand — `forgectl\n\
         # git-serve` rewrites this file on every receive-pack it runs.\n\
         prefix=\"${env}\"\n\
         [ -z \"$prefix\" ] && exit 0\n\
         status=0\n\
         while read old new ref; do\n\
         \tcase \"$ref\" in\n\
         \t\t\"$prefix\"*) ;;\n\
         \t\t*)\n\
         \t\t\techo \"forgectl: refused: $ref is outside $prefix\" >&2\n\
         \t\t\tstatus=1\n\
         \t\t\t;;\n\
         \tesac\n\
         done\n\
         exit \"$status\"\n",
        env = ALLOWED_REF_PREFIX_ENV,
    );
    // Written the same way `write_authorized_keys` writes the roster's own
    // managed file: to a same-directory temp path, made executable, then
    // renamed into place — never a direct `fs::write` to `hook_path` itself.
    // `decide` calls this fresh on *every* receive-pack, so under concurrent
    // pushes into the same bare repo (the exact shape a multi-writer fleet
    // produces) a plain truncate-in-place write would let git's hook runner
    // open the file mid-rewrite and see a half-written or momentarily-empty
    // script. A same-filesystem rename is atomic (POSIX `rename(2)`): any
    // hook invocation racing this one sees either the old script, complete,
    // or the new one, complete — never a partial file. It does not order
    // concurrent installs against each other (the last rename to land wins,
    // and both write the same content here regardless), only make each
    // individual read atomic.
    let tmp = hook_path.with_file_name(format!("pre-receive.forgectl-tmp-{}", unique_tmp_suffix()));
    std::fs::write(&tmp, script).map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("could not make {} executable: {e}", tmp.display())
        })?;
    }
    std::fs::rename(&tmp, &hook_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not put {} in place: {e}", hook_path.display())
    })?;
    Ok(())
}

/// Run the forced command: parse `ssh_original_command`, confirm
/// `allowed_repo` is what it names and is a forge repo, and exec the real
/// `git` subprocess with stdio inherited (a forced command's whole contract
/// with sshd — the client on the other end of the pipe is speaking git's
/// wire protocol, not reading human-formatted text).
///
/// Returns the process exit code rather than a `Result`: every failure here
/// is something the *ssh client* has to see on its own stderr, not this
/// process's caller, and an exit code is what a forced command reports to
/// sshd and, through it, to the client.
/// What `git-serve` should do, decided but not yet *done* — `access.rs`
/// spawns no process for it (the crate as a whole does, for `ssh-keygen`
/// key management; see the module doc's `grep` for exactly where — but
/// none of it is the `git upload-pack`/`git receive-pack` exec this decides
/// on), so that exec lives one layer up, in `src/lib.rs`, via
/// `forge_git::run_inherited_env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeDecision {
    /// Run `git <verb> <repo>` with stdio inherited, and `env` (if any) set
    /// on the child.
    Run {
        verb: &'static str,
        repo: PathBuf,
        env: Vec<(String, String)>,
    },
    /// Refuse, and say why on stderr.
    Refuse(String),
}

/// Decide what a forced `forgectl git-serve --node <node_id> --repo
/// <allowed_repo>` invocation should do about `ssh_original_command` — the
/// whole of the restriction §7 asks for: only `upload-pack`/`receive-pack`
/// (via [`parse_original_command`]), only on `allowed_repo` itself, and only
/// when it is actually a forge repo ([`is_forge_repo`]). A `receive-pack`
/// additionally gets the pre-receive hook installed (or refreshed) and
/// [`ALLOWED_REF_PREFIX_ENV`] set to `node_id`'s own namespace — the two
/// halves of "writes only to `refs/forge/<id>/*`". An `upload-pack` gets
/// neither: reads are not the thing being restricted (see the module docs'
/// quote from this feature's handoff note).
pub fn decide(
    node_id: &str,
    allowed_repo: &Path,
    ssh_original_command: Option<&str>,
) -> ServeDecision {
    let Some(command) = ssh_original_command else {
        return ServeDecision::Refuse(format!(
            "this key only runs git-serve for {node_id}; no command was given (an interactive \
             shell is not offered here)"
        ));
    };
    let operation = match parse_original_command(command) {
        Ok(op) => op,
        Err(e) => return ServeDecision::Refuse(e),
    };
    let (requested_path, verb) = match &operation {
        RequestedOperation::UploadPack(p) => (p, "upload-pack"),
        RequestedOperation::ReceivePack(p) => (p, "receive-pack"),
    };
    let requested = PathBuf::from(requested_path);
    if requested != allowed_repo {
        return ServeDecision::Refuse(format!(
            "refused: this key is admitted for {}, not {}",
            allowed_repo.display(),
            requested.display()
        ));
    }
    if !is_forge_repo(&requested) {
        return ServeDecision::Refuse(format!(
            "refused: {} is not a forge repo",
            requested.display()
        ));
    }

    let mut env = Vec::new();
    if let RequestedOperation::ReceivePack(_) = &operation {
        if let Err(e) = install_pre_receive_hook(&requested) {
            return ServeDecision::Refuse(format!("could not install the pre-receive hook: {e}"));
        }
        env.push((
            ALLOWED_REF_PREFIX_ENV.to_string(),
            allowed_ref_prefix(node_id),
        ));
    }
    ServeDecision::Run {
        verb,
        repo: requested,
        env,
    }
}


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_a0d0a2d1() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_a0d0a2d1();
            std::env::temp_dir()
        }
        .join(crate::plan::test_support::scratch_name(name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_original_command_reads_both_verbs_and_refuses_anything_else() {
        assert_eq!(
            parse_original_command("git-upload-pack '/srv/forge/ctl.plan.git'").unwrap(),
            RequestedOperation::UploadPack("/srv/forge/ctl.plan.git".to_string())
        );
        assert_eq!(
            parse_original_command("git-receive-pack '/srv/forge/ctl.plan.git'").unwrap(),
            RequestedOperation::ReceivePack("/srv/forge/ctl.plan.git".to_string())
        );
        assert!(parse_original_command("/bin/sh").is_err());
        assert!(parse_original_command("git-upload-pack no-quotes-here").is_err());
    }

    #[test]
    fn is_forge_repo_is_true_only_for_a_bootstrapped_plan_repo() {
        let root = scratch("access-is-forge-repo");
        let store = root.join("proj.plan");
        crate::plan::bootstrap(&store).unwrap();
        let bare = crate::plan::paths::bare_dir(&store);
        assert!(is_forge_repo(&bare));

        let plain = root.join("plain.git");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(
            !is_forge_repo(&plain),
            "an empty directory is not a forge repo"
        );
    }

    #[test]
    fn forced_command_line_names_the_node_the_repo_and_the_key() {
        let repo = PathBuf::from("/srv/forge/ctl.plan.git");
        let line = forced_command_line("aa11", &repo, "ssh-ed25519 AAAA alice").unwrap();
        assert!(line.contains("forgectl git-serve --node aa11 --repo /srv/forge/ctl.plan.git"));
        assert!(line.contains("no-pty"));
        assert!(line.ends_with("ssh-ed25519 AAAA alice"));
    }

    fn entry(id: &str, pubkey: &str) -> crate::roster::RosterEntry {
        crate::roster::RosterEntry {
            id: id.to_string(),
            label: String::new(),
            url: "unused".to_string(),
            pubkey: pubkey.to_string(),
        }
    }

    #[test]
    fn reconcile_writes_one_line_per_peer_excluding_self_and_is_idempotent() {
        let root = scratch("access-reconcile");
        let store = root.join("proj.plan");
        crate::plan::bootstrap(&store).unwrap();
        let signer = crate::node::Signer::default();
        crate::roster::write_entry(
            &store,
            &entry("aa11", "ssh-ed25519 AAAA alice"),
            &signer,
            "admit aa11",
        )
        .unwrap();
        crate::roster::write_entry(
            &store,
            &entry("bb22", "ssh-ed25519 AAAA bob"),
            &signer,
            "admit bb22",
        )
        .unwrap();
        crate::roster::write_entry(
            &store,
            &entry("cc33", "ssh-ed25519 AAAA self"),
            &signer,
            "admit cc33",
        )
        .unwrap();

        let ak = root.join("authorized_keys");
        let repo = PathBuf::from("/srv/forge/ctl.plan.git");
        let report = reconcile(&store, &ak, &repo, "cc33").unwrap();
        assert_eq!(report.admitted, 2);

        let text = std::fs::read_to_string(&ak).unwrap();
        assert!(text.contains("--node aa11"));
        assert!(text.contains("--node bb22"));
        assert!(
            !text.contains("--node cc33"),
            "a node must not authorize itself"
        );

        // Idempotent: reconciling again with an unchanged roster writes the
        // same bytes.
        let before = text;
        reconcile(&store, &ak, &repo, "cc33").unwrap();
        let after = std::fs::read_to_string(&ak).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn reconcile_preserves_an_operators_own_lines_outside_the_managed_block() {
        let root = scratch("access-reconcile-preserve");
        let store = root.join("proj.plan");
        crate::plan::bootstrap(&store).unwrap();
        let ak = root.join("authorized_keys");
        std::fs::write(&ak, "ssh-ed25519 AAAA operator-own-key\n").unwrap();

        let repo = PathBuf::from("/srv/forge/ctl.plan.git");
        reconcile(&store, &ak, &repo, "self").unwrap();
        let text = std::fs::read_to_string(&ak).unwrap();
        assert!(text.contains("operator-own-key"));
    }

    #[test]
    fn reconcile_drops_a_revoked_peers_line() {
        let root = scratch("access-reconcile-revoke");
        let store = root.join("proj.plan");
        crate::plan::bootstrap(&store).unwrap();
        let signer = crate::node::Signer::default();
        crate::roster::write_entry(
            &store,
            &entry("dd44", "ssh-ed25519 AAAA dana"),
            &signer,
            "admit dd44",
        )
        .unwrap();
        let ak = root.join("authorized_keys");
        let repo = PathBuf::from("/srv/forge/ctl.plan.git");
        reconcile(&store, &ak, &repo, "self").unwrap();
        assert!(std::fs::read_to_string(&ak)
            .unwrap()
            .contains("--node dd44"));

        crate::roster::remove_entry(&store, "dd44", &signer, "revoke dd44").unwrap();
        let report = reconcile(&store, &ak, &repo, "self").unwrap();
        assert_eq!(report.revoked, 1);
        assert!(!std::fs::read_to_string(&ak)
            .unwrap()
            .contains("--node dd44"));
    }

    #[test]
    fn install_pre_receive_hook_is_executable_and_idempotent() {
        let root = scratch("access-hook-install");
        let store = root.join("proj.plan");
        crate::plan::bootstrap(&store).unwrap();
        let bare = crate::plan::paths::bare_dir(&store);
        install_pre_receive_hook(&bare).unwrap();
        let hook = bare.join("hooks").join("pre-receive");
        assert!(hook.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&hook).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "the hook must be executable");
        }
        // Reinstalling must not fail or change behaviour.
        install_pre_receive_hook(&bare).unwrap();
    }

    /// The class of bug review flagged on `install_pre_receive_hook`: a
    /// concurrent reader (git's own hook runner, mid-`receive-pack`) must
    /// never observe the hook file partially written. Four threads
    /// reinstall the hook in a tight loop while a fifth reads it
    /// continuously and demands every read equal the one known-good
    /// content byte-for-byte — a plain truncate-then-write can be caught
    /// with the file at length 0 (open with `O_TRUNC` lands before the
    /// write syscall that repopulates it), which this asserts against.
    #[test]
    fn install_pre_receive_hook_is_never_observed_partially_written_under_concurrent_installs() {
        let bare = bootstrapped_bare("access-hook-race");
        let hook = bare.join("hooks").join("pre-receive");
        install_pre_receive_hook(&bare).unwrap();
        let expected = std::fs::read(&hook).unwrap();
        assert!(!expected.is_empty(), "sanity: the hook script is not empty");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bad: std::sync::Arc<std::sync::Mutex<Option<usize>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));

        let writers: Vec<_> = (0..4)
            .map(|_| {
                let bare = bare.clone();
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        install_pre_receive_hook(&bare).unwrap();
                    }
                })
            })
            .collect();

        let reader = {
            let hook = hook.clone();
            let expected = expected.clone();
            let stop = stop.clone();
            let bad = bad.clone();
            std::thread::spawn(move || {
                let mut reads = 0usize;
                loop {
                    let done = stop.load(std::sync::atomic::Ordering::Relaxed);
                    if let Ok(bytes) = std::fs::read(&hook) {
                        if bytes != expected {
                            *bad.lock().unwrap() = Some(bytes.len());
                            break;
                        }
                    }
                    reads += 1;
                    if done || reads > 200_000 {
                        break;
                    }
                }
            })
        };

        std::thread::sleep(std::time::Duration::from_millis(300));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for w in writers {
            w.join().unwrap();
        }
        reader.join().unwrap();

        assert_eq!(
            *bad.lock().unwrap(),
            None,
            "a concurrent reader must never see the pre-receive hook at a length other than \
             {} bytes (the complete script)",
            expected.len()
        );
    }

    fn bootstrapped_bare(name: &str) -> PathBuf {
        let root = scratch(name);
        let store = root.join("proj.plan");
        crate::plan::bootstrap(&store).unwrap();
        crate::plan::paths::bare_dir(&store)
    }

    #[test]
    fn decide_runs_upload_pack_unrestricted_for_the_admitted_repo() {
        let bare = bootstrapped_bare("access-decide-upload-pack");
        let cmd = format!("git-upload-pack '{}'", bare.display());
        match decide("aa11", &bare, Some(&cmd)) {
            ServeDecision::Run { verb, repo, env } => {
                assert_eq!(verb, "upload-pack");
                assert_eq!(repo, bare);
                assert!(env.is_empty(), "a read gets no namespace restriction");
            }
            ServeDecision::Refuse(why) => panic!("expected to run, refused: {why}"),
        }
    }

    #[test]
    fn decide_runs_receive_pack_with_this_nodes_namespace_env() {
        let bare = bootstrapped_bare("access-decide-receive-pack");
        let cmd = format!("git-receive-pack '{}'", bare.display());
        match decide("aa11", &bare, Some(&cmd)) {
            ServeDecision::Run { verb, env, .. } => {
                assert_eq!(verb, "receive-pack");
                assert_eq!(
                    env,
                    vec![(
                        ALLOWED_REF_PREFIX_ENV.to_string(),
                        "refs/forge/aa11/".to_string()
                    )]
                );
            }
            ServeDecision::Refuse(why) => panic!("expected to run, refused: {why}"),
        }
        // And the hook it needs was actually installed.
        assert!(bare.join("hooks").join("pre-receive").is_file());
    }

    #[test]
    fn decide_refuses_a_repo_other_than_the_one_this_key_was_admitted_for() {
        let admitted = bootstrapped_bare("access-decide-wrong-repo-admitted");
        let other = bootstrapped_bare("access-decide-wrong-repo-other");
        let cmd = format!("git-upload-pack '{}'", other.display());
        match decide("aa11", &admitted, Some(&cmd)) {
            ServeDecision::Refuse(why) => assert!(why.contains("admitted for")),
            ServeDecision::Run { .. } => {
                panic!("must not serve a repo this key was not admitted for")
            }
        }
    }

    #[test]
    fn decide_refuses_a_directory_that_is_not_a_forge_repo() {
        let root = scratch("access-decide-not-a-forge-repo");
        let plain = root.join("plain.git");
        std::fs::create_dir_all(&plain).unwrap();
        let cmd = format!("git-upload-pack '{}'", plain.display());
        match decide("aa11", &plain, Some(&cmd)) {
            ServeDecision::Refuse(why) => assert!(why.contains("not a forge repo")),
            ServeDecision::Run { .. } => panic!("must not serve a non-forge repo"),
        }
    }

    #[test]
    fn decide_refuses_anything_but_upload_or_receive_pack() {
        let bare = bootstrapped_bare("access-decide-wrong-verb");
        assert!(matches!(
            decide("aa11", &bare, Some("/bin/sh")),
            ServeDecision::Refuse(_)
        ));
        assert!(matches!(
            decide("aa11", &bare, None),
            ServeDecision::Refuse(_)
        ));
    }
}
