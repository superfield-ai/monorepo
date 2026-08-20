use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::{FeatureStatus, FeatureKind, GateVerdict};
use crate::types::{
    Feature, Phase, Release, SelectRecord,     RegisteredFlow, FlowExecution,
    RegisteredSkill, RegisteredVendor, PromptDelivery, VendorOutput, SandboxConfig,
};
use crate::dag;

/// Marks a file as a forge database. Present so a file written before schema
/// versioning is recognised as legacy rather than decoded as garbage.
pub const SCHEMA_MAGIC: &[u8] = b"FORGEDB\0";

/// On-disk schema version. **Increment on every change to a persisted type** —
/// a new field, a changed field type, a renamed variant. Bincode is positional
/// and not self-describing, so a mismatched build does not fail cleanly on its
/// own; this integer is what makes it fail cleanly.
pub const SCHEMA_VERSION: u32 = 5;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Database {
    pub features: HashMap<String, Feature>,
    pub phases: HashMap<String, Phase>,
    pub releases: HashMap<String, Release>,
    #[serde(default)]
    pub ci_command: String,
    #[serde(default)]
    pub compliance_command: String,
    #[serde(default)]
    pub select_history: Vec<SelectRecord>,
    #[serde(default)]
    pub remediation_attempts: HashMap<String, u32>,
    #[serde(default)]
    pub flows: HashMap<String, RegisteredFlow>,
    #[serde(default)]
    pub flow_executions: HashMap<String, FlowExecution>,
    #[serde(default)]
    pub skills: HashMap<String, RegisteredSkill>,
    #[serde(default)]
    pub vendors: HashMap<String, RegisteredVendor>,
    #[serde(default)]
    pub sandbox: SandboxConfig,
}impl Database {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_feature(&mut self, feature: Feature) {
        self.features.insert(feature.id.clone(), feature);
    }

    pub fn get_feature_mut(&mut self, id: &str) -> Option<&mut Feature> {
        self.features.get_mut(id)
    }

    pub fn add_phase(&mut self, phase: Phase) {
        self.phases.insert(phase.id.clone(), phase);
    }

    pub fn add_phase_simple(&mut self, id: &str, name: &str) {
        self.add_phase(Phase {
            id: id.to_string(),
            name: name.to_string(),
            goal: String::new(),
            feature_ids: Vec::new(),
            release_id: None,
            depends_on: Vec::new(),
            parallelizable: false,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        });
    }

    pub fn assign_feature(&mut self, feature_id: &str, phase_id: &str) -> Result<(), String> {
        if !self.features.contains_key(feature_id) {
            return Err(format!("feature {} not found", feature_id));
        }
        if !self.phases.contains_key(phase_id) {
            return Err(format!("phase {} not found", phase_id));
        }
        let fid = feature_id.to_string();
        if let Some(phase) = self.phases.get_mut(phase_id) {
            if !phase.feature_ids.contains(&fid) {
                phase.feature_ids.push(fid);
            }
        }
        Ok(())
    }

    pub fn get_phase_mut(&mut self, id: &str) -> Option<&mut Phase> {
        self.phases.get_mut(id)
    }

    pub fn add_release(&mut self, release: Release) {
        self.releases.insert(release.id.clone(), release);
    }

    pub fn get_release_mut(&mut self, id: &str) -> Option<&mut Release> {
        self.releases.get_mut(id)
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
        bincode::deserialize(payload)
            .map_err(|e| format!("failed to decode {}: {}", path.display(), e))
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
            return Err(format!("{} is truncated: no schema version", path.display()));
        }
        let version = u32::from_le_bytes([bytes[start], bytes[start + 1], bytes[start + 2], bytes[start + 3]]);
        match version.cmp(&SCHEMA_VERSION) {
            std::cmp::Ordering::Equal => Ok(&bytes[end..]),
            std::cmp::Ordering::Greater => Err(format!(
                "{} is schema v{}, but this forgectl only understands v{}. \
                 Upgrade forgectl.",
                path.display(), version, SCHEMA_VERSION
            )),
            // No migrations exist yet. When one is added, dispatch on `version`
            // here rather than refusing.
            std::cmp::Ordering::Less => Err(format!(
                "{} is schema v{}, but this forgectl expects v{}, and no migration \
                 from v{} exists. Recreate the database, or use a forgectl built \
                 for v{}.",
                path.display(), version, SCHEMA_VERSION, version, version
            )),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(".forgectl.db.tmp");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(SCHEMA_MAGIC);
        bytes.extend_from_slice(&SCHEMA_VERSION.to_le_bytes());
        let payload =
            bincode::serialize(self).map_err(|e| format!("failed to encode: {}", e))?;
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
        })
    }

    // --- DAG queries ---

    pub fn phase_complete(&self, phase_id: &str) -> bool {
        match self.phases.get(phase_id) {
            Some(phase) => phase
                .feature_ids
                .iter()
                .all(|fid| self.features.get(fid).is_some_and(|f| f.status.is_done())),
            None => false,
        }
    }

    pub fn phase_blocked(&self, phase_id: &str) -> Vec<String> {
        let mut blockers = Vec::new();
        if let Some(phase) = self.phases.get(phase_id) {
            for dep_id in &phase.depends_on {
                if !self.phase_complete(dep_id) {
                    blockers.push(dep_id.clone());
                }
            }
        }
        blockers
    }

    pub fn feature_deps_closed(&self, feature_id: &str) -> bool {
        self.features.get(feature_id).is_some_and(|f| {
            f.dependencies
                .iter()
                .all(|dep_id| self.features.get(dep_id).is_some_and(|d| d.status.is_done()))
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
        dag::ready_features(&self.features, &self.phases)
    }

    pub fn check_merge_ready(&self, feature_id: &str) -> Vec<&'static str> {
        dag::check_merge_ready(&self.features, feature_id, !self.compliance_command.is_empty())
    }

    pub fn select_next(&self) -> Option<String> {
        dag::select_next(&self.features, &self.phases)
    }

    pub fn select_batch(&self, max_speculative: usize) -> Vec<String> {
        dag::select_batch(&self.features, &self.phases, &self.select_history, max_speculative)
    }

    pub fn record_select(&mut self, feature_id: &str) {
        let sha = self.features.get(feature_id)
            .and_then(|f| f.branch_sha.clone())
            .unwrap_or_default();
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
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
        let recent: Vec<&SelectRecord> = self.select_history.iter()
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
        self.remediation_attempts.get(feature_id).copied().unwrap_or(0)
    }

    pub fn record_remediation(&mut self, feature_id: &str) -> u32 {
        let attempts = self.remediation_attempts.entry(feature_id.to_string()).or_insert(0);
        *attempts += 1;
        *attempts
    }

    pub fn clear_remediation(&mut self, feature_id: &str) {
        self.remediation_attempts.remove(feature_id);
    }

    pub fn validate_feature(&self, feature_id: &str) -> Vec<String> {
        let mut errs = Vec::new();
        match self.features.get(feature_id) {
            None => { errs.push(format!("feature '{}' not found", feature_id)); }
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
                if !self.phases.values().any(|p| p.feature_ids.iter().any(|f| f == feature_id)) {
                    errs.push("not assigned to any phase".to_string());
                }
            }
        }
        errs
    }

    pub fn phase_position(&self, feature_id: &str) -> Option<String> {
        dag::phase_position(&self.features, &self.phases, feature_id)
    }

    pub fn bump_to_soonest(&mut self, feature_id: &str) -> Result<String, String> {
        let target_phase = dag::bump_to_soonest(&self.features, &self.phases, feature_id)
            .ok_or_else(|| format!("{}: no sooner phase available (deps not closed or already in earliest)", feature_id))?;
        let fid = feature_id.to_string();
        let pid = target_phase.clone();
        // Remove from current phase
        for phase in self.phases.values_mut() {
            phase.feature_ids.retain(|f| f != &fid);
        }
        // Add to target phase
        if let Some(phase) = self.phases.get_mut(&pid) {
            phase.feature_ids.push(fid.clone());
        }
        Ok(format!("{}: bumped to phase {}", fid, pid))
    }

    pub fn bump_now(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self.features.get_mut(feature_id)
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
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None,
            compliance_head_sha: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        };
        self.add_feature(feature);
        Ok(format!("adhoc feature {} created (branch: {})", feature_id, branch_name))
    }

    pub fn adhoc_integrate(&mut self, feature_id: &str, phase_id: &str) -> Result<String, String> {
        let f = self.features.get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        if !f.adhoc {
            return Err(format!("{}: not an adhoc feature", feature_id));
        }
        if !self.phases.contains_key(phase_id) {
            return Err(format!("phase {} not found", phase_id));
        }
        // Validate deps
        let deps: Vec<String> = f.dependencies.clone();
        for dep in &deps {
            if !self.features.contains_key(dep) {
                return Err(format!("dependency '{}' not found", dep));
            }
        }
        let fid = feature_id.to_string();
        let pid = phase_id.to_string();
        let f = self.features.get_mut(&fid).unwrap();
        f.adhoc = false;
        if let Some(phase) = self.phases.get_mut(&pid) {
            if !phase.feature_ids.contains(&fid) {
                phase.feature_ids.push(fid.clone());
            }
        }
        Ok(format!("{}: integrated into phase {}", fid, pid))
    }

    // --- Flow control ---

    pub fn register_flow(&mut self, flow: crate::types::RegisteredFlow) {
        self.flows.insert(flow.id.clone(), flow);
    }

    pub fn flow_start(&mut self, flow_id: &str) -> Result<String, String> {
        let flow = self.flows.get(flow_id)
            .ok_or_else(|| format!("flow {} not found", flow_id))?;
        let start_step = flow.steps.first()
            .ok_or_else(|| format!("flow {} has no steps", flow_id))?;
        // A millisecond stamp alone collides: starting several executions in the
        // same millisecond — routine when a batch of features begins together —
        // produced one id, so each insert silently overwrote the last. Suffix
        // until the id is free.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        let mut exec_id = format!("{}-{}", flow_id, stamp);
        let mut suffix = 1;
        while self.flow_executions.contains_key(&exec_id) {
            exec_id = format!("{}-{}-{}", flow_id, stamp, suffix);
            suffix += 1;
        }
        self.flow_executions.insert(exec_id.clone(), FlowExecution {
            flow_id: flow_id.to_string(),
            state: crate::types::FlowState {
                current_step: start_step.id.clone(),
                variables: HashMap::new(),
                executed: Vec::new(),
                done: false,
            },
        });
        Ok(exec_id)
    }

    pub fn flow_current_prompt(&self, exec_id: &str) -> Result<String, String> {
        let exec = self.flow_executions.get(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        let flow = self.flows.get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow.steps.iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| format!("step {} not found in flow {}", exec.state.current_step, exec.flow_id))?;

        let mut prompt = step.prompt.clone();
        for (name, value) in &exec.state.variables {
            let placeholder = format!("${{{}}}", name);
            prompt = prompt.replace(&placeholder, value);
        }
        Ok(prompt)
    }

    pub fn flow_advance(&mut self, exec_id: &str, response: &str) -> Result<Option<String>, String> {
        let exec = self.flow_executions.get_mut(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        if exec.state.done {
            return Err("flow already done".to_string());
        }

        let flow = self.flows.get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow.steps.iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| format!("step {} not found", exec.state.current_step))?;

        let parsed: Option<serde_json::Value> = match step.expect {
            crate::types::FlowExpect::Json => {
                Some(serde_json::from_str(response)
                    .map_err(|e| format!("JSON parse error: {}", e))?)
            }
            crate::types::FlowExpect::Text => None,
        };

        // Capture output variable
        let mut variables = Vec::new();
        if let Some(ref output_name) = step.output {
            let value = if let Some(ref json) = parsed {
                json.as_str().map(|s| s.to_string())
                    .unwrap_or_else(|| serde_json::to_string(json).unwrap_or_else(|_| response.to_string()))
            } else {
                response.to_string()
            };
            exec.state.variables.insert(output_name.clone(), value.clone());
            variables.push(crate::types::FlowVariable { name: output_name.clone(), value });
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
            step.default.as_ref().cloned()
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

    pub fn flow_list_executions(&self, flow_id: &str) -> Vec<(&String, &crate::types::FlowExecution)> {
        self.flow_executions.iter()
            .filter(|(_, exec)| exec.flow_id == flow_id)
            .collect()
    }

    pub fn flows_list(&self) -> Vec<&crate::types::RegisteredFlow> {
        self.flows.values().collect()
    }

    pub fn flow_get(&self, flow_id: &str) -> Option<&crate::types::RegisteredFlow> {
        self.flows.get(flow_id)
    }

    // --- Skills ---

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
        if prompt_delivery == PromptDelivery::Arg
            && !args.iter().any(|a| a.contains("{prompt}"))
        {
            return Err(
                "arg delivery needs a {prompt} placeholder in --args (or use --prompt-via stdin)"
                    .to_string(),
            );
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        self.vendors.insert(id.to_string(), RegisteredVendor {
            id: id.to_string(),
            binary: binary.to_string(),
            args,
            prompt_delivery,
            output,
            error_field,
            created_at: now,
            updated_at: now,
        });
        Ok(format!("vendor {} registered", id))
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

    pub fn skill_register(&mut self, id: &str, name: &str, description: &str, body: &str, tags: Vec<String>) -> Result<String, String> {
        if self.skills.contains_key(id) {
            return Err(format!("skill {} already exists", id));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        self.skills.insert(id.to_string(), RegisteredSkill {
            id: id.to_string(),
            name: name.to_string(),
            description: description.to_string(),
            body: body.to_string(),
            tags,
            created_at: now,
            updated_at: now,
        });
        Ok(format!("skill {} registered", id))
    }

    pub fn skill_update(&mut self, id: &str, name: Option<&str>, description: Option<&str>, body: Option<&str>, tags: Option<Vec<String>>) -> Result<String, String> {
        let skill = self.skills.get_mut(id)
            .ok_or_else(|| format!("skill {} not found", id))?;
        if let Some(n) = name { skill.name = n.to_string(); }
        if let Some(d) = description { skill.description = d.to_string(); }
        if let Some(b) = body { skill.body = b.to_string(); }
        if let Some(t) = tags { skill.tags = t; }
        skill.updated_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        Ok(format!("skill {} updated", id))
    }

    pub fn skill_get(&self, id: &str) -> Option<&RegisteredSkill> {
        self.skills.get(id)
    }

    pub fn skill_list(&self) -> Vec<&RegisteredSkill> {
        self.skills.values().collect()
    }

    pub fn skill_delete(&mut self, id: &str) -> Result<String, String> {
        if self.skills.remove(id).is_some() {
            Ok(format!("skill {} deleted", id))
        } else {
            Err(format!("skill {} not found", id))
        }
    }

    pub fn skill_match(&self, tag: &str) -> Vec<&RegisteredSkill> {
        self.skills.values()
            .filter(|s| s.tags.iter().any(|t| t == tag))
            .collect()
    }

    pub fn skill_inject(&self, body: &str, skill_id: &str) -> Result<String, String> {
        let skill = self.skills.get(skill_id)
            .ok_or_else(|| format!("skill {} not found", skill_id))?;
        Ok(format!("{}\n\n---\n\n**Skill: {}**\n\n{}", body, skill.name, skill.body))
    }

    /// Build the full prompt for a flow step, injecting any `@skill:<id>` references.
    /// Also substitutes variables from the execution state.
    pub fn flow_build_prompt_with_skills(&self, exec_id: &str) -> Result<String, String> {
        let prompt = self.flow_current_prompt(exec_id)?;
        let injected = self.inject_skills_from_prompt(&prompt)?;
        Ok(injected)
    }

    /// Scan a prompt for `@skill:<id>` tokens and inject skill bodies.
    pub fn inject_skills_from_prompt(&self, prompt: &str) -> Result<String, String> {
        let mut result = prompt.to_string();
        for (id, skill) in &self.skills {
            let placeholder = format!("@skill:{}", id);
            if result.contains(&placeholder) {
                result = result.replace(&placeholder, &format!(
                    "\n\n---\n\n**Skill: {}**\n\n{}\n\n---\n\n", skill.name, skill.body
                ));
            }
        }
        Ok(result)
    }

    // --- Audit (pure, no I/O) ---

    pub fn audit_features_pure(&self) -> Vec<String> {
        dag::audit_features(&self.features, &self.phases)
    }

    pub fn audit_phases(&self) -> Vec<String> {
        dag::audit_phases(&self.features, &self.phases)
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
            return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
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
            feature_id, branch, &sha[..8], merged, ahead, mergeable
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
            return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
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

    pub fn sync_compliance(&mut self, feature_id: &str) -> Result<String, String> {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.branch_sha.clone())
            .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

        let check = crate::git_cmd("cargo", &["check"]);
        let clippy = crate::git_cmd("cargo", &["clippy", "--", "-D", "warnings"]);
        let fmt = crate::git_cmd("cargo", &["fmt", "--", "--check"]);

        let verdict = if check.exit_ok && clippy.exit_ok && fmt.exit_ok {
            GateVerdict::Pass
        } else {
            GateVerdict::Fail
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.compliance_verdict = verdict;
        f.compliance_head_sha = Some(sha.clone());

        Ok(format!("{}: compliance={} sha={}", feature_id, verdict, &sha[..8]))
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

        Ok(format!("{}: review={} sha={}", feature_id, verdict, &sha[..8]))
    }

    pub fn sync_all_feature(&mut self, feature_id: &str) -> Vec<String> {
        let mut msgs = Vec::new();
        if let Ok(m) = self.sync_branch(feature_id) {
            msgs.push(m);
        }
        if let Ok(m) = self.sync_compliance(feature_id) {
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
            test_r.stdout.lines().filter(|l| l.contains("test result:"))
                .filter_map(|l| l.split_whitespace().find(|w| w.chars().all(|c| c.is_ascii_digit())))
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
        test_r.stdout.lines()
            .filter(|l| l.contains("test result:"))
            .filter_map(|l| l.split_whitespace().find(|w| w.chars().all(|c| c.is_ascii_digit())))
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
            id: id.to_string(), problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id), status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()], test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(), dependencies: Vec::new(), parallel_safe: false,
            parallel_group: None, kind: FeatureKind::Feature, risk: 5,
            expected_touchpoints: Vec::new(), test_surfaces: Vec::new(),
            branch_sha: None, draft: true, mergeable: false, branch_behind: false,
            adhoc: false, bumped_now: false,
            ci_checks_green: false, ci_tests_collected: 0, ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None, compliance_head_sha: None,
            review_verdict: GateVerdict::None, review_head_sha: None, spec_quality: None, ci_output: None,
        }
    }

    fn make_phase(id: &str) -> Phase {
        Phase {
            id: id.to_string(), name: format!("Phase {}", id), goal: format!("goal {}", id),
            feature_ids: Vec::new(), release_id: None, depends_on: Vec::new(),
            parallelizable: true, serialization_reason: None, parallel_groups: Vec::new(),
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
        f.compliance_verdict = GateVerdict::Pass;
        f.compliance_head_sha = Some("abc".to_string());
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
        for s in &["proposed", "specced", "wontfix", "in-progress", "coded", "qa", "merged"] {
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
        assert!(Database::status_transition_valid(FeatureStatus::Proposed, FeatureStatus::Specced));
        assert!(Database::status_transition_valid(FeatureStatus::Specced, FeatureStatus::InProgress));
        assert!(Database::status_transition_valid(FeatureStatus::InProgress, FeatureStatus::Coded));
        assert!(Database::status_transition_valid(FeatureStatus::Coded, FeatureStatus::Qa));
        assert!(Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Merged));
    }

    #[test]
    fn backward_transitions_rejected() {
        assert!(!Database::status_transition_valid(FeatureStatus::Merged, FeatureStatus::Proposed));
        assert!(!Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Coded));
        assert!(!Database::status_transition_valid(FeatureStatus::Coded, FeatureStatus::Specced));
    }

    #[test]
    fn wontfix_allowed_from_any() {
        assert!(Database::status_transition_valid(FeatureStatus::Proposed, FeatureStatus::Wontfix));
        assert!(Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Wontfix));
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
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_one_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_transitive() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        let mut c = make_feature("c"); c.dependencies = vec!["b".to_string()]; db.add_feature(c);
        assert!(!db.feature_deps_closed("c"));
        db.features.get_mut("b").unwrap().status = FeatureStatus::Wontfix;
        assert!(db.feature_deps_closed("c"));
    }

    #[test]
    fn feature_deps_closed_missing_dep() {
        let mut db = Database::new();
        let mut b = make_feature("b"); b.dependencies = vec!["nonexistent".to_string()]; db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    // --- Cycle detection ---

    #[test]
    fn no_cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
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
        let mut a = make_feature("a"); a.dependencies = vec!["b".to_string()]; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["c".to_string()]; db.add_feature(b);
        db.add_feature(make_feature("c"));
        assert!(db.has_cycle("c", "a"));
    }

    // --- Phase completion ---

    #[test]
    fn phase_complete_empty() {
        let mut db = Database::new(); db.add_phase(make_phase("p1"));
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_one_open() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        db.add_feature(make_feature("b"));
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string(), "b".to_string()]; db.add_phase(p);
        assert!(!db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_wontfix_counts() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Wontfix; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_nonexistent() {
        let db = Database::new();
        assert!(!db.phase_complete("nope"));
    }

    // --- Phase blocking ---

    #[test]
    fn phase_blocked_no_deps() {
        let mut db = Database::new(); db.add_phase(make_phase("p1"));
        assert!(db.phase_blocked("p1").is_empty());
    }

    #[test]
    fn phase_blocked_dep_not_complete() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.depends_on = vec!["p1".to_string()]; db.add_phase(p2);
        assert_eq!(db.phase_blocked("p2"), vec!["p1"]);
    }

    #[test]
    fn phase_blocked_dep_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.depends_on = vec!["p1".to_string()]; db.add_phase(p2);
        assert!(db.phase_blocked("p2").is_empty());
    }

    #[test]
    fn phase_blocked_multiple_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        db.add_feature(make_feature("x"));
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["x".to_string()]; db.add_phase(p2);
        let mut p3 = make_phase("p3"); p3.depends_on = vec!["p1".to_string(), "p2".to_string()]; db.add_phase(p3);
        assert_eq!(db.phase_blocked("p3"), vec!["p2"]);
    }

    // --- Ready features ---

    #[test]
    fn ready_features_none_when_deps_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert_eq!(db.ready_features(), vec!["a"]);
    }

    #[test]
    fn ready_features_excludes_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        assert!(db.ready_features().is_empty());
    }

    #[test]
    fn ready_features_respects_phase_blocking() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("x"));
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["x".to_string()]; db.add_phase(p2);
        let mut p1 = make_phase("p1"); p1.depends_on = vec!["p2".to_string()];
        p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let ready = db.ready_features();
        assert!(!ready.contains(&"a".to_string()));
        assert!(ready.contains(&"x".to_string()));
    }

    #[test]
    fn ready_features_includes_eligible() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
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
        let mut db = Database::new(); db.add_feature(make_mergeable_feature("a"));
        assert!(db.check_merge_ready("a").is_empty());
    }

    #[test]
    fn merge_ready_already_done() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.status = FeatureStatus::Merged; db.add_feature(f);
        assert_eq!(db.check_merge_ready("a"), vec!["already-done"]);
    }

    #[test]
    fn merge_ready_none_verdict_blocks_when_compliance_is_configured() {
        let mut db = Database::new();
        db.compliance_command = "./compliance.sh".to_string();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::None; f.review_verdict = GateVerdict::None; db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"compliance-fail"));
        assert!(reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_fail_verdict_blocks_when_compliance_is_configured() {
        let mut db = Database::new();
        db.compliance_command = "./compliance.sh".to_string();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::Fail; f.review_verdict = GateVerdict::Fail; db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"compliance-fail"));
        assert!(reasons.contains(&"review-fail"));
    }

    /// An optional gate nobody turned on must not block a merge. Without this,
    /// every feature was permanently blocked by a check that never ran.
    #[test]
    fn merge_ready_ignores_compliance_when_it_is_not_configured() {
        let mut db = Database::new();
        assert!(db.compliance_command.is_empty(), "precondition: no compliance command");
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::None;
        f.compliance_head_sha = None; // would otherwise read as stale
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(!reasons.contains(&"compliance-fail"), "got: {:?}", reasons);
        assert!(!reasons.contains(&"compliance-stale"), "got: {:?}", reasons);
    }

    /// A configured compliance gate still blocks on a stale verdict.
    #[test]
    fn merge_ready_still_catches_stale_compliance_when_configured() {
        let mut db = Database::new();
        db.compliance_command = "./compliance.sh".to_string();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::Pass;
        f.compliance_head_sha = Some("an-older-sha".to_string());
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"compliance-stale"));
    }

    #[test]
    fn merge_ready_advisory_ok() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::Advisory; f.review_verdict = GateVerdict::Advisory;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(!reasons.contains(&"compliance-fail"));
        assert!(!reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_pr_not_mergeable() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.mergeable = false; db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"branch-not-mergeable"));
    }

    #[test]
    fn merge_ready_no_branch_not_mergeable_skipped() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.branch_sha = None; f.mergeable = false;
        f.compliance_head_sha = None; f.review_head_sha = None;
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
        f.ci_tests_collected = 12; f.ci_tests_executed = 0;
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
        f.ci_tests_collected = 0; f.ci_tests_executed = 0;
        db.add_feature(f);
        assert!(!db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    #[test]
    fn merge_ready_no_branch() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.branch_sha = None;
        f.compliance_head_sha = None; f.review_head_sha = None; db.add_feature(f);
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
        let mut f = make_feature("auth"); f.status = FeatureStatus::Coded;
        f.dependencies = vec!["scout".to_string()]; f.branch_sha = Some("abc123".to_string());
        f.ci_checks_green = true; f.compliance_verdict = GateVerdict::Pass; db.add_feature(f);
        let mut p = make_phase("foundation"); p.feature_ids = vec!["auth".to_string()];
        p.depends_on = vec!["setup".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "0.1.0".to_string(), phase_ids: vec!["foundation".to_string()] });
        db.save(&db_path).unwrap();
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.features.len(), 1);
        let lf = &loaded.features["auth"];
        assert_eq!(lf.status, FeatureStatus::Coded);
        assert_eq!(lf.dependencies, vec!["scout"]);
        assert_eq!(lf.branch_sha, Some("abc123".to_string()));
        assert!(lf.ci_checks_green);
        assert_eq!(lf.compliance_verdict, GateVerdict::Pass);
        assert_eq!(loaded.phases.len(), 1);
        assert_eq!(loaded.releases.len(), 1);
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
        db.register_flow(crate::types::RegisteredFlow {
            id: "f".to_string(),
            name: "f".to_string(),
            steps: vec![crate::types::FlowStep {
                id: "only".to_string(),
                prompt: "go".to_string(),
                expect: crate::types::FlowExpect::Text,
                branches: Vec::new(),
                default: None,
                output: None,
            }],
        });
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
        db.register_flow(crate::types::RegisteredFlow {
            id: "triage".to_string(),
            name: "triage".to_string(),
            steps: vec![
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
        });
        let exec_id = db.flow_start("triage").unwrap();
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, Some("research".to_string()));

        db.save(&db_path).unwrap();
        let loaded = Database::load(&db_path).unwrap();
        let exec = &loaded.flow_executions[&exec_id];
        assert_eq!(exec.state.current_step, "research");
        assert_eq!(exec.state.executed.len(), 1);
        assert!(exec.state.executed[0].parsed.as_ref().unwrap().contains("novel"));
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
        let v = u32::from_le_bytes(bytes[SCHEMA_MAGIC.len()..SCHEMA_MAGIC.len() + 4].try_into().unwrap());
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
        assert!(err.contains(&format!("v{}", SCHEMA_VERSION + 7)), "got: {}", err);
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
        let mut scout = make_feature("scout"); scout.kind = FeatureKind::DevScout;
        scout.status = FeatureStatus::Merged; db.add_feature(scout);
        let mut auth = make_feature("auth"); auth.dependencies = vec!["scout".to_string()]; db.add_feature(auth);
        db.add_feature(make_feature("db"));
        let mut api = make_feature("api"); api.dependencies = vec!["auth".to_string(), "db".to_string()]; db.add_feature(api);
        let mut p_foundation = make_phase("foundation"); p_foundation.feature_ids = vec!["scout".to_string()]; db.add_phase(p_foundation);
        let mut p_core = make_phase("core"); p_core.depends_on = vec!["foundation".to_string()];
        p_core.feature_ids = vec!["auth".to_string(), "db".to_string()]; db.add_phase(p_core);
        let mut p_api = make_phase("api"); p_api.depends_on = vec!["core".to_string()];
        p_api.feature_ids = vec!["api".to_string()]; db.add_phase(p_api);
        assert!(db.phase_complete("foundation"));
        assert!(db.phase_blocked("core").is_empty());
        assert_eq!(db.phase_blocked("api"), vec!["core"]);
        let ready = db.ready_features();
        assert!(ready.contains(&"auth".to_string()));
        assert!(ready.contains(&"db".to_string()));
        assert!(!ready.contains(&"api".to_string()));
        db.features.get_mut("auth").unwrap().status = FeatureStatus::Merged;
        db.features.get_mut("db").unwrap().status = FeatureStatus::Merged;
        assert!(db.phase_complete("core"));
        assert!(db.phase_blocked("api").is_empty());
        assert!(db.ready_features().contains(&"api".to_string()));
    }

    #[test]
    fn add_duplicate_dep_idempotent() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let b = db.features.get_mut("b").unwrap();
        b.dependencies.push("a".to_string()); b.dependencies.push("a".to_string());
        db.features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(db.feature_deps_closed("b"));
    }

    // --- Release readiness ---

    #[test]
    fn release_ready_all_phases_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "r1".to_string(), phase_ids: vec!["p1".to_string()] });
        let incomplete: Vec<String> = db.releases["r1"].phase_ids.iter()
            .filter(|pid| !db.phase_complete(pid)).cloned().collect();
        assert!(incomplete.is_empty());
    }

    #[test]
    fn release_not_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "r1".to_string(), phase_ids: vec!["p1".to_string()] });
        let incomplete: Vec<String> = db.releases["r1"].phase_ids.iter()
            .filter(|pid| !db.phase_complete(pid)).cloned().collect();
        assert_eq!(incomplete, vec!["p1"]);
    }

    #[test]
    fn release_add_phase_sets_phase_release_id() {
        let mut db = Database::new();
        db.add_phase(make_phase("p1"));
        db.add_release(Release { id: "r1".to_string(), phase_ids: Vec::new() });
        if let Some(r) = db.get_release_mut("r1") { r.phase_ids.push("p1".to_string()); }
        if let Some(p) = db.get_phase_mut("p1") { p.release_id = Some("r1".to_string()); }
        assert_eq!(db.phases["p1"].release_id.as_deref(), Some("r1"));
        assert!(db.releases["r1"].phase_ids.contains(&"p1".to_string()));
    }

    #[test]
    fn remove_dependency() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        db.features.get_mut("b").unwrap().dependencies.retain(|d| d != "a");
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
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let next = db.select_next();
        assert!(next.is_some());
    }

    #[test]
    fn select_next_none_when_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        assert!(db.select_next().is_none());
    }

    #[test]
    fn select_next_respects_phase_order() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["b".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["a".to_string()]; db.add_phase(p2);
        let next = db.select_next().unwrap();
        assert_eq!(next, "b");
    }

    // --- Audit ---

    #[test]
    fn audit_features_catches_empty_criteria() {
        let mut db = Database::new();
        let mut f = make_feature("a"); f.acceptance_criteria = Vec::new(); db.add_feature(f);
        let issues = db.audit_features_pure();
        assert!(issues.iter().any(|i| i.contains("acceptance_criteria")));
    }

    #[test]
    fn audit_phases_catches_missing_goal() {
        let mut db = Database::new();
        let mut p = make_phase("p1"); p.goal = String::new(); db.add_phase(p);
        let issues = db.audit_phases();
        assert!(issues.iter().any(|i| i.contains("goal")));
    }

    #[test]
    fn audit_gates_catches_stale_sha() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.branch_sha = Some("abc".to_string());
        f.compliance_head_sha = Some("xyz".to_string());
        db.add_feature(f);
        let issues = db.audit_gates();
        assert!(issues.iter().any(|i| i.contains("compliance SHA stale")));
    }
}
