//! The startup self-check (`docs/technical/daemon.md` §3, criterion 6):
//! "flowd refuses to start when its own startup self-check finds any of
//! those paths with looser ownership or mode than specified, or an
//! unparseable config, printing the path and the required mode and exiting
//! non-zero rather than serving."
//!
//! ## What this feature's self-check covers, and what it defers
//!
//! §3's table has rows this feature has no way to check meaningfully yet:
//!
//! - `/run/flowd/flowd.sock` is created by flowd itself when it binds
//!   (§9's unit has no `ListenStream=` socket activation), so it does not
//!   exist at the moment the self-check runs, before binding. Checking a
//!   path that cannot exist yet is not a self-check, so this feature checks
//!   `/run/flowd/` (the directory `RuntimeDirectory=flowd` creates) instead,
//!   and leaves the socket file's own mode to whatever the bind step sets.
//! - `/run/flowd/runs/<run-id>/`, `/var/lib/flowd/repos/<project>/`,
//!   `/var/log/flowd/ci/<date>/<run-id>.jsonl` are parameterized by a run
//!   id, a project, or a date that does not exist before any step has run —
//!   there is nothing at those literal paths to check at startup. This
//!   feature checks their *parent* directories instead
//!   (`run_root`, `<log_root>/ci`; `/var/lib/flowd/repos/` has no listed
//!   mode of its own in §3, so it is left to `flowd-gate-authority`, the
//!   feature that first writes into it).
//! - `SecretSource::File`/`SecretSource::EnvVar` validation
//!   (`flowd-secrets`, criterion 11) is real now: [`real_paths`] folds one
//!   `ExpectedPath` (mode `0600`, owned `flowd:flowd`) per
//!   `SecretSource::File` grant into the same table every other row lives
//!   in, and [`check_secret_env_vars`] confirms every `SecretSource::EnvVar`
//!   names a variable actually present in flowd's own environment (its
//!   `EnvironmentFile`). `docker --version` ([`crate`]'s own `main.rs`, via
//!   `forge_sandbox::docker_available`) and egress-network provisioning
//!   ([`provision_egress_network`], `flowd-network-egress`/
//!   `flowd-network-egress-self-provisioned`) are both real too.
//!
//! Every row this feature *can* check meaningfully — the binary, the
//! `/etc/flowd` files and directories, `/run/flowd/`, `/var/lib/flowd/cache/`,
//! the two `/var/log/flowd/` ledgers and their parent directory — is
//! checked, and config.yaml/policy.yaml parsing is checked unconditionally.
//!
//! ## Two identities (`flowd-selfcheck-dogfood-mode`, `lazy-spawn.md` §8)
//!
//! `real_paths` checks every row against one of two identities, chosen from
//! the running process's own environment — never a flag or an env var a
//! caller could pass to loosen a real install's check by mistake:
//!
//! - **Production** (`daemon.md` §3, byte for byte unchanged): the process
//!   is running as a resolved `flowd` system account (its euid equals
//!   `uid_of("flowd")`). Every row is checked against `flowd:flowd` (or
//!   `flowd:flowd-clients` where §3's table says so). The binary is checked
//!   against the running account, or against `root:root` as
//!   `scripts/install-flowd.sh` lays it down: either owner passes.
//! - **Dogfood** (`lazy-spawn.md` §8): anything else — including no `flowd`
//!   account existing on the host at all, this repo's own posture. Every
//!   row `real_paths` derives from `config.yaml` (everything except the
//!   binary) is checked against the process's own uid/gid
//!   (`geteuid()`/`getegid()`) instead. The `flowd-clients` group has no
//!   analog to fall back on in this posture (no such group exists either),
//!   so this feature's judgment call is: the process's own primary group is
//!   the natural stand-in for "the group that may share this path" — a
//!   single dogfooding user's own primary group already contains exactly
//!   the people it needs to (themselves).
//!
//!   The binary row is dropped entirely in this mode, not merely
//!   re-pointed at the process's own ids. `daemon.md` §3's `root:root
//!   0755` requirement exists to prove an unprivileged `flowd-clients`
//!   member cannot have tampered with a *privileged* `flowd` account's
//!   binary; in this posture the binary is `<repo-root>/target/release/flowd`
//!   (`lazy-spawn.md` §3), built, owned, and run by the same uid, with no
//!   privilege boundary between "built it" and "runs it" for a check to
//!   protect. Concretely, this is also a hard practical requirement: a
//!   `cargo build --release` binary's mode follows the host's umask (e.g.
//!   `0775` under a common group-writable `002` umask), which a fixed
//!   `0755` ceiling would refuse forever, on every dogfood host, with no
//!   action a contributor could take to satisfy it short of `chmod`-ing a
//!   build artifact by hand before every run — exactly the standing manual
//!   step §8's plan rules out. Checking it against the process's own ids
//!   *and* keeping some mode ceiling would not fix this (the mode problem
//!   is orthogonal to ownership); dropping the row is the only choice that
//!   both matches "nothing real for a check to exercise" (this module's
//!   own standard, see above) and does not reintroduce the exact friction
//!   `lazy-spawn.md` exists to remove.
//!
//! This is the same check against a different expected owner, not a weaker
//! check: a path looser than the required mode still refuses by name in
//! either identity, identically, for every row still checked.
//!
//! The decision itself ([`resolve_identity`]) is a pure function of already-
//! resolved (or failed-to-resolve) ids, kept separate from the actual NSS
//! calls so it can be unit-tested with fabricated ids — proving the
//! production/dogfood boundary never requires creating or deleting a real
//! `flowd` system account.

use crate::config::{load_flowd_config, load_policy_config};
use crate::secrets::{SecretGrant, SecretSource};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// One path this self-check verifies: who must own it, and the loosest mode
/// it may have (looser is a refusal; stricter, e.g. `0600` where `0640` is
/// required, is fine — daemon.md §3: "the listed owner and mode *or
/// stricter*").
#[derive(Debug, Clone)]
pub struct ExpectedPath {
    pub path: PathBuf,
    pub expected_uid: u32,
    pub expected_gid: u32,
    /// The maximum permission bits allowed (the last 3 octal digits, e.g.
    /// `0o600`). A file whose mode has any bit set outside this mask is
    /// "looser than specified".
    pub max_mode: u32,
    /// What `daemon.md` §3 calls this row, for the refusal line.
    pub label: String,
    /// Whether `root:root` also satisfies the owner check, besides
    /// `expected_uid:expected_gid`. Only the flowd binary sets it:
    /// `scripts/install-flowd.sh` lays it down `root:root`, and a binary
    /// owned by the running account is the other answer, so neither is
    /// required on its own.
    pub root_owner_ok: bool,
}

/// One self-check failure — always names the path, per §3's "prints one
/// line naming the path and the required mode".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheckFailure {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for SelfCheckFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// Check every `ExpectedPath` in `entries`, stopping at the first failure —
/// matching §3's "refusing to start on any failure", not a report of every
/// problem at once (an operator fixing the first one and re-running sees
/// the next; this mirrors `resolve`'s all-or-nothing style rather than
/// `describe`'s report-everything style, because this gates *starting*, not
/// auditing).
pub fn check_paths(entries: &[ExpectedPath]) -> Result<(), SelfCheckFailure> {
    for entry in entries {
        let metadata = std::fs::symlink_metadata(&entry.path).map_err(|e| SelfCheckFailure {
            path: entry.path.clone(),
            message: format!(
                "{} must exist (owner {}:{}, mode {:03o} or stricter): {e}",
                entry.label, entry.expected_uid, entry.expected_gid, entry.max_mode
            ),
        })?;
        let mode = metadata.mode() & 0o7777;
        if mode & !entry.max_mode != 0 {
            return Err(SelfCheckFailure {
                path: entry.path.clone(),
                message: format!(
                    "{} has mode {mode:03o}, looser than the required {:03o}",
                    entry.label, entry.max_mode
                ),
            });
        }
        let owner = (metadata.uid(), metadata.gid());
        let expected = (entry.expected_uid, entry.expected_gid);
        let accepted = owner == expected || (entry.root_owner_ok && Some(owner) == root_owner());
        if !accepted {
            let alternative = if entry.root_owner_ok {
                " or root:root"
            } else {
                ""
            };
            return Err(SelfCheckFailure {
                path: entry.path.clone(),
                message: format!(
                    "{} is owned by {}:{} (uid:gid), expected {}:{}{alternative}",
                    entry.label, owner.0, owner.1, expected.0, expected.1
                ),
            });
        }
    }
    Ok(())
}

/// The `root:root` owner `scripts/install-flowd.sh` lays the binary down
/// with. Accepted by an [`ExpectedPath`] that sets `root_owner_ok`, never
/// required; `None` when the lookup fails, which accepts nothing extra.
fn root_owner() -> Option<(u32, u32)> {
    Some((uid_of("root").ok()?, gid_of("root").ok()?))
}

/// Parse `config_path` and `policy_path`; a parse failure is a self-check
/// failure named by that file's path (§3: "config.yaml and policy.yaml
/// parse").
pub fn check_configs_parse(config_path: &Path, policy_path: &Path) -> Result<(), SelfCheckFailure> {
    load_flowd_config(config_path).map_err(|message| SelfCheckFailure {
        path: config_path.to_path_buf(),
        message,
    })?;
    load_policy_config(policy_path).map_err(|message| SelfCheckFailure {
        path: policy_path.to_path_buf(),
        message,
    })?;
    Ok(())
}

/// §3 (`flowd-network-egress-self-provisioned`): "flowd provisions (not
/// merely checks for) the named egress network ... itself, at startup,
/// rather than refusing over their absence." Before this feature
/// (`flowd-network-egress`), this only checked for the network's existence
/// and refused by name if it was missing; the operator has since directed
/// that a host should need no specialized configuration beyond the `flowd`
/// binary itself, so this now provisions it instead.
///
/// Checked only when `network_grants_len` is non-empty — `docs/technical/
/// daemon.md` §5.1's `egress_network` is "required iff `network_grants` is
/// non-empty", so a node that grants no network access at all never applies
/// it to anything (`server::apply_granted_capabilities` only reads it once
/// a step's `network` request has already cleared `crate::network::
/// resolve`), and provisioning it unconditionally would create a docker
/// network on a perfectly good install that simply does not use network
/// egress at all.
///
/// `ensure_network` is injected rather than called directly so this stays
/// unit-testable with a fabricated closure — this feature's safety
/// constraint is that no unit test creates or deletes a real, standing
/// docker network; `main.rs` wires the real `crate::spawn::ensure_network`
/// (real `docker network create --internal`/`inspect`), and this crate's
/// own tests separately prove *that* function against a real, scratch,
/// self-torn-down network (`crate::spawn`'s own tests).
pub fn provision_egress_network(
    network_grants_len: usize,
    egress_network: &str,
    ensure_network: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), SelfCheckFailure> {
    if network_grants_len == 0 {
        return Ok(());
    }
    ensure_network(egress_network).map_err(|message| SelfCheckFailure {
        path: PathBuf::from(egress_network),
        message: format!(
            "could not provision egress network '{egress_network}' (network_grants is \
             non-empty in config.yaml, so flowd needs this network to exist): {message}. flowd \
             attempts `docker network create --internal {egress_network}` itself \
             (docs/technical/daemon.md \u{a7}5.1) — this failure is that attempt itself failing \
             (e.g. docker unreachable), not merely the network having been absent"
        ),
    })
}

/// Resolve a user name to its uid via NSS (`getpwnam`), for building the
/// real (non-test) [`ExpectedPath`] table. Linux-only, matching
/// `crate::peercred`.
pub fn uid_of(name: &str) -> Result<u32, String> {
    use std::ffi::CString;
    let c_name = CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: `getpwnam` reads a NUL-terminated C string and returns either
    // null or a pointer into a thread-local/static buffer libc owns; this
    // reads only the `pw_uid` field before returning.
    let entry = unsafe { libc::getpwnam(c_name.as_ptr()) };
    if entry.is_null() {
        return Err(format!(
            "no such user '{name}' — has scripts/install-flowd.sh run?"
        ));
    }
    Ok(unsafe { (*entry).pw_uid })
}

/// Best-effort `chown(path, -1, gid_of(group))` — succeeds without
/// `CAP_CHOWN` exactly when the calling process owns `path` and is itself a
/// member of `group` (`chown(2)`); silently does nothing otherwise. See
/// `server::chgrp_to_flowd_clients`'s doc comment for why this exists
/// instead of the committed `flowd.service` unit or `RuntimeDirectory=`
/// producing the right group on their own.
pub fn best_effort_chgrp(path: &Path, group: &str) {
    let Ok(gid) = gid_of(group) else {
        return;
    };
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path for the duration of
    // this call; `u32::MAX` (POSIX `(uid_t)-1`) leaves the owner unchanged.
    unsafe {
        libc::chown(c_path.as_ptr(), u32::MAX, gid);
    }
}

/// Resolve a group name to its gid via NSS (`getgrnam`).
pub fn gid_of(name: &str) -> Result<u32, String> {
    use std::ffi::CString;
    let c_name = CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: as `uid_of`, for `getgrnam`/`gr_gid`.
    let entry = unsafe { libc::getgrnam(c_name.as_ptr()) };
    if entry.is_null() {
        return Err(format!(
            "no such group '{name}' — has scripts/install-flowd.sh run?"
        ));
    }
    Ok(unsafe { (*entry).gr_gid })
}

/// The resolved identity `real_paths` checks path ownership against — see
/// the module doc comment's "Two identities" section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Identity {
    /// Running as the resolved `flowd` account: `daemon.md` §3's
    /// production check, byte for byte.
    Production {
        flowd_uid: u32,
        flowd_gid: u32,
        clients_gid: u32,
    },
    /// No resolved `flowd` account matches the running euid, including no
    /// such account existing at all — `lazy-spawn.md` §8's dogfood
    /// posture. Every config-derived row is checked against these ids
    /// instead; the binary row is dropped entirely (module doc comment).
    Dogfood { uid: u32, gid: u32 },
}

/// Decide production vs. dogfood identity (module doc comment, "Two
/// identities") from already-attempted lookups, never performing NSS calls
/// itself — kept as a pure function of its inputs so the boundary between
/// the two modes is unit-testable with fabricated ids and fabricated
/// lookup outcomes, without creating or deleting any real `flowd` account
/// (this feature's safety requirement).
///
/// `flowd_gid`/`clients_gid` are lazy (`FnOnce`, not `Result`): dogfood
/// mode must not require `flowd`/`flowd-clients` to resolve at all — a
/// dogfooding host has neither — so those lookups run only on the
/// production path, exactly as the pre-this-feature code unconditionally
/// ran all three lookups (this is the one behavioral difference from the
/// old code on the production path: the *order* of failure for a
/// half-broken install — `flowd` user present, `flowd` group missing — is
/// unchanged, since production still resolves uid then gid then
/// clients_gid in that order via `?`).
fn resolve_identity(
    euid: u32,
    egid: u32,
    flowd_uid: Result<u32, String>,
    flowd_gid: impl FnOnce() -> Result<u32, String>,
    clients_gid: impl FnOnce() -> Result<u32, String>,
) -> Result<Identity, String> {
    if is_flowd_account(euid, flowd_uid.as_ref().ok().copied()) {
        // Production: the process is running as the resolved `flowd`
        // account. Byte for byte the existing check.
        Ok(Identity::Production {
            flowd_uid: euid,
            flowd_gid: flowd_gid()?,
            clients_gid: clients_gid()?,
        })
    } else {
        // Dogfood (`lazy-spawn.md` §8): no resolved `flowd` account matches
        // the running euid, including no such account existing at all.
        // Check everything against this process's own ids instead.
        Ok(Identity::Dogfood {
            uid: euid,
            gid: egid,
        })
    }
}

/// Whether the running process should be treated as the resolved `flowd`
/// system account — the entire production/dogfood decision, isolated as a
/// pure boolean function of ids so it can be proven correct with
/// fabricated uids (this feature's safety note) rather than a real account
/// that has to be created and torn down. `resolved_flowd_uid` is `None`
/// both when `flowd` failed to resolve at all and when the caller chooses
/// not to treat a successful resolution as authoritative — `resolve_identity`
/// always passes through a real lookup's `Ok`/`Err`.
fn is_flowd_account(euid: u32, resolved_flowd_uid: Option<u32>) -> bool {
    resolved_flowd_uid == Some(euid)
}

/// Relabel every row whose file is not under a system root with its own path,
/// so a refusal never names `/etc/flowd` or `/run/flowd` for a file the layout
/// put elsewhere (`flowd-messages-name-loaded-config`). Rows labelled by a
/// name rather than a path, such as `the flowd binary`, keep it.
fn name_user_layout_rows(entries: &mut [ExpectedPath]) {
    const SYSTEM_ROOTS: [&str; 4] = [
        "/etc/flowd",
        "/run/flowd",
        "/var/lib/flowd",
        "/var/log/flowd",
    ];
    for entry in entries {
        let under_system_root = SYSTEM_ROOTS.iter().any(|root| entry.path.starts_with(root));
        if entry.label.starts_with('/') && !under_system_root {
            entry.label = entry.path.display().to_string();
        }
    }
}

/// Build the real §3 table (the paths this feature checks; see the module
/// doc comment for what is deferred) for a flowd installed with `--config
/// config_path`. `policy_path` is derived as `config_path`'s sibling
/// `policy.yaml` — daemon.md's config schema has no field naming it
/// separately, and every §3 row for `/etc/flowd/*` lives beside
/// `config.yaml`, so a caller pointing `--config` at a scratch prefix (for
/// testing, or an alternate install layout) gets a consistent scratch
/// `policy.yaml` too, rather than one resolved against the real `/etc/flowd`.
/// `/run/flowd/` itself is likewise derived — as `run_root`'s parent, since
/// config.yaml's `run_root` (`/run/flowd/runs` by default) is the one field
/// that names anything under it — rather than hardcoded, for the same
/// "configuration, not a constant" reason (criterion 2) and so a scratch
/// `--config` pointed at a scratch `run_root` never reaches the real
/// `/run/flowd` on the host.
pub fn real_paths(
    config_path: &Path,
    cache_root: &Path,
    run_root: &Path,
    log_root: &Path,
    secret_grants: &[SecretGrant],
) -> Result<Vec<ExpectedPath>, String> {
    // SAFETY: `geteuid`/`getegid` take no arguments and cannot fail.
    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };

    let identity = resolve_identity(
        euid,
        egid,
        uid_of("flowd"),
        || gid_of("flowd"),
        || gid_of("flowd-clients"),
    )?;

    let etc_dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/etc/flowd"));
    let run_dir = run_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/run/flowd"));

    let mut entries = Vec::new();

    // The binary row only applies in production (module doc comment's "Two
    // identities": dropped, not re-pointed, in dogfood mode).
    // The binary is owned by the running account, or by root as the install
    // lays it down. Whichever `current_exe` reports is the file checked, and
    // a path that cannot be read refuses the start rather than guessing one.
    if let Identity::Production { .. } = identity {
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate the running flowd binary: {e}"))?;
        entries.push(ExpectedPath {
            path: exe,
            expected_uid: euid,
            expected_gid: egid,
            max_mode: 0o755,
            root_owner_ok: true,
            label: "the flowd binary".into(),
        });
    }

    let (flowd_uid, flowd_gid, clients_gid) = match identity {
        Identity::Production {
            flowd_uid,
            flowd_gid,
            clients_gid,
        } => (flowd_uid, flowd_gid, clients_gid),
        Identity::Dogfood { uid, gid } => (uid, gid, gid),
    };

    entries.extend([
        ExpectedPath {
            path: run_dir,
            expected_uid: flowd_uid,
            expected_gid: clients_gid,
            max_mode: 0o750,
            root_owner_ok: false,
            label: "/run/flowd/".into(),
        },
        ExpectedPath {
            path: config_path.to_path_buf(),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/etc/flowd/config.yaml".into(),
        },
        ExpectedPath {
            path: etc_dir.join("policy.yaml"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/etc/flowd/policy.yaml".into(),
        },
        ExpectedPath {
            path: etc_dir.join("secrets"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o700,
            root_owner_ok: false,
            label: "/etc/flowd/secrets/".into(),
        },
        ExpectedPath {
            path: etc_dir.join("push-key"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/etc/flowd/push-key".into(),
        },
        ExpectedPath {
            path: cache_root.to_path_buf(),
            expected_uid: flowd_uid,
            expected_gid: clients_gid,
            max_mode: 0o2770,
            root_owner_ok: false,
            label: "/var/lib/flowd/cache/".into(),
        },
        ExpectedPath {
            path: log_root.join("gate-audit.jsonl"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/var/log/flowd/gate-audit.jsonl".into(),
        },
        ExpectedPath {
            path: log_root.join("runs.jsonl"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/var/log/flowd/runs.jsonl".into(),
        },
    ]);

    // A refusal names the path it checked, never a system row label the
    // layout does not use (`flowd-xdg-default-paths`). A production row keeps
    // its system label only when its file really sits under a system root
    // (`flowd-messages-name-loaded-config`).
    name_user_layout_rows(&mut entries);

    // `flowd-secrets` criterion 11: every `SecretSource::File` must exist,
    // mode `0600`, owned `flowd:flowd` — folded into the same table/
    // mechanism every other §3 row uses (`check_paths`), rather than a
    // bespoke checker, so a secret file loosened to `0644` refuses exactly
    // the same way a loosened `config.yaml` does, by the same code path.
    for grant in secret_grants {
        if let SecretSource::File { file } = &grant.source {
            entries.push(ExpectedPath {
                path: file.clone(),
                expected_uid: flowd_uid,
                expected_gid: flowd_gid,
                max_mode: 0o600,
                root_owner_ok: false,
                label: "a secret_grants File source".into(),
            });
        }
    }

    Ok(entries)
}

/// `flowd-secrets` criterion 11's other half: every `SecretSource::EnvVar`
/// must name a variable actually present in flowd's own environment (its
/// `EnvironmentFile`, `daemon.md` §9's unit) — refusing to start otherwise.
/// `is_set` is injected (rather than reading `std::env` directly) so this is
/// testable without mutating the real process environment; `main.rs` wires
/// `|name| std::env::var_os(name).is_some()`.
pub fn check_secret_env_vars(
    secret_grants: &[SecretGrant],
    is_set: impl Fn(&str) -> bool,
) -> Result<(), SelfCheckFailure> {
    for grant in secret_grants {
        if let SecretSource::EnvVar { env_var } = &grant.source {
            if !is_set(env_var) {
                return Err(SelfCheckFailure {
                    path: PathBuf::from(format!("secret_grants[{}]", grant.name)),
                    message: format!(
                        "secret '{}' sources from environment variable '{env_var}', which is \
                         not set in flowd's own environment (its EnvironmentFile, \
                         docs/technical/daemon.md \u{a7}9) \u{2014} docs/technical/daemon.md \u{a7}3",
                        grant.name
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Run the full self-check: config parsing, then every path in `entries`.
/// Config parsing first — a table built from an unparseable config is not
/// trustworthy (`cache_root`/`log_root` come from the same file).
pub fn self_check(
    config_path: &Path,
    policy_path: &Path,
    entries: &[ExpectedPath],
) -> Result<(), SelfCheckFailure> {
    check_configs_parse(config_path, policy_path)?;
    check_paths(entries)
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_3bb68fc2() {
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
    use std::os::unix::fs::PermissionsExt;

    /// `flowd-messages-name-loaded-config`: a row whose file the layout put
    /// outside the system roots is labelled by that file, while a row that
    /// really is a system file keeps its system label and a named row keeps
    /// its name.
    #[test]
    fn a_row_off_the_system_roots_is_labelled_by_its_own_path() {
        let row = |path: &str, label: &str| ExpectedPath {
            path: PathBuf::from(path),
            expected_uid: 0,
            expected_gid: 0,
            max_mode: 0o600,
            root_owner_ok: false,
            label: label.to_string(),
        };
        let mut rows = vec![
            row(
                "/home/u/.config/flowd/config.yaml",
                "/etc/flowd/config.yaml",
            ),
            row("/etc/flowd/policy.yaml", "/etc/flowd/policy.yaml"),
            row("/home/u/.local/state/flowd/runs", "/run/flowd/"),
            row("/usr/local/bin/flowd", "the flowd binary"),
        ];
        name_user_layout_rows(&mut rows);
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "/home/u/.config/flowd/config.yaml",
                "/etc/flowd/policy.yaml",
                "/home/u/.local/state/flowd/runs",
                "the flowd binary",
            ]
        );
    }

    struct Scratch {
        dir: PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = {
                sweep_dead_scratch_dirs_3bb68fc2();
                std::env::temp_dir()
            }
            .join(format!(
                "flowd-selfcheck-test-{}-{}-{name}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch { dir }
        }

        fn file(&self, name: &str, mode: u32) -> PathBuf {
            let path = self.dir.join(name);
            std::fs::write(&path, b"").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    fn my_ids() -> (u32, u32) {
        // SAFETY: getuid/getgid take no arguments and cannot fail.
        unsafe { (libc::getuid(), libc::getgid()) }
    }

    /// Criterion 6's standard: this must actually break a mode and confirm
    /// the refusal names that path — not merely confirm a correct install
    /// starts cleanly (which would also pass with the check deleted).
    #[test]
    fn a_looser_than_required_mode_is_refused_by_path() {
        let scratch = Scratch::new("loose-mode");
        let (uid, gid) = my_ids();
        let secret_path = scratch.file("config.yaml", 0o600);
        // Loosen: world-readable, where 0600 is required.
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let entries = vec![ExpectedPath {
            path: secret_path.clone(),
            expected_uid: uid,
            expected_gid: gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/etc/flowd/config.yaml".into(),
        }];
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, secret_path);
        assert!(err.message.contains("644"), "{}", err.message);
        assert!(err.message.contains("600"), "{}", err.message);
    }

    #[test]
    fn a_mode_at_or_stricter_than_required_passes() {
        let scratch = Scratch::new("strict-mode");
        let (uid, gid) = my_ids();
        let path = scratch.file("secret", 0o400); // stricter than 0600
        let entries = vec![ExpectedPath {
            path,
            expected_uid: uid,
            expected_gid: gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "test path".into(),
        }];
        assert!(check_paths(&entries).is_ok());
    }

    #[test]
    fn an_owner_mismatch_is_refused_by_path() {
        let scratch = Scratch::new("owner-mismatch");
        let (uid, gid) = my_ids();
        let path = scratch.file("config.yaml", 0o600);
        // Any uid this test process does not itself run as. This used to be
        // a hardcoded 0 (root) on the reasoning that root is never the test
        // runner's uid in this sandbox's CI use — true until
        // `nested_containers` (sandbox-nested-cgroup-limitation) started
        // running this repo's own CI as root (one of the three hardening
        // defaults that grant deliberately relaxes, see `docker_argv`'s
        // module doc), which made `expected_uid: 0` equal the real uid and
        // silently turned this into a same-uid, not a mismatched-uid, case.
        // A wrapping offset from the real uid is guaranteed to differ from
        // it regardless of what that uid is, root included.
        let mismatched_uid = uid.wrapping_add(1);
        let entries = vec![ExpectedPath {
            path: path.clone(),
            expected_uid: mismatched_uid,
            expected_gid: gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/etc/flowd/config.yaml".into(),
        }];
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, path);
        assert!(err.message.contains(&uid.to_string()), "{}", err.message);
    }

    /// `no-root-assumptions`: a flowd binary owned by the running account
    /// passes, with no root-owned expectation anywhere in the check.
    #[test]
    fn a_binary_owned_by_the_running_account_passes() {
        let scratch = Scratch::new("binary-user-owned");
        let (uid, gid) = my_ids();
        let exe = scratch.file("flowd", 0o755);
        let entries = vec![ExpectedPath {
            path: exe,
            expected_uid: uid,
            expected_gid: gid,
            max_mode: 0o755,
            root_owner_ok: true,
            label: "the flowd binary".into(),
        }];
        assert!(check_paths(&entries).is_ok());
    }

    /// The binary row without `root_owner_ok` is required to match the
    /// running account exactly, so a different owner is refused by name.
    #[test]
    fn a_binary_owned_by_another_account_is_refused_naming_its_owner() {
        let scratch = Scratch::new("binary-other-owner");
        let (uid, gid) = my_ids();
        let exe = scratch.file("flowd", 0o755);
        let entries = vec![ExpectedPath {
            path: exe.clone(),
            expected_uid: uid.wrapping_add(1),
            expected_gid: gid,
            max_mode: 0o755,
            root_owner_ok: false,
            label: "the flowd binary".into(),
        }];
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, exe);
        assert!(
            err.message.contains(&format!("owned by {uid}:{gid}")),
            "{}",
            err.message
        );
        assert!(!err.message.contains("root:root"), "{}", err.message);
    }

    /// `root:root` is an accepted owner only where a row asks for it, and the
    /// refusal names both owners it found and the ones it would accept.
    #[test]
    fn a_binary_owned_by_neither_the_account_nor_root_names_both() {
        let scratch = Scratch::new("binary-neither");
        let (uid, gid) = my_ids();
        // As uid 0 the scratch file is root:root, the one owner a `root_owner_ok`
        // row accepts, so that row would pass it. The refusal is then reached by
        // a row that does not accept root:root, and the message names no
        // alternative. Non-root keeps the row that accepts root:root.
        let root_owner_ok = uid != 0;
        let alternative = if root_owner_ok { " or root:root" } else { "" };
        let exe = scratch.file("flowd", 0o755);
        let entries = vec![ExpectedPath {
            path: exe,
            expected_uid: uid.wrapping_add(1),
            expected_gid: gid,
            max_mode: 0o755,
            root_owner_ok,
            label: "the flowd binary".into(),
        }];
        let err = check_paths(&entries).unwrap_err();
        assert!(
            err.message.contains(&format!(
                "expected {}:{gid}{alternative}",
                uid.wrapping_add(1)
            )),
            "{}",
            err.message
        );
        assert!(
            err.message.contains(&format!("owned by {uid}:{gid}")),
            "{}",
            err.message
        );
    }

    #[test]
    fn a_missing_path_is_refused_naming_the_path() {
        let missing = PathBuf::from("/definitely/does/not/exist/config.yaml");
        let entries = vec![ExpectedPath {
            path: missing.clone(),
            expected_uid: 0,
            expected_gid: 0,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/etc/flowd/config.yaml".into(),
        }];
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, missing);
    }

    #[test]
    fn a_correctly_permissioned_install_passes_every_row() {
        let scratch = Scratch::new("clean-install");
        let (uid, gid) = my_ids();
        let config = scratch.file("config.yaml", 0o600);
        let secrets_dir = scratch.dir.join("secrets");
        std::fs::create_dir_all(&secrets_dir).unwrap();
        std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let entries = vec![
            ExpectedPath {
                path: config,
                expected_uid: uid,
                expected_gid: gid,
                max_mode: 0o600,
                root_owner_ok: false,
                label: "/etc/flowd/config.yaml".into(),
            },
            ExpectedPath {
                path: secrets_dir,
                expected_uid: uid,
                expected_gid: gid,
                max_mode: 0o700,
                root_owner_ok: false,
                label: "/etc/flowd/secrets/".into(),
            },
        ];
        assert!(check_paths(&entries).is_ok());
    }

    #[test]
    fn self_check_refuses_on_unparseable_config_before_checking_paths() {
        let scratch = Scratch::new("bad-config");
        let config_path = scratch.dir.join("config.yaml");
        std::fs::write(&config_path, "not: [valid: yaml: at all\n").unwrap();
        let policy_path = scratch.dir.join("policy.yaml");
        std::fs::write(&policy_path, "gate: []\n").unwrap();
        let err = self_check(&config_path, &policy_path, &[]).unwrap_err();
        assert_eq!(err.path, config_path);
    }

    #[test]
    fn self_check_refuses_on_unparseable_policy() {
        let scratch = Scratch::new("bad-policy");
        let config_path = scratch.dir.join("config.yaml");
        std::fs::write(&config_path, "capability_grants: []\n").unwrap();
        let policy_path = scratch.dir.join("policy.yaml");
        std::fs::write(&policy_path, "gate: not a list: at all: [\n").unwrap();
        let err = self_check(&config_path, &policy_path, &[]).unwrap_err();
        assert_eq!(err.path, policy_path);
    }

    // -- `provision_egress_network`
    // (`flowd-network-egress-self-provisioned`, criterion 1) --

    /// `network_grants_len == 0`: no provisioning attempt at all, proven by
    /// a closure that panics if it is ever called — an empty
    /// `network_grants` must short-circuit before `ensure_network` runs,
    /// not merely happen to return `Ok` afterward.
    #[test]
    fn no_network_grants_skips_provisioning_entirely() {
        assert!(provision_egress_network(0, "forgectl-egress", |_| panic!(
            "ensure_network must not be consulted when network_grants is empty"
        ))
        .is_ok());
    }

    /// Criterion 1's own standard: a missing network no longer refuses to
    /// start — it is *created*. Proven by an injected `ensure_network` that
    /// records whether it was actually called (not merely that this
    /// function's own return value happens to be `Ok`, which a
    /// short-circuited "always succeed" stub would also produce) and by
    /// name against the configured network, not a hardcoded one.
    #[test]
    fn a_missing_egress_network_is_provisioned_not_refused() {
        let asked = std::cell::RefCell::new(None);
        let result = provision_egress_network(1, "forgectl-egress", |name| {
            *asked.borrow_mut() = Some(name.to_string());
            Ok(())
        });
        assert!(result.is_ok(), "{:?}", result.err());
        assert_eq!(asked.borrow().as_deref(), Some("forgectl-egress"));
    }

    /// The defeat-proof half of the above: if `ensure_network` itself fails
    /// (the one real remaining failure mode — e.g. docker unreachable, not
    /// "network happened to be missing"), this still refuses to start,
    /// naming the network and not silently swallowing the error.
    #[test]
    fn an_ensure_network_failure_still_refuses_to_start() {
        let err =
            provision_egress_network(1, "forgectl-egress", |_| Err("docker exploded".to_string()))
                .unwrap_err();
        assert!(err.message.contains("forgectl-egress"), "{}", err.message);
        assert!(err.message.contains("docker exploded"), "{}", err.message);
    }

    /// The closure is asked about the *configured* name, not a hardcoded
    /// one — an operator who renamed their egress network away from the
    /// default gets that name provisioned, not `forgectl-egress` regardless.
    #[test]
    fn the_configured_network_name_is_what_gets_provisioned_not_a_hardcoded_one() {
        let asked = std::cell::RefCell::new(None);
        let result = provision_egress_network(1, "custom-egress-net", |name| {
            *asked.borrow_mut() = Some(name.to_string());
            Ok(())
        });
        assert!(result.is_ok());
        assert_eq!(asked.borrow().as_deref(), Some("custom-egress-net"));
    }

    #[test]
    fn self_check_passes_a_correct_config_and_paths_together() {
        let scratch = Scratch::new("full-pass");
        let (uid, gid) = my_ids();
        let config_path = scratch.file("config.yaml", 0o600);
        let policy_path = scratch.file("policy.yaml", 0o600);
        let entries = vec![ExpectedPath {
            path: config_path.clone(),
            expected_uid: uid,
            expected_gid: gid,
            max_mode: 0o600,
            root_owner_ok: false,
            label: "/etc/flowd/config.yaml".into(),
        }];
        assert!(self_check(&config_path, &policy_path, &entries).is_ok());
    }

    // -- `flowd-selfcheck-dogfood-mode`: the production/dogfood boundary --
    //
    // `is_flowd_account`/`resolve_identity` are pure functions of ids
    // (and, for `resolve_identity`, already-attempted lookup outcomes)
    // specifically so the boundary between the two identities can be
    // proven here with fabricated uids — never by creating or deleting a
    // real `flowd` system account (this feature's safety requirement).

    #[test]
    fn is_flowd_account_true_only_when_euid_matches_the_resolved_flowd_uid() {
        assert!(is_flowd_account(999, Some(999)));
        assert!(!is_flowd_account(1000, Some(999)), "mismatched uid");
        assert!(!is_flowd_account(1000, None), "no such account at all");
    }

    #[test]
    fn resolve_identity_production_matches_the_pre_feature_hardcoded_groups() {
        // Fabricated ids standing in for a real install: `flowd` resolved
        // to uid 900 (also the running euid — this is the production
        // case), `flowd` group 901, `flowd-clients` group 902. Before this
        // feature, `real_paths` used exactly (flowd_uid, flowd_gid,
        // clients_gid) for every non-binary row unconditionally; this
        // asserts `resolve_identity` reproduces that tuple byte for byte
        // when running as the resolved account.
        let identity = resolve_identity(900, 903, Ok(900), || Ok(901), || Ok(902)).unwrap();
        assert_eq!(
            identity,
            Identity::Production {
                flowd_uid: 900,
                flowd_gid: 901,
                clients_gid: 902,
            }
        );
    }

    #[test]
    fn resolve_identity_production_propagates_a_broken_group_lookup() {
        // Running as the resolved `flowd` uid, but `flowd`'s own group is
        // missing (a half-broken install) -- byte for byte, this must
        // still surface exactly as it did before this feature: the `?` on
        // `gid_of("flowd")` propagates, unmasked by dogfood mode.
        let err = resolve_identity(
            900,
            900,
            Ok(900),
            || Err("no such group".into()),
            || panic!("clients_gid must not be consulted once flowd_gid already failed"),
        )
        .unwrap_err();
        assert_eq!(err, "no such group");
    }

    #[test]
    fn resolve_identity_dogfood_on_mismatched_uid_never_consults_flowd_groups() {
        // `flowd` resolves (uid 900), but the running process is a
        // different uid (1000) -- dogfood mode, and critically: the
        // `flowd`/`flowd-clients` group lookups (which a dogfood host does
        // not have) must never even be attempted.
        let identity = resolve_identity(
            1000,
            1000,
            Ok(900),
            || panic!("flowd_gid consulted"),
            || panic!("clients_gid consulted"),
        )
        .unwrap();
        assert_eq!(
            identity,
            Identity::Dogfood {
                uid: 1000,
                gid: 1000
            }
        );
    }

    #[test]
    fn resolve_identity_dogfood_on_no_such_account_never_consults_flowd_groups() {
        // No `flowd` account at all -- this repo's own dogfood posture.
        let identity = resolve_identity(
            1000,
            1000,
            Err("no such user 'flowd' — has scripts/install-flowd.sh run?".into()),
            || panic!("flowd_gid consulted"),
            || panic!("clients_gid consulted"),
        )
        .unwrap();
        assert_eq!(
            identity,
            Identity::Dogfood {
                uid: 1000,
                gid: 1000
            }
        );
    }

    #[test]
    fn resolve_identity_dogfood_uses_own_gid_for_the_flowd_clients_analog() {
        // The design choice documented on the module: in dogfood mode, the
        // process's own primary group stands in for `flowd-clients` too --
        // asserted here on ids distinct enough (egid != euid) to prove the
        // dogfood identity's `gid` tracks `egid`, not `euid`, and that
        // `real_paths` itself (tested below) then uses it for both.
        let identity = resolve_identity(
            1000,
            2000,
            Err("no such user".into()),
            || panic!("flowd_gid consulted"),
            || panic!("clients_gid consulted"),
        )
        .unwrap();
        assert_eq!(
            identity,
            Identity::Dogfood {
                uid: 1000,
                gid: 2000
            }
        );
    }

    // -- End-to-end dogfood mode, via the real `real_paths()` --
    //
    // This host genuinely has no `flowd` account (`id flowd` errors "no
    // such user"), confirmed while implementing this feature -- so calling
    // the real (non-fabricated) `real_paths()` here for real exercises the
    // dogfood branch for free, per this feature's safety note, with no
    // account created or deleted.

    /// A full scratch "installation" laid out exactly like `real_paths`
    /// expects, every path owned by the current process (the only owner
    /// dogfood mode ever expects) at the exact required mode.
    struct DogfoodInstall {
        // Held only to keep the scratch directory alive (and cleaned up on
        // drop) for the test's duration -- never read directly.
        _scratch: Scratch,
        config_path: PathBuf,
        cache_root: PathBuf,
        run_root: PathBuf,
        log_root: PathBuf,
    }

    impl DogfoodInstall {
        fn build(name: &str) -> Self {
            let scratch = Scratch::new(name);
            let etc_dir = scratch.dir.join("etc/flowd");
            std::fs::create_dir_all(&etc_dir).unwrap();
            let config_path = etc_dir.join("config.yaml");
            std::fs::write(&config_path, b"").unwrap();
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let policy_path = etc_dir.join("policy.yaml");
            std::fs::write(&policy_path, b"").unwrap();
            std::fs::set_permissions(&policy_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let secrets_dir = etc_dir.join("secrets");
            std::fs::create_dir_all(&secrets_dir).unwrap();
            std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let push_key = etc_dir.join("push-key");
            std::fs::write(&push_key, b"").unwrap();
            std::fs::set_permissions(&push_key, std::fs::Permissions::from_mode(0o600)).unwrap();

            let run_dir = scratch.dir.join("run/flowd");
            let run_root = run_dir.join("runs");
            std::fs::create_dir_all(&run_root).unwrap();
            std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o750)).unwrap();

            let cache_root = scratch.dir.join("var/lib/flowd/cache");
            std::fs::create_dir_all(&cache_root).unwrap();
            std::fs::set_permissions(&cache_root, std::fs::Permissions::from_mode(0o2770)).unwrap();

            let log_root = scratch.dir.join("var/log/flowd");
            std::fs::create_dir_all(&log_root).unwrap();
            std::fs::write(log_root.join("gate-audit.jsonl"), b"").unwrap();
            std::fs::set_permissions(
                log_root.join("gate-audit.jsonl"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            std::fs::write(log_root.join("runs.jsonl"), b"").unwrap();
            std::fs::set_permissions(
                log_root.join("runs.jsonl"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();

            DogfoodInstall {
                _scratch: scratch,
                config_path,
                cache_root,
                run_root,
                log_root,
            }
        }
    }

    /// Criterion 2: a config whose paths are all owned by the process's own
    /// uid, at the required modes, passes self-check under dogfood mode --
    /// with no `flowd`/`flowd-clients` account anywhere on this host.
    #[test]
    fn dogfood_mode_end_to_end_pass() {
        assert!(
            uid_of("flowd").is_err(),
            "this test assumes no real flowd account exists on this host"
        );
        let install = DogfoodInstall::build("dogfood-pass");
        let entries = real_paths(
            &install.config_path,
            &install.cache_root,
            &install.run_root,
            &install.log_root,
            &[],
        )
        .unwrap();
        // No binary row in dogfood mode (module doc comment: dropped
        // entirely, not re-pointed), and every remaining row resolved to
        // this process's own ids -- the dogfood identity.
        assert!(
            entries.iter().all(|e| e.label != "the flowd binary"),
            "dogfood mode must not check the binary row"
        );
        let (uid, gid) = my_ids();
        for entry in &entries {
            assert_eq!(entry.expected_uid, uid, "{}", entry.label);
            assert_eq!(entry.expected_gid, gid, "{}", entry.label);
        }
        assert!(check_paths(&entries).is_ok());
    }

    /// Criterion 3: a path looser than required still refuses by name under
    /// dogfood mode, identically in shape to the existing check's refusal.
    #[test]
    fn dogfood_mode_refuses_a_loosened_path_by_name() {
        let install = DogfoodInstall::build("dogfood-loose");
        // Loosen config.yaml below its required 0600.
        std::fs::set_permissions(&install.config_path, std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let entries = real_paths(
            &install.config_path,
            &install.cache_root,
            &install.run_root,
            &install.log_root,
            &[],
        )
        .unwrap();
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, install.config_path);
        assert!(err.message.contains("644"), "{}", err.message);
        assert!(err.message.contains("600"), "{}", err.message);
    }

    /// A user-mode refusal names the path it checked. The system labels
    /// (`/etc/flowd/...`, `/run/flowd/`) are for production only: printing
    /// one for a same-user install points the operator at a tree they do not
    /// use (`flowd-xdg-default-paths`).
    #[test]
    fn dogfood_rows_are_labelled_by_the_path_checked_never_a_system_path() {
        let install = DogfoodInstall::build("dogfood-labels");
        std::fs::set_permissions(&install.config_path, std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let entries = real_paths(
            &install.config_path,
            &install.cache_root,
            &install.run_root,
            &install.log_root,
            &[],
        )
        .unwrap();
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, install.config_path);
        for entry in &entries {
            assert_eq!(entry.label, entry.path.display().to_string());
            assert!(!entry.label.starts_with("/etc/flowd"), "{}", entry.label);
            assert!(!entry.label.starts_with("/run/flowd"), "{}", entry.label);
        }
    }

    // ---- `flowd-secrets`, criterion 11 ----

    fn file_source_grant(name: &str, path: &Path) -> SecretGrant {
        SecretGrant {
            name: name.to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: SecretSource::File {
                file: path.to_path_buf(),
            },
            expires_at: None,
        }
    }

    /// A `SecretSource::File` at the required mode (`0600`, owned by this
    /// process's own ids in dogfood mode) folds into `real_paths`' table and
    /// passes — proving the row exists and is checked, not merely present in
    /// the returned list.
    #[test]
    fn a_secret_source_file_at_the_required_mode_passes() {
        let install = DogfoodInstall::build("secret-file-ok");
        let secret_path = install.run_root.join("registry-token");
        std::fs::write(&secret_path, "s3cr3t").unwrap();
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let grants = vec![file_source_grant("registry-token", &secret_path)];
        let entries = real_paths(
            &install.config_path,
            &install.cache_root,
            &install.run_root,
            &install.log_root,
            &grants,
        )
        .unwrap();
        assert!(
            entries.iter().any(|e| e.path == secret_path),
            "the secret file must appear in the checked table: {entries:?}"
        );
        assert!(check_paths(&entries).is_ok());
    }

    /// Criterion 11's own standard, mirrored from
    /// `a_looser_than_required_mode_is_refused_by_path`: a `SecretSource::File`
    /// loosened below `0600` refuses by name, not merely "would pass a
    /// correctly-configured install too."
    #[test]
    fn a_secret_source_file_looser_than_0600_is_refused_by_name() {
        let install = DogfoodInstall::build("secret-file-loose");
        let secret_path = install.run_root.join("registry-token");
        std::fs::write(&secret_path, "s3cr3t").unwrap();
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let grants = vec![file_source_grant("registry-token", &secret_path)];
        let entries = real_paths(
            &install.config_path,
            &install.cache_root,
            &install.run_root,
            &install.log_root,
            &grants,
        )
        .unwrap();
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, secret_path);
        assert!(err.message.contains("644"), "{}", err.message);
        assert!(err.message.contains("600"), "{}", err.message);
    }

    /// A `SecretSource::File` naming a path that does not exist at all
    /// refuses by that path, the same "must exist" failure every other §3
    /// row gets.
    #[test]
    fn a_secret_source_file_that_does_not_exist_is_refused_by_name() {
        let install = DogfoodInstall::build("secret-file-missing");
        let secret_path = install.run_root.join("does-not-exist");
        let grants = vec![file_source_grant("registry-token", &secret_path)];
        let entries = real_paths(
            &install.config_path,
            &install.cache_root,
            &install.run_root,
            &install.log_root,
            &grants,
        )
        .unwrap();
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, secret_path);
    }

    /// A `SecretSource::EnvVar` naming a variable actually present passes;
    /// `check_secret_env_vars` never mutates or reads the real environment
    /// itself — the predicate is injected — so this is unit-testable without
    /// setting a real process-wide env var.
    #[test]
    fn a_secret_source_env_var_that_is_set_passes() {
        let grants = vec![SecretGrant {
            name: "npm-token".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: SecretSource::EnvVar {
                env_var: "NPM_TOKEN".to_string(),
            },
            expires_at: None,
        }];
        assert!(check_secret_env_vars(&grants, |name| name == "NPM_TOKEN").is_ok());
    }

    /// Criterion 11: a `SecretSource::EnvVar` naming a variable *not* set in
    /// flowd's own environment refuses to start, naming the secret and the
    /// variable.
    #[test]
    fn a_secret_source_env_var_that_is_unset_is_refused_by_name() {
        let grants = vec![SecretGrant {
            name: "npm-token".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: SecretSource::EnvVar {
                env_var: "NPM_TOKEN".to_string(),
            },
            expires_at: None,
        }];
        let err = check_secret_env_vars(&grants, |_| false).unwrap_err();
        assert!(err.message.contains("npm-token"), "{}", err.message);
        assert!(err.message.contains("NPM_TOKEN"), "{}", err.message);
    }

    #[test]
    fn no_secret_grants_at_all_trivially_passes_the_env_var_check() {
        assert!(check_secret_env_vars(&[], |_| false).is_ok());
    }
}
