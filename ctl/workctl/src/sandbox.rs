// --- Sandboxing ---
//
// Docker is the only mechanism, deliberately: one mechanism that is actually
// exercised — by both callers, agent and CI alike — beats several that are
// not, and there is no bubblewrap or per-host wrapper option to keep working.

/// Where the repository's real object database appears inside the container.
///
/// Deliberately not the repository's own object path: the container's view of
/// the git directory is a copy that owns that path already, so the read-only
/// view of the real objects has to land somewhere else or the two mounts would
/// fight over one mountpoint.
const BASE_OBJECTS_MOUNT: &str = "/forge/base-objects";

/// Where the container is told to look for hooks. Nothing is installed there,
/// and the directory git would otherwise look in is on a read-only mount, so
/// nothing can be.
const NO_HOOKS_PATH: &str = "/forge/no-hooks";

/// Directory under the shared git directory holding one scratch tree per
/// worktree. Not mounted into any container, so nothing an agent runs can
/// reach a sibling's scratch — or its own bookkeeping.
const SCRATCH_DIR: &str = "forge-sandbox";

/// File inside a scratch tree recording why the last import against it failed.
///
/// Under `scratch` rather than `shadow`, so it sits outside every mount and
/// the container can neither read nor forge it.
const FAILED_IMPORT_MARKER: &str = "import-failed";

/// How much new object data one import will pull into the real database.
///
/// Generous — a kernel-sized commit is a few hundred megabytes — and the point
/// is that it is finite: without it a hostile agent can make the host index an
/// arbitrarily large pack before anything gets to refuse the branch move.
const MAX_IMPORT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Branch names an import will never move, whatever the worktree says it is on.
///
/// Criterion 3 says trunk is specifically protected, and until this list
/// existed that rested entirely on `ensure-worktree` naming its branches
/// `feature/<id>`: point a run at a hand-made worktree that has trunk checked
/// out — possible whenever the main checkout is detached — and the import
/// would happily fast-forward trunk to whatever the agent committed. Cheaper
/// to refuse by name than to argue from a naming convention.
const PROTECTED_BRANCHES: &[&str] = &["main", "master", "trunk"];

/// Layouts this process has prepared, keyed by canonical worktree path.
///
/// The import deliberately does *not* re-derive the layout from
/// `<worktree>/.git`. That file lives inside the writable worktree mount, so
/// re-reading it afterwards would let the agent choose which repository the
/// import writes into — and a retarget that merely breaks the lookup would
/// make the import silently do nothing. What this process prepared is the one
/// answer nothing inside the container can influence.
static PREPARED_ISOLATIONS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, GitIsolation>>,
> = std::sync::OnceLock::new();

fn remember_isolation(iso: &GitIsolation) {
    if let Ok(mut map) = PREPARED_ISOLATIONS.get_or_init(Default::default).lock() {
        map.insert(iso.key(), iso.clone());
    }
}

fn prepared_isolation(workdir: &Path) -> Option<GitIsolation> {
    prepared_isolation_in(workdir, false)
}

/// The layout prepared for `workdir` in one mode. A read-only review run keeps
/// its own, so the author's scratch tree is never the one a reviewer wrote to.
fn prepared_isolation_in(workdir: &Path, read_only: bool) -> Option<GitIsolation> {
    let worktree = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf())
        .display()
        .to_string();
    PREPARED_ISOLATIONS
        .get()?
        .lock()
        .ok()?
        .get(&isolation_key(&worktree, read_only))
        .cloned()
}

fn isolation_key(worktree: &str, read_only: bool) -> String {
    if read_only {
        format!("{worktree}{READ_ONLY_KEY_SUFFIX}")
    } else {
        worktree.to_string()
    }
}

/// Suffix of the key a read-only layout is remembered under. A path cannot end
/// in a newline-led marker by accident.
const READ_ONLY_KEY_SUFFIX: &str = "\n#read-only";

/// Suffix of the scratch directory a read-only run uses, beside the author's.
/// It is rebuilt before every read-only run and removed after its audit.
const READ_ONLY_SCRATCH_SUFFIX: &str = ".read-only";

/// Staging ref the import fetches into, before anything decides to move a
/// branch. Under `refs/forge-import/` rather than `refs/heads/`, so a failed
/// or refused import leaves something an operator can inspect and delete
/// without it looking like a branch anyone should merge.
fn import_ref(name: &str) -> String {
    format!("refs/forge-import/{}", name)
}

/// The git directories a sandboxed run works against.
///
/// The container never sees the repository's real shared git directory. It
/// sees a *shadow*: a small directory this process writes from scratch before
/// every run and mounts at the shared directory's own path, so git inside the
/// container resolves exactly as it always did while every write lands in a
/// copy that is thrown away afterwards. Reads still see the whole history,
/// because the real object database is mounted read-only at a path of its own
/// and named as an alternate.
///
/// What the agent commits comes back through [`import_sandbox_work`], which
/// fetches it as a pack git verifies on the way in and then moves exactly one
/// branch. That is the whole of the agent's write access to shared git state.
#[derive(Clone)]
struct GitIsolation {
    /// The feature worktree. Mounted read-write: editing it is the job.
    worktree: String,
    /// The repository's real shared git directory. Its *path* is what the
    /// shadow takes over inside the container; the directory itself is never
    /// mounted at any permission.
    common: String,
    /// This worktree's name under `<common>/worktrees`.
    name: String,
    /// Host directory holding the shadow and the run's bookkeeping.
    scratch: PathBuf,
    /// Whether the worktree is mounted read-only. A read-only run's shadow is
    /// never imported: it is audited for what the reviewer tried and discarded.
    read_only: bool,
}

impl GitIsolation {
    /// Work out the layout for a worktree without creating anything.
    ///
    /// Kept separate from [`GitIsolation::materialise`] so `sandbox show` can
    /// print the command a directory would run without writing to disk.
    fn plan(workdir: &Path) -> Result<GitIsolation, String> {
        GitIsolation::plan_in(workdir, false)
    }

    /// [`GitIsolation::plan`] for a read-only review run when `read_only`.
    fn plan_in(workdir: &Path, read_only: bool) -> Result<GitIsolation, String> {
        let worktree = workdir
            .canonicalize()
            .map_err(|e| format!("cannot resolve {}: {}", workdir.display(), e))?
            .display()
            .to_string();
        let common = git_path_of(&worktree, "--git-common-dir").map_err(|error| {
            if error.contains("refstorage") {
                "this repository uses the `reftable` ref storage extension; the sandbox's \
                 shadow git directory only reproduces the `files` format"
                    .to_string()
            } else {
                error
            }
        })?;
        let private = git_path_of(&worktree, "--git-dir")?;

        // A main checkout keeps its HEAD, index, lock files and merge state
        // directly in the shared git directory. There is no way to hand it a
        // read-only shadow and still let it commit, so rather than quietly
        // mounting the real directory again, say what to do instead.
        if private == common {
            return Err(format!(
                "{} is the repository's main checkout, not a linked worktree.\n\
                 A sandbox gives the container a copy of the git directory, and a main \
                 checkout writes its HEAD, index and lock files into that directory itself \
                 — so an isolated run there could not commit.\n\
                 Run the agent in a worktree instead; `workctl work` creates one.",
                worktree
            ));
        }
        let private = PathBuf::from(&private);
        let name = private
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("cannot name the worktree git dir {}", private.display()))?
            .to_string();
        if private.parent() != Some(&Path::new(&common).join("worktrees")) {
            return Err(format!(
                "{} does not sit under {}/worktrees; this is not a layout the sandbox \
                 knows how to isolate",
                private.display(),
                common
            ));
        }

        // reftable keeps refs in a format this shadow does not reproduce, and
        // a shadow that silently has no refs would look like an agent that
        // committed nothing. Refuse instead of guessing.
        let refstorage = config_value(&read_git_config(&common)?, "extensions.refstorage");
        if let Some(fmt) = refstorage.filter(|f| f != "files") {
            return Err(format!(
                "this repository stores refs as {:?}; the sandbox's shadow git directory \
                 only reproduces the `files` format",
                fmt
            ));
        }

        let scratch_name = if read_only {
            format!("{name}{READ_ONLY_SCRATCH_SUFFIX}")
        } else {
            name.clone()
        };
        let scratch = Path::new(&common).join(SCRATCH_DIR).join(scratch_name);
        Ok(GitIsolation {
            worktree,
            common,
            name,
            scratch,
            read_only,
        })
    }

    /// What this layout is remembered under.
    fn key(&self) -> String {
        isolation_key(&self.worktree, self.read_only)
    }

    /// The shadow git directory: what the container sees at `<common>`.
    fn shadow(&self) -> PathBuf {
        self.scratch.join("common")
    }

    /// The `-v` values for one run.
    ///
    /// The three writable directories are nested *inside* the read-only shadow
    /// and mounted over themselves, which is what makes the result readable
    /// afterwards as an ordinary repository: refs the agent writes and objects
    /// it creates end up in the same directory the import later fetches from.
    fn volume_specs(&self) -> Vec<String> {
        let shadow = self.shadow();
        let show = |p: PathBuf| p.display().to_string();
        vec![
            // The agent's own working tree — the one place it is meant to
            // write. A read-only run (an independent reviewer) gets it with
            // `:ro`, so a write fails in the kernel with EROFS.
            if self.read_only {
                format!("{w}:{w}:ro", w = self.worktree)
            } else {
                format!("{w}:{w}", w = self.worktree)
            },
            // …except for the one file in it that says which git directory
            // this is. Every host-side git command trusts that file, so it is
            // pinned read-only rather than checked afterwards.
            format!("{w}/.git:{w}/.git:ro", w = self.worktree),
            // The shadow, standing in for the shared git directory at its own
            // path. Read-only, so the curated config and the empty hooks
            // directory cannot be replaced — including by the host-side
            // `upload-pack` that reads them again at import time.
            format!("{}:{}:ro", show(shadow.clone()), self.common),
            // The three places git has to write to commit. All scratch.
            format!("{}:{}/objects", show(shadow.join("objects")), self.common),
            format!("{}:{}/refs", show(shadow.join("refs")), self.common),
            format!("{}:{}/logs", show(shadow.join("logs")), self.common),
            // This worktree's own HEAD and index — a copy, so the real ones
            // keep whatever the host last wrote, and the other worktrees'
            // metadata is not even enumerable from inside.
            format!(
                "{}:{}/worktrees/{}",
                show(shadow.join("worktrees").join(&self.name)),
                self.common,
                self.name
            ),
            // The real object database, read-only and at a path of its own, so
            // reading history costs no copying and no write can reach it.
            format!("{}/objects:{}:ro", self.common, BASE_OBJECTS_MOUNT),
        ]
    }

    /// Build the shadow git directory and record what the import will need.
    ///
    /// Rebuilt from nothing on every run: whatever the last agent left behind
    /// is not state this one should inherit, and a stale index would name
    /// objects that only ever existed in the previous scratch store.
    fn materialise(&self) -> Result<(), String> {
        let shadow = self.shadow();
        if self.scratch.exists() {
            // The previous run's import may have refused, in which case this
            // tree is what its message told the operator to go and look at.
            // Say so before it goes, rather than deleting it silently and
            // leaving that message pointing at nothing.
            if let Some(why) = failed_import_note(&self.scratch) {
                println!(
                    "sandbox: discarding the scratch tree from a failed import of {} — {}",
                    self.name, why
                );
            }
            std::fs::remove_dir_all(&self.scratch)
                .map_err(|e| format!("cannot clear {}: {}", self.scratch.display(), e))?;
        }
        self.prune_orphaned_scratch();
        for dir in [
            shadow.join("objects").join("info"),
            shadow.join("refs"),
            shadow.join("logs"),
            shadow.join("hooks"),
            shadow.join("info"),
            shadow.join("worktrees").join(&self.name),
        ] {
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
        }
        // The scratch tree carries the agent's objects and, briefly, whatever
        // it wrote into its copy of the git directory. Nobody else on the host
        // has business reading it.
        restrict_to_owner(&self.scratch)?;
        // …which means the container, which runs as the *worktree's* owner,
        // has to be that same user. When it is not, every mount below is a
        // directory the container cannot traverse, and the only symptom is
        // `git commit` failing inside the sandbox for no stated reason.
        owners_must_agree(owner_of_path(&self.scratch)?, owner_of(&self.worktree)?)?;

        write_file(
            &shadow.join("config"),
            &curated_git_config(&read_git_config(&self.common)?),
        )?;
        // A symref line or a raw sha either way; copying keeps a detached main
        // checkout from being described as attached.
        let head = std::fs::read(Path::new(&self.common).join("HEAD"))
            .unwrap_or_else(|_| b"ref: refs/heads/main\n".to_vec());
        std::fs::write(shadow.join("HEAD"), head)
            .map_err(|e| format!("cannot write the shadow HEAD: {}", e))?;
        // Every ref as one snapshot file on the read-only mount. The agent can
        // shadow an entry with a loose ref in its scratch `refs/`, which is how
        // it commits; it cannot change what this file says trunk is.
        write_file(&shadow.join("packed-refs"), &refs_snapshot(&self.worktree)?)?;
        write_file(
            &shadow.join("objects").join("info").join("alternates"),
            &format!("{}\n", BASE_OBJECTS_MOUNT),
        )?;
        // Everything else at the top of a git directory that changes what the
        // history *means*. `shallow` is the one that bit: without it the
        // container's git believes the history is complete, walks straight
        // past the graft boundary into objects the read-only alternate does
        // not hold, and answers `git log` with "could not read <sha>" — while
        // `git commit` keeps working, so the agent reasons about a truncated
        // history and nothing says so.
        let shallow = Path::new(&self.common).join("shallow");
        if shallow.is_file() {
            std::fs::copy(&shallow, shadow.join("shallow"))
                .map_err(|e| format!("cannot copy {}: {}", shallow.display(), e))?;
        }
        for name in ["exclude", "attributes", "grafts"] {
            let from = Path::new(&self.common).join("info").join(name);
            if from.is_file() {
                std::fs::copy(&from, shadow.join("info").join(name))
                    .map_err(|e| format!("cannot copy {}: {}", from.display(), e))?;
            }
        }
        self.copy_worktree_metadata(&shadow)?;

        // Bookkeeping, written under `scratch` rather than `shadow` so it sits
        // outside every mount: the container can neither read what the import
        // will check nor rewrite it.
        let branch = current_branch(&self.worktree)?;
        let pre = git_rev(&self.worktree, "HEAD")?;
        write_file(&self.scratch.join("branch"), &branch)?;
        write_file(&self.scratch.join("pre"), &pre)?;
        // The file that says which git directory this worktree belongs to is
        // mounted read-only, but it lives inside the writable worktree, so its
        // bytes are still worth checking before anything host-side trusts it.
        let gitfile = Path::new(&self.worktree).join(".git");
        if gitfile.is_file() {
            std::fs::copy(&gitfile, self.scratch.join("gitfile"))
                .map_err(|e| format!("cannot snapshot {}: {}", gitfile.display(), e))?;
        }
        remember_isolation(self);
        Ok(())
    }

    /// Delete the scratch trees of worktrees that no longer exist.
    ///
    /// `git worktree remove` knows nothing about `<gitdir>/forge-sandbox`, so
    /// without this every worktree the forge ever created leaves its shadow
    /// and its object store behind for good. Best-effort: a scratch tree that
    /// will not delete is not a reason to refuse the run that is about to
    /// start.
    fn prune_orphaned_scratch(&self) {
        let live = Path::new(&self.common).join("worktrees");
        let Some(parent) = self.scratch.parent() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            // A read-only run's scratch tree is named for its worktree plus a
            // suffix: it is live exactly when that worktree is.
            let stem = name
                .to_str()
                .map(|n| n.strip_suffix(READ_ONLY_SCRATCH_SUFFIX).unwrap_or(n))
                .unwrap_or_default()
                .to_string();
            if stem == self.name || live.join(&stem).is_dir() || live.join(&name).is_dir() {
                continue;
            }
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }

    /// Copy this worktree's private git metadata into the shadow.
    ///
    /// `config.worktree` is deliberately left behind: the copy is writable, and
    /// a repository with `extensions.worktreeConfig` on would honour a
    /// `core.hooksPath` planted there. The curated config does not enable that
    /// extension, and not carrying the file across means enabling it later
    /// cannot reopen the hole either.
    fn copy_worktree_metadata(&self, shadow: &Path) -> Result<(), String> {
        let src = Path::new(&self.common).join("worktrees").join(&self.name);
        let dst = shadow.join("worktrees").join(&self.name);
        copy_tree(&src, &dst, &["config.worktree"])?;
        std::fs::create_dir_all(dst.join("logs"))
            .map_err(|e| format!("cannot create {}: {}", dst.join("logs").display(), e))?;
        Ok(())
    }

    /// Re-author everything the host is about to read out of the shadow.
    ///
    /// The container is gone by now, but `git fetch <shadow>` runs
    /// `upload-pack` *inside* it, which reads its config and could run a
    /// `uploadpack.packObjectsHook` from it. The read-only mount already
    /// prevents an agent from planting one; writing these again costs three
    /// syscalls and means the import does not depend on that being true.
    ///
    /// Every write here goes through [`replace_file_safely`], because
    /// `objects/` is on the one mount the agent *can* write and this function
    /// is the host, running as the invoking user, writing into it. A plain
    /// `fs::write` follows a symlink: an agent that replaced
    /// `objects/info/alternates` with a link to the repository's `config`, or
    /// to anything else the host user can write, would have had the host
    /// truncate that file and write this path into it.
    fn sanitize_for_import(&self) -> Result<(), String> {
        let shadow = self.shadow();
        replace_file_safely(
            &shadow,
            Path::new("config"),
            &curated_git_config(&read_git_config(&self.common)?),
        )?;
        let hooks = shadow.join("hooks");
        // `remove_dir_all` refuses to follow a symlink, so a link planted here
        // is removed rather than followed — and the `create_dir_all` after it
        // then makes a real directory in its place.
        if let Ok(meta) = hooks.symlink_metadata() {
            let removed = if meta.is_dir() {
                std::fs::remove_dir_all(&hooks)
            } else {
                std::fs::remove_file(&hooks)
            };
            removed.map_err(|e| format!("cannot clear {}: {}", hooks.display(), e))?;
        }
        std::fs::create_dir_all(&hooks)
            .map_err(|e| format!("cannot reset {}: {}", hooks.display(), e))?;
        // The alternate pointed at the container's view of the object
        // database. On the host that path does not exist, and leaving an
        // agent-authored value here would let it name any directory it liked.
        replace_file_safely(
            &shadow,
            Path::new("objects/info/alternates"),
            &format!("{}/objects\n", self.common),
        )
    }
}

/// Write `relative` under `root`, refusing rather than following a symlink
/// anywhere along the way.
///
/// The host runs this against a directory tree a confined agent had write
/// access to, so every path component is hostile input. `fs::write` opens with
/// `O_CREAT|O_TRUNC` and follows links, which turns "re-author one file in the
/// scratch tree" into "truncate and overwrite any file the invoking user can
/// write" the moment the agent replaces that file with a link. Two things stop
/// that: every directory on the way down has to be a real directory, checked
/// with `symlink_metadata` rather than `metadata`; and the file itself is
/// unlinked and then created with `create_new`, which opens `O_CREAT|O_EXCL`
/// and therefore fails on a symlink instead of resolving it.
fn replace_file_safely(root: &Path, relative: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    let mut at = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    let Some((name, directories)) = components.split_last() else {
        return Err(format!("{} names no file", relative.display()));
    };
    for component in directories {
        at.push(component);
        let meta = at
            .symlink_metadata()
            .map_err(|e| format!("cannot inspect {}: {}", at.display(), e))?;
        if !meta.is_dir() {
            return Err(format!(
                "{} is not a directory — the sandbox's scratch tree has been tampered with, so nothing will be written through it",
                at.display()
            ));
        }
    }
    at.push(name);
    match std::fs::remove_file(&at) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot replace {}: {}", at.display(), e)),
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&at)
        .map_err(|e| format!("cannot write {}: {}", at.display(), e))?;
    file.write_all(contents.as_bytes())
        .map_err(|e| format!("cannot write {}: {}", at.display(), e))
}

/// Build the `docker run` argv that confines one agent invocation.
///
/// Plans the git isolation without building it, so `sandbox show` can print
/// the command for any directory without writing anything. The run path calls
/// [`docker_wrapper_prepared`] instead.
///
/// The result ends with `{cmd}`, which `forge_agent` replaces with the vendor
/// command and its arguments.
fn docker_wrapper(
    config: &forge_core::SandboxConfig,
    workdir: &Path,
) -> Result<Vec<String>, String> {
    let iso = GitIsolation::plan(workdir)?;
    docker_argv(&with_cargo_registry(config), Path::new(&iso.worktree), &iso.volume_specs())
}

/// The same argv, with the shadow git directory it mounts actually built.
fn docker_wrapper_prepared(
    config: &forge_core::SandboxConfig,
    workdir: &Path,
) -> Result<Vec<String>, String> {
    if config.docker_args.iter().any(|arg| arg == "--name" || arg.starts_with("--name=")) {
        return Err("agent sandbox docker_args cannot set --name; workctl owns the container name for timeout recovery".to_string());
    }
    let iso = GitIsolation::plan(workdir)?;
    // A deterministic name is the durable handle for this worktree's agent
    // container. It exists before `docker run` starts and survives a killed
    // workctl process. Reconcile it before replacing the shadow git tree.
    let name = agent_container_name(workdir);
    reconcile_agent_container(&name)?;
    let mut argv = docker_argv(&with_cargo_registry(config), Path::new(&iso.worktree), &iso.volume_specs())?;
    let owner = std::process::id();
    let started = crate::process_start_time(owner).unwrap_or_default();
    let insert_at = argv.len() - 2; // image, then {cmd}
    argv.splice(insert_at..insert_at, [
        "--name".to_string(), name,
        "--label".to_string(), format!("workctl.owner_pid={owner}"),
        "--label".to_string(), format!("workctl.owner_start={started}"),
    ]);
    iso.materialise()?;
    Ok(argv)
}

fn agent_container_name(workdir: &Path) -> String {
    // Stable across controller restarts and independent of RandomState's
    // process seed. Docker names only need to be unique on this host.
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in workdir.as_os_str().as_encoded_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    format!("workctl-agent-{hash:016x}")
}

fn reconcile_agent_container(name: &str) -> Result<(), String> {
    reconcile_agent_container_with(name, "docker")
}

/// Stop and remove the agent container this worktree's runs are named for,
/// if its owner is gone. Startup recovery calls this before a dead worker's
/// claim is released: the daemon keeps a container running after its client
/// pid has died, so the pid alone does not prove the writer stopped.
pub(crate) fn reconcile_worktree_container(worktree: &Path) -> Result<(), String> {
    reconcile_agent_container(&agent_container_name(worktree))
}

fn reconcile_agent_container_with(name: &str, docker: &str) -> Result<(), String> {
    let inspect = std::process::Command::new(docker)
        .args(["container", "inspect", "--format", "{{index .Config.Labels \"workctl.owner_pid\"}}|{{index .Config.Labels \"workctl.owner_start\"}}", name])
        .output()
        .map_err(|e| format!("cannot inspect agent container {name}: {e}"))?;
    if !inspect.status.success() {
        let stderr = String::from_utf8_lossy(&inspect.stderr);
        if stderr.contains("No such container") || stderr.contains("No such object") {
            return Ok(());
        }
        return Err(format!("cannot inspect agent container {name}: {}", stderr.trim()));
    }
    let labels = String::from_utf8_lossy(&inspect.stdout);
    let (pid, started) = labels.trim().split_once('|').ok_or_else(|| format!("agent container {name} has no readable owner identity"))?;
    let pid = pid.parse::<u32>().map_err(|_| format!("agent container {name} has no readable owner pid"))?;
    if crate::process_matches(pid, if started.is_empty() { None } else { Some(started) }) {
        return Err(format!("agent container {name} is still owned by live process {pid}; refusing a second writer"));
    }
    let removed = std::process::Command::new(docker)
        .args(forge_sandbox::container_rm_args(name))
        .output()
        .map_err(|e| format!("cannot remove abandoned agent container {name}: {e}"))?;
    if !removed.status.success() {
        return Err(format!("cannot remove abandoned agent container {name}: {}", String::from_utf8_lossy(&removed.stderr).trim()));
    }
    Ok(())
}

/// Bring whatever the agent committed inside the sandbox back into the real
/// repository, verifying it on the way in.
///
/// Runs after every sandboxed invocation rather than only at the end of a
/// flow, so a later step's prompt, the forge's sync and CI all see a branch
/// that exists. When nothing changed it costs one `rev-parse`.
///
/// Only ever moves the one branch the worktree was on, only ever forwards it,
/// and only after git has checked every incoming object. Anything else the
/// agent left in its scratch git directory — a tag, an invented branch, a
/// rewritten history — is reported and discarded, never merged.
/// Reports whether the work made it back. An import that refused leaves the
/// agent's commits in a scratch directory the next sandboxed run on this
/// worktree rebuilds over the top of — so a caller that carries on treats a
/// worktree without the work as a worktree with it, syncs it, finds nothing
/// changed, and exits 0 having lost the whole step.
fn import_sandbox_work(workdir: &Path) -> Result<(), String> {
    // Nothing prepared for this directory means nothing was isolated: an
    // unconfined run, or a step that never entered a container.
    let Some(iso) = prepared_isolation(workdir) else {
        return Ok(());
    };
    // Never read or import a shadow repository while its container may still
    // be changing refs. A failed Docker stop must remain a hard boundary even
    // in the batch path, which imports after the vendor policy returns.
    reconcile_agent_container(&agent_container_name(workdir))?;
    let (lines, imported) = import_and_report(&iso);
    for line in lines {
        println!("{}", line);
    }
    imported
}

/// Run the import and hand back exactly what it wants said, so a test can
/// assert on the account rather than on stdout.
///
/// The reporting is not decoration here: an import that refuses, or that finds
/// work on a branch it will not move, is the only warning anybody gets before
/// the next run rebuilds the scratch tree over the top of it.
fn import_and_report(iso: &GitIsolation) -> (Vec<String>, Result<(), String>) {
    match import_from_scratch(iso) {
        Ok(lines) => {
            let _ = std::fs::remove_file(iso.scratch.join(FAILED_IMPORT_MARKER));
            (lines, Ok(()))
        }
        Err(e) => {
            let _ = write_file(&iso.scratch.join(FAILED_IMPORT_MARKER), &e);
            (
                vec![
                    format!("sandbox import: {}", e),
                    format!(
                        "  The agent's work is still in {}, and stays there until the next \
                         sandboxed run on this worktree rebuilds that directory.",
                        iso.shadow().display()
                    ),
                ],
                Err(e),
            )
        }
    }
}

/// The import, keyed off the options one invocation ran with.
///
/// A run with no sandbox, or one with no working directory, has nothing
/// isolated to bring back.
pub(crate) fn import_after_sandboxed_run(opts: &forge_agent::InvokeOptions) -> Result<(), String> {
    let Some(argv) = opts.sandbox.as_deref() else {
        return Ok(());
    };
    match opts.cwd.as_deref() {
        // A read-only run (an independent reviewer) is audited and discarded.
        // It is never imported: whatever it committed in its scratch git
        // directory is exactly what it may not do.
        Some(cwd) if mounts_worktree_read_only(argv, cwd) => audit_read_only_run(cwd).map(|_| ()),
        Some(cwd) => import_sandbox_work(cwd),
        None => Ok(()),
    }
}

fn import_from_scratch(iso: &GitIsolation) -> Result<Vec<String>, String> {
    // First, because every step below runs git in the worktree, and the file
    // that says which git directory that is lives inside the writable mount.
    restore_gitfile(iso)?;

    let branch = read_trimmed(&iso.scratch.join("branch"))?;
    let pre = read_trimmed(&iso.scratch.join("pre"))?;
    // Re-author the shadow before anything reads out of it, including the
    // reachability checks the stray-work report makes.
    iso.sanitize_for_import()?;
    let shadow = iso.shadow().display().to_string();

    if branch.is_empty() {
        // The worktree's HEAD was already detached when the sandbox was
        // prepared, so there is no branch for an import to move. Whatever the
        // agent committed is still findable, and saying where beats returning
        // quietly and letting the next run delete it.
        let mut lines = vec![format!(
            "sandbox import: {} was on a detached HEAD, so there is no branch to import onto.",
            iso.worktree
        )];
        lines.extend(stray_work_report(iso, &shadow, std::slice::from_ref(&pre)));
        return Ok(lines);
    }

    let head = git_rev_in_gitdir(&shadow, &format!("refs/heads/{}", branch)).unwrap_or_default();
    if head.is_empty() || head == pre {
        // The branch is where the host left it. That is the ordinary "this
        // step changed nothing" case — and it is also what an agent that
        // committed on a branch of its own invention looks like, which is why
        // the stray-work scan runs here rather than only on failure.
        return Ok(stray_work_report(iso, &shadow, &[pre]));
    }

    // Criterion 3, enforced rather than assumed. `ensure-worktree` only ever
    // makes `feature/<id>` branches, but a hand-made worktree sitting on trunk
    // is a layout git allows whenever the main checkout is detached.
    if PROTECTED_BRANCHES.contains(&branch.as_str()) {
        return Err(format!(
            "{} is checked out on {}, which an import will not move. Move the work onto a \
             branch of its own; it is in {}",
            iso.worktree, branch, shadow
        ));
    }
    import_within_budget(&iso.shadow().join("objects"), MAX_IMPORT_BYTES)?;

    let staging = import_ref(&iso.name);
    // `fetch.fsckObjects` is the verification: `index-pack --strict` checks
    // every incoming object's hash and structure before it is written into the
    // real database. It refuses git's fsck *error* class — a tree with a
    // `.git` entry, a bad mode, a duplicate name — and lets the *warning*
    // class through, which is git's own transfer policy and not something this
    // flag can widen.
    git_ok(
        &iso.worktree,
        &[
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "gc.auto=0",
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--quiet",
            &shadow,
            &format!("+refs/heads/{}:{}", branch, staging),
        ],
    )?;
    let imported = git_rev(&iso.worktree, &staging)?;

    // Fast-forward only. A rewritten or unrelated history is a thing to look
    // at, not a thing to apply: the staging ref is left in place so it can be.
    if !pre.is_empty()
        && git_ok(
            &iso.worktree,
            &["merge-base", "--is-ancestor", &pre, &imported],
        )
        .is_err()
    {
        return Err(format!(
            "the sandbox's {} ({}) does not descend from {}; refusing to move the branch. \
             Its objects are in this repository now, held by {} — inspect it, then \
             `git update-ref -d {}` to let them be collected",
            branch, imported, pre, staging, staging
        ));
    }
    // Compare-and-swap: if anything on the host moved the branch while the
    // agent ran, this fails rather than overwriting that.
    git_ok(
        &iso.worktree,
        &[
            "update-ref",
            "-m",
            "forge: import sandboxed work",
            &format!("refs/heads/{}", branch),
            &imported,
            &pre,
        ],
    )?;
    // The host's index still describes the pre-run commit, and it is a
    // different file from the copy the container staged into. Without this the
    // worktree reads as wholly modified.
    let _ = git_ok(&iso.worktree, &["reset", "--mixed", "--quiet"]);
    let _ = git_ok(&iso.worktree, &["update-ref", "-d", &staging]);
    // A flow runs the agent once per step and imports after each one, so this
    // is not the last time through: the branch is where it now is, and a
    // compare-and-swap against the value it had before step one would fail
    // every time after the first.
    write_file(&iso.scratch.join("pre"), &imported)?;
    let mut lines = vec![format!(
        "sandbox import: {} -> {}",
        branch,
        &imported[..7.min(imported.len())]
    )];
    lines.extend(stray_work_report(iso, &shadow, &[pre, imported]));
    Ok(lines)
}

/// Say where the agent left work that no branch move is going to carry.
///
/// Only `refs/heads/<the branch the worktree was on>` is ever imported. An
/// agent that ran `git checkout -b something-else` and committed there, or
/// that ended on a detached HEAD, has done real work that this process is
/// about to delete when the next run rebuilds the scratch tree. Reporting it
/// is the difference between "we only import one branch" and "we silently
/// throw the rest away".
///
/// `carried` names the commits already accounted for — the branch as the host
/// last saw it and, when an import just happened, the commit it landed. A
/// stray head that is an ancestor of one of those is the agent's own history,
/// not something lost.
fn stray_work_report(iso: &GitIsolation, shadow: &str, carried: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    for (location, sha) in stray_heads(iso, shadow) {
        if carried.iter().any(|c| {
            c == &sha || git_in_gitdir(shadow, &["merge-base", "--is-ancestor", &sha, c]).is_ok()
        }) {
            continue;
        }
        lines.push(format!(
            "sandbox import: the agent also committed {} on {}, which is not the branch this \
             worktree is on — that work is not being imported.",
            &sha[..7.min(sha.len())],
            location
        ));
        lines.push(format!(
            "  Recover it before the next run rebuilds the scratch tree:  git -C {} fetch {} {}",
            iso.worktree, shadow, sha
        ));
    }
    lines
}

/// Every commit the agent left somewhere other than the branch it was given.
///
/// Read from the scratch tree's *loose* refs and from the copy of this
/// worktree's own `HEAD` — the two places a container's git writes. Not from
/// `rev-parse` against the shadow: the shadow's `packed-refs` is a snapshot of
/// every ref in the repository, mounted read-only, so a lookup there answers
/// for refs the agent never touched and can never fail to resolve. That is
/// what made the previous version of this report unreachable code.
fn stray_heads(iso: &GitIsolation, shadow: &str) -> Vec<(String, String)> {
    fn walk(dir: &Path, prefix: &str, into: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let at = format!("{}/{}", prefix, name);
            if entry.path().is_dir() {
                walk(&entry.path(), &at, into);
            } else if let Ok(text) = std::fs::read_to_string(entry.path()) {
                let value = text.trim().to_string();
                if !value.is_empty() && !value.starts_with("ref:") {
                    into.push((at, value));
                }
            }
        }
    }
    let mut found = Vec::new();
    walk(&iso.shadow().join("refs"), "refs", &mut found);
    // A detached HEAD leaves no ref at all, only a sha in the worktree's own
    // HEAD — the copy in the scratch tree, never the shadow's top-level one,
    // which is the *main checkout's* HEAD and says nothing about this run.
    let private = iso.shadow().join("worktrees").join(&iso.name).join("HEAD");
    if let Ok(text) = std::fs::read_to_string(&private) {
        let value = text.trim().to_string();
        if !value.is_empty() && !value.starts_with("ref:") {
            found.push(("a detached HEAD".to_string(), value));
        }
    }
    let branch = read_trimmed(&iso.scratch.join("branch")).unwrap_or_default();
    found.retain(|(at, sha)| {
        at != &format!("refs/heads/{}", branch)
            && git_rev_in_gitdir(shadow, &format!("{}^{{commit}}", sha)).is_ok()
    });
    found.sort();
    found.dedup();
    found
}

/// Put `<worktree>/.git` back if the agent pointed it somewhere else.
///
/// It is an ordinary file inside the writable worktree mount, and every
/// host-side git command in this module trusts what it says.
fn restore_gitfile(iso: &GitIsolation) -> Result<(), String> {
    let snapshot = iso.scratch.join("gitfile");
    if !snapshot.is_file() {
        return Ok(());
    }
    let live = Path::new(&iso.worktree).join(".git");
    let want = std::fs::read(&snapshot).map_err(|e| format!("cannot read the snapshot: {}", e))?;
    if std::fs::read(&live).ok().as_deref() == Some(want.as_slice()) {
        return Ok(());
    }
    // The worktree is the one mount the agent can write, so this file may be
    // anything by now — a symlink to a file the invoking user can write
    // included. Restoring it with `fs::write` would follow that link, so an
    // entry that is no longer a plain file is reported rather than written
    // through.
    match live.symlink_metadata() {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "{} is no longer a plain file; refusing to write through it",
                live.display()
            ))
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("cannot inspect {}: {}", live.display(), e))
        }
        Err(_) => {}
    }
    let _ = std::fs::remove_file(&live);
    std::fs::write(&live, &want)
        .map_err(|e| format!("cannot restore {}: {}", live.display(), e))?;
    println!(
        "sandbox import: {} had been retargeted and was restored.",
        live.display()
    );
    Ok(())
}

/// Refuse a run whose container could not read its own scratch tree.
///
/// The scratch tree is `0700` and owned by whoever ran `workctl`; the
/// container is deliberately run as the owner of the *worktree*, so that the
/// objects it writes are not owned by somebody the host user cannot then add
/// objects alongside. When those two are different users, every scratch mount
/// is a directory the container cannot traverse and the only symptom is `git`
/// failing inside the sandbox with a permission error about a path the
/// operator has never heard of. Saying it here is worth a refusal.
fn owners_must_agree(scratch: (u32, u32), worktree: (u32, u32)) -> Result<(), String> {
    if scratch.0 == worktree.0 {
        return Ok(());
    }
    Err(format!(
        "this worktree is owned by uid {} but workctl is running as uid {}.\n\
         The container runs as the worktree's owner, and the sandbox's scratch tree is \
         readable only by the user that created it, so the two have to be the same user.\n\
         Run workctl as uid {}, or override the container's identity with \
         `workctl sandbox set … --arg=--user={}:{}`.",
        worktree.0, scratch.0, worktree.0, scratch.0, scratch.1
    ))
}

/// Why the last import against this scratch tree failed, if it did.
///
/// Written by [`import_sandbox_work`] and read by
/// [`GitIsolation::materialise`], which is the thing that deletes the tree the
/// failure message pointed the operator at.
fn failed_import_note(scratch: &Path) -> Option<String> {
    std::fs::read_to_string(scratch.join(FAILED_IMPORT_MARKER))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Bytes under a directory, following nothing.
fn tree_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => tree_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// Refuse to index a pack larger than the host is willing to spend on one
/// import.
///
/// `git fetch` writes every incoming object into the real database before
/// anything gets to decide whether the branch may move, and the cost of that
/// is bounded only by the disk. An agent that commits a very large blob and
/// then makes its history non-fast-forward gets the disk spent anyway. The
/// ceiling is on the *scratch* object store, which holds only what this run
/// created — everything older is read through the alternate — so it is a
/// measure of what the agent produced and nothing else.
fn import_within_budget(objects: &Path, limit: u64) -> Result<(), String> {
    let size = tree_size(objects);
    if size <= limit {
        return Ok(());
    }
    Err(format!(
        "the sandbox produced {} MB of new objects, over the {} MB an import will index. \
         Nothing was fetched. They are still in {}",
        size / (1024 * 1024),
        limit / (1024 * 1024),
        objects.display()
    ))
}

/// One of git's own directory answers for a working directory.
fn git_path_of(workdir: &str, flag: &str) -> Result<String, String> {
    let dir = git_ok(workdir, &["rev-parse", "--path-format=absolute", flag])?;
    if dir.is_empty() {
        return Err(format!("no git directory found for {}", workdir));
    }
    Ok(dir)
}

/// Run git in a directory, failing with whatever it said.
fn git_ok(dir: &str, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("could not run git: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Resolve a revision in a working directory.
fn git_rev(dir: &str, rev: &str) -> Result<String, String> {
    git_ok(dir, &["rev-parse", "--verify", rev])
}

/// Run git against a bare-style git directory — the scratch shadow, which has
/// no working tree of its own. Named twice on purpose: `--git-dir` is what git
/// acts on, and the working directory is what the child process starts in.
fn git_in_gitdir(gitdir: &str, args: &[&str]) -> Result<String, String> {
    let mut full = vec!["--git-dir", gitdir];
    full.extend_from_slice(args);
    git_ok(gitdir, &full)
}

/// Resolve a revision in a bare-style git directory.
fn git_rev_in_gitdir(gitdir: &str, rev: &str) -> Result<String, String> {
    git_in_gitdir(gitdir, &["rev-parse", "--verify", rev])
}

/// The branch a worktree is on, or an empty string when its HEAD is detached.
///
/// `symbolic-ref --quiet` exits non-zero on a detached HEAD with nothing on
/// stderr, which is exactly the "no branch" answer this wants.
fn current_branch(worktree: &str) -> Result<String, String> {
    Ok(git_ok(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default())
}

/// Every ref in the repository, as a `packed-refs` file.
///
/// No trailing header line, so git makes no assumption about peeled tags being
/// present and reads the objects instead — which it can, through the read-only
/// alternate.
fn refs_snapshot(worktree: &str) -> Result<String, String> {
    let refs = git_ok(
        worktree,
        &["for-each-ref", "--format=%(objectname) %(refname)"],
    )?;
    Ok(if refs.is_empty() {
        String::new()
    } else {
        format!("{}\n", refs)
    })
}

/// A repository's own config file, read once.
///
/// One `git config --list` rather than a `--get` per key, and a `Result`
/// rather than an `Option`, both for the same reason: the previous version
/// spawned eight processes per run and turned *any* failure to run one —
/// including a fork that lost a race for resources under load — into "the key
/// is not set". That is silent and it is the wrong direction: an unreadable
/// `core.repositoryformatversion` becomes a shadow that describes a sha256
/// repository as sha1, which its own git then cannot read at all. Seen as an
/// intermittent test failure; it would have been an intermittent broken
/// sandbox.
fn read_git_config(common: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    let file = Path::new(common).join("config");
    if !file.is_file() {
        return Ok(std::collections::BTreeMap::new());
    }
    // The working directory is named explicitly, as it is for every other git
    // call in this module. A child inherits the *process's* cwd otherwise, and
    // a process whose cwd has been deleted underneath it gets
    // "fatal: Unable to read current working directory" out of git — which
    // this function would then have to decide what to make of.
    let out = std::process::Command::new("git")
        .args(["config", "--list", "-z", "--file"])
        .arg(&file)
        .current_dir(common)
        .output()
        .map_err(|e| format!("could not read {}: {}", file.display(), e))?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() && !stderr.is_empty() {
        return Err(format!("could not read {}: {}", file.display(), stderr));
    }
    // `-z` records are `key\nvalue\0`; a record with no newline is a key set
    // with no value, which git reads as true.
    Ok(String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|record| !record.is_empty())
        .map(|record| match record.split_once('\n') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (record.to_string(), "true".to_string()),
        })
        .collect())
}

/// One value from a config already read, if it is set to anything.
fn config_value(config: &std::collections::BTreeMap<String, String>, key: &str) -> Option<String> {
    config.get(key).filter(|v| !v.is_empty()).cloned()
}

/// The config the container's git reads.
///
/// Written from a template with a *whitelist* of values carried over from the
/// real config, never a copy with the dangerous keys removed: the failure mode
/// of a blacklist is the git key nobody thought to add to it. So no remotes
/// (`git push` fails with "does not appear to be a git repository"), no
/// credential helper, no `url.*` rewrites, no `core.sshCommand`, no aliases,
/// no `include.path`, and specifically no `extensions.worktreeConfig` — the
/// per-worktree copy is writable, and that extension is what would make a
/// `core.hooksPath` planted there take effect.
fn curated_git_config(config: &std::collections::BTreeMap<String, String>) -> String {
    let mut out = String::from("[core]\n");
    let version =
        config_value(config, "core.repositoryformatversion").unwrap_or_else(|| "0".to_string());
    out.push_str(&format!("\trepositoryformatversion = {}\n", version));
    // Facts about the filesystem the repository sits on, written by `git init`
    // and wrong to guess at: a container told the wrong answer stages every
    // file as modified, or loses a mode bit on every commit it makes.
    for key in ["filemode", "symlinks", "ignorecase", "precomposeunicode"] {
        if let Some(value) = config_value(config, &format!("core.{}", key)) {
            out.push_str(&format!("\t{} = {}\n", key, value));
        }
    }
    out.push_str("\tbare = false\n\tlogallrefupdates = true\n");
    // Two independent reasons no hook runs: this path holds nothing, and the
    // directory git would otherwise use is empty and read-only.
    out.push_str(&format!("\thooksPath = {}\n", NO_HOOKS_PATH));
    // A repack inside the container would rewrite the scratch object store
    // while the import is trying to read it, and buys nothing.
    out.push_str("[gc]\n\tauto = 0\n");
    if let Some(format) = config_value(config, "extensions.objectformat") {
        out.push_str(&format!("[extensions]\n\tobjectformat = {}\n", format));
    }
    // Authorship is part of the record a forge keeps, and the shadow is the
    // only config the container has: without these the commit is attributed to
    // whatever identity the *image* happens to bake in, and an image with none
    // gives the agent a "Please tell me who you are" it cannot act on, because
    // `git config --local` writes into the read-only shadow. Neither value is
    // a secret, unlike everything else this deliberately leaves behind.
    let user: Vec<String> = ["name", "email"]
        .iter()
        .filter_map(|key| {
            config_value(config, &format!("user.{}", key)).map(|v| format!("\t{} = {}\n", key, v))
        })
        .collect();
    if !user.is_empty() {
        out.push_str("[user]\n");
        out.push_str(&user.concat());
    }
    out
}

/// Copy a directory tree, skipping named entries and lock files.
fn copy_tree(src: &Path, dst: &Path, skip: &[&str]) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("cannot create {}: {}", dst.display(), e))?;
    let entries =
        std::fs::read_dir(src).map_err(|e| format!("cannot read {}: {}", src.display(), e))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // A `.lock` is a half-finished write belonging to a process that is
        // not this one; copying it would make git think the copy is locked.
        if skip.contains(&name) || name.ends_with(".lock") {
            continue;
        }
        let from = entry.path();
        let to = dst.join(name);
        if from.is_dir() {
            copy_tree(&from, &to, skip)?;
        } else {
            std::fs::copy(&from, &to)
                .map_err(|e| format!("cannot copy {}: {}", from.display(), e))?;
        }
    }
    Ok(())
}

fn write_file(path: &Path, contents: &str) -> Result<(), String> {
    std::fs::write(path, contents).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

fn read_trimmed(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))
}

fn restrict_to_owner(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot restrict {}: {}", path.display(), e))
}

/// Values shorter than this are not redacted: replacing a one- or two-character
/// value would mangle ordinary text far more often than it would hide a secret.
const MIN_REDACTABLE_SECRET: usize = 8;

/// Replace forwarded credential values with a placeholder.
///
/// Flow executions persist agent replies verbatim, so an agent that echoes a
/// credential — deliberately, in a stack trace, or by dumping its environment —
/// writes it into the database in plaintext. The values are known here, so they
/// can be removed before anything is stored.
fn redact_secrets(text: &str, env_names: &[String]) -> String {
    let mut out = text.to_string();
    for name in env_names {
        let Some(value) = std::env::var_os(name.as_str()) else {
            continue;
        };
        let Some(value) = value.to_str() else {
            continue;
        };
        if value.len() < MIN_REDACTABLE_SECRET {
            continue;
        }
        if out.contains(value) {
            out = out.replace(value, &format!("[redacted:{}]", name));
        }
    }
    out
}

/// Warn about forwarded variables that are unset on the host.
///
/// `docker run -e NAME` for an unset variable silently passes nothing, and the
/// agent then fails inside the container with an authentication error that says
/// nothing about the real cause.
fn report_unset_env(names: &[String]) {
    let missing: Vec<&String> = names
        .iter()
        .filter(|n| std::env::var_os(n.as_str()).is_none())
        .collect();
    if !missing.is_empty() {
        println!(
            "  Warning: unset in this environment, so nothing will be forwarded: {}",
            missing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// Decide the sandbox for a run, refusing to proceed unconfined by default.
///
/// Agents are given a shell and told to edit a repository. Running one with no
/// confinement is a deliberate choice, not something to fall into because a
/// config was missing.
#[cfg(test)]
fn sandbox_for(
    db: &Database,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
) -> Result<Option<Vec<String>>, String> {
    sandbox_for_config(&db.sandbox, workdir, allow_unsandboxed)
}

#[cfg(test)]
fn sandbox_for_config(
    sandbox: &forge_core::SandboxConfig,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
) -> Result<Option<Vec<String>>, String> {
    sandbox_for_config_in(sandbox, workdir, allow_unsandboxed, false)
}

/// [`sandbox_for_config`], with the worktree mounted read-only when
/// `read_only`. A read-only run has no unconfined form: with no sandbox
/// configured it is refused even where an unconfined author run is allowed.
fn sandbox_for_config_in(
    sandbox: &forge_core::SandboxConfig,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
    read_only: bool,
) -> Result<Option<Vec<String>>, String> {
    if !sandbox.is_configured() {
        if read_only {
            return Err(
                "a read-only review flow needs a sandbox: it cannot run unconfined.\n\
                 Set one up:  workctl sandbox set --image <image-with-the-agent-cli>"
                    .to_string(),
            );
        }
        if allow_unsandboxed {
            return Ok(None);
        }
        return Err(
            "no sandbox configured, and agents are not run unconfined by default.\n\
             Set one up:  workctl sandbox set --image <image-with-the-agent-cli>"
                .to_string(),
        );
    }
    let Some(workdir) = workdir else {
        return Err(
            "a sandbox needs a working directory; --no-worktree cannot be sandboxed".to_string(),
        );
    };
    agent_backend_is_docker(sandbox)?;
    report_unset_env(&sandbox.env);
    report_credential_exposure(sandbox);
    if read_only {
        docker_wrapper_read_only(sandbox, workdir).map(Some)
    } else {
        docker_wrapper_prepared(sandbox, workdir).map(Some)
    }
}

/// `ctl-agent-sandbox-on-fastenv`: the agent sandbox switch. Docker, the
/// default, is `Ok(Docker)`. A selected `fastenv` is refused by name, naming the
/// first missing native piece, and never falls back to Docker or the host
/// (`forge_sandbox::native_agent::agent_route`). A ready provider is
/// `Ok(Fastenv)` and the caller runs the turn on it
/// (`ctl-native-agent-turn-run`, `native_agent_turn.rs`).
fn agent_backend_choice(
    sandbox: &forge_core::SandboxConfig,
) -> Result<forge_sandbox::native_agent::AgentBackend, String> {
    agent_backend_decision(sandbox, || {
        forge_sandbox::native_agent::agent_readiness(
            &forge_sandbox::native_wire::Probe::from_env(),
        )
    })
}

/// `agent_backend_choice` with the native readiness handed in.
fn agent_backend_decision(
    sandbox: &forge_core::SandboxConfig,
    native_ready: impl FnOnce() -> Result<(), String>,
) -> Result<forge_sandbox::native_agent::AgentBackend, String> {
    forge_sandbox::native_agent::agent_route(sandbox, native_ready).map_err(|r| r.to_string())
}

/// For a caller that has no vendor login profile to build a native turn from:
/// `Ok` only for Docker. A selected native sandbox is refused by name.
fn agent_backend_is_docker(sandbox: &forge_core::SandboxConfig) -> Result<(), String> {
    match agent_backend_choice(sandbox)? {
        forge_sandbox::native_agent::AgentBackend::Docker => Ok(()),
        forge_sandbox::native_agent::AgentBackend::Fastenv => Err(native_without_vendor_profile()),
    }
}

fn print_agent_backend(sandbox: &forge_core::SandboxConfig) {
    match forge_sandbox::native_agent::selected_agent_backend(sandbox) {
        Ok(forge_sandbox::native_agent::AgentBackend::Docker) => {
            println!("Backend:     docker (the default)")
        }
        Ok(forge_sandbox::native_agent::AgentBackend::Fastenv) => println!(
            "Backend:     fastenv, by the operator switch. A turn is refused by name until the \
             native agent sandbox is ready; it never falls back to Docker or the host."
        ),
        Err(r) => println!("Backend:     {r}"),
    }
}

/// The login-scoped sandbox config against an explicit environment — `HOME`,
/// `XDG_CONFIG_HOME` and `CLAUDE_CONFIG_DIR` are what decide where the login
/// is looked for (`workctl-credential-config`), so tests hand in their own.
/// A `file` source only: a credential-manager source needs a run to receive
/// it, which [`login_sandbox_config_for_run`] provides.
#[cfg(test)]
fn login_sandbox_config_with(
    config: &forge_core::SandboxConfig,
    harness: &str,
    login: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<forge_core::SandboxConfig, String> {
    let Some(profile) = forge_agent::credentials::auth_profile_for(harness, login, env)? else {
        return Ok(config.clone());
    };
    apply_login(config, &profile, env)
}

/// Where a run's fetched login lives (`workctl-credential-manager`): one
/// owner-only directory per worktree under the repository's shared git
/// directory, beside the sandbox scratch trees — the run's own confined
/// mount source, never the host HOME. Created by `prepare_login` when a
/// manager source is fetched, removed when the run's lease drops.
const LOGIN_DIR: &str = "forge-sandbox-login";

fn login_dir_for(workdir: &Path) -> Result<PathBuf, String> {
    let iso = GitIsolation::plan(workdir)?;
    Ok(Path::new(&iso.common).join(LOGIN_DIR).join(&iso.name))
}

/// The login-scoped sandbox config for one run in `workdir`, plus the lease
/// on a fetched login when the vendor's source is a credential manager. The
/// caller holds the lease for exactly as long as the run; dropping it
/// removes the fetched file and its directory.
fn login_sandbox_config_for_run(
    config: &forge_core::SandboxConfig,
    harness: &str,
    login: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    workdir: &Path,
) -> Result<(forge_core::SandboxConfig, Option<forge_agent::credentials::FetchedLogin>), String> {
    let credentials = forge_agent::credentials::load_default(env)?;
    let run_dir = login_dir_for(workdir)?;
    let Some(prepared) =
        forge_agent::credentials::prepare_login(harness, login, &credentials, env, Some(&run_dir))?
    else {
        return Ok((config.clone(), None));
    };
    let scoped = apply_login(config, &prepared.profile, env)?;
    Ok((scoped, prepared.fetched))
}

fn apply_login(
    config: &forge_core::SandboxConfig,
    profile: &forge_sandbox::AuthProfile,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<forge_core::SandboxConfig, String> {
    #[cfg(not(test))]
    let provision = &forge_sandbox::egress_proxy::provision;
    #[cfg(test)]
    let provision = &fake_egress;
    apply_login_with(config, profile, env, provision)
}

/// Provisions an egress path for a host set: the real one starts a proxy on
/// an internal docker network, a test hands in a fixed plan.
type ProvisionEgress<'a> =
    dyn Fn(&[String]) -> Result<forge_sandbox::egress_proxy::ProvisionedEgress, String> + 'a;

/// The egress path a test run gets, so no test creates a docker network.
#[cfg(test)]
pub(crate) fn fake_egress(
    hosts: &[String],
) -> Result<forge_sandbox::egress_proxy::ProvisionedEgress, String> {
    Ok(forge_sandbox::egress_proxy::ProvisionedEgress {
        network: forge_sandbox::egress_proxy::egress_network_name(hosts),
        plan: forge_sandbox::egress::EgressPlan {
            policy_digest: forge_sandbox::egress_proxy::policy_digest(hosts),
            proxy: "172.30.0.1:40000".parse().unwrap(),
            dns: "172.30.0.1".parse().unwrap(),
        },
    })
}

/// Scope `config` to the vendor's login, and give a vendor that declares
/// egress hosts its only way out (`workctl-agent-egress-proxy`).
///
/// A profile with egress hosts and no network chosen gets workctl's own
/// path: an internal docker network bound to a proxy that tunnels to those
/// hosts only, applied through [`forge_sandbox::apply_login_profile_confined`].
/// An explicit `none` keeps no network. Any other network has no proxy
/// bound to it, so the confined check refuses it by name.
fn apply_login_with(
    config: &forge_core::SandboxConfig,
    profile: &forge_sandbox::AuthProfile,
    env: &dyn Fn(&str) -> Option<String>,
    provision: &ProvisionEgress<'_>,
) -> Result<forge_core::SandboxConfig, String> {
    let home = env("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set, so the CLI login cannot be found".to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let chosen = !config.network.is_empty()
        || config.docker_args.iter().any(|a| {
            let flag = a.split('=').next().unwrap_or(a);
            flag == "--network" || flag == "--net"
        });
    if profile.egress_hosts.is_empty() || (chosen && effective_network(config) == "none") {
        return forge_sandbox::apply_login_profile(config, profile, &home, env, now);
    }
    // The operator's added hosts (`workctl sandbox set --egress-host`) widen
    // this one run's allow list: the proxy, the profile and its label all
    // name the same set, so the confined check below still holds.
    let profile = &with_added_egress_hosts(profile, &config.egress_hosts);
    let mut scoped = config.clone();
    let plan = if chosen {
        None
    } else {
        // A missing login refuses before any network or proxy exists.
        forge_sandbox::check_login(profile, &home, now)?;
        let egress = provision(&profile.egress_hosts)?;
        scoped.network = egress.network;
        Some(egress.plan)
    };
    forge_sandbox::apply_login_profile_confined(
        &scoped,
        profile,
        &home,
        env,
        now,
        plan.as_ref(),
        &profile.egress_hosts,
    )
}

/// `profile` with `added` appended to its egress hosts, each named once.
fn with_added_egress_hosts(
    profile: &forge_sandbox::AuthProfile,
    added: &[String],
) -> forge_sandbox::AuthProfile {
    let mut out = profile.clone();
    for host in added {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if !host.is_empty() && !out.egress_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
            out.egress_hosts.push(host);
        }
    }
    out
}

/// Where an agent container's private `CARGO_HOME` lives when the host's
/// cargo registry is mounted (`workctl sandbox set --cargo-registry`).
pub(crate) const AGENT_CARGO_HOME: &str = "/forge-cargo";

/// `config` with the host cargo registry mounted read-only under a private,
/// writable `CARGO_HOME`. Cargo keeps its locks, its cache tracker and any
/// git checkout beside `registry/`, so the home is a tmpfs and only the
/// registry is the host's. Added after the login profile is applied, which
/// refuses `--tmpfs` in the operator's own args.
fn with_cargo_registry(config: &forge_core::SandboxConfig) -> forge_core::SandboxConfig {
    let mut out = config.clone();
    if config.cargo_registry.is_empty() {
        return out;
    }
    out.docker_args.extend([
        "--tmpfs".to_string(),
        format!("{AGENT_CARGO_HOME}:rw,exec,mode=1777"),
        "-v".to_string(),
        format!("{}:{AGENT_CARGO_HOME}/registry:ro", config.cargo_registry),
        "-e".to_string(),
        format!("CARGO_HOME={AGENT_CARGO_HOME}"),
    ]);
    out
}

/// The host cargo registry `--cargo-registry` mounts: `$CARGO_HOME/registry`,
/// else `~/.cargo/registry`. Refused when it does not exist, since a mount
/// of nothing would make docker create it root-owned.
pub(crate) fn host_cargo_registry(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    let home = match env("CARGO_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => env("HOME")
            .map(|h| PathBuf::from(h).join(".cargo"))
            .ok_or_else(|| "neither CARGO_HOME nor HOME is set".to_string())?,
    };
    let registry = home.join("registry");
    if !registry.is_dir() {
        return Err(format!(
            "no cargo registry at {}: run a cargo build on the host first",
            registry.display()
        ));
    }
    registry
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {}", registry.display(), e))
}

fn execute_sandbox(db: &mut Database, command: SandboxCommands) -> CommandOutcome {
    match command {
        SandboxCommands::Set {
            image,
            docker_args,
            env,
            network,
            cpus,
            memory,
            pids,
            nested_containers,
            egress_hosts,
            cargo_registry,
            agent_backend,
        } => {
            // Storing a secret in the database would persist it in plaintext and
            // leak it to anyone who can read the file. Names only.
            if let Some(bad) = env.iter().find(|e| e.contains('=')) {
                println!("Error: --env takes a NAME, not NAME=value (got {:?}).", bad);
                println!(
                    "The host's value is forwarded at run time, so the secret is never stored."
                );
                println!("To set a literal value anyway: --arg=-e --arg={}", bad);
                return CommandOutcome::refused();
            }
            let (egress_hosts, cargo_registry) = match build_access(&egress_hosts, cargo_registry) {
                Ok(access) => access,
                Err(e) => {
                    println!("Error: {}", e);
                    return CommandOutcome::refused();
                }
            };
            let candidate = forge_core::SandboxConfig {
                image,
                docker_args,
                env,
                network: network.unwrap_or_default(),
                cpus: cpus.unwrap_or_default(),
                memory: memory.unwrap_or_default(),
                pids: pids.unwrap_or_default(),
                nested_containers,
                egress_hosts,
                cargo_registry,
                agent_backend: agent_backend.unwrap_or_default(),
                ..Default::default()
            };
            // A credential in a container that cannot reach anything is a
            // credential the agent can read for nothing. Refusing the pair
            // makes the operator say which of the two they actually meant,
            // rather than quietly forwarding a secret that never works.
            if !candidate.env.is_empty() && effective_network(&candidate) == "none" {
                println!(
                    "Error: --env {} with no network. The credential would reach the agent \
                     and reach nothing else.",
                    candidate.env.join(", ")
                );
                println!("Either drop the --env, or say --network bridge and accept that the");
                println!("agent can then reach the whole network with that credential.");
                return CommandOutcome::refused();
            }
            // Said before the new sandbox is reported, so the removal reads as
            // part of what this command just did rather than as a footnote
            // under the configuration that replaced it.
            for line in dropped_build_access_note(&db.sandbox, &candidate) {
                println!("{}", line);
            }
            db.sandbox = candidate;
            println!("Sandbox image: {}", db.sandbox.image);
            println!("Confinement:   {}", sandbox_summary(&db.sandbox));
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags:   {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
                report_credential_exposure(&db.sandbox);
            }
            print_build_access(&db.sandbox);
            print_agent_backend(&db.sandbox);
            println!("\nThe image must contain the agent CLI. See docker/agent.Dockerfile");
            println!("for a reference image; you are expected to supply your own.");
            CommandOutcome::changed()
        }

        SandboxCommands::Show { workdir } => {
            if !db.sandbox.is_configured() {
                println!("No sandbox configured. Agents refuse to run until one is set.");
                println!("Set one up: workctl sandbox set --image <image-with-the-agent-cli>");
                return CommandOutcome::ok();
            }
            println!("Image:       {}", db.sandbox.image);
            println!("Confinement: {}", sandbox_summary(&db.sandbox));
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags: {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
                report_credential_exposure(&db.sandbox);
            }
            print_build_access(&db.sandbox);
            print_agent_backend(&db.sandbox);
            println!(
                "Git:         the shared git directory is never mounted; the container gets a \
                 copy, and what it commits is fetched back as a verified pack."
            );
            if let Some(dir) = workdir {
                match docker_wrapper(&db.sandbox, &dir) {
                    Ok(argv) => println!("\nFor {}:\n  {}", dir.display(), argv.join(" ")),
                    Err(e) => println!("\nCannot expand for {}: {}", dir.display(), e),
                }
            }
            CommandOutcome::ok()
        }

        SandboxCommands::Clear => {
            db.sandbox = forge_core::SandboxConfig::default();
            println!("Sandbox cleared. Agents now refuse to run until one is set: workctl sandbox set --image <image-with-the-agent-cli>");
            CommandOutcome::changed()
        }
    }
}

/// The stored form of `sandbox set --egress-host` and `--cargo-registry`.
/// A host is a bare DNS name: the proxy tunnels port 443 only and matches
/// the CONNECT target by name, so a scheme, port, path or wildcard would be
/// a host that never matches.
fn build_access(egress_hosts: &[String], cargo_registry: bool) -> Result<(Vec<String>, String), String> {
    if let Some(bad) = egress_hosts.iter().find(|h| !valid_egress_host(h)) {
        return Err(format!(
            "--egress-host takes a bare host name such as index.crates.io (got {:?}).",
            bad
        ));
    }
    let hosts = egress_hosts
        .iter()
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .collect();
    let registry = if cargo_registry {
        host_cargo_registry(&forge_agent::credentials::process_env)
            .map_err(|e| format!("--cargo-registry: {}", e))?
            .display()
            .to_string()
    } else {
        String::new()
    };
    Ok((hosts, registry))
}

/// A bare DNS host name: letters, digits, `-` and `.`, with a dot.
fn valid_egress_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.');
    host.contains('.')
        && host
            .split('.')
            .all(|label| !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

/// What a `sandbox set` is about to take away, when the stored sandbox had a
/// build grant this invocation does not name again.
///
/// `sandbox set` replaces the whole sandbox — image, flags, env, network,
/// limits — and until this existed the two build grants went with it in
/// silence. On 22 October 2026 a `sandbox set` that re-stated the image and
/// the limits, and nothing else, left the plan with no egress hosts and no
/// cargo registry. Agents were answered 403 by the egress proxy for
/// `index.crates.io` and cargo sat on a futex for fifteen minutes without
/// printing anything, and `sandbox set`'s own output had given no hint that
/// the grants were gone. Replacing is still what `set` means; what changes is
/// that it says so, names each grant it removed, and prints the flags that
/// would have kept it.
///
/// Returned as lines rather than printed so the wording is asserted in a test
/// instead of eyeballed, exactly as [`credential_exposure_note`] is.
fn dropped_build_access_note(
    stored: &forge_core::SandboxConfig,
    candidate: &forge_core::SandboxConfig,
) -> Vec<String> {
    let hosts_dropped: Vec<&str> = stored
        .egress_hosts
        .iter()
        .filter(|h| {
            !candidate
                .egress_hosts
                .iter()
                .any(|k| k.eq_ignore_ascii_case(h))
        })
        .map(String::as_str)
        .collect();
    let registry_dropped =
        (!stored.cargo_registry.is_empty() && candidate.cargo_registry.is_empty())
            .then_some(stored.cargo_registry.as_str());
    if hosts_dropped.is_empty() && registry_dropped.is_none() {
        return Vec::new();
    }
    let mut lines = vec![
        "WARNING: this `sandbox set` REMOVES build access the stored sandbox had.".to_string(),
        "  `sandbox set` replaces the whole sandbox; a grant it does not name is dropped."
            .to_string(),
    ];
    if !hosts_dropped.is_empty() {
        lines.push(format!("  egress hosts removed: {}", hosts_dropped.join(", ")));
        lines.push(
            "    an agent now gets 403 from the egress proxy for each of them.".to_string(),
        );
        lines.push(format!(
            "    keep them: re-run with {}",
            hosts_dropped
                .iter()
                .map(|h| format!("--egress-host {}", h))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if let Some(registry) = registry_dropped {
        lines.push(format!("  cargo registry removed: {}", registry));
        lines.push(
            "    cargo inside the agent no longer has the host registry mounted.".to_string(),
        );
        lines.push("    keep it: re-run with --cargo-registry".to_string());
    }
    lines
}

/// The two build grants `sandbox set` can store, one line each when present.
fn print_build_access(sandbox: &forge_core::SandboxConfig) {
    if !sandbox.egress_hosts.is_empty() {
        println!(
            "Added egress:  {} (through workctl's egress proxy, beside the vendor login's hosts)",
            sandbox.egress_hosts.join(", ")
        );
    }
    if !sandbox.cargo_registry.is_empty() {
        println!(
            "Cargo registry: {} mounted read-only at {}/registry (CARGO_HOME={})",
            sandbox.cargo_registry, AGENT_CARGO_HOME, AGENT_CARGO_HOME
        );
    }
}

/// [`login_sandbox_config_with`] for a bare host HOME and nothing else set:
/// the CLI-default resolution, which is what the pre-config tests exercise.
#[cfg(test)]
fn login_sandbox_config_in(
    config: &forge_core::SandboxConfig,
    harness: &str,
    home: &Path,
) -> Result<forge_core::SandboxConfig, String> {
    let home = home.display().to_string();
    let xdg = Path::new(&home).join(".config-unused").display().to_string();
    login_sandbox_config_with(config, harness, None, &move |name| match name {
        "HOME" => Some(home.clone()),
        // Keep the real operator's ~/.config/workctl/config.yaml out of a test.
        "XDG_CONFIG_HOME" => Some(xdg.clone()),
        _ => None,
    })
}

/// The harness a vendor runs and the `credentials:` entry it logs in with
/// (`workctl-vendor-login-profiles`). A registered vendor says both; an
/// unregistered id is its own harness with no named login.
pub(crate) fn login_identity(db: &Database, vendor_id: &str) -> (String, Option<String>) {
    match db.vendors.get(vendor_id) {
        Some(vendor) => (vendor.harness().to_string(), vendor.login.clone()),
        None => (vendor_id.to_string(), None),
    }
}

/// [`sandbox_for`] for a named vendor: applies the vendor's login profile
/// first, chosen by the vendor's harness and its named login. An unconfined
/// run still gets the login check, so a missing login fails before work
/// starts either way — and a login held by a credential manager is refused
/// there outright, since only a confined run has a mount to receive it. The
/// second half of the result is the lease on a fetched login; the caller
/// keeps it alive for the whole run and no longer.
fn sandbox_for_vendor(
    db: &Database,
    vendor_id: &str,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
) -> Result<(Option<Vec<String>>, Option<forge_agent::credentials::FetchedLogin>), String> {
    sandbox_for_vendor_in(db, vendor_id, workdir, allow_unsandboxed, false)
}

/// [`sandbox_for_vendor`] with the worktree mounted read-only when `read_only`.
fn sandbox_for_vendor_in(
    db: &Database,
    vendor_id: &str,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
    read_only: bool,
) -> Result<(Option<Vec<String>>, Option<forge_agent::credentials::FetchedLogin>), String> {
    sandbox_for_vendor_ready(
        db,
        vendor_id,
        workdir,
        allow_unsandboxed,
        read_only,
        &forge_agent::credentials::process_env,
        &|| {
            forge_sandbox::native_agent::agent_readiness(
                &forge_sandbox::native_wire::Probe::from_env(),
            )
        },
    )
}

/// Whether a native failure is served by Docker instead. Never, except in the defeat run that shows the
/// no-silent-fallback test catches it.
fn native_falls_back_to_docker() -> bool {
    #[cfg(test)]
    {
        NATIVE_FALLS_BACK_TO_DOCKER.with(|d| d.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// [`sandbox_for_vendor_in`] with the environment and the native readiness handed in, so a test decides both.
fn sandbox_for_vendor_ready(
    db: &Database,
    vendor_id: &str,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
    read_only: bool,
    env: &dyn Fn(&str) -> Option<String>,
    native_ready: &dyn Fn() -> Result<(), String>,
) -> Result<(Option<Vec<String>>, Option<forge_agent::credentials::FetchedLogin>), String> {
    let (harness, login) = login_identity(db, vendor_id);
    let login = login.as_deref();
    if forge_agent::presets::auth_profile(&harness).is_none() {
        return sandbox_for_config_in(&db.sandbox, workdir, allow_unsandboxed, read_only).map(|s| (s, None));
    }
    if !db.sandbox.is_configured() {
        if allow_unsandboxed {
            // Refuses a manager source by name: no confined mount to put it in.
            let profile = forge_agent::credentials::auth_profile_for(&harness, login, env)?
                .expect("a harness with a preset profile resolves one");
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            forge_sandbox::check_login(&profile, &home, now)?;
        }
        return sandbox_for_config_in(&db.sandbox, workdir, allow_unsandboxed, read_only).map(|s| (s, None));
    }
    // Before any login is fetched: a selected native sandbox refuses here, by name, or runs the turn natively.
    let backend = agent_backend_decision(&db.sandbox, native_ready)?;
    let Some(workdir) = workdir else {
        // Says why a sandbox needs a directory, exactly as before.
        return sandbox_for_config_in(&db.sandbox, None, allow_unsandboxed, read_only).map(|s| (s, None));
    };
    if backend == forge_sandbox::native_agent::AgentBackend::Fastenv {
        if read_only {
            return Err(forge_sandbox::native_agent::read_only_not_served().to_string());
        }
        // The wrapper that runs the turn on the native provider. A refusal is the result: it is never served by
        // Docker or by the host.
        match native_agent_wrapper(db, &harness, login, workdir, env) {
            Ok((argv, lease)) => return Ok((Some(argv), lease)),
            Err(e) if !native_falls_back_to_docker() => return Err(e),
            // Only the defeat run gets here: the native failure is served by Docker with the switch cleared.
            Err(_) => {
                let mut cleared = db.sandbox.clone();
                cleared.agent_backend.clear();
                let (config, lease) =
                    login_sandbox_config_for_run(&cleared, &harness, login, env, workdir)?;
                let argv = sandbox_for_config_in(&config, Some(workdir), allow_unsandboxed, read_only)?;
                return Ok((argv, lease));
            }
        }
    }
    let (config, lease) =
        login_sandbox_config_for_run(&db.sandbox, &harness, login, env, workdir)?;
    let argv = sandbox_for_config_in(&config, Some(workdir), allow_unsandboxed, read_only)?;
    Ok((argv, lease))
}

/// [`sandbox_for_vendor`] for every vendor a policy names, so a failover hop
/// runs under its own vendor's wrapper and login. Every login is checked here,
/// before any container exists, so a bad login on the second vendor refuses
/// the run up front rather than after the first vendor has failed.
pub(crate) fn sandboxes_for_policy(
    db: &Database,
    vendor_ids: &[&str],
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
) -> Result<(crate::vendor_policy::VendorSandboxes, Vec<forge_agent::credentials::FetchedLogin>), String> {
    let mut sandboxes = crate::vendor_policy::VendorSandboxes::new();
    let mut leases = Vec::new();
    for id in vendor_ids {
        if sandboxes.contains_key(*id) {
            continue;
        }
        let (sandbox, lease) = sandbox_for_vendor(db, id, workdir, allow_unsandboxed)?;
        leases.extend(lease);
        sandboxes.insert(id.to_string(), sandbox);
    }
    Ok((sandboxes, leases))
}

/// Print the host file each vendor of `spec` would mount, for a dry run. Every
/// vendor is shown, since a failover hop mounts its own login. The first login
/// that would be refused is the error, so the dry run stops before any
/// container exists.
pub(crate) fn print_dry_run_logins(db: &Database, spec: &str) -> Result<(), String> {
    let env = &forge_agent::credentials::process_env;
    let dry_dir = std::env::temp_dir().join(format!("workctl-dry-run-login-{}", std::process::id()));
    let vendor_ids: Vec<String> = vendor_policy::resolve_policy(db, spec)?
        .policy
        .vendor_ids()
        .into_iter()
        .map(str::to_string)
        .collect();
    for vendor_id in &vendor_ids {
        // The harness and named login come from the vendor's registration, so
        // `--vendor claude-sd` previews the claude-sd file, not the default.
        let (harness, login) = login_identity(db, vendor_id);
        let prepared = forge_agent::credentials::load_default(env).and_then(|cfg| {
            forge_agent::credentials::prepare_login(&harness, login.as_deref(), &cfg, env, Some(&dry_dir))
        })?;
        let Some(prepared) = prepared else {
            continue;
        };
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        forge_sandbox::check_login(&prepared.profile, &home, crate::now_secs())?;
        if prepared.fetched.is_some() {
            println!(
                "login:   fetched for this dry run and removed again ({}), vendor {}",
                prepared.profile.source_note, vendor_id
            );
        } else {
            println!(
                "login:   {} ({}), vendor {}",
                prepared.profile.host_credential_path(0, &home).display(),
                prepared.profile.source_note,
                vendor_id
            );
        }
    }
    Ok(())
}

/// Say what the combination of forwarded credentials and a network mode means.
///
/// Neither half is wrong on its own — an agent calling a model API needs both.
/// Together they are an exfiltration path, and the point of printing it every
/// time is that it stops being something an operator configured once and
/// forgot.
///
/// The other direction matters just as much, and only shows up on an upgrade:
/// a configuration written before the network had a default keeps its
/// forwarded names and now gets no network, so the agent fails to authenticate
/// for a reason nothing in its error message mentions.
fn report_credential_exposure(config: &forge_core::SandboxConfig) {
    for line in credential_exposure_note(config) {
        println!("{}", line);
    }
}

/// The lines [`report_credential_exposure`] prints, so what it says can be
/// asserted on rather than eyeballed.
fn credential_exposure_note(config: &forge_core::SandboxConfig) -> Vec<String> {
    if config.env.is_empty() {
        return Vec::new();
    }
    let network = effective_network(config);
    let names = config.env.join(", ");
    if network == "none" {
        return vec![
            format!(
                "  Note: {} are forwarded into a container with no network, so nothing the \
                 agent does with them can leave it.",
                names
            ),
            "  If the agent needs to call an API: workctl sandbox set --network bridge …"
                .to_string(),
        ];
    }
    vec![format!(
        "  Note: {} reach a container with network {} — the agent can read them and can \
         reach the network.",
        names, network
    )]
}
