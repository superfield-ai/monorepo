//! Shadow predictions from a step's declared inputs, for runs of a registered workflow version.
//!
//! Plan: flowd-reuse-receipt and platform-forge-ci-memory (forge plan §4.6); checklist "Next, in order" item 2.
//! Intent: every step of every run on a hosted forge has a prediction a reader can check: would this step's earlier
//!         result have stood, why, and was that right.
//! Approach: [`crate::check_reuse`] predicts for the operator's pinned gate, whole, on an identical tree. A hosted
//!           project runs registered workflow versions, which that code leaves out, because an operator cannot list
//!           the steps of a file an agent registers. Here the statement comes from the file itself: a step may
//!           declare `inputs:` (`forge_flow::gate::declared_inputs_from_flow_text`). The version is named by the
//!           digest of the file, so a branch cannot change a declaration without registering another version.
//!
//!           For a step that declares inputs, flowd digests the declared paths in the run's commit (path, mode and
//!           blob of each file). The newest earlier run of the same version and environment with that digest is the
//!           source. A reuse is predicted when that run's step passed and its step read record is usable: no gap
//!           but the ambient one, no open outside the declaration, and no open of a file the commit does not hold.
//!           The step still runs. Its real result is written beside the prediction, with what it read. A failure
//!           where a reuse was predicted is a miss. A miss is kept under `reuse-misses/` and stops predictions for
//!           the step until the operator clears it, as in [`crate::check_reuse`].
//!
//!           What this is not: enforcement. `reuse_enforce` signs from `would_reuse` alone, which is never set
//!           here. No approval record names a prediction by declared inputs, and none can turn one on.
//!
//!           What the step read record cannot see is stated by FastEnv (`crates/fastenv/src/forge_ci/step_reads.rs`):
//!           a `stat`, an existence check and a failed lookup open nothing, and neither do the clock and random
//!           numbers. The declaration is the author's statement about those. The shadow comparison tests it.
//! Status: prototype. Ran on the forge demo on 23 December 2026, no test. Off unless a `check_reuse` entry says
//!         `registered_workflows: true`, or `hosted_projects.check_reuse` is set.

use crate::check_reuse::{newest_json, ReuseGrant, ShadowRecord, ShadowStep, SHADOW_SCHEMA};
use crate::execution::AttemptEngine;
use forge_flowd_protocol::forge_host::{
    ApprovalState, InputPrediction, InputSource, SampleState, SeenReads,
};
use forge_flowd_protocol::{
    AttemptRecord, ExecutionManifest, InstallProfile, OperationId, RegisteredProject,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The most shadow records one prediction reads back.
const MAX_SCAN: usize = 2000;
/// The most paths one list in a record names.
const MAX_NAMED: usize = 20;
/// The most opened paths a record keeps.
const MAX_PATHS: usize = 200;
/// The one gap every record has: nobody declares to the runtime that a step needs no clock.
const AMBIENT_GAP: &str = "ambient_input_not_observed";

/// The gap a record has because flowd mounts the project's Git clone read-only into every step, so that the
/// checkout's `.git` link resolves. FastEnv cannot call a mount that is not empty pinned. flowd made that mount and
/// knows what it is, so this one gap does not void a record: a step that uses Git opens the checkout's `.git`
/// first, which the record shows and which is not a file of the commit. A step that reads the clone by its host
/// path, without that open, is not seen. Every record of a run says so under `not_pinned`.
const CLONE_MOUNT_GAP: &str = "outside_source_not_observed";

/// The reason every check of a registered version runs, whatever is predicted for it.
pub(crate) const NOT_THE_PINNED_GATE: &str =
    "a registered workflow version is not the operator's pinned gate, so no reuse of it can be enforced";

/// Where the step runtime leaves what it observed of the last step of an attempt.
pub(crate) fn observed_path(run_root: &Path, execution: &str) -> PathBuf {
    run_root
        .join("step-reads")
        .join(format!("{execution}.json"))
}

/// The file `fastenv exec --read-record` writes (`fastenv.exec-read-record.v1`), as far as flowd reads it.
#[derive(Debug, Deserialize)]
struct Observed {
    schema: String,
    wall_millis: Option<u64>,
    reads: ObservedReads,
}

#[derive(Debug, Deserialize)]
struct ObservedReads {
    paths: Vec<String>,
    gaps: Vec<String>,
    outside: Option<String>,
}

/// One entry of a commit's tree.
struct TreeEntry {
    mode: String,
    oid: String,
    path: String,
}

/// Whether `path` (a file, or a listed folder that ends in a slash) is inside one of the declared inputs.
fn covered(declared: &[String], path: &str) -> bool {
    declared
        .iter()
        .any(|d| d == "./" || d == path || (d.ends_with('/') && path.starts_with(d.as_str())))
}

fn some(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    paths.into_iter().take(MAX_NAMED).collect()
}

impl AttemptEngine {
    fn tree_entries(&self, project_id: &str, oid: &str) -> Option<Vec<TreeEntry>> {
        let clone = self.clone_path(project_id);
        let out = forge_git::run_in(
            "git",
            &[
                "-C",
                clone.to_str()?,
                "ls-tree",
                "-r",
                "-z",
                "--full-tree",
                oid,
            ],
            None,
        );
        if !out.exit_ok {
            return None;
        }
        let mut entries = Vec::new();
        for line in out.stdout.split('\0').filter(|l| !l.is_empty()) {
            let (meta, path) = line.split_once('\t')?;
            let mut parts = meta.split(' ');
            let (mode, _kind, oid) = (parts.next()?, parts.next()?, parts.next()?);
            entries.push(TreeEntry {
                mode: mode.to_string(),
                oid: oid.to_string(),
                path: path.to_string(),
            });
        }
        Some(entries)
    }

    /// The digest of the declared paths in a commit, and the entries it covers.
    fn declared_digest(
        entries: &[TreeEntry],
        declared: &[String],
    ) -> (String, BTreeMap<String, String>) {
        let inside: BTreeMap<String, String> = entries
            .iter()
            .filter(|e| covered(declared, &e.path))
            .map(|e| (e.path.clone(), format!("{} {}", e.mode, e.oid)))
            .collect();
        let mut text = String::from("flowd.declared-inputs.v1\n");
        for (path, what) in &inside {
            text.push_str(&format!("{what}\t{path}\n"));
        }
        (forge_flowd_protocol::jcs::digest(&text), inside)
    }

    /// Everything of a run that is the same for two commits, as one digest, and what of it is named and not pinned.
    /// `Err` holds the inputs flowd cannot state at all, and then nothing is predicted.
    fn environment_of(
        &self,
        project: &RegisteredProject,
        manifest: &ExecutionManifest,
    ) -> Result<(String, Vec<String>), Vec<String>> {
        let mut unknown = Vec::new();
        let mut not_pinned = Vec::new();
        let mut when = |yes: bool, why: &str| {
            if yes {
                unknown.push(format!("unknown input: {why}"));
            }
        };
        when(manifest.build.is_some(), "the image is built per run");
        when(
            manifest.network_rules.iter().any(|n| n != "none"),
            "the steps have a network",
        );
        when(!manifest.environment.is_empty(), "the steps hold secrets");
        when(
            !manifest.mounts.is_empty(),
            "the steps mount a cache that outlives a run",
        );
        when(project.allow_submodules, "the source may name submodules");
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        when(kernel.is_none(), "the kernel release cannot be read");
        let profile = serde_json::to_string(&self.profile_for(&manifest.execution_profile)).ok();
        when(profile.is_none(), "the execution profile cannot be stated");
        let same_for_both = ExecutionManifest {
            source_oid: String::new(),
            candidate: None,
            ..manifest.clone()
        };
        let policy = same_for_both.digest().ok();
        when(policy.is_none(), "the manifest cannot be stated");
        if !unknown.is_empty() {
            return Err(unknown);
        }
        let pinned = project
            .image
            .rsplit_once('@')
            .is_some_and(|(_, d)| forge_flowd_protocol::GateFlowPin::digest_is_sha256(d));
        if !pinned {
            not_pinned.push(format!(
                "the image `{}` is named by a tag: the step read record's `outside` digest holds the layer, and a \
                 miss names a change of it",
                project.image
            ));
        }
        not_pinned.push(
            "the project's Git clone is mounted read-only into every step: the step read record shows an open of \
             the checkout's `.git`, and not a read of the clone by its host path"
                .to_string(),
        );
        if self.build_store.is_some() {
            not_pinned.push(
                "the owner's store of compiled crates may be mounted read-only into every step \
                 (`step_runtime.build_store`): a step reads it through the compiler's wrapper, and the step read \
                 record does not show that. Only a build of trunk fills it"
                    .to_string(),
            );
        }
        let stamp = &self.build_stamp;
        if !(stamp.len() >= 7 && stamp.bytes().all(|b| b.is_ascii_hexdigit())) {
            not_pinned.push(format!("flowd's own build `{stamp}` names no exact commit"));
        }
        let parts = serde_json::json!({
            "schema": "flowd.reuse-environment.v1",
            "manifest": policy,
            "image": project.image,
            "profile": profile,
            "flowd": stamp,
            "kernel": kernel,
            "arch": std::env::consts::ARCH,
        });
        forge_flowd_protocol::jcs::canonicalize_restricted(&parts)
            .map(|text| (forge_flowd_protocol::jcs::digest(&text), not_pinned))
            .map_err(|e| vec![format!("unknown input: {e}")])
    }

    /// The shadow records of `project_id`, newest decision first.
    fn shadow_records(&self, project_id: &str) -> Vec<ShadowRecord> {
        let dir = self.durable.storage_dir().join("reuse-shadow");
        let mut records: Vec<ShadowRecord> = newest_json(&dir)
            .unwrap_or_default()
            .into_iter()
            .take(MAX_SCAN)
            .filter_map(|path| std::fs::read(path).ok())
            .filter_map(|bytes| serde_json::from_slice::<ShadowRecord>(&bytes).ok())
            .filter(|r| r.project_id == project_id)
            .collect();
        records.sort_by_key(|r| std::cmp::Reverse(r.decided_at));
        records
    }

    /// Predict each step of a run of a registered version, before its first step. Every step still runs.
    pub(crate) fn shadow_begin_registered(
        &self,
        project: &RegisteredProject,
        grant: &ReuseGrant,
        record: &AttemptRecord,
    ) {
        let manifest = &record.manifest;
        let now = (self.clock)();
        let declared = self
            .declared_inputs(&project.project_id, &manifest.workflow_version)
            .unwrap_or_default();
        let environment = self.environment_of(project, manifest);
        let entries = self.tree_entries(&project.project_id, &manifest.source_oid);
        let earlier = self.shadow_records(&project.project_id);
        let max_age = grant.max_age_hours * 3600;
        let same_environment = |r: &ShadowRecord| {
            r.execution_id != record.execution_id
                && r.environment.is_some()
                && r.environment.as_ref() == environment.as_ref().ok().map(|(e, _)| e)
        };
        let steps = manifest
            .required_step_ids
            .iter()
            .map(|step| {
                let mut inputs = InputPrediction {
                    declared: declared.get(step).cloned().unwrap_or_default(),
                    prediction: "run".to_string(),
                    ..InputPrediction::default()
                };
                let mut because = Vec::new();
                if inputs.declared.is_empty() {
                    because.push(
                        "the step declares no `inputs:` in its flow file, so nobody said what its result depends on"
                            .to_string(),
                    );
                }
                if let Err(unknown) = &environment {
                    because.extend(unknown.iter().cloned());
                }
                if entries.is_none() {
                    because.push("unknown input: the commit's tree cannot be read".to_string());
                }
                // The operator's list does not apply to a registered version. An open miss does.
                because.extend(
                    self.step_obstacles(grant, step)
                        .into_iter()
                        .filter(|why| why.starts_with("disabled by") || why.starts_with("the misses")),
                );
                if let (true, Some(entries)) = (!inputs.declared.is_empty(), &entries) {
                    let (digest, inside) = Self::declared_digest(entries, &inputs.declared);
                    if inside.is_empty() {
                        because.push("the declared inputs name no file of the commit".to_string());
                    }
                    let of_step = |r: &ShadowRecord| {
                        r.steps
                            .iter()
                            .find(|s| &s.step_id == step)
                            .and_then(|s| s.inputs.clone())
                            .filter(|i| i.outcome.is_some())
                    };
                    let source_of = |r: &ShadowRecord| InputSource {
                        execution_id: r.execution_id,
                        source_oid: r.source_oid.clone(),
                        decided_at: r.decided_at,
                    };
                    let mut runs = earlier
                        .iter()
                        .filter(|r| same_environment(r))
                        .filter_map(|r| of_step(r).map(|i| (r, i)));
                    let same = runs
                        .clone()
                        .find(|(_, i)| i.digest.as_deref() == Some(digest.as_str()));
                    match same {
                        Some((run, was)) if because.is_empty() => {
                            inputs.source = Some(source_of(run));
                            let passed = run
                                .steps
                                .iter()
                                .any(|s| &s.step_id == step && s.passed == Some(true));
                            let reads = was.reads.unwrap_or_default();
                            if !passed {
                                because.push("the newest run of these inputs did not pass".to_string());
                            } else if now.saturating_sub(run.decided_at) > max_age {
                                because.push("the earlier run of these inputs is too old".to_string());
                            } else if !reads.usable {
                                because.push(format!(
                                    "the earlier run's step read record does not bear the declaration out: {}",
                                    reads.unusable_because.join("; ")
                                ));
                            }
                        }
                        Some((run, _)) => inputs.source = Some(source_of(run)),
                        None => match runs.next() {
                            None => because.push(
                                "no earlier run of this step with this workflow version and environment is recorded"
                                    .to_string(),
                            ),
                            Some((run, _)) => {
                                inputs.source = Some(source_of(run));
                                let before = self
                                    .tree_entries(&project.project_id, &run.source_oid)
                                    .map(|e| Self::declared_digest(&e, &inputs.declared).1)
                                    .unwrap_or_default();
                                let names: std::collections::BTreeSet<&String> =
                                    before.keys().chain(inside.keys()).collect();
                                let differs = names
                                    .into_iter()
                                    .filter(|p| before.get(*p) != inside.get(*p))
                                    .cloned();
                                inputs.changed = some(differs);
                                because.push(format!(
                                    "the declared inputs changed since the newest earlier run: {}",
                                    inputs.changed.join(", ")
                                ));
                            }
                        },
                    }
                    inputs.digest = Some(digest);
                }
                if because.is_empty() {
                    inputs.prediction = "reuse".to_string();
                }
                inputs.because = because;
                ShadowStep {
                    step_id: step.clone(),
                    decision: "run".to_string(),
                    because: vec![NOT_THE_PINNED_GATE.to_string()],
                    would_reuse: None,
                    passed: None,
                    miss: false,
                    inputs: Some(inputs),
                }
            })
            .collect();
        let (environment, not_pinned) = match environment {
            Ok((digest, not_pinned)) => (Some(digest), not_pinned),
            Err(_) => (None, Vec::new()),
        };
        self.save_shadow(&ShadowRecord {
            schema: SHADOW_SCHEMA.to_string(),
            mode: "shadow".to_string(),
            execution_id: record.execution_id,
            project_id: project.project_id.clone(),
            source_oid: manifest.source_oid.clone(),
            fingerprint: None,
            decided_at: now,
            steps,
            workflow_version: manifest.workflow_version.clone(),
            environment,
            not_pinned,
        });
    }

    /// What the runtime observed of the step that just ended, taken once. `None` when it records nothing.
    fn take_observed(&self, execution_id: OperationId) -> Option<Observed> {
        let path = observed_path(&self.run_root, &execution_id.to_string());
        let bytes = std::fs::read(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        serde_json::from_slice::<Observed>(&bytes)
            .ok()
            .filter(|o| o.schema == "fastenv.exec-read-record.v1")
    }

    /// Write what a step of a registered version read, how long it ran, and whether its prediction held. Returns
    /// whether this is a miss.
    pub(crate) fn shadow_end_registered(
        &self,
        shadow: &ShadowRecord,
        step: &str,
        passed: bool,
        inputs: &mut InputPrediction,
    ) -> bool {
        let observed = self.take_observed(shadow.execution_id);
        let entries = self.tree_entries(&shadow.project_id, &shadow.source_oid);
        inputs.millis = observed.as_ref().and_then(|o| o.wall_millis);
        inputs.reads = Some(match (&observed, &entries) {
            (None, _) => SeenReads {
                unusable_because: vec![
                    "the step runtime wrote no step read record (flowd's `step_runtime.read_records` is off, or \
                     the runtime is not `fastenv_exec`)"
                        .to_string(),
                ],
                ..SeenReads::default()
            },
            (Some(observed), entries) => {
                let reads = &observed.reads;
                let files: std::collections::BTreeSet<&str> = entries
                    .iter()
                    .flatten()
                    .map(|e| e.path.as_str())
                    .collect();
                let in_commit = |path: &str| match path.strip_suffix('/') {
                    // A listed folder is in the commit when a file of the commit is under it.
                    Some(".") => true,
                    Some(dir) => files.iter().any(|f| f.starts_with(&format!("{dir}/"))),
                    None => files.contains(path),
                };
                let outside: Vec<String> = reads
                    .paths
                    .iter()
                    .filter(|p| !covered(&inputs.declared, p))
                    .cloned()
                    .collect();
                let absent: Vec<String> = reads
                    .paths
                    .iter()
                    .filter(|p| !in_commit(p))
                    .cloned()
                    .collect();
                let mut why = Vec::new();
                // With a known environment the run has no cache mount, no secret and no network. The mounts that
                // are not empty are flowd's own: its read-only clone, and with `step_runtime.build_store` the
                // owner's store of compiled crates, read-only, and the attempt's own store. Both are named under
                // `not_pinned`.
                let known = |g: &&String| {
                    *g == AMBIENT_GAP || (*g == CLONE_MOUNT_GAP && shadow.environment.is_some())
                };
                let gaps: Vec<&String> = reads.gaps.iter().filter(|g| !known(g)).collect();
                if !gaps.is_empty() {
                    let names: Vec<&str> = gaps.iter().map(|g| g.as_str()).collect();
                    why.push(format!("the record has gaps: {}", names.join(", ")));
                }
                if entries.is_none() {
                    why.push("the commit's tree cannot be read".to_string());
                }
                if !outside.is_empty() {
                    why.push(format!(
                        "the step opened {} outside its declared inputs: {}",
                        outside.len(),
                        some(outside.iter().cloned()).join(", ")
                    ));
                }
                if !absent.is_empty() {
                    why.push(format!(
                        "the step opened {} that the commit does not hold: {}",
                        absent.len(),
                        some(absent.iter().cloned()).join(", ")
                    ));
                }
                if reads.outside.is_none() {
                    why.push("the runtime pinned nothing outside the checkout".to_string());
                }
                SeenReads {
                    paths: reads.paths.iter().take(MAX_PATHS).cloned().collect(),
                    path_count: reads.paths.len() as u64,
                    gaps: reads.gaps.clone(),
                    outside_declared: some(outside),
                    not_in_commit: some(absent),
                    outside: reads.outside.clone(),
                    usable: why.is_empty(),
                    unusable_because: why,
                }
            }
        });
        let predicted = inputs.prediction == "reuse";
        inputs.outcome = Some(
            match (predicted, passed) {
                (true, true) => "hit",
                (true, false) => "miss",
                (false, _) => "ran",
            }
            .to_string(),
        );
        if predicted && !passed {
            inputs.miss_cause = self.miss_cause(shadow, step, inputs);
        }
        predicted && !passed
    }

    /// What flowd can say about why a step failed where its declared inputs were the same as in a run that passed.
    fn miss_cause(
        &self,
        shadow: &ShadowRecord,
        step: &str,
        inputs: &InputPrediction,
    ) -> Vec<String> {
        let mut cause = Vec::new();
        let Some(source) = &inputs.source else {
            return cause;
        };
        let reads = inputs.reads.clone().unwrap_or_default();
        let earlier = self
            .shadow_records(&shadow.project_id)
            .into_iter()
            .find(|r| r.execution_id == source.execution_id)
            .and_then(|r| r.steps.into_iter().find(|s| s.step_id == step))
            .and_then(|s| s.inputs)
            .and_then(|i| i.reads);
        if let Some(earlier) = earlier {
            if earlier.outside != reads.outside {
                cause.push(
                    "the runtime's `outside` digest differs from the source run's: the image layer, the command, \
                     a limit or a mount changed"
                        .to_string(),
                );
            }
        }
        let clone = self.clone_path(&shadow.project_id);
        let diff = forge_git::run_in(
            "git",
            &[
                "-C",
                clone.to_str().unwrap_or_default(),
                "diff",
                "--name-only",
                "-z",
                &source.source_oid,
                &shadow.source_oid,
            ],
            None,
        );
        if diff.exit_ok {
            let changed: Vec<String> = diff
                .stdout
                .split('\0')
                .filter(|p| !p.is_empty() && !covered(&inputs.declared, p))
                .map(str::to_string)
                .collect();
            if !changed.is_empty() {
                cause.push(format!(
                    "{} changed outside the declared inputs since the source run: {}. A step sees a file's name, \
                     size and presence without opening it, and the step read record does not show that",
                    changed.len(),
                    some(changed).join(", ")
                ));
            }
        }
        if !reads.outside_declared.is_empty() {
            cause.push(format!(
                "this run opened outside its declared inputs: {}",
                reads.outside_declared.join(", ")
            ));
        }
        if cause.is_empty() {
            cause.push(
                "nothing flowd records differs: the step may depend on the clock, on random numbers or on an \
                 earlier step's output"
                    .to_string(),
            );
        }
        cause
    }

    /// Where a project stands against the rule that turns a reuse on. Read from every shadow record of it.
    pub(crate) fn approval_state(&self, grant: &ReuseGrant, enforced: bool) -> ApprovalState {
        #[derive(Default)]
        struct Step {
            clean_from: Option<u64>,
            last: Option<u64>,
        }
        fn count(
            sample: &mut SampleState,
            steps: &mut BTreeMap<String, Step>,
            step: &str,
            at: u64,
            miss: bool,
            millis: u64,
        ) {
            sample.comparisons += 1;
            sample.first_at = Some(sample.first_at.map_or(at, |f| f.min(at)));
            sample.last_at = Some(sample.last_at.map_or(at, |l| l.max(at)));
            let entry = steps.entry(step.to_string()).or_default();
            if miss {
                sample.misses += 1;
                *entry = Step::default();
            } else {
                sample.hits += 1;
                sample.hit_millis += millis;
                entry.clean_from.get_or_insert(at);
                entry.last = Some(at);
            }
        }
        let clean = |steps: &BTreeMap<String, Step>| {
            let span = |s: &Step| {
                s.last
                    .unwrap_or(0)
                    .saturating_sub(s.clean_from.unwrap_or(0))
            };
            steps.values().map(span).min().unwrap_or(0)
        };
        let (mut counted, mut declared) = (SampleState::default(), SampleState::default());
        let (mut counted_steps, mut declared_steps) = (BTreeMap::new(), BTreeMap::new());
        let mut records = self.shadow_records(&grant.project_id);
        records.reverse();
        let mut registered = false;
        for record in &records {
            registered |= !record.workflow_version.is_empty();
            for step in &record.steps {
                let Some(passed) = step.passed else { continue };
                if step.would_reuse.is_some() {
                    let at = record.decided_at;
                    count(
                        &mut counted,
                        &mut counted_steps,
                        &step.step_id,
                        at,
                        !passed,
                        0,
                    );
                }
                let Some(inputs) = step.inputs.as_ref().filter(|i| i.prediction == "reuse") else {
                    continue;
                };
                let millis = inputs.millis.unwrap_or(0);
                let at = record.decided_at;
                count(
                    &mut declared,
                    &mut declared_steps,
                    &step.step_id,
                    at,
                    !passed,
                    millis,
                );
            }
        }
        counted.clean_secs = clean(&counted_steps);
        declared.clean_secs = clean(&declared_steps);
        let days = |secs: u64| format!("{:.2}", secs as f64 / 86_400.0);
        let mut missing = Vec::new();
        if counted.comparisons == 0 {
            missing.push(
                "a comparison the rule counts: it counts a reuse of the operator's pinned gate, whole, on an \
                 identical tree, from the receipt of a protected install. None was compared yet"
                    .to_string(),
            );
        }
        missing.push(format!(
            "14 days between the first and the last clean comparison of every step: {} days so far for the \
             predictions the rule counts ({} days for the predictions by declared inputs, which it does not count)",
            days(counted.clean_secs),
            days(declared.clean_secs)
        ));
        if counted.misses + declared.misses > 0 {
            missing.push(format!(
                "no miss since the sample began: {} of the counted predictions and {} of those by declared inputs \
                 missed. A cleared miss still counts",
                counted.misses, declared.misses
            ));
        }
        if grant.owner_approval.is_none() {
            missing.push(
                "the owner's approval, written in flowd's policy as `owner_approval` after the owner read the \
                 sample: none exists"
                    .to_string(),
            );
        }
        if self.install_profile != InstallProfile::Protected {
            missing.push(format!(
                "a protected install: this flowd is a `{}` install, and only a protected install signs a reuse",
                self.install_profile.as_str()
            ));
        }
        if registered {
            missing.push(
                "a rule for registered workflow versions: canon lets only the operator's pinned gate be reused, \
                 so no record can approve a prediction by declared inputs today"
                    .to_string(),
            );
        }
        if grant.flake_audits.is_none() {
            missing.push(
                "the list of open flake audits (`flake_audits`): no file is named, so flowd cannot tell that a \
                 step has none"
                    .to_string(),
            );
        }
        ApprovalState {
            enforced,
            counted,
            by_declared_inputs: declared,
            missing,
        }
    }
}
