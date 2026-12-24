//! Who files a run, how runs are listed, and what counts as green (forge plan §4.3).

use serde_json::{json, Value};
use uuid::Uuid;

use super::code::CommitRow;
use super::members::QueueFiling;
use super::workflows::{is_sha256, ResolvedWorkflow, WorkflowDigest};
use super::{Component, ForgeError, ProjectRef, RepoRef, Unsupported};
use crate::ci_receipt::{is_reuse, verify, Binding, TrustedKeys};

// Plan: platform-forge-serial-queue and platform-forge-queue-actor-and-billing (forge plan §4.3 "What starts a
//       run"; decision 2; §4.10 CI)
// Intent: two callers file a run: an agent, for a commit, and the queue, for a candidate. A push alone starts
//         nothing.
// Approach: a run is the `ci` service request `requests.rs` already admits (`POST /v1/ci/runs`), with one more kind
//           of requester. That route pins a `workflow_digest`, which is the digest of the flowd manifest. A
//           manifest holds its commit, so the pin is new for every commit and is not the registered version's
//           name. `WorkflowRegistry::resolve` answers one from the other. The `ManifestDigest` below keeps the two
//           apart.
// Status: the agent path is implemented, compile only, untested. With the forge on, `POST /v1/ci/runs` takes a
//         `workflow_version` in place of the digest, and `requests.rs` resolves it and pins both. This trait has no
//         implementation but `flow::Unbuilt`, because only the executable reaches the database. The queue path refuses:
//         no code files a run without an agent.
/// Who filed a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunCaller {
    Agent {
        agent_id: Uuid,
    },
    /// `system:forge-queue`, for a ticket one agent entered.
    Queue(QueueFiling),
}

/// The digest of the manifest flowd resolves for one commit under one workflow: what a run pins today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestDigest(String);

impl ManifestDigest {
    pub fn parse(text: &str) -> Option<ManifestDigest> {
        is_sha256(text).then(|| ManifestDigest(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A run to file: one commit and one registered workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequest {
    pub project: ProjectRef,
    pub repo: RepoRef,
    /// The full object id of the commit under test.
    pub commit_oid: String,
    pub workflow: WorkflowDigest,
    pub caller: RunCaller,
}

/// A filed run: the service request's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunRef {
    pub request_id: Uuid,
}

// Plan: platform-forge-ci-lists (forge plan §4.3 "Adds"; `platform/docs/ui-scheme.md` proposes `GET /v1/ci/runs`)
// Intent: list a project's workflows and runs with what a reader needs and no logs.
// Approach: a row copies what `GET /v1/requests/<id>` already shows for a CI request (`ci_runs.rs`, rule 7). The
//           rows live in the executable's `service_requests` table, which only the executable can query.
// Status: the list is implemented, compile only, untested. `src/forge_worker.rs` (`runs`) reads the rows from
//         `service_requests`, because only the executable can. `CiRuns::list` here still refuses. A row is a copy for
//         display. It is never proof of green: only `ProtectedGreen` is.
/// What a run's row says about its result. A display copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunView {
    Queued,
    Running,
    Failed {
        summary: String,
    },
    Canceled,
    /// A cancel is asked for and not yet confirmed.
    Canceling,
    /// The result is not known. A success with no stored receipt is one of these, never a green.
    Unknown,
    /// The request succeeded and a protected receipt is stored for it. The digest is the receipt's.
    GreenByReceipt {
        receipt_digest: String,
    },
    /// Green, and no check ran for it: protected flowd let the run `reused_execution` stand. It lands nothing.
    GreenByReuse {
        receipt_digest: String,
        reused_execution: String,
    },
}

impl RunView {
    /// The word a page prints.
    pub fn as_str(&self) -> &'static str {
        match self {
            RunView::Queued => "queued",
            RunView::Running => "running",
            RunView::Failed { .. } => "failed",
            RunView::Canceled => "canceled",
            RunView::Canceling => "canceling",
            RunView::Unknown => "unknown",
            RunView::GreenByReceipt { .. } => "green",
            RunView::GreenByReuse { .. } => "reused",
        }
    }
}

/// One row of the runs list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub run: RunRef,
    pub commit: CommitRow,
    /// The digest admission pinned. `None` when the stored request holds none.
    pub manifest: Option<ManifestDigest>,
    /// The registered workflow the run was filed for. `None` when the caller named a manifest digest instead.
    pub workflow: Option<WorkflowDigest>,
    pub view: RunView,
    /// The agent the run names and its usage row records. For a queue's run it is the agent that entered the ticket.
    pub requested_by: Option<String>,
    /// The run's `operation` label. The queue's own runs say `queue-candidate`.
    pub operation: Option<String>,
    /// What flowd reported really ran the run's steps and what each used (`ci_runs::facts_of`). `None` when
    /// nothing was reported.
    pub ran: Option<Value>,
    /// The summary of Sharp's trace of the run (owner decision 24): the mode, the causes, each check, the counts and
    /// the trace's digest. `None` for a run that asked for no selection, or has not ended.
    pub selection: Option<Value>,
}

impl RunRow {
    /// A few words on what the run selected, or an empty text for a run that asked for no selection.
    pub fn selection_line(&self) -> String {
        let Some(s) = &self.selection else {
            return String::new();
        };
        let checks = s["checks"].as_array().cloned().unwrap_or_default();
        let count = |run: &str| checks.iter().filter(|c| c["run"] == run).count();
        match s["mode"].as_str() {
            Some("selected") => format!(
                "SELECTED by trace: {} of about {} tests, {} check(s) not reached. ",
                s["tests_selected"].as_u64().unwrap_or(0),
                s["tests_in_tree_by_text_scan"]
                    .as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                count("not_reached"),
            ),
            Some("everything") => format!(
                "everything ran ({}). ",
                s["everything_because"]
                    .as_array()
                    .and_then(|c| c.first())
                    .and_then(Value::as_str)
                    .unwrap_or("no cause named")
            ),
            _ => "selection asked, no trace reported. ".to_string(),
        }
    }

    /// One line for a page: the runtime, then the sums of what the steps used.
    pub fn ran_line(&self) -> String {
        let Some(ran) = &self.ran else {
            return "not recorded".to_string();
        };
        let steps = ran["steps"].as_array().cloned().unwrap_or_default();
        let sum = |part: &str, key: &str| -> u64 {
            steps.iter().filter_map(|s| s[part][key].as_u64()).sum()
        };
        let peak = steps
            .iter()
            .filter_map(|s| s["usage"]["memory_peak_bytes"].as_u64())
            .max()
            .unwrap_or(0);
        // The bound that ended a step comes first: a page cuts a long cell at its end.
        let mut line = match steps.iter().find_map(|s| s["stopped"]["limit"].as_str()) {
            Some(limit) => format!("stopped: {limit}. "),
            None => String::new(),
        };
        line.push_str(&self.selection_line());
        line.push_str(ran["runtime"].as_str().unwrap_or("unknown"));
        if let Some(profile) = steps.iter().find_map(|s| s["profile"].as_str()) {
            line.push_str(&format!(" {profile}"));
        }
        if steps.iter().any(|s| s["usage"].is_object()) {
            line.push_str(&format!(
                ": cpu {} ms, peak {} KiB, wrote {} KiB",
                sum("usage", "cpu_usec") / 1000,
                peak / 1024,
                sum("disk", "bytes_written") / 1024
            ));
        }
        line
    }
}

// Plan: platform-forge-serial-queue (forge plan §4.9 step 8; decision 2; PRD P5); it waits on
//       flowd-protected-install-on-hosted-platform
// Intent: the queue lands a candidate only on a green that a protected flowd receipt backs, bound to that exact
//         commit and workflow.
// Approach: `ProtectedGreen` has private fields, and `prove` is the only function that makes one. It runs the receipt
//           verifier (`ci_receipt.rs`) again on the receipt the dispatcher stored, with the keys the operator trusts
//           and the clock of now. So a key taken away, a stale receipt, a developer receipt or another commit refuses
//           at the landing, even when the run was green before. The executable is another crate, so it can ask for a
//           proof and can never make one. `queue::MergeEngine::land` and `queue::MergeQueue::admit` take it.
// Status: implemented, and tested by `platform/tests/forge_landing.rs` with a flowd that is no install. No
//         protected flowd is installed on any host yet, so no receipt passes and every landing is refused in practice.
/// Proof that one run is green by a protected receipt, for one commit of one project under one workflow. It is not
/// `Clone`: one proof is for one landing.
#[derive(Debug)]
pub struct ProtectedGreen {
    project: ProjectRef,
    run: RunRef,
    commit_oid: String,
    workflow: WorkflowDigest,
    manifest: ManifestDigest,
    policy_version: String,
    receipt_digest: String,
    /// flowd's attempt, as its receipt names it.
    execution_id: String,
    /// The install profile the receipt names. Anything but `protected` or `protected-closed-account` got here only
    /// through the prototype setting, and is shown as unprotected wherever the landing is shown.
    install_profile: String,
}

/// What Platform stored for a run it ended as green.
#[derive(Debug, Clone, Copy)]
pub struct StoredGreen<'a> {
    pub run: RunRef,
    /// The commit admission pinned.
    pub commit_oid: &'a str,
    /// The manifest digest admission pinned.
    pub manifest: &'a str,
    pub policy_version: &'a str,
    pub receipt_digest: &'a str,
    /// The receipt's payload and signature.
    pub receipt: &'a Value,
}

impl ProtectedGreen {
    /// Prove that `stored` is green for exactly what `resolved` names: one commit under one registered workflow, as
    /// flowd resolves it now. `now` is in seconds since the Unix epoch. Any doubt is a refusal.
    pub fn prove(
        project: &ProjectRef,
        resolved: &ResolvedWorkflow,
        stored: &StoredGreen<'_>,
        keys: &TrustedKeys,
        now: u64,
        // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14): the project's forge configuration has
        // `prototype_only_accept_unprotected_flowd_receipt`. Not a product setting.
        prototype_unprotected_ok: bool,
    ) -> Result<ProtectedGreen, ForgeError> {
        let refuse = |why: &str| Err(ForgeError::failed("forge_no_protected_green", why));
        // Trunk needs a run of the candidate itself. ctl reads that very attempt from flowd, and a reuse has none.
        if is_reuse(stored.receipt) {
            return refuse("a_reused_result_lands_nothing");
        }
        if stored.commit_oid != resolved.commit_oid {
            return refuse("run_of_another_commit");
        }
        // The manifest holds the workflow and the commit, so an equal digest is a run of this very workflow.
        if stored.manifest != resolved.manifest.as_str() {
            return refuse("run_of_another_workflow");
        }
        if stored.policy_version != resolved.policy_version {
            return refuse("run_under_another_policy");
        }
        let project_id = project.project.to_string();
        let binding = Binding {
            project_id: &project_id,
            commit_sha: &resolved.commit_oid,
            workflow_digest: resolved.manifest.as_str(),
            policy_version: &resolved.policy_version,
            prototype_unprotected_ok,
        };
        let verified = match verify(Some(stored.receipt), &binding, keys, now) {
            Ok(verified) => verified,
            Err(why) => return refuse(why),
        };
        if verified.digest != stored.receipt_digest {
            return refuse("receipt_is_not_the_stored_one");
        }
        Ok(ProtectedGreen {
            project: *project,
            run: stored.run,
            commit_oid: verified.source_oid,
            workflow: resolved.version.clone(),
            manifest: resolved.manifest.clone(),
            policy_version: verified.policy_version,
            receipt_digest: verified.digest,
            execution_id: verified.execution_id,
            install_profile: verified.install_profile,
        })
    }

    /// Prove again the green that `begun` recorded, for the landing that was cut off after it. The stored receipt is
    /// verified whole, with the keys trusted now, and only its age is measured at the moment that landing began.
    pub fn prove_begun(
        begun: &BegunLanding,
        stored: &StoredGreen<'_>,
        keys: &TrustedKeys,
        prototype_unprotected_ok: bool,
    ) -> Result<ProtectedGreen, ForgeError> {
        if stored.run != begun.run || stored.receipt_digest != begun.receipt_digest {
            return Err(ForgeError::failed(
                "forge_no_protected_green",
                "receipt_is_not_the_one_the_landing_began_with",
            ));
        }
        let resolved = ResolvedWorkflow {
            version: begun.workflow.clone(),
            commit_oid: begun.commit_oid.clone(),
            manifest: begun.manifest.clone(),
            required_step_ids: Vec::new(),
            policy_version: begun.policy_version.clone(),
        };
        ProtectedGreen::prove(
            &begun.project,
            &resolved,
            stored,
            keys,
            begun.proven_at,
            prototype_unprotected_ok,
        )
    }

    pub fn execution_id(&self) -> &str {
        &self.execution_id
    }

    pub fn run(&self) -> RunRef {
        self.run
    }

    pub fn commit_oid(&self) -> &str {
        &self.commit_oid
    }

    pub fn workflow(&self) -> &WorkflowDigest {
        &self.workflow
    }

    pub fn receipt_digest(&self) -> &str {
        &self.receipt_digest
    }

    /// The install profile of the flowd that signed the receipt.
    pub fn install_profile(&self) -> &str {
        &self.install_profile
    }

    /// True when the receipt is not from a protected install: a landing the prototype setting let through
    /// (forge prototype plan, owner decisions 12 and 14). The API reply, the audit record and the QUEUE page say so.
    pub fn unprotected(&self) -> bool {
        !matches!(
            self.install_profile.as_str(),
            "protected" | "protected-closed-account"
        )
    }

    /// Refuse a landing of any other commit, or in any other project.
    pub fn require(&self, project: &ProjectRef, commit_oid: &str) -> Result<(), ForgeError> {
        if self.project == *project && self.commit_oid == commit_oid {
            return Ok(());
        }
        Err(ForgeError::failed(
            "forge_no_protected_green",
            "the proof is for another commit or another project",
        ))
    }
}

// Plan: platform-forge-serial-queue (forge plan §4.9 step 8; PRD P5)
// Intent: a landing that moved the plan's trunk and not the remote's can be finished after its receipt is a day old. The
//         queue would stay stopped otherwise.
// Approach: Platform writes this record into the append-only audit log after it proved the green and before it asks ctl
//           to land. Later it is Platform's own word that this very landing began in time. It is no green: `prove_begun`
//           still needs the receipt, and `queue.finish_landing` still needs ctl to say that it landed the candidate.
// Status: implemented and tested (`platform/tests/forge_landing.rs`). A landing from before this record existed has none, and it is refused.
/// One landing that began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BegunLanding {
    pub project: ProjectRef,
    pub repository: String,
    /// Where the remote's trunk was.
    pub base_oid: String,
    pub commit_oid: String,
    pub run: RunRef,
    workflow: WorkflowDigest,
    manifest: ManifestDigest,
    policy_version: String,
    receipt_digest: String,
    /// The install profile of the receipt's flowd, and whether that is an unprotected one (prototype only).
    pub install_profile: String,
    pub unprotected: bool,
    /// Seconds since the Unix epoch.
    proven_at: u64,
}

impl BegunLanding {
    pub fn new(
        green: &ProtectedGreen,
        repo: &RepoRef,
        base_oid: &str,
        proven_at: u64,
    ) -> BegunLanding {
        BegunLanding {
            project: green.project,
            repository: repo.name.clone(),
            base_oid: base_oid.to_string(),
            commit_oid: green.commit_oid.clone(),
            run: green.run,
            workflow: green.workflow.clone(),
            manifest: green.manifest.clone(),
            policy_version: green.policy_version.clone(),
            receipt_digest: green.receipt_digest.clone(),
            install_profile: green.install_profile.clone(),
            unprotected: green.unprotected(),
            proven_at,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "repository": self.repository,
            "base_oid": self.base_oid,
            "commit_oid": self.commit_oid,
            "request_id": self.run.request_id.to_string(),
            "workflow_version": self.workflow.as_str(),
            "manifest_digest": self.manifest.as_str(),
            "policy_version": self.policy_version,
            "receipt_digest": self.receipt_digest,
            "receipt_install_profile": self.install_profile,
            "unprotected": self.unprotected,
            "proven_at": self.proven_at,
        })
    }

    /// Read a record of `project` back. `None` for anything that is not whole.
    pub fn from_json(project: &ProjectRef, doc: &Value) -> Option<BegunLanding> {
        let text = |key: &str| doc[key].as_str().filter(|v| !v.is_empty());
        Some(BegunLanding {
            project: *project,
            repository: text("repository")?.to_string(),
            base_oid: text("base_oid")?.to_string(),
            commit_oid: text("commit_oid")?.to_string(),
            run: RunRef {
                request_id: Uuid::parse_str(text("request_id")?).ok()?,
            },
            workflow: WorkflowDigest::parse(text("workflow_version")?)?,
            manifest: ManifestDigest::parse(text("manifest_digest")?)?,
            policy_version: text("policy_version")?.to_string(),
            receipt_digest: text("receipt_digest")?.to_string(),
            // A record from before the prototype setting names no profile: only a protected receipt passed then.
            install_profile: text("receipt_install_profile")
                .unwrap_or("protected")
                .to_string(),
            unprotected: doc["unprotected"].as_bool().unwrap_or(false),
            proven_at: doc["proven_at"].as_u64()?,
        })
    }
}

/// Files, lists and proves runs.
pub trait CiRuns {
    fn file(&self, request: &RunRequest) -> Result<RunRef, ForgeError>;
    fn list(&self, project: &ProjectRef) -> Result<Vec<RunRow>, ForgeError>;
    /// The proof that `run` is green for exactly `commit_oid`. Any doubt is a refusal.
    fn protected_green(&self, run: &RunRef, commit_oid: &str)
        -> Result<ProtectedGreen, ForgeError>;
}

/// The refusal of a run filed or listed through this library.
pub(super) fn unbuilt() -> ForgeError {
    Unsupported::new(
        "forge_ci_seam_unbuilt",
        Component::Platform,
        "platform-forge-ci-lists and platform-forge-serial-queue",
    )
    .into()
}

/// The refusal to prove a green.
pub(super) fn no_green() -> ForgeError {
    Unsupported::new(
        "forge_no_protected_green",
        Component::Ctl,
        "flowd-protected-install-on-hosted-platform",
    )
    .because("no protected flowd install exists, so no receipt can make a run green")
    .into()
}
