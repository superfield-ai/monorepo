/// Validate and convert policy.yaml `projects:` entries into the registry
/// map the engine resolves against. This is the only source of
/// repository/workflow facts; validation failures are load-time errors.
pub fn validate_registered_projects(
    entries: &[crate::config::RegisteredProjectYaml],
) -> Result<HashMap<String, RegisteredProject>, String> {
    let mut projects = HashMap::new();
    for entry in entries {
        if entry.project_id.trim().is_empty() {
            return Err("registered project with empty project_id".to_string());
        }
        if entry.repository.trim().is_empty() {
            return Err(format!("project {}: empty repository", entry.project_id));
        }
        if entry.gate_workflow.steps.is_empty() {
            return Err(format!(
                "project {}: gate_workflow has no steps (a gate must require at least one)",
                entry.project_id
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for step in &entry.gate_workflow.steps {
            if step.id.trim().is_empty() {
                return Err(format!(
                    "project {}: gate_workflow step with empty id",
                    entry.project_id
                ));
            }
            if !ids.insert(step.id.clone()) {
                return Err(format!(
                    "project {}: duplicate gate step id {}",
                    entry.project_id, step.id
                ));
            }
        }
        if let Some(adoption) = &entry.policy_adoption {
            if adoption.adopt_source_workflow
                && adoption.min_required_steps > entry.gate_workflow.steps.len()
            {
                return Err(format!(
                    "project {}: policy_adoption.min_required_steps {} exceeds the {} registered gate steps",
                    entry.project_id,
                    adoption.min_required_steps,
                    entry.gate_workflow.steps.len()
                ));
            }
        }
        for te in &entry.trusted_executors {
            if te.key_id.trim().is_empty() {
                return Err(format!(
                    "project {}: trusted_executor has empty key_id",
                    entry.project_id
                ));
            }
            let pk_bytes = crate::receipt::hex_decode(&te.public_key).map_err(|e| {
                format!(
                    "project {}: trusted_executor {} has invalid public key hex: {}",
                    entry.project_id, te.key_id, e
                )
            })?;
            if pk_bytes.len() != 32 {
                return Err(format!(
                    "project {}: trusted_executor {} public key must be 32 bytes (got {})",
                    entry.project_id,
                    te.key_id,
                    pk_bytes.len()
                ));
            }
        }
        for rk in &entry.revoked_keys {
            if rk.key_id.trim().is_empty() {
                return Err(format!(
                    "project {}: revoked_key has empty key_id",
                    entry.project_id
                ));
            }
        }
        let project = RegisteredProject {
            project_id: entry.project_id.clone(),
            repository: entry.repository.clone(),
            protected_destination: entry.protected_destination.clone(),
            allowed_staging_refs: entry.allowed_staging_refs.clone(),
            gate_workflow: forge_flowd_protocol::RegisteredWorkflow {
                name: entry.gate_workflow.name.clone(),
                steps: entry
                    .gate_workflow
                    .steps
                    .iter()
                    .map(|s| ManifestStep {
                        id: s.id.clone(),
                        command: s.command.clone(),
                        timeout_seconds: s.timeout_seconds,
                    })
                    .collect(),
            },
            policy_adoption: entry.policy_adoption.as_ref().map(|a| {
                forge_flowd_protocol::PolicyAdoptionRule {
                    adopt_source_workflow: a.adopt_source_workflow,
                    min_required_steps: a.min_required_steps,
                }
            }),
            execution_profile: entry.execution_profile.clone(),
            image: entry.image.clone(),
            builder_image: entry.builder_image.clone(),
            builder_platform: entry.builder_platform.clone(),
            secrets: entry
                .secrets
                .iter()
                .map(|s| forge_flowd_protocol::SecretSourceEntry {
                    name: s.name.clone(),
                    file: s.file.clone(),
                })
                .collect(),
            mounts: entry.mounts.clone(),
            network_rules: entry.network_rules.clone(),
            allowed_parameters: entry.allowed_parameters.clone(),
            defaults: entry.defaults.clone(),
            runtime_limits: entry.runtime_limits.clone(),
            policy_version: entry.policy_version.clone(),
            allow_submodules: entry.allow_submodules,
            trusted_executors: entry.trusted_executors.clone(),
            revoked_keys: entry.revoked_keys.clone(),
            receipt_freshness_seconds: entry.receipt_freshness_seconds,
            ancestry_rule: entry.ancestry_rule,
            pinned_policy: entry.pinned_policy.clone(),
        };
        if projects.insert(entry.project_id.clone(), project).is_some() {
            return Err(format!("duplicate registered project {}", entry.project_id));
        }
    }
    Ok(projects)
}
