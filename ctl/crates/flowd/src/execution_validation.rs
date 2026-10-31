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
        let application = match &entry.application {
            None => None,
            Some(app) => Some(validate_application(entry, app)?),
        };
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
            application,
        };
        if projects.insert(entry.project_id.clone(), project).is_some() {
            return Err(format!("duplicate registered project {}", entry.project_id));
        }
    }
    Ok(projects)
}

/// An application graph registration is a different kind of project: it
/// can never be a gate. The registration must name its owner and at least
/// one full source object id, and may not carry any gate machinery.
fn validate_application(
    entry: &crate::config::RegisteredProjectYaml,
    app: &crate::config::ApplicationWorkflowYaml,
) -> Result<forge_flowd_protocol::ApplicationWorkflowRegistration, String> {
    let id = &entry.project_id;
    if app.application.trim().is_empty() {
        return Err(format!("project {id}: application workflow has an empty application name"));
    }
    if app.source_oids.is_empty() {
        return Err(format!(
            "project {id}: application workflow registers no source objects (a caller could name nothing)"
        ));
    }
    for oid in &app.source_oids {
        if !(oid.len() == 40 || oid.len() == 64) || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "project {id}: application source object is not a full git object id: {oid}"
            ));
        }
    }
    if entry.policy_adoption.is_some() {
        return Err(format!(
            "project {id}: an application workflow cannot adopt steps from source (policy_adoption)"
        ));
    }
    if entry.pinned_policy.is_some() {
        return Err(format!(
            "project {id}: an application workflow cannot carry a pinned gate policy"
        ));
    }
    if !entry.trusted_executors.is_empty() || entry.ancestry_rule.is_some() {
        return Err(format!(
            "project {id}: an application workflow is never a protected gate (no trusted_executors or ancestry_rule)"
        ));
    }
    Ok(forge_flowd_protocol::ApplicationWorkflowRegistration {
        application: app.application.clone(),
        source_oids: app.source_oids.iter().map(|o| o.to_ascii_lowercase()).collect(),
    })
}

/// Refuse an application graph `BeginExecution` that asserts any scope
/// ("Zero Caller-Asserted Scope", `ctl/docs/flowd-transports.md` 11.6). The
/// caller may name the project, an expected digest, a profile that must
/// equal the registered one and a registered source object. Nothing else.
fn admit_application_begin(
    project: &RegisteredProject,
    app: &forge_flowd_protocol::ApplicationWorkflowRegistration,
    intent: &BeginExecutionIntent,
) -> Result<(), ProtocolError> {
    let spec = &intent.spec;
    let deny = |field: &str| {
        Err(ProtocolError::PolicyDenied(format!(
            "application workflow {}: caller-asserted scope refused: `{field}` (project {})",
            app.application, project.project_id
        )))
    };
    if intent.workspace.is_some() {
        return deny("workspace");
    }
    if intent.destination_ref.is_some()
        || intent.staging_ref.is_some()
        || intent.candidate_oid.is_some()
    {
        return deny("candidate binding");
    }
    if !spec.commands.is_empty() {
        return deny("spec.commands");
    }
    if !spec.env.is_empty() {
        return deny("spec.env");
    }
    if !spec.capabilities.is_empty() {
        return deny("spec.capabilities");
    }
    if !spec.secrets.is_empty() {
        return deny("spec.secrets");
    }
    if !spec.cache.is_empty() {
        return deny("spec.cache");
    }
    if spec.max_runtime_seconds != 0 {
        return deny("spec.max_runtime_seconds");
    }
    if spec.resources != forge_flowd_protocol::ResourceLimits::default() {
        return deny("spec.resources");
    }
    let oid = spec.source_oid.to_ascii_lowercase();
    if !app.source_oids.iter().any(|r| *r == oid) {
        return Err(ProtocolError::PolicyDenied(format!(
            "application workflow {}: source object {} is not registered for project {}",
            app.application, spec.source_oid, project.project_id
        )));
    }
    Ok(())
}

/// Extend the request policy with the application graph projects: for them
/// the engine, not a fixed per-project digest, compares the caller's
/// expected workflow digest with the manifest it resolves
/// (`resolve_manifest`). Projects that are gates are untouched and keep the
/// deny-by-default digest rule.
pub fn application_request_policy(
    projects: &HashMap<String, RegisteredProject>,
    mut policy: forge_flowd_proto_grpc::RequestPolicy,
) -> forge_flowd_proto_grpc::RequestPolicy {
    let mut ids: Vec<&String> = projects
        .iter()
        .filter(|(_, p)| p.application.is_some())
        .map(|(id, _)| id)
        .collect();
    ids.sort();
    for id in ids {
        policy = policy.defer_workflow_digest_to_engine(id);
    }
    policy
}
