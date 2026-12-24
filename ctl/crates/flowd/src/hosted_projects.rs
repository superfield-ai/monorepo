//! Projects that a trusted host admits while flowd runs.
//!
//! ```yaml
//! hosted_projects:
//!   admissions_dir: /srv/forge/admissions       # one file per project: <project uuid>.json
//!   repositories_root: /srv/forge/repositories  # a project's repository is <root>/<tenant uuid>/<name>.git
//!   parent_sessions: [forge-hosted-plan, forge-hosted-executor]
//!   template:                                   # a `projects:` entry without `project_id` and `repository`
//!     protected_destination: refs/heads/main
//!     gate_flow: {name: gate, path: .forgectl/gate.yaml, digest: "sha256:..."}
//!     image: ...
//!     builder_image: ...
//!     policy_version: ...
//!     execution_profile: ...
//!   check_reuse:                                # optional: shadow predictions for every hosted project
//!     max_age_hours: 720
//! ```
//!
//! An admission file is `<admissions_dir>/<project uuid>.json`, and holds exactly
//! `{"project_id": "<uuid>", "repository": "<tenant uuid>/<name>.git"}`. The operator's rule hands admission to
//! whoever may write that directory. The file says only which repository under `repositories_root` the project has.
//! Every other fact of the project is the operator's template.
//!
//! A project admitted this way has no `workflow_registration` and no `attempt_readers` entry. Instead, a session
//! may register its workflows and read its attempts when it is a live child of one of `parent_sessions` and the
//! child is bound to that one project. A child bound to project A is refused for project B, and the unbound parent is
//! refused for every project. `workflow_secrets` has no entry for such a project: its workflows get no secret.
//! `check_reuse` has no entry for it either. With `hosted_projects.check_reuse`, flowd predicts in shadow for each step
//! of each run of such a project, from the inputs the step declares ([`crate::check_reuse_inputs`]). That section has
//! no `mode` and no `owner_approval`: it is shadow only, every step runs, and nothing can turn a reuse on through it.

// Plan: forge prototype plan, owner decision 21 (23 December 2026): a project that Platform starts by itself is
//       connected to the deployment's flowd with no operator step, and flowd keeps the projects apart.
// Intent: flowd loads `projects:` once, and its grants name fixed session ids. A project that appears later needs a
//         rule the operator writes once, and a grant that follows the project a session is bound to.
// Approach: one lazy lookup behind `AttemptEngine::project`, fed by a file per project. The grant reads the
//           session's own record in the durable store, so the binding flowd made at `CreateChildSession` decides.
// Status: implemented, compile only, untested. Off without a `hosted_projects:` section: every lookup and every
//         grant answers as before.
use crate::config::RegisteredProjectYaml;
use crate::execution::AttemptEngine;
use forge_flowd_protocol::RegisteredProject;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The most bytes an admission file may have.
const MAX_ADMISSION_BYTES: u64 = 4096;
/// Stands in for `project_id` and `repository` while the template alone is validated.
const PLACEHOLDER: &str = "hosted-projects-template";

/// The `hosted_projects:` section of `policy.yaml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedProjectsRule {
    pub admissions_dir: PathBuf,
    pub repositories_root: PathBuf,
    /// The enrolled sessions whose project-bound children act for a hosted project.
    pub parent_sessions: Vec<String>,
    pub template: HostedProjectTemplate,
    /// Shadow predictions for every hosted project. Absent, none is made.
    #[serde(default)]
    pub check_reuse: Option<HostedReuse>,
    /// The image of a hosted project that is not the template's, by project id. The operator names each one, such
    /// as a base with a compiler for one project. Absent, every hosted project has the template's image.
    #[serde(default)]
    pub images: std::collections::BTreeMap<String, String>,
}

/// `hosted_projects.check_reuse`. It has no mode: a hosted project's predictions are a log, and every step runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedReuse {
    /// How old the run may be whose result a prediction names. From 1 to 720.
    pub max_age_hours: u64,
}

/// A `projects:` entry without `project_id` and `repository`. It is parsed as a `projects:` entry is, with
/// placeholders for the two, so the two shapes cannot drift apart. A scalar keeps its YAML type on the way: write
/// `policy_version: "7"`, not `policy_version: 7`.
#[derive(Debug, Clone)]
pub struct HostedProjectTemplate(RegisteredProjectYaml);

impl<'de> Deserialize<'de> for HostedProjectTemplate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut value = serde_json::Value::deserialize(deserializer)?;
        let map = value
            .as_object_mut()
            .ok_or_else(|| D::Error::custom("hosted_projects.template must be a mapping"))?;
        for key in ["project_id", "repository"] {
            if map.contains_key(key) {
                return Err(D::Error::custom(format!(
                    "hosted_projects.template must not set `{key}`: the admission file of each project gives it"
                )));
            }
        }
        // The keys a `projects:` entry retired are refused here as well (`config::refuse_retired_policy_keys`).
        for key in ["gate_workflow", "policy_adoption"] {
            if map.contains_key(key) {
                return Err(D::Error::custom(format!(
                    "hosted_projects.template: `{key}` is retired: pin the gate flow file with `gate_flow`"
                )));
            }
        }
        if let Some(pinned) = map.get("pinned_policy") {
            for key in ["steps", "workflow"] {
                if pinned.get(key).is_some() {
                    return Err(D::Error::custom(format!(
                        "hosted_projects.template: `pinned_policy.{key}` is retired"
                    )));
                }
            }
        }
        map.insert("project_id".into(), PLACEHOLDER.into());
        map.insert("repository".into(), PLACEHOLDER.into());
        let entry: RegisteredProjectYaml = serde_json::from_value(value)
            .map_err(|e| D::Error::custom(format!("hosted_projects.template: {e}")))?;
        Ok(HostedProjectTemplate(entry))
    }
}

impl HostedProjectTemplate {
    /// The execution profile every hosted project runs under.
    pub fn execution_profile(&self) -> &str {
        &self.0.execution_profile
    }
}

impl HostedProjectsRule {
    /// The line `main.rs` logs at startup when the rule is on.
    pub fn startup_line(&self) -> String {
        format!(
            "flowd: hosted projects are on: admissions in {}, repositories under {}, parent sessions {}",
            self.admissions_dir.display(),
            self.repositories_root.display(),
            self.parent_sessions.join(", ")
        )
    }
}

/// Refuse a rule that names a relative directory, no parent session, or a template a `projects:` entry could not be.
pub fn validate(rule: &HostedProjectsRule) -> Result<(), String> {
    let refuse = |why: String| Err(format!("hosted_projects: {why}"));
    for (key, dir) in [
        ("admissions_dir", &rule.admissions_dir),
        ("repositories_root", &rule.repositories_root),
    ] {
        if !dir.is_absolute() {
            return refuse(format!("`{key}` must be an absolute path"));
        }
    }
    if let Some(reuse) = &rule.check_reuse {
        if !(1..=crate::check_reuse::MAX_AGE_HOURS).contains(&reuse.max_age_hours) {
            return refuse("`check_reuse.max_age_hours` must be from 1 to 720".into());
        }
    }
    let sessions = &rule.parent_sessions;
    if sessions.is_empty() || sessions.iter().any(|s| s.trim().is_empty()) {
        return refuse(
            "`parent_sessions` must name each enrolled session whose children act for a project"
                .into(),
        );
    }
    // An application workflow needs its project in the authority's request policy, which is built once at startup
    // (`execution::application_request_policy`). A project that appears later is not in it.
    if rule.template.0.application.is_some() {
        return refuse(
            "`template.application` is not supported: a hosted project runs registered workflows"
                .into(),
        );
    }
    crate::execution::validate_registered_projects(std::slice::from_ref(&rule.template.0))
        .map(|_| ())
        .or_else(|e| refuse(format!("template: {e}")))
}

/// The rule, and the projects admitted under it since this daemon started.
pub struct HostedProjects {
    rule: HostedProjectsRule,
    /// Each admitted project is one small allocation that lives as long as the daemon (`Box::leak`). That keeps
    /// `AttemptEngine::project` answering a plain reference, as it does for a project of `projects:`. The number of
    /// leaks is bounded by the number of admission files with a repository behind them.
    admitted: Mutex<HashMap<String, &'static RegisteredProject>>,
}

impl HostedProjects {
    pub fn new(rule: HostedProjectsRule) -> Self {
        HostedProjects {
            rule,
            admitted: Mutex::new(HashMap::new()),
        }
    }

    /// The project `project_id`, admitted now when it was not yet. `None` when the id cannot be a hosted
    /// project's, so no file is looked for. A refusal is not remembered: the file may appear later.
    pub(crate) fn admit(
        &self,
        project_id: &str,
    ) -> Option<Result<&'static RegisteredProject, String>> {
        if !uuid_shaped(project_id) {
            return None;
        }
        let mut admitted = self.admitted.lock().unwrap();
        if let Some(project) = admitted.get(project_id) {
            return Some(Ok(project));
        }
        Some(self.read_admission(project_id).map(|project| {
            let project: &'static RegisteredProject = Box::leak(Box::new(project));
            admitted.insert(project_id.to_string(), project);
            project
        }))
    }

    fn read_admission(&self, project_id: &str) -> Result<RegisteredProject, String> {
        // `project_id` is UUID-shaped, so the file name has no separator and no dot segment.
        let path = self.rule.admissions_dir.join(format!("{project_id}.json"));
        let bytes = read_bounded(&path)?;
        let admission: Admission = serde_json::from_slice(&bytes)
            .map_err(|e| format!("the admission file {} is not valid: {e}", path.display()))?;
        if admission.project_id != project_id {
            return Err(format!(
                "the admission file {} names project {}",
                path.display(),
                admission.project_id
            ));
        }
        check_repository_name(&admission.repository)?;
        let root = self.rule.repositories_root.canonicalize().map_err(|e| {
            format!(
                "repositories root {}: {e}",
                self.rule.repositories_root.display()
            )
        })?;
        let repository = self.rule.repositories_root.join(&admission.repository);
        let canonical = repository
            .canonicalize()
            .map_err(|e| format!("repository {}: {e}", repository.display()))?;
        if !canonical.starts_with(&root) || canonical == root {
            return Err(format!(
                "repository {} is not under the repositories root",
                repository.display()
            ));
        }
        if !canonical.is_dir() {
            return Err(format!(
                "repository {} is not a directory",
                repository.display()
            ));
        }
        let repository = canonical
            .to_str()
            .ok_or_else(|| format!("repository {} is not UTF-8", canonical.display()))?;
        let mut entry = self.rule.template.0.clone();
        entry.project_id = project_id.to_string();
        entry.repository = repository.to_string();
        if let Some(image) = self.rule.images.get(project_id) {
            entry.image = image.clone();
        }
        crate::execution::validate_registered_projects(std::slice::from_ref(&entry))?
            .remove(project_id)
            .ok_or_else(|| "the template gave no project".to_string())
    }
}

/// What an admission file holds. Nothing in it sets policy.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    project_id: String,
    repository: String,
}

/// Read at most [`MAX_ADMISSION_BYTES`] of a regular file.
fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let describe = |e: std::io::Error| format!("no admission: {}: {e}", path.display());
    let meta = std::fs::metadata(path).map_err(describe)?;
    if !meta.is_file() {
        return Err(format!(
            "no admission: {} is not a regular file",
            path.display()
        ));
    }
    let file = std::fs::File::open(path).map_err(describe)?;
    let mut bytes = Vec::new();
    file.take(MAX_ADMISSION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(describe)?;
    if bytes.len() as u64 > MAX_ADMISSION_BYTES {
        return Err(format!(
            "the admission file {} has more than {MAX_ADMISSION_BYTES} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

/// A lowercase hyphenated UUID: 8-4-4-4-12 hex digits.
fn uuid_shaped(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// `<tenant uuid>/<name>.git`: two components, and a name of 1 to 64 safe characters that does not start with a dot.
fn check_repository_name(repository: &str) -> Result<(), String> {
    let refuse = |why: &str| Err(format!("repository {repository:?} {why}"));
    let mut parts = repository.split('/');
    let (Some(tenant), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return refuse("must be `<tenant uuid>/<name>.git`");
    };
    if !uuid_shaped(tenant) {
        return refuse("must start with a lowercase hyphenated tenant UUID");
    }
    let safe = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('.')
        || !name.ends_with(".git")
        || !name.bytes().all(safe)
    {
        return refuse(
            "must end in a name of 1 to 64 characters of [A-Za-z0-9._-] that ends in `.git` and starts with no dot",
        );
    }
    Ok(())
}

impl AttemptEngine {
    /// The shadow entry `hosted_projects.check_reuse` stands for, when `project_id` is a hosted project.
    pub(crate) fn hosted_reuse_grant(
        &self,
        project_id: &str,
    ) -> Option<crate::check_reuse::ReuseGrant> {
        let reuse = self.hosted.as_ref()?.rule.check_reuse.as_ref()?;
        self.is_hosted_project(project_id)
            .then(|| crate::check_reuse::ReuseGrant {
                project_id: project_id.to_string(),
                mode: crate::check_reuse::ReuseMode::Shadow,
                steps: Vec::new(),
                max_age_hours: reuse.max_age_hours,
                cleared_misses: Vec::new(),
                flake_audits: None,
                owner_approval: None,
                registered_workflows: true,
            })
    }

    /// Whether `project_id` is a project of the hosted rule, and not one of `projects:`. A project of `projects:`
    /// always keeps the operator's own grants.
    pub(crate) fn is_hosted_project(&self, project_id: &str) -> bool {
        !self.is_static_project(project_id)
            && self
                .hosted
                .as_ref()
                .and_then(|hosted| hosted.admit(project_id))
                .is_some_and(|admitted| admitted.is_ok())
    }

    /// Whether `session_id` acts for the hosted project `project_id`: a session that is not revoked, that flowd
    /// bound to this project, and whose parent the operator named. The unbound parent itself is refused.
    pub(crate) fn hosted_session_allowed(&self, project_id: &str, session_id: &str) -> bool {
        let Some(hosted) = &self.hosted else {
            return false;
        };
        if !self.is_hosted_project(project_id) {
            return false;
        }
        let Ok(Some(session)) = self.durable.get_session(session_id) else {
            return false;
        };
        session.revoked_at.is_none()
            && session.project_id.as_deref() == Some(project_id)
            && session
                .parent_session_id
                .as_ref()
                .is_some_and(|parent| hosted.rule.parent_sessions.contains(parent))
    }
}
