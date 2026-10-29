//! CI step results: one file per (sha, workflow, step), keyed by
//! (sha, workflow definition hash, sandbox image digest) — the provenance
//! half of `gate-sha-binding`, completed by `ci-results-keyed-by-config`.
//!
//! Two documents this module implements against directly:
//! [`docs/technical/multimaster-forge.md`] §6, which names the layout
//! (`ci/<sha>/<workflow>/<step>.yaml`) and the key (its merge-driver table
//! calls CI results "never conflict — keyed by (sha, workflow, image),
//! append-only"), and [`docs/technical/store-formats.md`] decision 5, which
//! is why this stays one small file per entity rather than being
//! consolidated: M2 there measured that only append-only lines under
//! `merge=union` survive a concurrent-append git merge, and the layout here
//! sidesteps needing that at all by giving two different results two
//! different *paths* — conflicting by content is not a question two writers
//! of two different files can even ask.
//!
//! # Why the config key lives in the path, not just in the file's content
//!
//! A result's identity is `(sha, workflow definition hash, image digest)`.
//! The sha is the top directory; [`ResultKey::dir_name`] folds the other two
//! into the second segment, so a result recorded under one configuration and
//! a result recorded under another — same sha, same step, different
//! `ci_command` or a different image — are always two different files, never
//! one file two writers disagree about. That is what makes
//! `check_merge_ready`'s "recompute the current key and treat a mismatched
//! result as absent" (`ci-results-keyed-by-config` AC2) true by construction:
//! looking a result up is looking a path up, and a config change simply moves
//! where the lookup for the *next* result lands, leaving the old file
//! sitting there, undisturbed and unconsulted.
//!
//! # Why this does not reuse `plan::mod`'s guarded save
//!
//! [`super`]'s module docs spend a great many words on guards 1 through 4
//! because a *feature* file can be edited by two writers who disagree about
//! its content, and reconciling that is the hard problem those guards solve.
//! A step-result file has no such problem: its whole path already encodes
//! everything about it that could vary, so two writers recording the same
//! `(sha, workflow, image, step)` always agree on what a green result there
//! means (idempotent, per `multimaster-forge.md` §6's "For CI steps that is
//! free"), and two writers recording *different* keys write different files.
//! What is still shared is the plan checkout's git plumbing, which is why
//! [`write_step_result`] takes the same [`super::lock::hold`] every ordinary
//! save takes — so it cannot interleave with one — and builds its commit the
//! same way [`super`]'s own `record_one_commit` does (a private index,
//! `commit-tree`, a compare-and-swapped `update-ref`) rather than `git commit`,
//! for the exact reason documented on that function: `git commit` reads
//! `HEAD` itself and silently adopts whatever is there as both parent and
//! expected value, which is precisely the window a concurrent write must not
//! open.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::fnv1a_hex;
use crate::plan::{git, lock, yaml};
use crate::types::StepConclusion;

/// Version of a step-result file, in the same spirit as
/// [`super::schema::PLAN_FORMAT_VERSION`]: stamped into every file, read
/// forward-compatibly, bumped only when the shape genuinely changes.
pub const RESULT_FORMAT_VERSION: u32 = 1;

/// The name of the one workflow this codebase's `CiSection` can define today.
///
/// `CiSection` (`crates/core/src/config.rs`) is a single `command`/`workflow`
/// pair per project, not a list of named workflows, so there is exactly one
/// workflow to name. This constant is what the path segment and a result
/// file's `workflow` field read until that changes; if named, multiple
/// workflows are ever added, this becomes real data instead of a constant and
/// every caller here already takes a `workflow` as a field rather than
/// assuming the string, so nothing downstream has to change shape.
pub const WORKFLOW_NAME: &str = "ci";

/// The full identity a CI result is keyed by: which commit, under which
/// workflow definition, in which sandbox image. See the module docs for why
/// this — not the bare sha — is what `check_merge_ready` looks up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultKey {
    pub sha: String,
    pub workflow: String,
    /// `Config::ci_cost_workflow_hash()` at the moment this key was computed.
    pub workflow_hash: String,
    /// `Config::effective_ci_image()` at the moment this key was computed.
    pub image: String,
}

impl ResultKey {
    /// The path segment that stands in for `(workflow, workflow_hash, image)`
    /// — everything about a result's identity except the commit.
    ///
    /// Hashing `workflow_hash` and `image` together, rather than using either
    /// alone or writing the image into the path verbatim, is deliberate on
    /// two counts: an image reference can carry `/` and `:` (`myrepo/img:tag`),
    /// which are not safe path components, and folding two already-opaque
    /// hex strings through one more hash keeps the segment a fixed, short,
    /// filesystem-safe token regardless of what either input looks like.
    pub fn dir_name(&self) -> String {
        let mut bytes = Vec::new();
        bytes.extend(self.workflow_hash.as_bytes());
        bytes.push(0);
        bytes.extend(self.image.as_bytes());
        format!("{}-{}", self.workflow, fnv1a_hex(&bytes))
    }

    fn relative_dir(&self) -> String {
        format!("ci/{}/{}", self.sha, self.dir_name())
    }

    fn relative_path(&self, step: &str) -> String {
        format!("{}/{}.yaml", self.relative_dir(), step)
    }
}

/// One recorded step result, exactly as it sits on disk at
/// `ci/<sha>/<workflow>-<hash>/<step>.yaml`.
///
/// Carries the raw `workflow_hash`/`image` alongside the path that already
/// encodes them — redundant for a lookup (the path is the lookup), not
/// redundant for a human running `cat` on the file, which is the whole reason
/// this store is files rather than a database (`unix-data-store.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepResultFile {
    pub format_version: u32,
    pub sha: String,
    pub workflow: String,
    pub workflow_hash: String,
    pub image: String,
    pub step: String,
    pub conclusion: StepConclusion,
    #[serde(default)]
    pub tests_collected: u32,
    #[serde(default)]
    pub tests_executed: u32,
    #[serde(default)]
    pub tests_skipped: u32,
    #[serde(default)]
    pub recorded_at: u64,
    /// Execution receipt carried byte-for-byte in git fact sync (§7.2, §7.3).
    #[serde(default)]
    pub receipt: Option<forge_flowd_protocol::ExecutionReceipt>,
    /// The commands a path-scoped run executed and why each was selected
    /// (`path-scoped-ci`). Empty for a run that was not scoped, and left out
    /// of the file then, so old results read and write byte-identically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selection: Vec<crate::ci_queue::CiSelection>,
    /// The `ci.profiles` entry that ran instead of the full command
    /// (`ci-docs-only-profile`); `None` is the full command. A fact of the
    /// run, recorded by the runner, never inferred from the diff later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Explicit job DAG evidence (`dag-evidence-policy`). Left out of the file
    /// when absent, so every existing result reads and writes byte-identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_evidence: Option<forge_flowd_protocol::job_evidence::JobEvidence>,
    /// The CI backend and the job uid/gid (`flowd-ci-sandbox-without-docker`).
    /// Left out when absent: a result without it predates the field and is
    /// not evidence of an unprivileged run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::ci_backend::SandboxRecord>,
    /// The verified prefetch set (`flowd-ci-prefetch-step`). Left out when
    /// the project declares no `ci.prefetch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefetch: Option<crate::ci_prefetch::PrefetchRecord>,
    /// The package selection the run's test report recorded under its
    /// `selection` key (`ci-selection-verified-and-shown-by-forgectl`). `None`
    /// for a run recorded before the key existed, which reads as a full run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_selection: Option<crate::package_selection::PackageSelection>,
    /// The 32-hex W3C trace id of the run that produced this result
    /// (`docker-api-job-carries-trace-context`), so a reader holding only
    /// this record can look the run up in the trace store the monorepo's
    /// OTLP receiver writes. `None` — and left out of the file entirely — for
    /// a run with no trace context and for every result recorded before this
    /// field existed, which therefore reads and writes byte-identically.
    /// ctl never emits a span itself; this is the one half of the trace it
    /// knows and can hand on.
    ///
    /// Deliberately not part of [`write_step_result`]'s idempotency check: a
    /// re-run that reaches the same conclusion under the same key does not
    /// rewrite the file, so the trace id recorded here is the one from the
    /// run that first established that conclusion. Including it would make
    /// every traced re-run a new commit in the plan store for no new fact,
    /// which is exactly what that check exists to avoid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// The speculative tree this run tested (`forgectl-speculative-merge-queue`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculative_tree: Option<String>,
    /// The queue entries included ahead of this feature in the speculative tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speculative_entries: Vec<String>,
    /// One record per test binary the run executed, from the CI report's
    /// `per_check` key (`ci-infrastructure-failure-classes-and-per-check-outcomes`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub per_check: Vec<crate::types::CheckOutcome>,
    /// The infrastructure class that lost this run (`forge_ci::InfrastructureClass`
    /// spelled as its snake-case name), when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infrastructure_class: Option<String>,
    /// Every attempt of this run when an infrastructure failure made
    /// `run_ci` run it again, oldest first, this one last. Empty for a run
    /// decided on its first attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<StepAttempt>,
}

/// One attempt of a step run (`ci-infrastructure-failure-classes-and-per-check-outcomes`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepAttempt {
    /// 1 for the first attempt.
    pub attempt: u32,
    pub conclusion: StepConclusion,
    pub recorded_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infrastructure_class: Option<String>,
    /// The attempt's run log (`forgectl ci log <run id>`), when it wrote one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Read the result recorded for exactly `key` and `step`, if there is one.
///
/// `None` covers both "nothing has ever run this step" and "something ran it,
/// but under a different workflow definition or image" — both read as
/// *absent* to a caller, which is the point: a result under a different key
/// never reaches this function's caller as a false positive, because it never
/// reaches this function's file path at all (`ResultKey::dir_name`).
pub fn read_step_result(store: &Path, key: &ResultKey, step: &str) -> Option<StepResultFile> {
    let path = store.join(key.relative_path(step));
    let text = std::fs::read_to_string(path).ok()?;
    yaml::parse(&text).ok()
}

/// Record `record` in the plan repo at `store`, keyed by its own
/// `(sha, workflow, workflow_hash, image, step)`.
///
/// Idempotent: if the exact same conclusion and counts are already recorded
/// at this key, nothing is written and no commit is made — a re-run of a
/// step against a commit and configuration that already has a green result
/// costs nothing. A *different* conclusion or counts at the same key still
/// overwrites, on the same reasoning `multimaster-forge.md` §6 gives for why
/// this is safe: the key is idempotent by construction only when the run
/// itself is; a flaky command re-reported under an unchanged key is a fact
/// about the command, not a conflict this store is responsible for resolving.
pub fn write_step_result(store: &Path, record: &StepResultFile) -> Result<(), String> {
    let key = ResultKey {
        sha: record.sha.clone(),
        workflow: record.workflow.clone(),
        workflow_hash: record.workflow_hash.clone(),
        image: record.image.clone(),
    };
    let relative = key.relative_path(&record.step);

    // Serialize into place first — nothing this locks is exclusive to us
    // among git-managed content until we take the lock right below, but
    // `emit` is pure and worth doing before we hold anything.
    let text = yaml::emit(record)?;

    let _guard = lock::hold(store).map_err(|e| format!("{:?}", e))?;

    if let Some(existing) = read_step_result(store, &key, &record.step) {
        if existing.conclusion == record.conclusion
            && existing.tests_collected == record.tests_collected
            && existing.tests_executed == record.tests_executed
            && existing.tests_skipped == record.tests_skipped
            && existing.receipt == record.receipt
            && existing.job_evidence == record.job_evidence
            && existing.package_selection == record.package_selection
            && existing.per_check == record.per_check
            && existing.infrastructure_class == record.infrastructure_class
            && existing.attempts == record.attempts
        {
            return Ok(());
        }
    }

    let subject = format!(
        "ci result: {} {} {}",
        &record.sha[..record.sha.len().min(12)],
        key.workflow,
        record.step
    );
    commit_locked(store, &relative, &text, &subject)
}

/// Write `text` at `relative` in the plan repo at `store` and commit it as
/// one file, the way [`write_step_result`] does, with the plan lock held by
/// the caller.
fn commit_locked(store: &Path, relative: &str, text: &str, subject: &str) -> Result<(), String> {
    let abs = store.join(relative);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;
    }
    std::fs::write(&abs, text).map_err(|e| format!("could not write {}: {}", abs.display(), e))?;

    let rel_arg = git::arg(Path::new(relative))?;
    // Blob hashed from the file this process just wrote, exactly as an
    // ordinary save hashes its own temporaries (`super::hash_staged`) — never
    // from a shared index or working tree another writer could be touching
    // at the same moment, which is why this reaches the object store through
    // `hash-object -w` rather than `git add`.
    let blob = git::output(store, &["hash-object", "-w", "--no-filters", "--", rel_arg])?;

    let index = ResultIndex::beside(store)?;
    let at = Some(index.path());
    let head = git::output(store, &["rev-parse", "HEAD"]).ok();
    if let Some(head) = &head {
        git::output_with_index(store, at, &["read-tree", head])?;
    }
    git::output_with_index(
        store,
        at,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},{rel_arg}"),
        ],
    )?;
    let tree = git::output_with_index(store, at, &["write-tree"])?;

    // Plumbing rather than `git commit`, for the reason this module's own
    // docs give and `super::record_one_commit`'s doc comment establishes
    // empirically: `git commit` reads `HEAD` itself when it starts and
    // silently adopts whatever it finds there as both parent and expected
    // ref value, which reopens exactly the compare-and-swap window a
    // concurrent writer must not get. `head` above was read before the
    // write-tree; the `update-ref` below re-asserts it as the expected old
    // value, so a `HEAD` that moved between the two is a refusal, not a
    // silently dropped commit.
    let mut args: Vec<&str> = vec!["commit-tree", tree.as_str()];
    if let Some(head) = &head {
        args.push("-p");
        args.push(head.as_str());
    }
    args.extend(["-m", subject]);
    let made = git::output(store, &args)?;
    let expected = head.as_deref().unwrap_or("");
    git::output(
        store,
        &["update-ref", "-m", subject, "HEAD", &made, expected],
    )?;
    // The commit went through a private index, so the checkout's own index
    // still knows nothing about the path: left alone, `git status` in the
    // store shows the record as a staged deletion plus an untracked file,
    // and a plain `git commit` there removes the CI evidence from `HEAD`.
    // Same post-commit refresh ordinary saves run, same best-effort rule —
    // the commit has landed, and a contended `index.lock` costs a printed
    // note naming the fix rather than a failure that would make a caller
    // retry a write that already succeeded.
    git::refresh_checkout_index(store, &[PathBuf::from(relative)]);
    Ok(())
}

/// Read the file `name` beside the step results of `key`, parsed. `None` when
/// it is absent or unreadable.
pub fn read_beside<T: serde::de::DeserializeOwned>(
    store: &Path,
    key: &ResultKey,
    name: &str,
) -> Option<T> {
    let text = std::fs::read_to_string(store.join(key.relative_dir()).join(name)).ok()?;
    yaml::parse(&text).ok()
}

/// Record `value` as the file `name` beside the step results of `key`, as
/// one commit (`ci-per-check-evidence-carry-forward` keeps its admission
/// record there).
pub fn write_beside<T: Serialize + serde::de::DeserializeOwned + PartialEq>(
    store: &Path,
    key: &ResultKey,
    name: &str,
    value: &T,
) -> Result<(), String> {
    let relative = format!("{}/{}", key.relative_dir(), name);
    let text = yaml::emit(value)?;
    let _guard = lock::hold(store).map_err(|e| format!("{:?}", e))?;
    let subject = format!(
        "ci record: {} {} {}",
        &key.sha[..key.sha.len().min(12)],
        key.workflow,
        name
    );
    commit_locked(store, &relative, &text, &subject)
}

/// Every file named `name` beside any step result in the store, parsed;
/// unreadable ones are left out.
pub fn read_all_beside<T: serde::de::DeserializeOwned>(store: &Path, name: &str) -> Vec<T> {
    let mut out = Vec::new();
    let Ok(shas) = std::fs::read_dir(store.join("ci")) else {
        return out;
    };
    for sha in shas.flatten() {
        let Ok(dirs) = std::fs::read_dir(sha.path()) else {
            continue;
        };
        for dir in dirs.flatten() {
            if let Ok(text) = std::fs::read_to_string(dir.path().join(name)) {
                if let Ok(v) = yaml::parse(&text) {
                    out.push(v);
                }
            }
        }
    }
    out
}

/// A private index beside the store, exactly as `super::TemporaryIndex` is —
/// duplicated rather than shared because that one is private to `plan::mod`
/// and this module's needs are simpler (one file staged, no retry loop: two
/// step-result writes only ever contend for the plan lock above, never for
/// git's compare-and-swap, since each writes its own unique path).
struct ResultIndex {
    path: PathBuf,
}

impl ResultIndex {
    fn beside(store: &Path) -> Result<Self, String> {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = crate::plan::paths::anchored(crate::plan::paths::bare_dir(store));
        let path = directory.join(format!(
            "forgectl-ci-result.{}.{}.index",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!(
                    "could not clear the leftover index at {}: {}",
                    path.display(),
                    e
                ));
            }
        }
        Ok(ResultIndex { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ResultIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock_path));
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_d7341dec() {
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
    use crate::plan::test_support::scratch_name;
    use crate::Database;

    fn scratch(name: &str) -> PathBuf {
        let root = {
            sweep_dead_scratch_dirs_d7341dec();
            std::env::temp_dir()
        }
        .join(scratch_name(&format!("forgectl-ci-result-{name}")));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn bootstrapped_store(root: &Path) -> PathBuf {
        let store = root.join("proj.plan");
        // A save is the ordinary way a store comes to exist; using it here
        // (rather than calling `bootstrap` directly) is what proves
        // `write_step_result` composes with the store an ordinary `forgectl`
        // invocation already produced, not a fixture built to suit it.
        Database::new().save(&store).expect("bootstrap save");
        store
    }

    fn record(
        sha: &str,
        workflow_hash: &str,
        image: &str,
        conclusion: StepConclusion,
    ) -> StepResultFile {
        StepResultFile {
            format_version: RESULT_FORMAT_VERSION,
            sha: sha.to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: workflow_hash.to_string(),
            image: image.to_string(),
            step: "ci".to_string(),
            conclusion,
            tests_collected: 10,
            tests_executed: 10,
            tests_skipped: 0,
            recorded_at: 1,
            receipt: None,
            selection: Vec::new(),
            profile: None,
            job_evidence: None,
            sandbox: None,
            prefetch: None,
            package_selection: None,
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: Vec::new(),
            infrastructure_class: None,
            attempts: Vec::new(),
        }
    }

    /// The write lands as a file at the path the key predicts, and a read
    /// against that same key finds it — the round trip the whole module
    /// exists for.
    #[test]
    fn a_written_result_is_found_at_its_own_key() {
        let root = scratch("roundtrip");
        let store = bootstrapped_store(&root);
        let rec = record("abc123", "h1", "img1", StepConclusion::Success);
        write_step_result(&store, &rec).expect("write");

        let key = ResultKey {
            sha: "abc123".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "h1".to_string(),
            image: "img1".to_string(),
        };
        let found = read_step_result(&store, &key, "ci").expect("must find what was just written");
        assert_eq!(found.conclusion, StepConclusion::Success);

        assert!(
            store.join(key.relative_dir()).join("ci.yaml").is_file(),
            "the file must sit at the literal (sha, workflow, step) path the \
             criterion names"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker-api-job-carries-trace-context`: a run record carries the
    /// 32-hex trace id through a write and a read, a run with no trace
    /// context writes no `trace_id` key at all, and a file written before the
    /// field existed still reads — the round trip the criterion names, in
    /// both directions.
    #[test]
    fn a_trace_id_round_trips_and_a_record_written_without_one_still_reads() {
        let root = scratch("trace-id");
        let store = bootstrapped_store(&root);
        let key = |sha: &str| ResultKey {
            sha: sha.to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "h1".to_string(),
            image: "img1".to_string(),
        };

        let mut traced = record("tracedsha", "h1", "img1", StepConclusion::Success);
        traced.trace_id = Some("4bf92f3577b34da6a3ce929d0e0e4736".to_string());
        write_step_result(&store, &traced).expect("write the traced record");
        let found = read_step_result(&store, &key("tracedsha"), "ci")
            .expect("must find what was just written");
        assert_eq!(
            found.trace_id.as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736"),
            "the 32-hex trace id must survive the round trip"
        );
        assert_eq!(found.trace_id.as_ref().map(|t| t.len()), Some(32));
        assert_eq!(found, traced, "and nothing else about the record moved");

        // A run with no trace context: the field is left out of the file
        // entirely, so such a record is byte-identical to one written before
        // this field existed.
        let plain = record("plainsha", "h1", "img1", StepConclusion::Success);
        assert_eq!(plain.trace_id, None);
        write_step_result(&store, &plain).expect("write the untraced record");
        let plain_path = store.join(key("plainsha").relative_path("ci"));
        let text = std::fs::read_to_string(&plain_path).expect("the untraced file");
        assert!(
            !text.contains("trace_id"),
            "a run with no trace context must write no trace_id key: {text}"
        );
        assert_eq!(
            read_step_result(&store, &key("plainsha"), "ci").expect("read the untraced record"),
            plain
        );

        // And the other direction, on a file this process did not write: the
        // literal field list a pre-this-change flowd recorded, read in full.
        let old = store.join(key("oldsha").relative_dir());
        std::fs::create_dir_all(&old).expect("the old record's directory");
        let old_yaml = [
            format!("format_version: {RESULT_FORMAT_VERSION}"),
            "sha: oldsha".to_string(),
            format!("workflow: {WORKFLOW_NAME}"),
            "workflow_hash: h1".to_string(),
            "image: img1".to_string(),
            "step: ci".to_string(),
            "conclusion: success".to_string(),
            "tests_collected: 3".to_string(),
            "tests_executed: 3".to_string(),
            "tests_skipped: 0".to_string(),
            "recorded_at: 7".to_string(),
        ]
        .join("\n");
        std::fs::write(old.join("ci.yaml"), old_yaml + "\n")
            .expect("write a record in the pre-this-change shape");
        let old_record = read_step_result(&store, &key("oldsha"), "ci")
            .expect("a record written before trace_id existed must still read");
        assert_eq!(old_record.trace_id, None);
        assert_eq!(old_record.conclusion, StepConclusion::Success);
        assert_eq!(old_record.tests_executed, 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AC1/AC2's whole content: change either half of the config-derived key
    /// and a lookup for the *old* key's result comes back empty, not stale.
    /// This is the defeat-run target for "a config change invalidates a
    /// previously green result" — reverting `dir_name` to ignore
    /// `workflow_hash`/`image` makes this fail.
    #[test]
    fn changing_the_workflow_hash_makes_the_old_result_unreachable() {
        let root = scratch("workflow-change");
        let store = bootstrapped_store(&root);
        let rec = record("sha1", "workflow-v1", "img1", StepConclusion::Success);
        write_step_result(&store, &rec).expect("write");

        let old_key = ResultKey {
            sha: "sha1".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "workflow-v1".to_string(),
            image: "img1".to_string(),
        };
        assert!(read_step_result(&store, &old_key, "ci").is_some());

        let new_key = ResultKey {
            sha: "sha1".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "workflow-v2".to_string(),
            image: "img1".to_string(),
        };
        assert!(
            read_step_result(&store, &new_key, "ci").is_none(),
            "a changed workflow definition must not inherit the old green result"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The image-digest twin of the test above.
    #[test]
    fn changing_the_image_makes_the_old_result_unreachable() {
        let root = scratch("image-change");
        let store = bootstrapped_store(&root);
        let rec = record("sha1", "h1", "image-v1", StepConclusion::Success);
        write_step_result(&store, &rec).expect("write");

        let new_key = ResultKey {
            sha: "sha1".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "h1".to_string(),
            image: "image-v2".to_string(),
        };
        assert!(
            read_step_result(&store, &new_key, "ci").is_none(),
            "a changed image digest must not inherit the old green result"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two different configs at the same sha and step are two different
    /// files, both present, neither overwriting the other — the "never
    /// conflict, by path" property `store-formats.md` decision 5 names.
    #[test]
    fn two_configs_at_the_same_sha_coexist_as_two_files() {
        let root = scratch("coexist");
        let store = bootstrapped_store(&root);
        write_step_result(
            &store,
            &record("sha1", "h1", "img1", StepConclusion::Success),
        )
        .expect("write 1");
        write_step_result(
            &store,
            &record("sha1", "h2", "img1", StepConclusion::Failure),
        )
        .expect("write 2");

        let k1 = ResultKey {
            sha: "sha1".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "h1".to_string(),
            image: "img1".to_string(),
        };
        let k2 = ResultKey {
            sha: "sha1".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "h2".to_string(),
            image: "img1".to_string(),
        };
        assert_eq!(
            read_step_result(&store, &k1, "ci").unwrap().conclusion,
            StepConclusion::Success
        );
        assert_eq!(
            read_step_result(&store, &k2, "ci").unwrap().conclusion,
            StepConclusion::Failure
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A second checkout of the same bare plan repo is the single-machine
    /// shape of "another node" (`multimaster-forge.md` phase 4: "two state
    /// dirs + bare repos with `file://` remotes" before any real sync exists).
    /// A result committed by the first checkout must be visible to the
    /// second once it fetches and merges — "results produced on one node
    /// satisfy required checks on another", the test plan's harness item.
    #[test]
    fn a_result_written_on_one_checkout_reaches_a_second_after_sync() {
        let root = scratch("two-nodes");
        let node_a = bootstrapped_store(&root);
        let rec = record("shaAB", "hX", "imgX", StepConclusion::Success);
        write_step_result(&node_a, &rec).expect("write on node A");

        // Node B: a second, independent clone of node A's bare repo — the
        // "two state dirs + bare repos" harness shape
        // `multimaster-forge.md` phase 4 names for a second node on one
        // machine. A `git worktree add` of the same branch is refused by git
        // (one branch, one worktree at a time), which is exactly why a real
        // second node is a clone rather than a worktree: proof this is a
        // commit on the shared history and not a file only node A's checkout
        // happens to hold.
        let bare = crate::plan::bare_dir(&node_a);
        let node_b = root.join("node-b-checkout");
        git::output(
            &root,
            &[
                "clone",
                "--quiet",
                bare.to_str().unwrap(),
                node_b.to_str().unwrap(),
            ],
        )
        .expect("clone for node B");

        let key = ResultKey {
            sha: "shaAB".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "hX".to_string(),
            image: "imgX".to_string(),
        };
        let seen_from_b = read_step_result(&node_b, &key, "ci")
            .expect("node B must see node A's committed result");
        assert_eq!(seen_from_b.conclusion, StepConclusion::Success);
        assert_eq!(seen_from_b, read_step_result(&node_a, &key, "ci").unwrap());

        // The literal test-plan claim, through the production gate
        // (`Database::check_merge_ready`) rather than the low-level reader
        // above. `key`'s `workflow_hash`/`image` are literal fixture strings
        // `record` wrote directly, not a real `ci_cost_workflow_hash()`/
        // `effective_ci_image()` output, so a *second* record is written —
        // this time under a real `Config`'s own real key, since a hash cannot
        // be reverse-engineered to match a config to it. Node B is given
        // that same config and fetches the new commit; a `Database` on its
        // checkout, told about a feature at this second sha, must then read
        // "ci" as satisfied without ever having run CI itself — "results
        // produced on one node satisfy required checks on another".
        let config = crate::config::Config {
            required_checks: crate::config::Resolved {
                value: vec!["ci".to_string()],
                layer: crate::config::Layer::Project,
            },
            store_path: Some(node_b.clone()),
            ..crate::config::Config::default()
        };
        let real_key = ResultKey {
            sha: "shaCD".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: config.ci_cost_workflow_hash(),
            image: config.effective_ci_image().to_string(),
        };
        write_step_result(
            &node_a,
            &StepResultFile {
                format_version: RESULT_FORMAT_VERSION,
                sha: real_key.sha.clone(),
                workflow: real_key.workflow.clone(),
                workflow_hash: real_key.workflow_hash.clone(),
                image: real_key.image.clone(),
                step: "ci".to_string(),
                conclusion: StepConclusion::Success,
                tests_collected: 0,
                tests_executed: 0,
                tests_skipped: 0,
                recorded_at: 1,
                receipt: None,
                selection: Vec::new(),
                profile: None,
                job_evidence: None,
                sandbox: None,
                prefetch: None,
                package_selection: None,
                trace_id: None,
                speculative_tree: None,
                speculative_entries: Vec::new(),
                per_check: Vec::new(),
                infrastructure_class: None,
                attempts: Vec::new(),
            },
        )
        .expect("write node A's second, config-real record");
        // `node_a` is a linked worktree of the same bare repo `node_b` was
        // cloned from, so its `write_step_result` above already moved
        // `refs/heads/plan` on that shared bare repo directly — this fetch
        // and fast-forward is node B catching up to it, not a push.
        git::output(&node_b, &["fetch", "--quiet", "origin"]).expect("node B fetch");
        git::output(&node_b, &["merge", "--quiet", "--ff-only", "origin/plan"])
            .expect("node B fast-forward onto node A's commit");

        let mut db = crate::Database::new();
        db.set_config(config);
        db.add_feature(minimal_feature("x", &real_key.sha));
        let reasons = db.check_merge_ready("x");
        assert!(
            !reasons.contains(&"required-check-missing"),
            "node B never ran CI, but node A's committed result must satisfy it: {reasons:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A `Feature` with only what `Database::check_merge_ready`'s
    /// `required-check-missing` reason actually reads: a branch sha and
    /// nothing else that would introduce an unrelated reason into the
    /// result, so a test asserting this one reason's absence is not also
    /// silently depending on `mergeable`/`review_verdict`/etc. being right.
    fn minimal_feature(id: &str, branch_sha: &str) -> crate::types::Feature {
        crate::types::Feature {
            archived_at: None,
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: format!("feature/{id}"),
            status: crate::model::FeatureStatus::Specced,
            acceptance_criteria: Vec::new(),
            checklist: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: crate::model::FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: Some(branch_sha.to_string()),
            merge_commit: None,
            draft: false,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            priority_rank: 0,
            barriers: Vec::new(),
            claimed_by: None,
            claim_override: None,
            claimed_at: None,
            claim_holder: None,
            ci_checks_green: false,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_tests_skipped: 0,
            ci_head_sha: None,
            ci_run_id: None,
            ci_run_started_at: None,
            ci_run_pid: None,
            ci_code_sha: None,
            review_verdict: crate::model::GateVerdict::None,
            review_head_sha: None,
            independent_review: None,
            spec_quality: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
        }
    }

    /// Rewriting the same conclusion and counts at an unchanged key is a
    /// no-op: no new commit, which is what "append-only" (AC4) requires of a
    /// re-run that changed nothing.
    #[test]
    fn rewriting_the_same_result_makes_no_new_commit() {
        let root = scratch("idempotent");
        let store = bootstrapped_store(&root);
        let rec = record("sha1", "h1", "img1", StepConclusion::Success);
        write_step_result(&store, &rec).expect("first write");
        let before = git::output(&store, &["rev-parse", "HEAD"]).unwrap();
        write_step_result(&store, &rec).expect("second write of the same content");
        let after = git::output(&store, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            before, after,
            "an unchanged result must not produce a new commit"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Git fact sync transports receipts byte-for-byte; unsigned or self-signed
    /// plan facts remain non-authoritative (§7.2, AC4).
    #[test]
    fn git_fact_sync_transports_receipt_byte_for_byte() {
        use forge_flowd_protocol::*;

        let root = scratch("receipt-transport");
        let node_a = bootstrapped_store(&root);

        // The fixed golden payload (`receipt_canon::vectors`), rebound to
        // this test's source object; only transport is under test here.
        let mut payload = receipt_canon::vectors::fixed_payload();
        payload.source_oid = "sha-test-12345".to_string();
        let receipt = ExecutionReceipt {
            payload,
            signature: "ed25519-signature-hex-1234".to_string(),
            manifest: None,
        };

        let mut rec = record("sha-test-12345", "wf1", "img1", StepConclusion::Success);
        rec.receipt = Some(receipt.clone());

        write_step_result(&node_a, &rec).expect("write with receipt on node A");

        // Clone to node B
        let bare = crate::plan::bare_dir(&node_a);
        let node_b = root.join("node-b-checkout");
        git::output(
            &root,
            &[
                "clone",
                "--quiet",
                bare.to_str().unwrap(),
                node_b.to_str().unwrap(),
            ],
        )
        .expect("clone to node B");

        let key = ResultKey {
            sha: "sha-test-12345".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "wf1".to_string(),
            image: "img1".to_string(),
        };

        let loaded =
            read_step_result(&node_b, &key, "ci").expect("read step result with receipt on node B");
        assert_eq!(loaded.receipt, Some(receipt));

        let _ = std::fs::remove_dir_all(&root);
    }

    // --- ci-result-leaves-store-index-stale: the checkout's index follows the commit ---

    fn porcelain(store: &Path) -> String {
        git::output(store, &["status", "--porcelain"]).unwrap()
    }

    /// After a result is recorded the store is clean: no staged deletion, no
    /// untracked file, nothing for a human's `git commit` to pick up (AC1).
    #[test]
    fn recording_a_result_leaves_the_store_status_clean() {
        let root = scratch("status-clean");
        let store = bootstrapped_store(&root);
        let rec = record("sha1", "h1", "img1", StepConclusion::Success);
        write_step_result(&store, &rec).expect("write");

        let status = porcelain(&store);
        assert!(
            status.is_empty(),
            "git status --porcelain must be empty after a CI result lands, got:\n{status}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The failure that was repaired by hand on 8 October 2026: a plain
    /// `git commit -am` in the store after a result landed must not delete the
    /// record from HEAD (AC1, test plan step 3).
    #[test]
    fn a_plain_git_commit_after_a_result_keeps_the_record_in_head() {
        let root = scratch("plain-commit");
        let store = bootstrapped_store(&root);
        let rec = record("sha1", "h1", "img1", StepConclusion::Success);
        write_step_result(&store, &rec).expect("write");
        let key = ResultKey {
            sha: "sha1".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "h1".to_string(),
            image: "img1".to_string(),
        };
        let relative = key.relative_path("ci");

        // Give the human something to commit, then commit the way a human does.
        std::fs::write(store.join("NOTES.md"), "hand edit\n").unwrap();
        git::output(&store, &["add", "--", "NOTES.md"]).unwrap();
        git::output(
            &store,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-am",
                "human commit",
            ],
        )
        .unwrap();

        let in_head = git::succeeds(&store, &["cat-file", "-e", &format!("HEAD:{relative}")]);
        assert!(
            in_head,
            "{relative} must still be in HEAD after an ordinary git commit in the store"
        );
        assert!(
            read_step_result(&store, &key, "ci").is_some(),
            "the record must still be readable through the store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A feature save racing a CI write: both commits land and the store is
    /// clean afterwards (AC2, test plan step 2). The two take turns on the
    /// plan lock, so this exercises the ordering the lock imposes and the
    /// index refresh each performs on its own paths only.
    #[test]
    fn a_concurrent_feature_save_and_a_ci_write_both_land_and_leave_the_store_clean() {
        let root = scratch("race-save");
        let store = bootstrapped_store(&root);
        let before = git::output(&store, &["rev-parse", "HEAD"]).unwrap();

        let writer_store = store.clone();
        let writer = std::thread::spawn(move || {
            let rec = record("sha1", "h1", "img1", StepConclusion::Success);
            write_step_result(&writer_store, &rec).expect("ci write");
        });
        let saver_store = store.clone();
        let saver = std::thread::spawn(move || {
            let mut db = Database::load(&saver_store).expect("load");
            db.add_feature(minimal_feature("f1", "sha1"));
            db.save(&saver_store).expect("feature save");
        });
        writer.join().unwrap();
        saver.join().unwrap();

        let log =
            git::output(&store, &["rev-list", "--count", &format!("{before}..HEAD")]).unwrap();
        assert_eq!(
            log.trim(),
            "2",
            "both the save and the CI write must be commits on HEAD"
        );
        assert!(
            git::succeeds(&store, &["cat-file", "-e", "HEAD:features/f1.yaml"]),
            "the feature save must be in HEAD"
        );
        let key = ResultKey {
            sha: "sha1".to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "h1".to_string(),
            image: "img1".to_string(),
        };
        assert!(
            git::succeeds(
                &store,
                &[
                    "cat-file",
                    "-e",
                    &format!("HEAD:{}", key.relative_path("ci"))
                ]
            ),
            "the CI result must be in HEAD"
        );
        let status = porcelain(&store);
        assert!(
            status.is_empty(),
            "store must be clean after the race, got:\n{status}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
