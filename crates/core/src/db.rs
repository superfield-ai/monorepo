use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use std::time::{SystemTime, UNIX_EPOCH};

use crate::dag;
use crate::model::{FeatureKind, FeatureStatus, GateVerdict};
use crate::types::{
    Budget, Feature, FeedbackOutcome, FlowExecution, FlowStep, FlowVersion, Group, GroupChild,
    HaltReason, HumanFeedback, NewVersionMeta, PromptDelivery, RegisteredFlow, RegisteredVendor,
    SandboxConfig, SelectRecord, Spend, SpinCheckConfig, VendorOutput, VersionOrigin,
    VersionStatus,
};

/// Marks a file as a forge database. Present so a file written before schema
/// versioning is recognised as legacy rather than decoded as garbage.
pub const SCHEMA_MAGIC: &[u8] = b"FORGEDB\0";

/// On-disk schema version. **Increment on every change to a persisted type** —
/// a new field, a changed field type, a renamed variant. Bincode is positional
/// and not self-describing, so a mismatched build does not fail cleanly on its
/// own; this integer is what makes it fail cleanly.
pub const SCHEMA_VERSION: u32 = 11;

/// Identity of a database file at a point in time: (modified, length).
///
/// Cheap to take and enough to notice that someone else rewrote the file. Not a
/// hash — the point is to catch a concurrent writer, not to detect corruption.
type FileStamp = (u128, u64);

fn stamp_of(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((modified, meta.len()))
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Database {
    pub features: HashMap<String, Feature>,
    pub groups: HashMap<String, Group>,
    #[serde(default)]
    pub ci_command: String,
    /// The trunk branch worktree creation, `merge-feature`, and sync target.
    /// Empty means unset — same "empty string means not configured"
    /// convention `ci_command` already uses — and falls back to `"main"` via
    /// `effective_default_branch()`, the historical hardcoded value.
    #[serde(default)]
    pub default_branch: String,
    #[serde(default)]
    pub select_history: Vec<SelectRecord>,
    #[serde(default)]
    pub remediation_attempts: HashMap<String, u32>,
    #[serde(default)]
    pub flows: HashMap<String, RegisteredFlow>,
    #[serde(default)]
    pub flow_executions: HashMap<String, FlowExecution>,
    #[serde(default)]
    pub vendors: HashMap<String, RegisteredVendor>,
    #[serde(default)]
    pub sandbox: SandboxConfig,

    /// What the file looked like when this database was loaded.
    ///
    /// Every save rewrites the whole file, so a process that loaded, worked for
    /// a while, and then saved would silently discard anything another process
    /// wrote in between — and `workctl loop` holds a database open for minutes.
    /// Comparing against this on save turns that lost update into an error.
    #[serde(skip)]
    loaded_stamp: std::cell::Cell<Option<FileStamp>>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Governance/rewrite-target settings for a new flow execution. All optional —
/// `flow_start` is the zero-config default; the CLI's `--budget-*`/
/// `--spin-check-*`/`--apply-to` flags are what actually populate this.
#[derive(Debug, Default, Clone)]
pub struct StartOptions {
    pub budget: Option<Budget>,
    pub spin_check: Option<SpinCheckConfig>,
    pub apply_to: Option<String>,
    pub apply_var: Option<String>,
    pub apply_draft: bool,
}

impl Database {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn effective_default_branch(&self) -> &str {
        if self.default_branch.is_empty() {
            "main"
        } else {
            &self.default_branch
        }
    }

    pub fn add_feature(&mut self, feature: Feature) {
        self.features.insert(feature.id.clone(), feature);
    }

    pub fn get_feature_mut(&mut self, id: &str) -> Option<&mut Feature> {
        self.features.get_mut(id)
    }

    pub fn add_group(&mut self, group: Group) {
        self.groups.insert(group.id.clone(), group);
    }

    pub fn add_group_simple(&mut self, id: &str, name: &str) {
        self.add_group(Group {
            id: id.to_string(),
            name: name.to_string(),
            goal: String::new(),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: crate::types::CompletionRule::AllChildrenDone,
            parallelizable: false,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        });
    }

    pub fn assign_feature(&mut self, feature_id: &str, group_id: &str) -> Result<(), String> {
        if !self.features.contains_key(feature_id) {
            return Err(format!("feature {} not found", feature_id));
        }
        if !self.groups.contains_key(group_id) {
            return Err(format!("group {} not found", group_id));
        }
        let child = GroupChild::Feature(feature_id.to_string());
        if let Some(group) = self.groups.get_mut(group_id) {
            if !group.children.contains(&child) {
                group.children.push(child);
            }
        }
        Ok(())
    }

    pub fn get_group_mut(&mut self, id: &str) -> Option<&mut Group> {
        self.groups.get_mut(id)
    }

    /// Nest `child_id` inside `parent_id`. No cycle rejection here — same
    /// convention as feature dependencies (`has_cycle`/`validate_feature`):
    /// mutation never refuses, `validate_group` is what surfaces a cycle.
    /// The one exception is direct self-containment, rejected inline since
    /// it's a free O(1) check and never a legitimate group shape.
    pub fn add_child_group(&mut self, parent_id: &str, child_id: &str) -> Result<(), String> {
        if parent_id == child_id {
            return Err(format!("group {} cannot contain itself", parent_id));
        }
        if !self.groups.contains_key(parent_id) {
            return Err(format!("group {} not found", parent_id));
        }
        if !self.groups.contains_key(child_id) {
            return Err(format!("group {} not found", child_id));
        }
        let child = GroupChild::Group(child_id.to_string());
        if let Some(parent) = self.groups.get_mut(parent_id) {
            if !parent.children.contains(&child) {
                parent.children.push(child);
            }
        }
        Ok(())
    }

    pub fn remove_child_group(&mut self, parent_id: &str, child_id: &str) {
        if let Some(parent) = self.groups.get_mut(parent_id) {
            parent
                .children
                .retain(|c| c != &GroupChild::Group(child_id.to_string()));
        }
    }

    /// Groups whose `children` list this group's id — the derived
    /// replacement for the old stored `Phase.release_id` pointer.
    pub fn group_parents(&self, group_id: &str) -> Vec<String> {
        let target = GroupChild::Group(group_id.to_string());
        self.groups
            .values()
            .filter(|g| g.children.contains(&target))
            .map(|g| g.id.clone())
            .collect()
    }

    /// Load a database, refusing anything this build cannot read correctly.
    ///
    /// Bincode is not self-describing: handed bytes from a different schema it
    /// will happily decode garbage or fail with something cryptic. The header
    /// makes a mismatch explicit instead of silent.
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let bytes =
            std::fs::read(path).map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        let payload = Self::check_header(&bytes, path)?;
        let db: Self = bincode::deserialize(payload)
            .map_err(|e| format!("failed to decode {}: {}", path.display(), e))?;
        db.loaded_stamp.set(stamp_of(path));
        Ok(db)
    }

    /// Validate the header and return the bincode payload after it.
    fn check_header<'a>(bytes: &'a [u8], path: &Path) -> Result<&'a [u8], String> {
        if !bytes.starts_with(SCHEMA_MAGIC) {
            return Err(format!(
                "{} was written before schema versioning and cannot be read safely. \
                 Its layout is unknown, and bincode would decode it as garbage rather \
                 than fail. Recreate it, or keep an older forgectl to export from.",
                path.display()
            ));
        }
        let start = SCHEMA_MAGIC.len();
        let end = start + 4;
        if bytes.len() < end {
            return Err(format!(
                "{} is truncated: no schema version",
                path.display()
            ));
        }
        let version = u32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]);
        match version.cmp(&SCHEMA_VERSION) {
            std::cmp::Ordering::Equal => Ok(&bytes[end..]),
            std::cmp::Ordering::Greater => Err(format!(
                "{} is schema v{}, but this forgectl only understands v{}. \
                 Upgrade forgectl.",
                path.display(),
                version,
                SCHEMA_VERSION
            )),
            // No migrations exist yet. When one is added, dispatch on `version`
            // here rather than refusing.
            std::cmp::Ordering::Less => Err(format!(
                "{} is schema v{}, but this forgectl expects v{}, and no migration \
                 from v{} exists. Recreate the database, or use a forgectl built \
                 for v{}.",
                path.display(),
                version,
                SCHEMA_VERSION,
                version,
                version
            )),
        }
    }

    /// Write the database out, refusing to clobber a concurrent writer.
    ///
    /// Only checked when this database was actually loaded from the file it is
    /// being written back to: a fresh `Database::new()` has nothing to conflict
    /// with.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(loaded) = self.loaded_stamp.get() {
            if let Some(current) = stamp_of(path) {
                if current != loaded {
                    return Err(format!(
                        "{} changed on disk since it was loaded — another forgectl or \
                         workctl process has written to it. Refusing to save, because \
                         doing so would discard that work. Re-run this command.",
                        path.display()
                    ));
                }
            }
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(".forgectl.db.tmp");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(SCHEMA_MAGIC);
        bytes.extend_from_slice(&SCHEMA_VERSION.to_le_bytes());
        let payload = bincode::serialize(self).map_err(|e| format!("failed to encode: {}", e))?;
        bytes.extend_from_slice(&payload);
        {
            let mut f = std::fs::File::create(&tmp)
                .map_err(|e| format!("failed to create {}: {}", tmp.display(), e))?;
            f.write_all(&bytes)
                .map_err(|e| format!("failed to write {}: {}", tmp.display(), e))?;
            f.sync_all()
                .map_err(|e| format!("failed to sync {}: {}", tmp.display(), e))?;
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            format!(
                "failed to rename {} -> {}: {}",
                tmp.display(),
                path.display(),
                e
            )
        })?;
        // Our own write is not a conflict for the next save.
        self.loaded_stamp.set(stamp_of(path));
        Ok(())
    }

    // --- DAG queries ---

    pub fn group_complete(&self, group_id: &str) -> bool {
        dag::group_complete(&self.features, &self.groups, group_id)
    }

    pub fn group_blocked(&self, group_id: &str) -> Vec<String> {
        dag::group_blocked(&self.features, &self.groups, group_id)
    }

    pub fn has_group_depends_cycle(&self, group_id: &str, dep: &str) -> bool {
        dag::has_group_depends_cycle(&self.groups, group_id, dep)
    }

    pub fn has_group_containment_cycle(&self, group_id: &str, child: &str) -> bool {
        dag::has_group_containment_cycle(&self.groups, group_id, child)
    }

    pub fn validate_group(&self, group_id: &str) -> Vec<String> {
        let mut errs = Vec::new();
        match self.groups.get(group_id) {
            None => {
                errs.push(format!("group '{}' not found", group_id));
            }
            Some(g) => {
                if g.goal.is_empty() {
                    errs.push("missing goal".to_string());
                }
                for dep in &g.depends_on {
                    if !self.groups.contains_key(dep) {
                        errs.push(format!("depends on nonexistent group '{}'", dep));
                    }
                    if self.has_group_depends_cycle(group_id, dep) {
                        errs.push(format!("depends_on '{}' creates a cycle", dep));
                    }
                }
                for child in &g.children {
                    match child {
                        GroupChild::Feature(fid) => {
                            if !self.features.contains_key(fid) {
                                errs.push(format!("references missing feature '{}'", fid));
                            }
                        }
                        GroupChild::Group(gid) => {
                            if !self.groups.contains_key(gid) {
                                errs.push(format!("references missing group '{}'", gid));
                            }
                            if self.has_group_containment_cycle(group_id, gid) {
                                errs.push(format!("contains '{}', which creates a cycle", gid));
                            }
                        }
                    }
                }
            }
        }
        errs
    }

    pub fn feature_deps_closed(&self, feature_id: &str) -> bool {
        self.features.get(feature_id).is_some_and(|f| {
            f.dependencies.iter().all(|dep_id| {
                self.features
                    .get(dep_id)
                    .is_some_and(|d| d.status.is_done())
            })
        })
    }

    pub fn has_cycle(&self, feature_id: &str, dep: &str) -> bool {
        dag::has_cycle(&self.features, feature_id, dep)
    }

    pub fn status_transition_valid(from: FeatureStatus, to: FeatureStatus) -> bool {
        if to == FeatureStatus::Wontfix || to == FeatureStatus::Merged {
            return true;
        }
        to.ordinal() > from.ordinal()
    }

    pub fn ready_features(&self) -> Vec<String> {
        dag::ready_features(&self.features, &self.groups)
    }

    /// `ready_features`, excluding anything currently claimed by someone
    /// other than `caller`. What `show-ready` uses so a feature someone else
    /// currently holds doesn't show as available.
    pub fn ready_features_for(&self, caller: Option<&str>, now: u64) -> Vec<String> {
        dag::ready_features_for(&self.features, &self.groups, caller, now)
    }

    pub fn check_merge_ready(&self, feature_id: &str) -> Vec<&'static str> {
        dag::check_merge_ready(&self.features, feature_id)
    }

    pub fn select_next(&self, caller: Option<&str>, now: u64) -> Option<String> {
        dag::select_next(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
        )
    }

    pub fn select_batch(
        &self,
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
    ) -> Vec<String> {
        dag::select_batch(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
            max_speculative,
        )
    }

    pub fn record_select(&mut self, feature_id: &str) {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.branch_sha.clone())
            .unwrap_or_default();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.select_history.push(SelectRecord {
            feature_id: feature_id.to_string(),
            branch_sha: sha,
            timestamp: ts,
        });
        let max_history = 20;
        if self.select_history.len() > max_history {
            let drain = self.select_history.len() - max_history;
            self.select_history.drain(..drain);
        }
    }

    pub fn is_spinning(&self, feature_id: &str, threshold: usize) -> bool {
        let recent: Vec<&SelectRecord> = self
            .select_history
            .iter()
            .rev()
            .filter(|r| r.feature_id == feature_id)
            .take(threshold)
            .collect();
        if recent.len() < threshold {
            return false;
        }
        let sha = &recent[0].branch_sha;
        recent.iter().all(|r| r.branch_sha == *sha)
    }

    pub fn remediation_attempts(&self, feature_id: &str) -> u32 {
        self.remediation_attempts
            .get(feature_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn record_remediation(&mut self, feature_id: &str) -> u32 {
        let attempts = self
            .remediation_attempts
            .entry(feature_id.to_string())
            .or_insert(0);
        *attempts += 1;
        *attempts
    }

    pub fn clear_remediation(&mut self, feature_id: &str) {
        self.remediation_attempts.remove(feature_id);
    }

    pub fn validate_feature(&self, feature_id: &str) -> Vec<String> {
        let mut errs = Vec::new();
        match self.features.get(feature_id) {
            None => {
                errs.push(format!("feature '{}' not found", feature_id));
            }
            Some(f) => {
                if f.risk == 0 || f.risk > 10 {
                    errs.push(format!("risk {} out of range 1-10", f.risk));
                }
                if f.acceptance_criteria.is_empty() {
                    errs.push("missing acceptance_criteria".to_string());
                }
                if f.test_plan.is_empty() {
                    errs.push("missing test_plan".to_string());
                }
                if f.problem.is_empty() {
                    errs.push("missing problem".to_string());
                }
                if f.branch_name.is_empty() {
                    errs.push("missing branch_name".to_string());
                }
                for dep in &f.dependencies {
                    if !self.features.contains_key(dep) {
                        errs.push(format!("dependency '{}' not found", dep));
                    }
                    if self.has_cycle(feature_id, dep) {
                        errs.push(format!("dependency '{}' creates a cycle", dep));
                    }
                }
                let as_child = GroupChild::Feature(feature_id.to_string());
                if !self.groups.values().any(|g| g.children.contains(&as_child)) {
                    errs.push("not assigned to any group".to_string());
                }
            }
        }
        errs
    }

    pub fn group_position(&self, feature_id: &str) -> Option<String> {
        dag::group_position(&self.features, &self.groups, feature_id)
    }

    pub fn bump_to_soonest(&mut self, feature_id: &str) -> Result<String, String> {
        let target_group = dag::bump_to_soonest(&self.features, &self.groups, feature_id)
            .ok_or_else(|| {
                format!(
                    "{}: no sooner group available (deps not closed or already in earliest)",
                    feature_id
                )
            })?;
        let fid = feature_id.to_string();
        let gid = target_group.clone();
        let child = GroupChild::Feature(fid.clone());
        // Remove from every group that currently holds it
        for group in self.groups.values_mut() {
            group.children.retain(|c| c != &child);
        }
        // Add to target group
        if let Some(group) = self.groups.get_mut(&gid) {
            group.children.push(child);
        }
        Ok(format!("{}: bumped to group {}", fid, gid))
    }

    pub fn bump_now(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get_mut(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        if f.status.is_done() {
            return Err(format!("{}: already done", feature_id));
        }
        f.bumped_now = true;
        Ok(format!("{}: marked for immediate execution", feature_id))
    }

    pub fn clear_bump_now(&mut self, feature_id: &str) {
        if let Some(f) = self.features.get_mut(feature_id) {
            f.bumped_now = false;
        }
    }

    pub fn adhoc_start(&mut self, feature_id: &str, branch_name: &str) -> Result<String, String> {
        if self.features.contains_key(feature_id) {
            return Err(format!("feature {} already exists", feature_id));
        }
        let feature = Feature {
            id: feature_id.to_string(),
            problem: format!("adhoc: {}", feature_id),
            branch_name: branch_name.to_string(),
            status: FeatureStatus::InProgress,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: true,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 3,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: true,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        };
        self.add_feature(feature);
        Ok(format!(
            "adhoc feature {} created (branch: {})",
            feature_id, branch_name
        ))
    }

    pub fn adhoc_integrate(&mut self, feature_id: &str, group_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        if !f.adhoc {
            return Err(format!("{}: not an adhoc feature", feature_id));
        }
        if !self.groups.contains_key(group_id) {
            return Err(format!("group {} not found", group_id));
        }
        // Validate deps
        let deps: Vec<String> = f.dependencies.clone();
        for dep in &deps {
            if !self.features.contains_key(dep) {
                return Err(format!("dependency '{}' not found", dep));
            }
        }
        let fid = feature_id.to_string();
        let gid = group_id.to_string();
        let f = self.features.get_mut(&fid).unwrap();
        f.adhoc = false;
        let child = GroupChild::Feature(fid.clone());
        if let Some(group) = self.groups.get_mut(&gid) {
            if !group.children.contains(&child) {
                group.children.push(child);
            }
        }
        Ok(format!("{}: integrated into group {}", fid, gid))
    }

    // --- Flow control ---

    /// Register a flow, always as a new `Live` version.
    ///
    /// `vendor` is the flow's own default vendor override (used when another
    /// flow nest-runs this one via `@skill:<id>`); `None` means "inherit
    /// whatever vendor the referencing execution is already using".
    pub fn register_flow(
        &mut self,
        id: &str,
        name: &str,
        vendor: Option<String>,
        raw_yaml: &str,
        steps: Vec<FlowStep>,
    ) -> u32 {
        let version = self
            .flow_apply_version(
                id,
                name,
                raw_yaml,
                steps,
                NewVersionMeta {
                    status: VersionStatus::Live,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .expect("registering a flow can never fail the way a rewrite proposal can");
        if let Some(flow) = self.flows.get_mut(id) {
            flow.vendor = vendor;
        }
        version
    }

    /// Store a new version of flow `id`. Only when `status` is `Live` does it
    /// overwrite the flow's denormalized `steps`/`raw_yaml`/`live_version` (and
    /// flip any prior `Live` version to `Superseded`) — a `Pending` draft is
    /// stored but never touches what `flow_start`/`flow_current_prompt`/
    /// `flow_advance` serve. This is the single mechanism behind both
    /// `register_flow` (always Live) and a proposed rewrite (Live by default,
    /// Pending with `--draft`).
    ///
    /// A `Pending` version for an id that doesn't exist yet is rejected — a
    /// rewrite can only revise a flow that's already registered, never invent
    /// one.
    pub fn flow_apply_version(
        &mut self,
        id: &str,
        name: &str,
        raw_yaml: &str,
        steps: Vec<FlowStep>,
        meta: NewVersionMeta,
    ) -> Result<u32, String> {
        let NewVersionMeta {
            status,
            origin,
            note,
        } = meta;
        if status != VersionStatus::Live && !self.flows.contains_key(id) {
            return Err(format!(
                "flow {} not found; a draft can only revise an existing flow",
                id
            ));
        }
        let now = now_secs();
        let flow = self
            .flows
            .entry(id.to_string())
            .or_insert_with(|| RegisteredFlow {
                id: id.to_string(),
                name: name.to_string(),
                steps: Vec::new(),
                description: String::new(),
                tags: Vec::new(),
                vendor: None,
                raw_yaml: String::new(),
                live_version: 0,
                versions: Vec::new(),
                created_at: now,
                updated_at: now,
            });
        let version = flow.versions.iter().map(|v| v.version).max().unwrap_or(0) + 1;
        flow.versions.push(FlowVersion {
            version,
            raw_yaml: raw_yaml.to_string(),
            steps,
            status,
            created_at: now,
            origin,
            note,
        });
        if status == VersionStatus::Live {
            // Reuse flow_set_live's flip-old-Live-to-Superseded-and-refresh
            // logic rather than duplicating it here — it's safe to call even
            // though `version` was just pushed as Live: the flip loop there
            // supersedes every Live version unconditionally (this one
            // included) and then explicitly re-sets the target back to Live,
            // so a target that's already Live is a net no-op.
            self.flow_set_live(id, version)?;
            if let Some(flow) = self.flows.get_mut(id) {
                flow.name = name.to_string();
            }
        }
        Ok(version)
    }

    /// Flip version `version` of flow `id` to `Live`, refreshing the flow's
    /// denormalized fields from it. Shared primitive behind promote/rollback —
    /// they differ only in which source status they accept.
    fn flow_set_live(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get_mut(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version).cloned() else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        for v in flow.versions.iter_mut() {
            if v.status == VersionStatus::Live {
                v.status = VersionStatus::Superseded;
            }
        }
        if let Some(v) = flow.versions.iter_mut().find(|v| v.version == version) {
            v.status = VersionStatus::Live;
        }
        // Name isn't versioned — only content is. Promote/rollback change which
        // version's steps/YAML are served; the flow's display name is unaffected.
        flow.steps = target.steps;
        flow.raw_yaml = target.raw_yaml;
        flow.live_version = version;
        flow.updated_at = now_secs();
        Ok(format!("flow {} version {} is now live", id, version))
    }

    /// Promote a pending draft to live. Rejects anything not currently
    /// `Pending` so an already-live or superseded version can't be
    /// "re-approved" by mistake.
    pub fn flow_promote(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version) else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        if target.status != VersionStatus::Pending {
            return Err(format!(
                "flow {} version {} is not pending (status: {:?})",
                id, version, target.status
            ));
        }
        self.flow_set_live(id, version)
    }

    /// Reactivate a previously-live version. Rejects `Pending` (point at
    /// `flow_promote` instead); rolling back to the version that's already
    /// live is a harmless no-op.
    pub fn flow_rollback(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version) else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        match target.status {
            VersionStatus::Pending => Err(format!(
                "flow {} version {} is pending, not previously live — use `flow approve` instead",
                id, version
            )),
            VersionStatus::Live => Ok(format!("flow {} version {} is already live", id, version)),
            VersionStatus::Superseded => self.flow_set_live(id, version),
        }
    }

    pub fn flow_versions_list(&self, id: &str) -> Option<&[FlowVersion]> {
        self.flows.get(id).map(|f| f.versions.as_slice())
    }

    pub fn flow_start(&mut self, flow_id: &str) -> Result<String, String> {
        self.flow_start_with_options(flow_id, StartOptions::default())
    }

    pub fn flow_start_with_options(
        &mut self,
        flow_id: &str,
        opts: StartOptions,
    ) -> Result<String, String> {
        let flow = self
            .flows
            .get(flow_id)
            .ok_or_else(|| format!("flow {} not found", flow_id))?;
        let start_step = flow
            .steps
            .first()
            .ok_or_else(|| format!("flow {} has no steps", flow_id))?;
        // A millisecond stamp alone collides: starting several executions in the
        // same millisecond — routine when a batch of features begins together —
        // produced one id, so each insert silently overwrote the last. Suffix
        // until the id is free.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let mut exec_id = format!("{}-{}", flow_id, stamp);
        let mut suffix = 1;
        while self.flow_executions.contains_key(&exec_id) {
            exec_id = format!("{}-{}-{}", flow_id, stamp, suffix);
            suffix += 1;
        }
        self.flow_executions.insert(
            exec_id.clone(),
            FlowExecution {
                flow_id: flow_id.to_string(),
                state: crate::types::FlowState {
                    current_step: start_step.id.clone(),
                    variables: HashMap::new(),
                    executed: Vec::new(),
                    done: false,
                },
                feedback: None,
                budget: opts.budget,
                spend: Spend::default(),
                spin_check: opts.spin_check,
                halted: None,
                apply_to: opts.apply_to,
                apply_var: opts.apply_var,
                apply_draft: opts.apply_draft,
            },
        );
        Ok(exec_id)
    }

    /// Record (overwriting any prior verdict) whether a human judges this
    /// execution to have succeeded. Deliberately not gated on `state.done` — a
    /// human watching the real world can flag a stalled or incomplete run too.
    pub fn flow_record_feedback(
        &mut self,
        exec_id: &str,
        outcome: FeedbackOutcome,
        note: &str,
        recorded_by: Option<&str>,
    ) -> Result<String, String> {
        let exec = self
            .flow_executions
            .get_mut(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        exec.feedback = Some(HumanFeedback {
            outcome,
            note: note.to_string(),
            recorded_at: now_secs(),
            recorded_by: recorded_by.map(|s| s.to_string()),
        });
        Ok(format!("feedback recorded for {}", exec_id))
    }

    /// Executions of `flow_id` that carry feedback, oldest first.
    pub fn flow_feedback_for(&self, flow_id: &str) -> Vec<(&String, &FlowExecution)> {
        let mut v: Vec<(&String, &FlowExecution)> = self
            .flow_executions
            .iter()
            .filter(|(_, e)| e.flow_id == flow_id && e.feedback.is_some())
            .collect();
        v.sort_by_key(|(_, e)| e.feedback.as_ref().map(|f| f.recorded_at).unwrap_or(0));
        v
    }

    /// Whether the root execution's budget (if any) still has headroom.
    /// Nested executions are charged against their root, so this is always
    /// checked against `root_exec_id`, never the (possibly nested) execution
    /// actually about to make a vendor call.
    pub fn flow_check_budget(&self, root_exec_id: &str) -> Result<(), String> {
        let Some(exec) = self.flow_executions.get(root_exec_id) else {
            return Err(format!("execution {} not found", root_exec_id));
        };
        let Some(budget) = exec.budget else {
            return Ok(());
        };
        if let Some(max_tokens) = budget.max_tokens {
            if exec.spend.tokens >= max_tokens {
                return Err(format!(
                    "budget exhausted: {} of {} tokens used",
                    exec.spend.tokens, max_tokens
                ));
            }
        }
        if let Some(max_usd) = budget.max_usd {
            if exec.spend.usd >= max_usd {
                return Err(format!(
                    "budget exhausted: ${:.4} of ${:.4} used",
                    exec.spend.usd, max_usd
                ));
            }
        }
        Ok(())
    }

    pub fn flow_record_spend(&mut self, root_exec_id: &str, delta: Spend) {
        if let Some(exec) = self.flow_executions.get_mut(root_exec_id) {
            exec.spend.tokens += delta.tokens;
            exec.spend.usd += delta.usd;
        }
    }

    pub fn flow_set_halted(&mut self, exec_id: &str, reason: HaltReason) {
        if let Some(exec) = self.flow_executions.get_mut(exec_id) {
            exec.halted = Some(reason);
        }
    }

    pub fn flow_current_prompt(&self, exec_id: &str) -> Result<String, String> {
        let exec = self
            .flow_executions
            .get(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        let flow = self
            .flows
            .get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow
            .steps
            .iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| {
                format!(
                    "step {} not found in flow {}",
                    exec.state.current_step, exec.flow_id
                )
            })?;

        let mut prompt = step.prompt.clone();
        for (name, value) in &exec.state.variables {
            let placeholder = format!("${{{}}}", name);
            prompt = prompt.replace(&placeholder, value);
        }
        Ok(prompt)
    }

    pub fn flow_advance(
        &mut self,
        exec_id: &str,
        response: &str,
    ) -> Result<Option<String>, String> {
        let exec = self
            .flow_executions
            .get_mut(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        if exec.state.done {
            return Err("flow already done".to_string());
        }
        // Without this, a manual `workctl flow advance` bypasses a halt
        // entirely: the automated flow_engine loop checks `halted` before
        // continuing, but nothing stopped a human or script from feeding a
        // response straight into an over-budget or judged-stalled execution.
        if let Some(reason) = &exec.halted {
            return Err(format!("flow halted ({:?}); cannot advance", reason));
        }

        let flow = self
            .flows
            .get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow
            .steps
            .iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| format!("step {} not found", exec.state.current_step))?;

        let parsed: Option<serde_json::Value> = match step.expect {
            crate::types::FlowExpect::Json => Some(
                serde_json::from_str(response).map_err(|e| format!("JSON parse error: {}", e))?,
            ),
            crate::types::FlowExpect::Text => None,
        };

        // Capture output variable
        let mut variables = Vec::new();
        if let Some(ref output_name) = step.output {
            let value = if let Some(ref json) = parsed {
                json.as_str().map(|s| s.to_string()).unwrap_or_else(|| {
                    serde_json::to_string(json).unwrap_or_else(|_| response.to_string())
                })
            } else {
                response.to_string()
            };
            exec.state
                .variables
                .insert(output_name.clone(), value.clone());
            variables.push(crate::types::FlowVariable {
                name: output_name.clone(),
                value,
            });
        }

        // Record execution
        exec.state.executed.push(crate::types::FlowExecutedStep {
            step_id: step.id.clone(),
            response: response.to_string(),
            parsed: parsed.as_ref().map(|v| v.to_string()),
            variables,
        });

        // Route to next step
        let next_id = if let Some(ref json) = parsed {
            crate::dag::evaluate_condition_on(json, &step.branches)
                .or_else(|| step.default.as_ref().cloned())
        } else {
            step.default
                .as_ref()
                .cloned()
                .or_else(|| step.branches.first().map(|b| b.goto.clone()))
        };

        if let Some(next) = next_id {
            if flow.steps.iter().any(|s| s.id == next) {
                exec.state.current_step = next;
                Ok(Some(exec.state.current_step.clone()))
            } else {
                exec.state.done = true;
                Ok(None)
            }
        } else {
            exec.state.done = true;
            Ok(None)
        }
    }

    pub fn flow_list_executions(
        &self,
        flow_id: &str,
    ) -> Vec<(&String, &crate::types::FlowExecution)> {
        self.flow_executions
            .iter()
            .filter(|(_, exec)| exec.flow_id == flow_id)
            .collect()
    }

    pub fn flows_list(&self) -> Vec<&crate::types::RegisteredFlow> {
        self.flows.values().collect()
    }

    pub fn flow_get(&self, flow_id: &str) -> Option<&crate::types::RegisteredFlow> {
        self.flows.get(flow_id)
    }

    /// Registered flow ids referenced via `@skill:<id>` anywhere in `prompt`.
    ///
    /// Pure lookup only — actually running a referenced flow means spawning a
    /// vendor, which is I/O and so lives in `workctl`'s flow_engine, not here
    /// (forge-core stays zero-I/O). This just tells the caller which ids to
    /// resolve.
    ///
    /// Tokenizes the text after each `@skill:` (taking the maximal run of
    /// alphanumeric/`-`/`_` characters as the id) rather than checking
    /// `prompt.contains("@skill:<id>")` per registered id — the substring
    /// form is a real bug for ids sharing a prefix (`review` vs
    /// `review-v2`): `@skill:review-v2` also contains `@skill:review`, so
    /// both would match and the shorter id's output would get spliced into
    /// the middle of the longer id's token.
    pub fn referenced_flow_ids(&self, prompt: &str) -> Vec<String> {
        const PREFIX: &str = "@skill:";
        let mut ids = Vec::new();
        let mut rest = prompt;
        while let Some(pos) = rest.find(PREFIX) {
            let after = &rest[pos + PREFIX.len()..];
            let end = after
                .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(after.len());
            let id = &after[..end];
            if !id.is_empty()
                && self.flows.contains_key(id)
                && !ids.iter().any(|i: &String| i == id)
            {
                ids.push(id.to_string());
            }
            rest = &after[end..];
        }
        ids
    }

    // --- Agent vendors ---

    pub fn vendor_register(
        &mut self,
        id: &str,
        binary: &str,
        args: Vec<String>,
        prompt_delivery: PromptDelivery,
        output: VendorOutput,
        error_field: Option<String>,
    ) -> Result<String, String> {
        if self.vendors.contains_key(id) {
            return Err(format!("vendor {} already exists", id));
        }
        if prompt_delivery == PromptDelivery::Arg && !args.iter().any(|a| a.contains("{prompt}")) {
            return Err(
                "arg delivery needs a {prompt} placeholder in --args (or use --prompt-via stdin)"
                    .to_string(),
            );
        }
        let now = now_secs();
        self.vendors.insert(
            id.to_string(),
            RegisteredVendor {
                id: id.to_string(),
                binary: binary.to_string(),
                args,
                prompt_delivery,
                output,
                error_field,
                usage_tokens_field: None,
                usage_cost_field: None,
                created_at: now,
                updated_at: now,
            },
        );
        Ok(format!("vendor {} registered", id))
    }

    /// Set which top-level JSON fields (if any) report token/cost usage, so
    /// `flow_check_budget`/`flow_record_spend` can track spend for this
    /// vendor. Separate from `vendor_register` so existing registrations
    /// (including every built-in preset) don't need to change shape.
    pub fn vendor_set_usage_fields(
        &mut self,
        id: &str,
        tokens_field: Option<String>,
        cost_field: Option<String>,
    ) -> Result<String, String> {
        let vendor = self
            .vendors
            .get_mut(id)
            .ok_or_else(|| format!("vendor {} not found", id))?;
        vendor.usage_tokens_field = tokens_field;
        vendor.usage_cost_field = cost_field;
        vendor.updated_at = now_secs();
        Ok(format!("vendor {} usage fields updated", id))
    }

    pub fn vendor_get(&self, id: &str) -> Option<&RegisteredVendor> {
        self.vendors.get(id)
    }

    pub fn vendor_list(&self) -> Vec<&RegisteredVendor> {
        let mut v: Vec<&RegisteredVendor> = self.vendors.values().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    pub fn vendor_delete(&mut self, id: &str) -> Result<String, String> {
        if self.vendors.remove(id).is_some() {
            Ok(format!("vendor {} deleted", id))
        } else {
            Err(format!("vendor {} not found", id))
        }
    }

    // --- Audit (pure, no I/O) ---

    pub fn audit_features_pure(&self) -> Vec<String> {
        dag::audit_features(&self.features, &self.groups)
    }

    pub fn audit_groups(&self) -> Vec<String> {
        dag::audit_groups(&self.features, &self.groups)
    }

    pub fn audit_gates(&self) -> Vec<String> {
        dag::audit_gates(&self.features)
    }

    // --- Sync methods (I/O — will move to workflow) ---

    pub fn sync_branch(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        let branch = f.branch_name.clone();

        let r = crate::git_cmd("git", &["rev-parse", "--verify", &branch]);
        if !r.exit_ok {
            return Ok(format!(
                "{}: branch '{}' does not exist",
                feature_id, branch
            ));
        }

        let sha = crate::git_head_sha(&branch).ok_or("failed to get HEAD SHA")?;
        let merged = crate::git_is_ancestor(&branch, "main");
        let ahead = crate::git_branch_ahead(&branch, "main");
        let mergeable = if merged {
            true
        } else {
            crate::git_merge_dry_run(&branch)
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.branch_sha = Some(sha.clone());
        f.draft = ahead > 0 && !merged;
        f.mergeable = mergeable;

        Ok(format!(
            "{}: branch='{}' sha={} merged={} ahead={} mergeable={}",
            feature_id,
            branch,
            &sha[..8],
            merged,
            ahead,
            mergeable
        ))
    }

    pub fn run_ci(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        let branch = f.branch_name.clone();

        let r = crate::git_cmd("git", &["rev-parse", "--verify", &branch]);
        if !r.exit_ok {
            return Ok(format!(
                "{}: branch '{}' does not exist",
                feature_id, branch
            ));
        }

        let r = crate::git_cmd("git", &["checkout", &branch]);
        if !r.exit_ok {
            return Err(format!("failed to checkout {}: {}", branch, r.stderr));
        }

        let ci = crate::run_ci_suite();

        let r = crate::git_cmd("git", &["checkout", "main"]);
        if !r.exit_ok {
            eprintln!("warning: failed to checkout main: {}", r.stderr);
        }

        let f = self.features.get_mut(feature_id).unwrap();
        f.ci_checks_green = ci.green;
        f.ci_tests_collected = ci.tests_collected;
        f.ci_tests_executed = ci.tests_executed;

        Ok(format!(
            "{}: green={} collected={} executed={}",
            feature_id, ci.green, ci.tests_collected, ci.tests_executed
        ))
    }

    pub fn sync_review(&mut self, feature_id: &str) -> Result<String, String> {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.branch_sha.clone())
            .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

        let f = self.features.get(feature_id).unwrap();
        let tests_ok = f.ci_tests_executed > 0 || f.status == FeatureStatus::Proposed;
        let coverage_ok = if f.ci_tests_collected > 0 {
            f.ci_tests_executed as f64 / f.ci_tests_collected as f64 >= 0.8
        } else {
            true
        };

        let verdict = if tests_ok && coverage_ok {
            GateVerdict::Pass
        } else if tests_ok {
            GateVerdict::Advisory
        } else {
            GateVerdict::Fail
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.review_verdict = verdict;
        f.review_head_sha = Some(sha.clone());

        Ok(format!(
            "{}: review={} sha={}",
            feature_id,
            verdict,
            &sha[..8]
        ))
    }

    pub fn sync_all_feature(&mut self, feature_id: &str) -> Vec<String> {
        let mut msgs = Vec::new();
        if let Ok(m) = self.sync_branch(feature_id) {
            msgs.push(m);
        }
        if let Ok(m) = self.sync_review(feature_id) {
            msgs.push(m);
        }
        msgs
    }
}

// --- Thin git/CI wrappers used by sync methods ---
// These will move to ps-git and ps-ci crates later.

pub(crate) struct CmdResult {
    pub exit_ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn git_cmd(cmd: &str, args: &[&str]) -> CmdResult {
    let output = std::process::Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run {} {}: {}", cmd, args.join(" "), e));
    match output {
        Ok(o) => CmdResult {
            exit_ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).to_string(),
            stderr: String::from_utf8_lossy(&o.stderr).to_string(),
        },
        Err(e) => CmdResult {
            exit_ok: false,
            stdout: String::new(),
            stderr: e,
        },
    }
}

pub(crate) fn git_head_sha(branch: &str) -> Option<String> {
    let r = git_cmd("git", &["rev-parse", branch]);
    if r.exit_ok {
        Some(r.stdout.trim().to_string())
    } else {
        None
    }
}

pub(crate) fn git_is_ancestor(branch: &str, base: &str) -> bool {
    git_cmd("git", &["merge-base", "--is-ancestor", branch, base]).exit_ok
}

pub(crate) fn git_branch_ahead(branch: &str, base: &str) -> u32 {
    let r = git_cmd(
        "git",
        &["rev-list", "--count", &format!("{}..{}", base, branch)],
    );
    if r.exit_ok {
        r.stdout.trim().parse().unwrap_or(0)
    } else {
        0
    }
}

pub(crate) fn git_merge_dry_run(branch: &str) -> bool {
    let r = git_cmd("git", &["merge-tree", "HEAD", branch]);
    r.exit_ok && !r.stdout.contains("CONFLICT")
}

pub(crate) fn run_ci_suite() -> CiResult {
    let check = git_cmd("cargo", &["check"]);
    let tests_collected = if check.exit_ok {
        let test_r = git_cmd("cargo", &["test", "--", "--list"]);
        if test_r.exit_ok {
            test_r
                .stdout
                .lines()
                .filter(|l| l.contains("test result:"))
                .filter_map(|l| {
                    l.split_whitespace()
                        .find(|w| w.chars().all(|c| c.is_ascii_digit()))
                })
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        } else {
            0
        }
    } else {
        0
    };

    let test_r = git_cmd("cargo", &["test"]);
    let tests_executed: u32 = if test_r.exit_ok {
        test_r
            .stdout
            .lines()
            .filter(|l| l.contains("test result:"))
            .filter_map(|l| {
                l.split_whitespace()
                    .find(|w| w.chars().all(|c| c.is_ascii_digit()))
            })
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    } else {
        0
    };

    let clippy = git_cmd("cargo", &["clippy"]);
    let fmt = git_cmd("cargo", &["fmt", "--", "--check"]);

    CiResult {
        green: check.exit_ok && clippy.exit_ok && fmt.exit_ok && test_r.exit_ok,
        tests_collected,
        tests_executed,
    }
}

pub(crate) struct CiResult {
    pub green: bool,
    pub tests_collected: u32,
    pub tests_executed: u32,
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FeatureKind;

    fn make_feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(),
            problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()],
            test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    fn make_group(id: &str) -> Group {
        Group {
            id: id.to_string(),
            name: format!("Group {}", id),
            goal: format!("goal {}", id),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: crate::types::CompletionRule::AllChildrenDone,
            parallelizable: true,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        }
    }

    fn make_mergeable_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.branch_behind = false;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        f
    }

    // --- Status lifecycle ---

    #[test]
    fn is_done_only_for_merged_and_wontfix() {
        assert!(!FeatureStatus::Proposed.is_done());
        assert!(!FeatureStatus::Specced.is_done());
        assert!(!FeatureStatus::InProgress.is_done());
        assert!(!FeatureStatus::Coded.is_done());
        assert!(!FeatureStatus::Qa.is_done());
        assert!(FeatureStatus::Merged.is_done());
        assert!(FeatureStatus::Wontfix.is_done());
    }

    #[test]
    fn status_parse_roundtrip() {
        for s in &[
            "proposed",
            "specced",
            "wontfix",
            "in-progress",
            "coded",
            "qa",
            "merged",
        ] {
            let parsed: FeatureStatus = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn status_parse_invalid() {
        assert!("bogus".parse::<FeatureStatus>().is_err());
    }

    #[test]
    fn valid_forward_transitions() {
        assert!(Database::status_transition_valid(
            FeatureStatus::Proposed,
            FeatureStatus::Specced
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Specced,
            FeatureStatus::InProgress
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::InProgress,
            FeatureStatus::Coded
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Coded,
            FeatureStatus::Qa
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Merged
        ));
    }

    #[test]
    fn backward_transitions_rejected() {
        assert!(!Database::status_transition_valid(
            FeatureStatus::Merged,
            FeatureStatus::Proposed
        ));
        assert!(!Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Coded
        ));
        assert!(!Database::status_transition_valid(
            FeatureStatus::Coded,
            FeatureStatus::Specced
        ));
    }

    #[test]
    fn wontfix_allowed_from_any() {
        assert!(Database::status_transition_valid(
            FeatureStatus::Proposed,
            FeatureStatus::Wontfix
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Wontfix
        ));
    }

    // --- Feature dependencies ---

    #[test]
    fn feature_deps_closed_no_deps() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.feature_deps_closed("a"));
    }

    #[test]
    fn feature_deps_closed_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_one_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_transitive() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        let mut c = make_feature("c");
        c.dependencies = vec!["b".to_string()];
        db.add_feature(c);
        assert!(!db.feature_deps_closed("c"));
        db.features.get_mut("b").unwrap().status = FeatureStatus::Wontfix;
        assert!(db.feature_deps_closed("c"));
    }

    #[test]
    fn feature_deps_closed_missing_dep() {
        let mut db = Database::new();
        let mut b = make_feature("b");
        b.dependencies = vec!["nonexistent".to_string()];
        db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    // --- Cycle detection ---

    #[test]
    fn no_cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        assert!(!db.has_cycle("a", "b"));
    }

    #[test]
    fn cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.has_cycle("a", "a"));
    }

    #[test]
    fn cycle_indirect() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.dependencies = vec!["b".to_string()];
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["c".to_string()];
        db.add_feature(b);
        db.add_feature(make_feature("c"));
        assert!(db.has_cycle("c", "a"));
    }

    // --- Group completion ---

    #[test]
    fn group_complete_empty() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_one_open() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        db.add_feature(make_feature("b"));
        let mut p = make_group("p1");
        p.children = vec![
            GroupChild::Feature("a".to_string()),
            GroupChild::Feature("b".to_string()),
        ];
        db.add_group(p);
        assert!(!db.group_complete("p1"));
    }

    #[test]
    fn group_complete_wontfix_counts() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Wontfix;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_nonexistent() {
        let db = Database::new();
        assert!(!db.group_complete("nope"));
    }

    // --- Group blocking ---

    #[test]
    fn group_blocked_no_deps() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        assert!(db.group_blocked("p1").is_empty());
    }

    #[test]
    fn group_blocked_dep_not_complete() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.depends_on = vec!["p1".to_string()];
        db.add_group(p2);
        assert_eq!(db.group_blocked("p2"), vec!["p1"]);
    }

    #[test]
    fn group_blocked_dep_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.depends_on = vec!["p1".to_string()];
        db.add_group(p2);
        assert!(db.group_blocked("p2").is_empty());
    }

    #[test]
    fn group_blocked_multiple_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        db.add_feature(make_feature("x"));
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("x".to_string())];
        db.add_group(p2);
        let mut p3 = make_group("p3");
        p3.depends_on = vec!["p1".to_string(), "p2".to_string()];
        db.add_group(p3);
        assert_eq!(db.group_blocked("p3"), vec!["p2"]);
    }

    // --- Ready features ---

    #[test]
    fn ready_features_none_when_deps_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert_eq!(db.ready_features(), vec!["a"]);
    }

    #[test]
    fn ready_features_excludes_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        assert!(db.ready_features().is_empty());
    }

    #[test]
    fn ready_features_respects_phase_blocking() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("x"));
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("x".to_string())];
        db.add_group(p2);
        let mut p1 = make_group("p1");
        p1.depends_on = vec!["p2".to_string()];
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let ready = db.ready_features();
        assert!(!ready.contains(&"a".to_string()));
        assert!(ready.contains(&"x".to_string()));
    }

    #[test]
    fn ready_features_includes_eligible() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let ready = db.ready_features();
        assert!(ready.contains(&"a".to_string()));
        assert!(ready.contains(&"b".to_string()));
    }

    // --- Merge readiness ---

    #[test]
    fn merge_ready_not_found() {
        let db = Database::new();
        assert_eq!(db.check_merge_ready("nope"), vec!["feature-not-found"]);
    }

    #[test]
    fn merge_ready_clean() {
        let mut db = Database::new();
        db.add_feature(make_mergeable_feature("a"));
        assert!(db.check_merge_ready("a").is_empty());
    }

    #[test]
    fn merge_ready_already_done() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.status = FeatureStatus::Merged;
        db.add_feature(f);
        assert_eq!(db.check_merge_ready("a"), vec!["already-done"]);
    }

    #[test]
    fn merge_ready_advisory_ok() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.review_verdict = GateVerdict::Advisory;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(!reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_pr_not_mergeable() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.mergeable = false;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"branch-not-mergeable"));
    }

    #[test]
    fn merge_ready_no_branch_not_mergeable_skipped() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.branch_sha = None;
        f.mergeable = false;
        f.review_head_sha = None;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"no-branch"));
        assert!(!reasons.contains(&"branch-not-mergeable"));
    }

    /// Tests were collected but none ran — a real signal, and a bad one.
    #[test]
    fn merge_ready_tests_collected_but_none_executed_blocks() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.ci_tests_collected = 12;
        f.ci_tests_executed = 0;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    /// No counts at all means *unknown*, not failed. The CI command is an
    /// arbitrary shell command, so nothing populates the counts unless someone
    /// sets them explicitly; treating that as failure blocked every feature.
    #[test]
    fn merge_ready_absent_test_counts_do_not_block() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.ci_tests_collected = 0;
        f.ci_tests_executed = 0;
        db.add_feature(f);
        assert!(!db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    #[test]
    fn merge_ready_no_branch() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.branch_sha = None;
        f.review_head_sha = None;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"no-branch"));
    }

    // --- Persistence ---

    #[test]
    fn persistence_roundtrip() {
        let dir = std::env::temp_dir().join("forgectl-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        let mut db = Database::new();
        let mut f = make_feature("auth");
        f.status = FeatureStatus::Coded;
        f.dependencies = vec!["scout".to_string()];
        f.branch_sha = Some("abc123".to_string());
        f.ci_checks_green = true;
        db.add_feature(f);
        let mut p = make_group("foundation");
        p.children = vec![GroupChild::Feature("auth".to_string())];
        p.depends_on = vec!["setup".to_string()];
        db.add_group(p);
        let mut r = make_group("0.1.0");
        r.children = vec![GroupChild::Group("foundation".to_string())];
        db.add_group(r);
        db.save(&db_path).unwrap();
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.features.len(), 1);
        let lf = &loaded.features["auth"];
        assert_eq!(lf.status, FeatureStatus::Coded);
        assert_eq!(lf.dependencies, vec!["scout"]);
        assert_eq!(lf.branch_sha, Some("abc123".to_string()));
        assert!(lf.ci_checks_green);
        assert_eq!(loaded.groups.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A JSON flow step records its parsed response. Regression test: storing a
    /// `serde_json::Value` there made the whole DB undecodable on the next load,
    /// because bincode cannot deserialize via `deserialize_any`.
    /// Executions started in the same millisecond must not share an id — a
    /// batch of features starting together did exactly that, and each insert
    /// silently overwrote the previous one.
    #[test]
    fn flow_start_gives_every_execution_a_distinct_id() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![crate::types::FlowStep {
                id: "only".to_string(),
                prompt: "go".to_string(),
                expect: crate::types::FlowExpect::Text,
                branches: Vec::new(),
                default: None,
                output: None,
            }],
        );
        let ids: Vec<String> = (0..25).map(|_| db.flow_start("f").unwrap()).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "ids collided: {:?}", ids);
        assert_eq!(db.flow_executions.len(), 25, "every execution must be kept");
    }

    #[test]
    fn persistence_roundtrip_after_json_flow_step() {
        let dir = std::env::temp_dir().join("forgectl-test-json-flow");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");

        let mut db = Database::new();
        db.register_flow(
            "triage",
            "triage",
            None,
            "name: triage\nsteps: []",
            vec![
                crate::types::FlowStep {
                    id: "classify".to_string(),
                    prompt: "Classify.".to_string(),
                    expect: crate::types::FlowExpect::Json,
                    branches: vec![crate::types::FlowBranch {
                        condition: ".novel == true".to_string(),
                        goto: "research".to_string(),
                    }],
                    default: None,
                    output: Some("verdict".to_string()),
                },
                crate::types::FlowStep {
                    id: "research".to_string(),
                    prompt: "Research.".to_string(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                },
            ],
        );
        let exec_id = db.flow_start("triage").unwrap();
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, Some("research".to_string()));

        db.save(&db_path).unwrap();
        let loaded = Database::load(&db_path).unwrap();
        let exec = &loaded.flow_executions[&exec_id];
        assert_eq!(exec.state.current_step, "research");
        assert_eq!(exec.state.executed.len(), 1);
        assert!(exec.state.executed[0]
            .parsed
            .as_ref()
            .unwrap()
            .contains("novel"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // --- Flow versioning, feedback, and budget ---

    fn simple_step(id: &str) -> crate::types::FlowStep {
        crate::types::FlowStep {
            id: id.to_string(),
            prompt: format!("step {}", id),
            expect: crate::types::FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
        }
    }

    #[test]
    fn flow_register_creates_version_one_live() {
        let mut db = Database::new();
        let v = db.register_flow("f", "F", None, "name: F\nsteps: []", vec![simple_step("a")]);
        assert_eq!(v, 1);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.versions.len(), 1);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.raw_yaml, "name: F\nsteps: []");
    }

    #[test]
    fn flow_register_again_supersedes_previous_live() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("f", "F", None, "v2", vec![simple_step("b")]);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 2);
        assert_eq!(flow.raw_yaml, "v2");
        assert_eq!(flow.versions[0].status, VersionStatus::Superseded);
        assert_eq!(flow.versions[1].status, VersionStatus::Live);
    }

    #[test]
    fn flow_apply_version_pending_does_not_change_live_fields() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let pending = db
            .flow_apply_version(
                "f",
                "F",
                "v2-draft",
                vec![simple_step("b")],
                NewVersionMeta {
                    status: VersionStatus::Pending,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .unwrap();
        assert_eq!(pending, 2);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1, "a pending draft must not become live");
        assert_eq!(flow.raw_yaml, "v1");
        let exec_id = db.flow_start("f").unwrap();
        assert_eq!(
            db.flow_current_prompt(&exec_id).unwrap(),
            "step a",
            "flow_start/current_prompt must still serve the live version, not the draft"
        );
    }

    #[test]
    fn flow_apply_version_pending_for_unknown_flow_is_rejected() {
        let mut db = Database::new();
        let err = db
            .flow_apply_version(
                "ghost",
                "F",
                "v1",
                vec![simple_step("a")],
                NewVersionMeta {
                    status: VersionStatus::Pending,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn flow_promote_moves_pending_to_live_and_supersedes_old_live() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();
        db.flow_promote("f", 2).unwrap();
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 2);
        assert_eq!(flow.raw_yaml, "v2-draft");
        assert_eq!(flow.versions[0].status, VersionStatus::Superseded);
        assert_eq!(flow.versions[1].status, VersionStatus::Live);
    }

    #[test]
    fn flow_promote_rejects_non_pending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let err = db.flow_promote("f", 1).unwrap_err();
        assert!(err.contains("not pending"), "got: {}", err);
    }

    #[test]
    fn flow_rollback_reactivates_a_superseded_version() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("f", "F", None, "v2", vec![simple_step("b")]);
        db.flow_rollback("f", 1).unwrap();
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.raw_yaml, "v1");
        let exec_id = db.flow_start("f").unwrap();
        assert_eq!(db.flow_current_prompt(&exec_id).unwrap(), "step a");
    }

    #[test]
    fn flow_rollback_rejects_pending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();
        let err = db.flow_rollback("f", 2).unwrap_err();
        assert!(err.contains("approve"), "got: {}", err);
    }

    #[test]
    fn flow_rollback_to_live_is_a_noop() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let msg = db.flow_rollback("f", 1).unwrap();
        assert!(msg.contains("already live"), "got: {}", msg);
    }

    #[test]
    fn flow_record_feedback_round_trips_through_persistence() {
        let dir = std::env::temp_dir().join("forgectl-test-feedback-roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");

        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_feedback(
            &exec_id,
            FeedbackOutcome::Success,
            "worked great",
            Some("lucas"),
        )
        .unwrap();
        db.save(&db_path).unwrap();

        let loaded = Database::load(&db_path).unwrap();
        let fb = loaded.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Success);
        assert_eq!(fb.note, "worked great");
        assert_eq!(fb.recorded_by.as_deref(), Some("lucas"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flow_record_feedback_overwrites_prior_feedback() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_feedback(&exec_id, FeedbackOutcome::Success, "first", None)
            .unwrap();
        db.flow_record_feedback(&exec_id, FeedbackOutcome::Failure, "actually no", None)
            .unwrap();
        let fb = db.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Failure);
        assert_eq!(fb.note, "actually no");
    }

    #[test]
    fn flow_record_feedback_unknown_execution_errors() {
        let mut db = Database::new();
        let err = db
            .flow_record_feedback("ghost", FeedbackOutcome::Success, "", None)
            .unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn flow_record_feedback_does_not_require_done() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "F",
            None,
            "v1",
            vec![simple_step("a"), simple_step("b")],
        );
        let exec_id = db.flow_start("f").unwrap();
        assert!(!db.flow_executions[&exec_id].state.done);
        assert!(db
            .flow_record_feedback(&exec_id, FeedbackOutcome::Failure, "stalled", None)
            .is_ok());
    }

    #[test]
    fn flow_feedback_for_filters_and_sorts_ascending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("g", "G", None, "v1", vec![simple_step("a")]);
        let e1 = db.flow_start("f").unwrap();
        let e2 = db.flow_start("f").unwrap();
        let e3 = db.flow_start("g").unwrap();
        // Recorded out of order; flow_feedback_for must sort by recorded_at.
        db.flow_executions.get_mut(&e2).unwrap().feedback = Some(HumanFeedback {
            outcome: FeedbackOutcome::Success,
            note: "second".into(),
            recorded_at: 200,
            recorded_by: None,
        });
        db.flow_executions.get_mut(&e1).unwrap().feedback = Some(HumanFeedback {
            outcome: FeedbackOutcome::Success,
            note: "first".into(),
            recorded_at: 100,
            recorded_by: None,
        });
        db.flow_record_feedback(&e3, FeedbackOutcome::Success, "other flow", None)
            .unwrap();

        let fb = db.flow_feedback_for("f");
        assert_eq!(fb.len(), 2);
        assert_eq!(fb[0].1.feedback.as_ref().unwrap().note, "first");
        assert_eq!(fb[1].1.feedback.as_ref().unwrap().note, "second");
    }

    #[test]
    fn flow_check_budget_rejects_once_spend_exceeds_max() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db
            .flow_start_with_options(
                "f",
                StartOptions {
                    budget: Some(Budget {
                        max_tokens: Some(100),
                        max_usd: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(db.flow_check_budget(&exec_id).is_ok());
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 100,
                usd: 0.0,
            },
        );
        let err = db.flow_check_budget(&exec_id).unwrap_err();
        assert!(err.contains("budget exhausted"), "got: {}", err);
    }

    #[test]
    fn flow_record_spend_accumulates() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 10,
                usd: 0.5,
            },
        );
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 5,
                usd: 0.25,
            },
        );
        let exec = &db.flow_executions[&exec_id];
        assert_eq!(exec.spend.tokens, 15);
        assert_eq!(exec.spend.usd, 0.75);
    }

    #[test]
    fn flow_advance_rejects_a_halted_execution() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_set_halted(&exec_id, HaltReason::BudgetExhausted);
        let err = db.flow_advance(&exec_id, "reply").unwrap_err();
        assert!(err.contains("halted"), "got: {}", err);
    }

    #[test]
    fn referenced_flow_ids_does_not_prefix_match_a_shorter_id() {
        let mut db = Database::new();
        db.register_flow("review", "Review", None, "v1", vec![simple_step("a")]);
        db.register_flow("review-v2", "Review v2", None, "v1", vec![simple_step("a")]);

        // Only "review-v2" appears in the prompt; "review" must not be
        // detected too just because "@skill:review" is a substring of
        // "@skill:review-v2".
        let ids = db.referenced_flow_ids("use @skill:review-v2 here");
        assert_eq!(ids, vec!["review-v2".to_string()], "got: {:?}", ids);

        let ids = db.referenced_flow_ids("use @skill:review here");
        assert_eq!(ids, vec!["review".to_string()], "got: {:?}", ids);

        let ids = db.referenced_flow_ids("use both: @skill:review and @skill:review-v2");
        assert_eq!(ids.len(), 2, "got: {:?}", ids);
        assert!(ids.contains(&"review".to_string()));
        assert!(ids.contains(&"review-v2".to_string()));
    }

    #[test]
    fn persistence_roundtrip_with_a_pending_draft_alongside_a_live_version() {
        let dir = std::env::temp_dir().join("forgectl-test-draft-roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");

        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Rewrite {
                    vendor_id: "claude".into(),
                },
                note: Some("try this".into()),
            },
        )
        .unwrap();
        db.save(&db_path).unwrap();

        let loaded = Database::load(&db_path).unwrap();
        let flow = loaded.flow_get("f").unwrap();
        assert_eq!(flow.versions.len(), 2);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.versions[1].status, VersionStatus::Pending);
        assert_eq!(flow.live_version, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // --- Default branch ---

    #[test]
    fn default_branch_falls_back_to_main_when_unset() {
        let db = Database::new();
        assert_eq!(db.default_branch, "");
        assert_eq!(db.effective_default_branch(), "main");
    }

    #[test]
    fn default_branch_override_takes_effect() {
        let mut db = Database::new();
        db.default_branch = "trunk".to_string();
        assert_eq!(db.effective_default_branch(), "trunk");
    }

    #[test]
    fn default_branch_override_survives_persistence() {
        let dir = std::env::temp_dir().join("forgectl-default-branch-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("d.db");
        let mut db = Database::new();
        db.default_branch = "trunk".to_string();
        db.save(&path).unwrap();
        let loaded = Database::load(&path).unwrap();
        assert_eq!(loaded.effective_default_branch(), "trunk");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // --- Schema versioning ---

    #[test]
    fn saved_files_carry_the_magic_and_version() {
        let dir = std::env::temp_dir().join("forgectl-schema-header-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("h.db");
        Database::new().save(&path).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(SCHEMA_MAGIC));
        let v = u32::from_le_bytes(
            bytes[SCHEMA_MAGIC.len()..SCHEMA_MAGIC.len() + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(v, SCHEMA_VERSION);
        // And it still round-trips.
        assert!(Database::load(&path).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file from before versioning has an unknown layout. Bincode would decode
    /// it as garbage rather than fail, so it must be refused by name.
    #[test]
    fn a_legacy_unversioned_file_is_refused_clearly() {
        let dir = std::env::temp_dir().join("forgectl-schema-legacy-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("legacy.db");
        // Exactly what an older build wrote: bare bincode, no header.
        std::fs::write(&path, bincode::serialize(&Database::new()).unwrap()).unwrap();

        let err = Database::load(&path).unwrap_err();
        assert!(err.contains("before schema versioning"), "got: {}", err);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_newer_schema_is_refused_with_an_upgrade_hint() {
        let dir = std::env::temp_dir().join("forgectl-schema-newer-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("newer.db");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(SCHEMA_MAGIC);
        bytes.extend_from_slice(&(SCHEMA_VERSION + 7).to_le_bytes());
        bytes.extend_from_slice(&bincode::serialize(&Database::new()).unwrap());
        std::fs::write(&path, bytes).unwrap();

        let err = Database::load(&path).unwrap_err();
        assert!(err.contains("Upgrade forgectl"), "got: {}", err);
        assert!(
            err.contains(&format!("v{}", SCHEMA_VERSION + 7)),
            "got: {}",
            err
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_older_schema_is_refused_until_a_migration_exists() {
        let dir = std::env::temp_dir().join("forgectl-schema-older-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("older.db");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(SCHEMA_MAGIC);
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&bincode::serialize(&Database::new()).unwrap());
        std::fs::write(&path, bytes).unwrap();

        let err = Database::load(&path).unwrap_err();
        assert!(err.contains("no migration"), "got: {}", err);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_truncated_header_is_reported_rather_than_panicking() {
        let dir = std::env::temp_dir().join("forgectl-schema-trunc-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("trunc.db");
        // Magic present, version cut short.
        let mut bytes = SCHEMA_MAGIC.to_vec();
        bytes.push(1);
        std::fs::write(&path, bytes).unwrap();

        let err = Database::load(&path).unwrap_err();
        assert!(err.contains("truncated"), "got: {}", err);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // --- Concurrent writers ---

    /// Every save rewrites the whole file, so a process that loaded, worked, and
    /// then saved would silently discard whatever another process wrote in
    /// between. `workctl loop` holds a database open for minutes.
    #[test]
    fn saving_over_a_concurrent_write_is_refused() {
        let dir = std::env::temp_dir().join("forgectl-concurrent-write-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.db");

        let mut first = Database::new();
        first.add_feature(make_feature("a"));
        first.save(&path).unwrap();

        // Two processes load the same database.
        let long_running = Database::load(&path).unwrap();
        let mut other = Database::load(&path).unwrap();

        // The second one writes something the user cares about.
        other.get_feature_mut("a").unwrap().status = FeatureStatus::Coded;
        other.save(&path).unwrap();

        // The first must not quietly undo it.
        let err = long_running.save(&path).unwrap_err();
        assert!(err.contains("changed on disk"), "got: {}", err);

        let on_disk = Database::load(&path).unwrap();
        assert_eq!(
            on_disk.features["a"].status,
            FeatureStatus::Coded,
            "the concurrent write must survive"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Saving repeatedly from one process is normal — `run_flow_auto` saves
    /// after every step — and must not trip the check on its own writes.
    #[test]
    fn repeated_saves_from_one_process_are_fine() {
        let dir = std::env::temp_dir().join("forgectl-repeat-save-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.db");

        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.save(&path).unwrap();
        let mut db = Database::load(&path).unwrap();
        for status in [
            FeatureStatus::Specced,
            FeatureStatus::Coded,
            FeatureStatus::Qa,
        ] {
            db.get_feature_mut("a").unwrap().status = status;
            db.save(&path)
                .expect("a process must be able to save its own work repeatedly");
        }
        assert_eq!(
            Database::load(&path).unwrap().features["a"].status,
            FeatureStatus::Qa
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A database that was never loaded has nothing to conflict with.
    #[test]
    fn a_fresh_database_saves_without_a_conflict_check() {
        let dir = std::env::temp_dir().join("forgectl-fresh-save-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.db");
        Database::new()
            .save(&path)
            .expect("a fresh database should save");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persistence_load_missing_file() {
        let db = Database::load(Path::new("/tmp/nonexistent-forgectl-test.db")).unwrap();
        assert!(db.features.is_empty());
    }

    // --- Gate verdict ---

    #[test]
    fn verdict_parse_roundtrip() {
        for s in &["pass", "advisory", "fail", "blocker", "none"] {
            let parsed: GateVerdict = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn verdict_is_acceptable() {
        assert!(GateVerdict::Pass.is_acceptable());
        assert!(GateVerdict::Advisory.is_acceptable());
        assert!(!GateVerdict::Fail.is_acceptable());
        assert!(!GateVerdict::Blocker.is_acceptable());
        assert!(!GateVerdict::None.is_acceptable());
    }

    // --- Feature kind ---

    #[test]
    fn kind_parse_roundtrip() {
        for s in &["feature", "dev-scout", "chore"] {
            let parsed: FeatureKind = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    // --- Full scenario ---

    #[test]
    fn full_scenario_waterfall_ordering() {
        let mut db = Database::new();
        let mut scout = make_feature("scout");
        scout.kind = FeatureKind::DevScout;
        scout.status = FeatureStatus::Merged;
        db.add_feature(scout);
        let mut auth = make_feature("auth");
        auth.dependencies = vec!["scout".to_string()];
        db.add_feature(auth);
        db.add_feature(make_feature("db"));
        let mut api = make_feature("api");
        api.dependencies = vec!["auth".to_string(), "db".to_string()];
        db.add_feature(api);
        let mut p_foundation = make_group("foundation");
        p_foundation.children = vec![GroupChild::Feature("scout".to_string())];
        db.add_group(p_foundation);
        let mut p_core = make_group("core");
        p_core.depends_on = vec!["foundation".to_string()];
        p_core.children = vec![
            GroupChild::Feature("auth".to_string()),
            GroupChild::Feature("db".to_string()),
        ];
        db.add_group(p_core);
        let mut p_api = make_group("api");
        p_api.depends_on = vec!["core".to_string()];
        p_api.children = vec![GroupChild::Feature("api".to_string())];
        db.add_group(p_api);
        assert!(db.group_complete("foundation"));
        assert!(db.group_blocked("core").is_empty());
        assert_eq!(db.group_blocked("api"), vec!["core"]);
        let ready = db.ready_features();
        assert!(ready.contains(&"auth".to_string()));
        assert!(ready.contains(&"db".to_string()));
        assert!(!ready.contains(&"api".to_string()));
        db.features.get_mut("auth").unwrap().status = FeatureStatus::Merged;
        db.features.get_mut("db").unwrap().status = FeatureStatus::Merged;
        assert!(db.group_complete("core"));
        assert!(db.group_blocked("api").is_empty());
        assert!(db.ready_features().contains(&"api".to_string()));
    }

    #[test]
    fn add_duplicate_dep_idempotent() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let b = db.features.get_mut("b").unwrap();
        b.dependencies.push("a".to_string());
        b.dependencies.push("a".to_string());
        db.features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(db.feature_deps_closed("b"));
    }

    // --- Release readiness (now just group_complete, recursively, on a group of groups) ---

    #[test]
    fn group_complete_release_ready_when_all_phases_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        let mut r = make_group("r1");
        r.children = vec![GroupChild::Group("p1".to_string())];
        db.add_group(r);
        // No separate "release readiness" check needed: the same group_complete
        // that answers "is this phase done" recurses into "is this release done".
        assert!(db.group_complete("r1"));
    }

    #[test]
    fn group_complete_release_not_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        let mut r = make_group("r1");
        r.children = vec![GroupChild::Group("p1".to_string())];
        db.add_group(r);
        assert!(!db.group_complete("r1"));
    }

    #[test]
    fn group_add_child_then_group_parents_derives_link() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        db.add_group(make_group("r1"));
        db.add_child_group("r1", "p1").unwrap();
        assert!(db.groups["r1"]
            .children
            .contains(&GroupChild::Group("p1".to_string())));
        // No stored back-pointer: the parent link is derived by scanning for it.
        assert_eq!(db.group_parents("p1"), vec!["r1".to_string()]);
        assert!(db.group_parents("r1").is_empty());
    }

    #[test]
    fn group_parents_returns_every_parent_when_shared() {
        let mut db = Database::new();
        db.add_group(make_group("child"));
        db.add_group(make_group("parent-a"));
        db.add_group(make_group("parent-b"));
        db.add_child_group("parent-a", "child").unwrap();
        db.add_child_group("parent-b", "child").unwrap();
        let mut parents = db.group_parents("child");
        parents.sort();
        assert_eq!(
            parents,
            vec!["parent-a".to_string(), "parent-b".to_string()]
        );
    }

    #[test]
    fn add_child_group_rejects_self_containment() {
        let mut db = Database::new();
        db.add_group(make_group("a"));
        assert!(db.add_child_group("a", "a").is_err());
    }

    #[test]
    fn validate_group_catches_depends_and_containment_cycles() {
        let mut db = Database::new();
        db.add_group(make_group("a"));
        let mut b = make_group("b");
        b.depends_on = vec!["a".to_string()];
        db.add_group(b);
        db.get_group_mut("a").unwrap().depends_on = vec!["b".to_string()];
        let errs = db.validate_group("a");
        assert!(
            errs.iter().any(|e| e.contains("creates a cycle")),
            "errs: {:?}",
            errs
        );
    }

    #[test]
    fn remove_dependency() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        db.features
            .get_mut("b")
            .unwrap()
            .dependencies
            .retain(|d| d != "a");
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn parallel_safe_default_is_false() {
        assert!(!make_feature("a").parallel_safe);
    }

    // --- Select next (pure DB query) ---

    #[test]
    fn select_next_returns_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let next = db.select_next(None, 0);
        assert!(next.is_some());
    }

    #[test]
    fn select_next_none_when_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        assert!(db.select_next(None, 0).is_none());
    }

    #[test]
    fn select_next_respects_phase_order() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("b".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p2);
        let next = db.select_next(None, 0).unwrap();
        assert_eq!(next, "b");
    }

    /// A feature claimed by someone else within the lease window is excluded
    /// from selection; the same caller can still reclaim it; once the lease
    /// expires it becomes selectable by anyone again.
    #[test]
    fn select_next_respects_claim_lease() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        db.add_feature(a);

        assert_eq!(
            db.select_next(Some("agent-2"), 1_000),
            None,
            "another caller must not be handed a freshly claimed feature"
        );
        assert_eq!(
            db.select_next(Some("agent-1"), 1_000),
            Some("a".to_string()),
            "the same caller must still be able to reclaim its own feature"
        );
        assert_eq!(
            db.select_next(None, 1_000 + 4 * 3600),
            Some("a".to_string()),
            "an expired lease must stop blocking other callers"
        );
    }

    // --- Audit ---

    #[test]
    fn audit_features_catches_empty_criteria() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.acceptance_criteria = Vec::new();
        db.add_feature(f);
        let issues = db.audit_features_pure();
        assert!(issues.iter().any(|i| i.contains("acceptance_criteria")));
    }

    #[test]
    fn audit_groups_catches_missing_goal() {
        let mut db = Database::new();
        let mut p = make_group("p1");
        p.goal = String::new();
        db.add_group(p);
        let issues = db.audit_groups();
        assert!(issues.iter().any(|i| i.contains("goal")));
    }

    #[test]
    fn audit_gates_catches_stale_sha() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.branch_sha = Some("abc".to_string());
        f.review_head_sha = Some("xyz".to_string());
        db.add_feature(f);
        let issues = db.audit_gates();
        assert!(issues.iter().any(|i| i.contains("review SHA stale")));
    }
}
