//! Protected refs (`platform/docs/architecture.md`, "Protected refs"). The Git worker enforces them on the
//! server, in its receive path. Nothing here trusts the client.
//!
//! The worker runs `git-http-backend` with `core.hooksPath` set to a directory the worker owns. That directory
//! holds one `pre-receive` hook. The hook runs this binary as `superfield-platform pre-receive`. It reads every
//! proposed ref update and refuses the whole push when one would force-update or delete a protected ref. Git
//! applies no update at all when `pre-receive` fails. So a refused push leaves every ref unchanged.
//!
//! A repository's protected refs are its default branch, read from its `HEAD`, and the refs its owner named
//! through the API. The worker reads the named refs from the registry and passes them to the hook in
//! `PLATFORM_PROTECTED_REFS`. The hook itself needs no database.
//!
//! A repository the forge is on for gets one more rule: a push never moves its default branch, because only the merge
//! queue does (`forge::code::trunk_rule`). The worker decides whether the forge is on and says so in
//! `PLATFORM_FORGE_TRUNK_RULE`. With the variable absent, the rules are the two above and nothing else.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use superfield_platform::forge::code::{trunk_rule, RefMover};

/// The hook runs the program this names.
pub const HOOK_EXE_ENV: &str = "PLATFORM_HOOK_EXE";
/// The named protected refs, one per line.
pub const PROTECTED_ENV: &str = "PLATFORM_PROTECTED_REFS";
/// Set to `1` when the forge is on for the repository, and absent otherwise.
pub const FORGE_TRUNK_ENV: &str = "PLATFORM_FORGE_TRUNK_RULE";
/// A repository's owner may name at most this many protected refs.
pub const MAX_NAMED: usize = 100;
/// The longest ref name the API accepts.
pub const MAX_REF_LEN: usize = 255;

/// The refs a repository's owner named. The repository's row owns them, so they go when it goes.
pub const REFS_DDL: &[&str] = &["create table if not exists protected_refs (
        owner text not null,
        name text not null,
        ref_name text not null check (ref_name like 'refs/%' and length(ref_name) <= 255),
        created_at timestamptz not null default now(),
        primary key (owner, name, ref_name),
        foreign key (owner, name) references repos (owner, name) on delete cascade
    )"];

const HOOK_SCRIPT: &str = "#!/bin/sh\n\
# Installed by the Platform Git worker. It refuses a push that force-updates or deletes a protected ref.\n\
# An unset program fails the hook, so the push is refused.\n\
exec \"$PLATFORM_HOOK_EXE\" pre-receive\n";

/// The hook directory under the worker's data root. It sits beside `repos`, so Git never serves it.
pub fn hooks_dir(root: &Path) -> PathBuf {
    root.join("hooks")
}

/// Write the `pre-receive` hook. It replaces the file in one rename, so a push never runs half a hook.
pub fn install_hook(root: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = hooks_dir(root);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".pre-receive.{}", std::process::id()));
    std::fs::write(&tmp, HOOK_SCRIPT)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, dir.join("pre-receive"))
}

/// Whether the hook is in place. Git skips a missing hook without a word, so the worker checks before every push.
pub fn hook_installed(root: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(hooks_dir(root).join("pre-receive"))
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The environment `git-http-backend` needs so that `receive-pack` runs the hook with these named refs. `forge` is
/// whether the forge is on for the repository.
pub fn hook_env(
    root: &Path,
    named: &[String],
    forge: bool,
) -> std::io::Result<Vec<(&'static str, OsString)>> {
    let mut env = vec![
        ("GIT_CONFIG_COUNT", "1".into()),
        ("GIT_CONFIG_KEY_0", "core.hooksPath".into()),
        ("GIT_CONFIG_VALUE_0", hooks_dir(root).into()),
        (HOOK_EXE_ENV, std::env::current_exe()?.into()),
        (PROTECTED_ENV, named.join("\n").into()),
    ];
    if forge {
        env.push((FORGE_TRUNK_ENV, "1".into()));
    }
    Ok(env)
}

/// Whether the API accepts `name` as a ref to protect: a full name under `refs/` that Git itself accepts.
pub fn valid_ref_name(name: &str) -> bool {
    if !name.starts_with("refs/") || name.len() > MAX_REF_LEN {
        return false;
    }
    Command::new("git")
        .args(["check-ref-format", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The ref a bare repository's `HEAD` names: its default branch. `None` when it cannot be read.
pub fn default_ref(repo: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["symbolic-ref", "-q", "HEAD"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && name.starts_with("refs/")).then_some(name)
}

/// One line of `pre-receive` input: `<old> <new> <ref>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub old: String,
    pub new: String,
    pub name: String,
}

/// Git's hook input, one update per line. `None` when a line is not three fields.
pub fn parse_updates(input: &str) -> Option<Vec<Update>> {
    input
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let mut f = line.split(' ');
            let (old, new, name) = (f.next()?, f.next()?, f.next()?);
            if f.next().is_some() || old.is_empty() || new.is_empty() || name.is_empty() {
                return None;
            }
            Some(Update {
                old: old.into(),
                new: new.into(),
                name: name.into(),
            })
        })
        .collect()
}

/// Git writes an all-zero object ID for a ref that does not exist on one side of an update.
fn is_zero(oid: &str) -> bool {
    oid.bytes().all(|b| b == b'0')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Delete(String),
    Force(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Delete(r) => write!(f, "refusing to delete protected ref {r}"),
            Refusal::Force(r) => write!(f, "refusing to force-update protected ref {r}"),
        }
    }
}

/// Every update that would delete a protected ref, or move it to a commit that does not descend from its
/// current one. Creating a protected ref is allowed. `descends(old, new)` is true only when `new` contains
/// `old`. An error there must answer false, so a doubt refuses.
pub fn refusals(
    updates: &[Update],
    protected: &[String],
    descends: impl Fn(&str, &str) -> bool,
) -> Vec<Refusal> {
    updates
        .iter()
        .filter(|u| protected.contains(&u.name))
        .filter_map(|u| {
            if is_zero(&u.new) {
                Some(Refusal::Delete(u.name.clone()))
            } else if is_zero(&u.old) || descends(&u.old, &u.new) {
                None
            } else {
                Some(Refusal::Force(u.name.clone()))
            }
        })
        .collect()
}

// Plan: platform-forge-trunk-rule (docs/prototypes/forge-prototype-plan.md §4.1 "Trunk rule" and "Gap")
// Intent: only a queue landing moves trunk, so a push to the default branch is refused even as a fast-forward. The
//         push that creates a trunk the repository does not have yet still lands.
// Approach: `run_hook` asks `forge::code::trunk_rule` (library) for each update, beside `refusals`. It also refuses
//           Sharp's own refs. `prepare_plain_push` tells Git to hide them, and a repository made before the forge was
//           on may lack that setting.
// Status: implemented and tested (`platform/tests/forge_landing.rs`). It adds nothing unless the worker set `FORGE_TRUNK_ENV`.
/// Every reason the forge refuses these updates. `exists` answers whether the repository holds a ref now.
fn forge_refusals(updates: &[Update], trunk: &str, exists: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for u in updates {
        // Git checks `old` again when it applies the update, so a trunk that appears meanwhile is not moved.
        let creates = is_zero(&u.old) && !is_zero(&u.new) && !exists(&u.name);
        if let Err(code) = trunk_rule(trunk, &u.name, RefMover::Push { creates }) {
            out.push(format!(
                "refusing to move trunk {}: {code}. Push a branch, open a ticket for it and enter the queue",
                u.name
            ));
        }
        if sharp::forge::is_sharp_ref(&u.name) {
            out.push(format!(
                "refusing to write {}: only the merge engine writes its own refs",
                u.name
            ));
        }
    }
    out
}

/// Whether the repository in the working directory holds the ref `name`. A doubt answers true, which refuses.
fn ref_exists(name: &str) -> bool {
    let status = Command::new("git")
        .args(["show-ref", "--verify", "--quiet", "--", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // 1 is the answer "no such ref". Any other failure is no answer.
    !status.is_ok_and(|s| s.code() == Some(1))
}

/// The repository's own `hooks/pre-receive`, if it has one. `core.hooksPath` hides it from Git, so this hook
/// runs it after the policy passes, with the same input. Its status is the push's status.
fn repo_hook(input: &str) -> i32 {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let git_dir = std::env::var_os("GIT_DIR").map_or_else(|| PathBuf::from("."), PathBuf::from);
    let hook = git_dir.join("hooks").join("pre-receive");
    if !std::fs::metadata(&hook).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
        return 0;
    }
    let Ok(mut child) = Command::new(&hook).stdin(Stdio::piped()).spawn() else {
        eprintln!("refusing the push: the repository's pre-receive hook could not start");
        return 1;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    child.wait().map_or(1, |s| s.code().unwrap_or(1))
}

/// `superfield-platform pre-receive`, run by Git inside the repository with the pushed objects in quarantine.
/// Returns the exit status: 0 accepts the push, anything else refuses all of it.
pub fn run_hook() -> i32 {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        eprintln!("refusing the push: the ref updates could not be read");
        return 1;
    }
    let Some(updates) = parse_updates(&input) else {
        eprintln!("refusing the push: the ref updates are malformed");
        return 1;
    };
    // Git runs the hook with the repository as its working directory and `GIT_DIR` set.
    let Some(default) = default_ref(Path::new(".")) else {
        eprintln!("refusing the push: the default branch could not be read");
        return 1;
    };
    let forge = match std::env::var_os(FORGE_TRUNK_ENV) {
        None => false,
        Some(v) if v == "1" => true,
        Some(_) => {
            eprintln!("refusing the push: {FORGE_TRUNK_ENV} is not a value this hook knows");
            return 1;
        }
    };
    let by_forge = if forge {
        forge_refusals(&updates, &default, ref_exists)
    } else {
        Vec::new()
    };
    let mut protected = vec![default];
    protected.extend(
        std::env::var(PROTECTED_ENV)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string),
    );
    let refused = refusals(&updates, &protected, |old, new| {
        Command::new("git")
            .args(["merge-base", "--is-ancestor", old, new])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    for r in &refused {
        eprintln!("{r}");
    }
    for r in &by_forge {
        eprintln!("{r}");
    }
    if refused.is_empty() && by_forge.is_empty() {
        repo_hook(&input)
    } else {
        eprintln!("the push changed no ref");
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const Z: &str = "0000000000000000000000000000000000000000";

    fn up(old: &str, new: &str, name: &str) -> Update {
        Update {
            old: old.into(),
            new: new.into(),
            name: name.into(),
        }
    }

    #[test]
    fn hook_input_is_three_fields_per_line() {
        let parsed =
            parse_updates(&format!("{A} {B} refs/heads/main\n{Z} {A} refs/tags/v1\n")).unwrap();
        assert_eq!(
            parsed,
            vec![up(A, B, "refs/heads/main"), up(Z, A, "refs/tags/v1")]
        );
        assert!(parse_updates(&format!("{A} {B}\n")).is_none());
        assert!(parse_updates(&format!("{A} {B} refs/heads/main extra\n")).is_none());
        assert_eq!(parse_updates("").unwrap(), vec![]);
    }

    #[test]
    fn a_protected_ref_refuses_delete_and_force_but_not_create_or_fast_forward() {
        let protected = vec!["refs/heads/main".to_string()];
        let ff = |_: &str, _: &str| true;
        let force = |_: &str, _: &str| false;
        assert!(refusals(&[up(A, B, "refs/heads/main")], &protected, ff).is_empty());
        assert!(refusals(&[up(Z, A, "refs/heads/main")], &protected, force).is_empty());
        assert_eq!(
            refusals(&[up(A, B, "refs/heads/main")], &protected, force),
            vec![Refusal::Force("refs/heads/main".into())]
        );
        assert_eq!(
            refusals(&[up(A, Z, "refs/heads/main")], &protected, ff),
            vec![Refusal::Delete("refs/heads/main".into())]
        );
        // An unprotected ref may do anything, and a name must match exactly.
        assert!(refusals(
            &[up(A, Z, "refs/heads/topic"), up(A, B, "refs/heads/main2")],
            &protected,
            force
        )
        .is_empty());
    }

    #[test]
    fn the_hook_script_runs_the_named_program() {
        assert!(HOOK_SCRIPT.starts_with("#!/bin/sh\n"));
        assert!(HOOK_SCRIPT.contains("exec \"$PLATFORM_HOOK_EXE\" pre-receive"));
    }
}
