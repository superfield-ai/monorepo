//! Pre-merge (and general) hooks — the decoupled-toolchain layer.
//!
//! The contract is `docs/hooks.md`, "Events", and `docs/hooks-guide.md` §3,
//! which says where each merge path runs the hooks. The design is
//! `docs/engineering-plan.md` §7a.
//!
//! Discovers executable files under `.sharp/hooks/<event>/`, runs each with a
//! JSON context on stdin and a chosen `cwd` (for pre-merge, the materialized
//! candidate tree), and treats a non-zero exit (or timeout) as a veto for
//! events that support veto.
//!
//! The merge engine is decoupled from any specific toolchain — it only invokes
//! whatever the user has dropped into `.sharp/hooks/`.

use crate::error::SharpError;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::time::{timeout, Duration};

/// Lifecycle events that may carry hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    PreCommit,
    PostCommit,
    PreMerge,
    PostMerge,
    PrePush,
}

impl HookEvent {
    /// The on-disk directory segment for this event under `.sharp/hooks/`.
    pub fn dir_name(self) -> &'static str {
        match self {
            HookEvent::PreCommit => "pre-commit",
            HookEvent::PostCommit => "post-commit",
            HookEvent::PreMerge => "pre-merge",
            HookEvent::PostMerge => "post-merge",
            HookEvent::PrePush => "pre-push",
        }
    }
}

/// The result of executing a single hook.
#[derive(Debug, Clone)]
pub struct HookResult {
    /// Absolute path of the hook executable.
    pub hook_path: PathBuf,
    /// Process exit code (`-1` on spawn error; `137` for SIGKILL on timeout).
    pub exit_code: i32,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Whether the hook was killed for exceeding [`HookExecOptions::timeout_ms`].
    pub timed_out: bool,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u128,
}

impl HookResult {
    /// A hook "passed" iff it exited 0 and did not time out.
    pub fn ok(&self) -> bool {
        self.exit_code == 0 && !self.timed_out
    }
}

/// Options controlling hook execution.
#[derive(Debug, Clone)]
pub struct HookExecOptions {
    /// Working directory the hook runs in. For pre-merge, the candidate tree.
    pub cwd: PathBuf,
    /// JSON-serializable context written to the hook's stdin (already encoded).
    pub context: Option<String>,
    /// Wall-clock timeout per hook in milliseconds. Defaults to 60 000.
    pub timeout_ms: u64,
}

impl Default for HookExecOptions {
    fn default() -> Self {
        Self {
            cwd: PathBuf::from("."),
            context: None,
            timeout_ms: 60_000,
        }
    }
}

/// Discover executable hooks for `event` under `<workspace_root>/.sharp/hooks/`.
///
/// Returns absolute paths sorted lexicographically (the run order). Honors the
/// POSIX executable bit; non-executable files are skipped. A missing directory
/// yields an empty list, not an error.
pub async fn discover_hooks(
    workspace_root: &Path,
    event: HookEvent,
) -> Result<Vec<PathBuf>, SharpError> {
    let dir = workspace_root
        .join(".sharp")
        .join("hooks")
        .join(event.dir_name());

    let mut out: Vec<PathBuf> = Vec::new();
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(rd) => rd,
        Err(_) => return Ok(out), // missing dir → no hooks
    };

    while let Some(entry) = entries.next_entry().await.map_err(SharpError::Io)? {
        let path = entry.path();
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            // `read_dir` followed by `metadata` resolves symlinks, so a
            // symlink to a file is reported as a file here.
            continue;
        }
        if is_executable(&meta) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    // Sharp's target hosts are Linux/macOS; on other platforms treat all
    // regular files as runnable.
    true
}

/// How many extra spawn attempts `run_hook` makes when exec fails with
/// `ETXTBSY`, and how long it waits between them.
const SPAWN_BUSY_RETRIES: usize = 5;
const SPAWN_BUSY_RETRY_DELAY: Duration = Duration::from_millis(10);

/// `ETXTBSY`. Matched by errno because `ErrorKind::ExecutableFileBusy` needs
/// Rust 1.83 and the workspace MSRV is 1.82.
#[cfg(unix)]
const ETXTBSY: i32 = 26;

fn is_text_file_busy(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

/// Run a single hook executable. Never returns `Err` for a hook that merely
/// fails or times out — those are reported via the [`HookResult`] fields. An
/// `Err` is only returned for unexpected host I/O issues.
pub async fn run_hook(hook_path: &Path, opts: &HookExecOptions) -> Result<HookResult, SharpError> {
    let start = Instant::now();

    let mut cmd = tokio::process::Command::new(hook_path);
    cmd.current_dir(&opts.cwd)
        .env("SHARP_HOOK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The hook leads its own process group, so a timeout can kill whatever
    // it spawned along with it.
    #[cfg(unix)]
    cmd.process_group(0);

    // A hook that was just written can fail to exec with ETXTBSY: a fork on
    // another thread may still hold the writer's descriptor open. Retry that
    // one error a few times. Every other spawn error is reported at once.
    let mut spawn = cmd.spawn();
    for _ in 0..SPAWN_BUSY_RETRIES {
        match &spawn {
            Err(e) if is_text_file_busy(e) => {
                tokio::time::sleep(SPAWN_BUSY_RETRY_DELAY).await;
                spawn = cmd.spawn();
            }
            _ => break,
        }
    }

    let mut child = match spawn {
        Ok(c) => c,
        Err(e) => {
            return Ok(HookResult {
                hook_path: hook_path.to_path_buf(),
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("\n[hook] spawn error: {e}"),
                timed_out: false,
                duration_ms: start.elapsed().as_millis(),
            });
        }
    };

    let pgid = child.id();

    // Write the context to stdin and close it.
    if let Some(stdin) = child.stdin.take() {
        let mut stdin = stdin;
        if let Some(ctx) = &opts.context {
            let _ = stdin.write_all(ctx.as_bytes()).await;
        }
        let _ = stdin.shutdown().await;
        drop(stdin);
    }

    let wait = child.wait_with_output();
    let dur = Duration::from_millis(opts.timeout_ms);

    match timeout(dur, wait).await {
        Ok(Ok(output)) => {
            let code = output.status.code().unwrap_or_else(|| {
                // Killed by signal.
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    output.status.signal().map(|s| 128 + s).unwrap_or(-1)
                }
                #[cfg(not(unix))]
                {
                    -1
                }
            });
            Ok(HookResult {
                hook_path: hook_path.to_path_buf(),
                exit_code: code,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                timed_out: false,
                duration_ms: start.elapsed().as_millis(),
            })
        }
        Ok(Err(e)) => Ok(HookResult {
            hook_path: hook_path.to_path_buf(),
            exit_code: -1,
            stdout: String::new(),
            stderr: format!("\n[hook] wait error: {e}"),
            timed_out: false,
            duration_ms: start.elapsed().as_millis(),
        }),
        Err(_) => {
            // Timed out: dropping the child killed the hook (`kill_on_drop`);
            // its descendants go with the process group.
            kill_process_group(pgid);
            Ok(HookResult {
                hook_path: hook_path.to_path_buf(),
                exit_code: 137, // 128 + SIGKILL
                stdout: String::new(),
                stderr: String::new(),
                timed_out: true,
                duration_ms: start.elapsed().as_millis(),
            })
        }
    }
}

/// Kill every process in the group `pgid` leads: a timed-out hook or gate
/// command and whatever it spawned, so nothing keeps running after the veto
/// in a directory that is about to be deleted.
pub(crate) fn kill_process_group(pgid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        // SAFETY: a plain syscall on a process group id this process created.
        unsafe {
            libc::kill(-(pgid as i32), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;
}

/// Outcome of running every hook for an event in lex order.
#[derive(Debug, Clone)]
pub struct HooksRun {
    /// `true` iff every hook passed.
    pub ok: bool,
    /// Results collected so far (stops after the first failure for veto).
    pub results: Vec<HookResult>,
}

/// Run every hook in `hook_paths` in order. Stops at the first failing hook
/// (non-zero exit or timeout) and reports `ok: false`.
pub async fn run_hooks(
    hook_paths: &[PathBuf],
    opts: &HookExecOptions,
) -> Result<HooksRun, SharpError> {
    let mut results = Vec::new();
    for path in hook_paths {
        let r = run_hook(path, opts).await?;
        let passed = r.ok();
        results.push(r);
        if !passed {
            return Ok(HooksRun { ok: false, results });
        }
    }
    Ok(HooksRun { ok: true, results })
}

/// Run the pre-merge hooks for `workspace_root` against a materialized
/// candidate tree at `candidate_root`. Returns `Ok(())` when no hooks veto.
///
/// On veto, returns [`SharpError::HookVeto`] carrying the failing hook path and
/// a reason (exit code or timeout plus any stderr). [`tier1_merge`] and
/// [`semantic_merge_ts`] reach it through [`run_pre_merge_hooks_on_tree`];
/// `land` calls [`discover_hooks`] and [`run_hooks`] itself.
///
/// [`tier1_merge`]: crate::tier1::tier1_merge
/// [`semantic_merge_ts`]: crate::semantic_merge_ts::semantic_merge_ts
pub async fn run_pre_merge_hooks(
    workspace_root: &Path,
    candidate_root: &Path,
    context: Option<String>,
) -> Result<(), SharpError> {
    let hooks = discover_hooks(workspace_root, HookEvent::PreMerge).await?;
    if hooks.is_empty() {
        return Ok(());
    }
    let opts = HookExecOptions {
        cwd: candidate_root.to_path_buf(),
        context,
        timeout_ms: 60_000,
    };
    let run = run_hooks(&hooks, &opts).await?;
    if run.ok {
        return Ok(());
    }
    let failed = run
        .results
        .last()
        .expect("a failed run has at least one result");
    let detail = if failed.timed_out {
        "timed out".to_string()
    } else {
        let mut d = format!("exited {}", failed.exit_code);
        let stderr = failed.stderr.trim();
        if !stderr.is_empty() {
            d.push_str(" — ");
            d.push_str(stderr);
        }
        d
    };
    Err(SharpError::HookVeto {
        hook: failed.hook_path.display().to_string(),
        reason: detail,
    })
}

/// Write `tree` (`path -> content`) under `root`, creating parent directories.
pub fn materialize_candidate_tree(
    root: &Path,
    tree: &BTreeMap<String, String>,
) -> Result<(), SharpError> {
    for (rel, content) in tree {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, content)?;
    }
    Ok(())
}

/// Run the pre-merge hooks of `workspace_root` against an in-memory merged
/// `tree`, materialized into a scratch directory that is deleted afterwards.
/// No hooks means no scratch directory. A veto is [`SharpError::HookVeto`],
/// as from [`run_pre_merge_hooks`].
pub async fn run_pre_merge_hooks_on_tree(
    workspace_root: &Path,
    tree: &BTreeMap<String, String>,
    context: Option<String>,
) -> Result<(), SharpError> {
    if discover_hooks(workspace_root, HookEvent::PreMerge)
        .await?
        .is_empty()
    {
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    materialize_candidate_tree(tmp.path(), tree)?;
    run_pre_merge_hooks(workspace_root, tmp.path(), context).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_dir_names() {
        assert_eq!(HookEvent::PreMerge.dir_name(), "pre-merge");
        assert_eq!(HookEvent::PreCommit.dir_name(), "pre-commit");
    }

    #[tokio::test]
    async fn missing_dir_yields_no_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks = discover_hooks(tmp.path(), HookEvent::PreMerge)
            .await
            .unwrap();
        assert!(hooks.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovers_only_executables() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".sharp/hooks/pre-merge");
        std::fs::create_dir_all(&dir).unwrap();
        // Executable hook.
        let exec = dir.join("a-check");
        std::fs::write(&exec, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Non-executable file.
        let plain = dir.join("b-readme");
        std::fs::write(&plain, "not a hook").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();

        let hooks = discover_hooks(tmp.path(), HookEvent::PreMerge)
            .await
            .unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].file_name().unwrap(), "a-check");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_hook_captures_exit_and_output() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let hook = tmp.path().join("h");
        std::fs::write(&hook, "#!/bin/sh\necho hi\nexit 3\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = HookExecOptions {
            cwd: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let r = run_hook(&hook, &opts).await.unwrap();
        assert_eq!(r.exit_code, 3, "stderr: {}", r.stderr);
        assert!(!r.ok());
        assert!(r.stdout.contains("hi"));
    }

    /// A spawn error other than ETXTBSY is reported at once as exit code -1
    /// with the error text, and is not retried.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_hook_reports_other_spawn_errors_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let opts = HookExecOptions {
            cwd: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let start = Instant::now();
        let r = run_hook(&missing, &opts).await.unwrap();
        assert_eq!(r.exit_code, -1);
        assert!(
            r.stderr.contains("[hook] spawn error:"),
            "stderr: {}",
            r.stderr
        );
        assert!(r.stderr.contains("No such file"), "stderr: {}", r.stderr);
        // No retry delay was spent on a non-busy error.
        assert!(start.elapsed() < SPAWN_BUSY_RETRY_DELAY * SPAWN_BUSY_RETRIES as u32);
    }

    /// Sixteen threads each write a hook script and spawn it at once. A fork
    /// on one thread can inherit another thread's still-open write descriptor,
    /// so exec of the freshly written script can fail with ETXTBSY. `run_hook`
    /// must retry that case so every thread sees its own exit code.
    #[cfg(unix)]
    #[test]
    fn run_hook_parallel_write_then_exec_sees_own_exit_code() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Barrier};
        const THREADS: usize = 16;
        const REPEATS: usize = 20;
        for repeat in 0..REPEATS {
            let tmp = tempfile::tempdir().unwrap();
            let barrier = Arc::new(Barrier::new(THREADS));
            let handles: Vec<_> = (0..THREADS)
                .map(|i| {
                    let dir = tmp.path().to_path_buf();
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .unwrap();
                        let hook = dir.join(format!("h{i}"));
                        let code = 10 + i as i32;
                        barrier.wait();
                        std::fs::write(&hook, format!("#!/bin/sh\nexit {code}\n")).unwrap();
                        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                            .unwrap();
                        let opts = HookExecOptions {
                            cwd: dir.clone(),
                            ..Default::default()
                        };
                        let r = rt.block_on(run_hook(&hook, &opts)).unwrap();
                        (code, r)
                    })
                })
                .collect();
            for h in handles {
                let (code, r) = h.join().unwrap();
                assert_eq!(
                    r.exit_code, code,
                    "repeat {repeat}: hook {:?} stderr: {}",
                    r.hook_path, r.stderr
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pre_merge_veto_on_nonzero() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".sharp/hooks/pre-merge");
        std::fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("fail");
        std::fs::write(&hook, "#!/bin/sh\necho boom 1>&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let candidate = tempfile::tempdir().unwrap();
        let err = run_pre_merge_hooks(tmp.path(), candidate.path(), None)
            .await
            .unwrap_err();
        match err {
            SharpError::HookVeto { reason, .. } => assert!(reason.contains("boom")),
            other => panic!("expected HookVeto, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pre_merge_passes_when_hook_succeeds() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".sharp/hooks/pre-merge");
        std::fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("ok");
        std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let candidate = tempfile::tempdir().unwrap();
        assert!(run_pre_merge_hooks(tmp.path(), candidate.path(), None)
            .await
            .is_ok());
    }

    /// `true` while `pid` names a process that has not exited. A zombie
    /// (exited, not yet reaped) counts as gone.
    #[cfg(target_os = "linux")]
    fn alive(pid: &str) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => false,
            Ok(stat) => {
                // The state follows the parenthesised command name.
                let state = stat.rsplit(')').next().unwrap_or("").trim_start();
                !state.starts_with('Z') && !state.starts_with('X')
            }
        }
    }

    /// A hook that sleeps past its timeout is vetoed, and the hook and the
    /// process it spawned are both gone afterwards.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sleeping_hook_is_killed_at_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let hook = tmp.path().join("sleeper");
        std::fs::write(
            &hook,
            "#!/bin/sh\necho $$ > leader.pid\nsleep 30 &\necho $! > child.pid\nwait\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = HookExecOptions {
            cwd: tmp.path().to_path_buf(),
            context: None,
            timeout_ms: 1_000,
        };
        let r = run_hook(&hook, &opts).await.unwrap();
        assert!(r.timed_out);
        assert_eq!(r.exit_code, 137);
        assert!(!r.ok());
        assert!(r.duration_ms < 10_000, "took {} ms", r.duration_ms);

        let leader = std::fs::read_to_string(tmp.path().join("leader.pid")).unwrap();
        let child = std::fs::read_to_string(tmp.path().join("child.pid")).unwrap();
        let (leader, child) = (leader.trim(), child.trim());
        let deadline = Instant::now() + Duration::from_secs(5);
        while (alive(leader) || alive(child)) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(leader), "hook {leader} still running after the veto");
        assert!(
            !alive(child),
            "hook child {child} still running after the veto"
        );
    }

    /// A timed-out pre-merge hook vetoes with the reason `timed out`.
    #[cfg(unix)]
    #[tokio::test]
    async fn pre_merge_veto_on_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let hook = tmp.path().join("sleeper");
        std::fs::write(&hook, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = HookExecOptions {
            cwd: tmp.path().to_path_buf(),
            context: None,
            timeout_ms: 200,
        };
        let run = run_hooks(&[hook.clone(), hook], &opts).await.unwrap();
        assert!(!run.ok);
        assert_eq!(run.results.len(), 1, "the run stops at the first veto");
        assert!(run.results[0].timed_out);
    }
}
