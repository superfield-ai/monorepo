//! The service behind `forgectl-hosted-plan` (`ctl-hosted-plan-adapter`): one project's plan store, served one
//! checked call at a time.
//!
//! A ticket is a feature. A write loads the store fresh, runs forgectl's own command on it
//! ([`forgectl::execute_command`]) and saves once, so the store's lock, its per-entity conflict check and the
//! compare-and-swap on the plan branch decide between writers. This crate adds what an HTTP caller needs on top:
//! the revision a write must name, the record that makes a repeat the same call, and the member's name on the commit.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use forge_ci::hosted_plan_adapter::PlanService;
use forge_core::attempt_proof::{self, AttemptPin, AttemptSaid, LandingKeys};
use forge_core::batches::BatchRecord;
use forge_core::config::{Config, Overrides};
use forge_core::exit::EXIT_CAPABILITY;
use forge_core::hosted_plan::{
    self, HostedPlanCall, HostedPlanError, HostedPlanReply, HostedPlanRequest,
    HostedPlanUnsupported, HostedState, HostedTicket, HostedWithdrawal, QueuePolicy, TicketFields,
};
use forge_core::plan::schema::QUEUE_POLICY_FORMAT_VERSION;
use forge_core::plan::{find_noted_commit, CommitNote, SaveOutcome};
use forge_core::{claim_state, ClaimState, Database, FeatureKind, FeatureStatus};
use forge_flowd_protocol::OperationId;
use forge_workflow::hosted_queue::{self as queue, CandidateComposer, PlainGit};
use forgectl::{now_secs, Commands};

mod flowd_calls;
mod remote;
pub use flowd_calls::FlowdCalls;
pub use remote::Remote;

/// The trailer that names a hosted call on the plan commit it made.
pub const CALL_TRAILER: &str = "Hosted-Call";
/// The trailer that digests the call, so one `call_id` cannot name two calls.
pub const DIGEST_TRAILER: &str = "Hosted-Digest";
/// The trailer that names the member the hosted service authenticated.
pub const MEMBER_TRAILER: &str = "Hosted-Member";
/// The trailer that holds the reply, for a caller that lost it.
pub const RESULT_TRAILER: &str = "Hosted-Result";

/// The trailer that names the ticket a call opened.
pub const OPENED_TRAILER: &str = "Hosted-Opened";
/// The trailer beside it: the commit trunk was at then.
pub const TRUNK_TRAILER: &str = "Hosted-Trunk";

/// How often the one move at the start gives way to another writer.
const SHARE_ATTEMPTS: usize = 20;

type Answer = Result<HostedPlanReply, HostedPlanError>;

/// One project's plan store.
pub struct StoreService {
    project: String,
    flags: Overrides,
    store: PathBuf,
    /// Merges the tickets of a candidate.
    composer: Box<dyn CandidateComposer>,
    /// The flowd that holds the project's workflows. `None` refuses those calls.
    flowd: Option<FlowdCalls>,
    /// Where agents push and candidates are published. `None` works on the checkout as it is.
    remote: Option<Remote>,
    /// One write at a time in this process, so a repeat that arrives while the first is still running waits for it
    /// and then finds its record. Writers in other processes are the store's to arbitrate.
    writing: Mutex<()>,
}

impl StoreService {
    /// Open the plan of the checkout this process stands in, or the one `db` names. A store that is not there is
    /// refused: a service that made one would answer for a plan nobody wrote.
    ///
    /// `share_records` moves the plan's queue and batch records out of `local.json` for good. Without it a plan that
    /// was not shared before stays as it is, and its queue calls are refused.
    pub fn open(
        project: &str,
        db: Option<PathBuf>,
        share_records: bool,
    ) -> Result<StoreService, String> {
        forge_core::plan::schema::validate_entity_id("project", project)?;
        let flags = Overrides {
            trunk: None,
            plan_path: db,
        };
        let config = forge_core::config::resolve_from_process(&flags)?;
        let store = forgectl::resolve_db_path(&config);
        if !forge_core::plan::is_managed(&store) {
            return Err(format!("no plan store at {}", store.display()));
        }
        let service = StoreService {
            project: project.to_string(),
            flags,
            store,
            composer: Box::new(PlainGit),
            flowd: None,
            remote: None,
            writing: Mutex::new(()),
        };
        if share_records {
            service.share_records()?;
        }
        service.load().map_err(|e| e.to_string())?;
        Ok(service)
    }

    /// Make the queue and batch records plan files, once per plan (`ctl-shared-batch-and-queue-records`). Another writer may be saving, or making the same move, meanwhile.
    fn share_records(&self) -> Result<(), String> {
        for _ in 0..SHARE_ATTEMPTS {
            let mut db = self.load().map_err(|e| e.to_string())?;
            if db.records_shared {
                return Ok(());
            }
            db.share_records();
            db.note_next_commit(CommitNote {
                subject: "share the queue and batch records".into(),
                trailers: Vec::new(),
            });
            match db.save(&self.store) {
                Ok(()) => return Ok(()),
                Err(_) if db.last_save_outcome() == SaveOutcome::Refused => {}
                Err(why) => return Err(why),
            }
        }
        Err("the queue and batch records could not be shared: other writers kept saving".into())
    }

    /// Compose candidates with `composer` in place of plain git, such as Sharp's.
    pub fn with_composer(mut self, composer: Box<dyn CandidateComposer>) -> StoreService {
        self.composer = composer;
        self
    }

    /// Pass the workflow calls on to `flowd`.
    pub fn with_flowd(mut self, flowd: FlowdCalls) -> StoreService {
        self.flowd = Some(flowd);
        self
    }

    /// Read pushed branches from `remote`, and publish candidates there.
    pub fn with_remote(mut self, remote: Remote) -> StoreService {
        self.remote = Some(remote);
        self
    }

    pub fn store(&self) -> &Path {
        &self.store
    }

    /// The store as it is now, under the configuration as it is now.
    fn load(&self) -> Result<Database, HostedPlanError> {
        let config: Config = forge_core::config::resolve_from_process(&self.flags)
            .map_err(HostedPlanError::Failed)?;
        Database::load_with_config(&self.store, config).map_err(HostedPlanError::Failed)
    }

    /// The flowd attempt a call points at. `None` when it names none, or when this program admits by the run ledger alone.
    fn attempt_of(&self, call: &HostedPlanCall) -> Result<Option<Attempt<'_>>, HostedPlanError> {
        let (HostedPlanCall::AdmitCandidate {
            candidate_oid,
            execution_id: Some(id),
            ..
        }
        | HostedPlanCall::ConfirmLanding {
            candidate_oid,
            execution_id: Some(id),
            ..
        }
        | HostedPlanCall::ParkFailedRun {
            candidate_oid,
            execution_id: Some(id),
            ..
        }) = call
        else {
            return Ok(None);
        };
        let Some((flowd, keys)) = self
            .flowd
            .as_ref()
            .and_then(|f| Some((f, f.landing_keys()?)))
        else {
            return Ok(None);
        };
        let execution_id = id
            .parse::<OperationId>()
            .map_err(|e| HostedPlanError::Invalid(format!("execution_id: {e}")))?;
        Ok(Some(Attempt {
            project: &self.project,
            keys,
            execution_id,
            said: flowd.attempt(&self.project, candidate_oid, execution_id)?,
        }))
    }

    fn read(&self, call: &HostedPlanCall) -> Answer {
        let mut db = self.load()?;
        if let HostedPlanCall::ReadTicket { ticket } = call {
            db.thaw_feature(ticket).map_err(HostedPlanError::Failed)?;
        }
        hosted_plan::read(&db, call)
    }

    fn write(&self, request: &HostedPlanRequest) -> Answer {
        let _one = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let digest = digest_of(request)?;
        // These answer from the state of the line, so a repeat needs no record. The same ticket can meet the same
        // conflict again after its answer, and a record would answer "parked" for a ticket that is in the line.
        let by_state = matches!(
            request.call,
            HostedPlanCall::QueuePark { .. }
                | HostedPlanCall::ParkFailedRun { .. }
                | HostedPlanCall::ComposeCandidate { .. }
        );
        let earlier = if by_state {
            None
        } else {
            find_noted_commit(&self.store, CALL_TRAILER, &request.call_id)
                .map_err(HostedPlanError::Failed)?
        };
        if let Some(earlier) = earlier {
            if earlier.get(DIGEST_TRAILER) != Some(&digest) {
                return Err(HostedPlanError::CallIdReused(request.call_id.clone()));
            }
            return earlier
                .get(RESULT_TRAILER)
                .and_then(|text| serde_json::from_str(text).ok())
                .ok_or_else(|| {
                    HostedPlanError::Failed(format!(
                        "the record of call {} holds no reply",
                        request.call_id
                    ))
                });
        }
        if let Some(remote) = &self.remote {
            remote.before(&self.load()?, &request.call)?;
        }
        // An admission moves trunk before its save. A save that is refused after that must not answer "nothing
        // changed", so the call goes on from what is there: it finds its candidate on trunk and records it.
        let landing = matches!(
            request.call,
            HostedPlanCall::AdmitCandidate { .. } | HostedPlanCall::ConfirmLanding { .. }
        );
        // Read once, before the store is: flowd's answer does not depend on the plan.
        let attempt = self.attempt_of(&request.call)?;
        for _ in 0..SHARE_ATTEMPTS {
            let mut db = self.load()?;
            let done = apply(
                &mut db,
                &self.store,
                self.composer.as_ref(),
                attempt.as_ref(),
                &request.call,
            )?;
            let result = serde_json::to_string(&done.reply)
                .map_err(|e| HostedPlanError::Failed(e.to_string()))?;
            let mut trailers = vec![
                (CALL_TRAILER.into(), request.call_id.clone()),
                (DIGEST_TRAILER.into(), digest.clone()),
                (MEMBER_TRAILER.into(), done.member),
                (RESULT_TRAILER.into(), result),
            ];
            if let HostedPlanCall::OpenTicket { ticket, .. } = &request.call {
                // What trunk holds now is not this ticket's work (`trunk_holds_work_of`).
                if let Some(trunk) = forge_git::git_head_sha(db.effective_default_branch()) {
                    trailers.push((OPENED_TRAILER.into(), ticket.clone()));
                    trailers.push((TRUNK_TRAILER.into(), trunk));
                }
            }
            db.note_next_commit(CommitNote {
                subject: format!("hosted {}", done.subject),
                trailers,
            });
            match db.save(&self.store) {
                Ok(()) => {
                    if let Some(remote) = &self.remote {
                        remote.after(&db, &request.call)?;
                    }
                    return Ok(done.reply);
                }
                Err(_) if landing && db.last_save_outcome() == SaveOutcome::Refused => {}
                Err(why) if db.last_save_outcome() == SaveOutcome::Refused => {
                    return Err(HostedPlanError::LostWrite(why))
                }
                Err(why) => return Err(HostedPlanError::Failed(why)),
            }
        }
        Err(HostedPlanError::Failed(
            "the candidate is on trunk and other writers kept saving; send the call again".into(),
        ))
    }
}

impl PlanService for StoreService {
    fn serve(&self, request: &HostedPlanRequest) -> Answer {
        if request.project != self.project {
            return Err(HostedPlanError::UnknownProject(request.project.clone()));
        }
        if request.call.is_for_flowd() {
            return match &self.flowd {
                Some(flowd) => flowd.serve(&self.project, &request.call),
                None => Err(HostedPlanUnsupported::FlowdNotConfigured.into()),
            };
        }
        if request.call.is_read() {
            self.read(&request.call)
        } else {
            self.write(request)
        }
    }
}

fn digest_of(request: &HostedPlanRequest) -> Result<String, HostedPlanError> {
    let call =
        serde_json::to_value(&request.call).map_err(|e| HostedPlanError::Failed(e.to_string()))?;
    Ok(forge_core::evidence_reuse::digest_lines([
        request.project.clone(),
        call.to_string(),
    ]))
}

/// One flowd attempt, as flowd told this program about it.
struct Attempt<'a> {
    project: &'a str,
    keys: &'a LandingKeys,
    execution_id: OperationId,
    said: AttemptSaid,
}

impl Attempt<'_> {
    fn pin<'a>(&'a self, record: &'a BatchRecord) -> AttemptPin<'a> {
        AttemptPin {
            project: self.project,
            source_oid: &record.tip_commit,
            base_oid: &record.expected_trunk,
            execution_id: self.execution_id,
        }
    }
}

/// Record that flowd passed the candidate in `record`, or refuse. The attempt decides when there is one, and else flowd's
/// run ledger. `fresh_at` holds an attempt to the landing window.
fn take_pass(
    db: &mut Database,
    record: &BatchRecord,
    attempt: Option<&Attempt<'_>>,
    fresh_at: Option<u64>,
    now: u64,
) -> Result<(), HostedPlanError> {
    let Some(attempt) = attempt else {
        return queue::adopt_tip_verdict(db, &record.name, now);
    };
    let proof = attempt_proof::prove(&attempt.pin(record), &attempt.said, attempt.keys, fresh_at)
        .map_err(|why| HostedPlanError::refused("candidate_not_green", why))?;
    queue::adopt_attempt(db, &record.name, &proof, now)
}

/// What one write did in memory.
struct Done {
    reply: HostedPlanReply,
    subject: String,
    member: String,
}

fn apply(
    db: &mut Database,
    store: &Path,
    composer: &dyn CandidateComposer,
    attempt: Option<&Attempt<'_>>,
    call: &HostedPlanCall,
) -> Result<Done, HostedPlanError> {
    match call {
        HostedPlanCall::OpenTicket {
            ticket,
            branch,
            fields,
            member,
        } => {
            open_ticket(db, ticket, branch, TicketFields::parse(fields)?, member)?;
            answered(db, "open-ticket", ticket, member)
        }
        HostedPlanCall::EditTicket {
            ticket,
            revision,
            fields,
            member,
        } => {
            at_revision(db, ticket, revision)?;
            edit_ticket(db, ticket, TicketFields::parse(fields)?, member)?;
            answered(db, "edit-ticket", ticket, member)
        }
        HostedPlanCall::CloseTicket {
            ticket,
            revision,
            member,
        } => {
            at_revision(db, ticket, revision)?;
            close_ticket(db, store, ticket, member)?;
            Ok(Done {
                reply: HostedPlanReply::Done {},
                subject: format!("close-ticket {ticket}"),
                member: member.clone(),
            })
        }
        HostedPlanCall::SetQueuePolicy {
            policy,
            lock_out_older_forgectl,
            member,
        } => {
            set_queue_policy(db, *policy, *lock_out_older_forgectl)?;
            Ok(Done {
                reply: HostedPlanReply::QueuePolicy {
                    policy: QueuePolicy::of(db),
                },
                subject: "set-queue-policy".into(),
                member: member.clone(),
            })
        }
        HostedPlanCall::RequestWithdrawal {
            ticket,
            revision,
            reason,
            member,
        } => {
            at_revision(db, ticket, revision)?;
            request_withdrawal(db, ticket, reason, member)?;
            answered(db, "request-withdrawal", ticket, member)
        }
        HostedPlanCall::CompleteCriterion {
            ticket,
            revision,
            group,
            item,
            evidence,
            member,
        } => {
            criteria_at_revision(db, ticket, revision)?;
            let command = Commands::CompleteChecklistItem {
                feature_id: ticket.clone(),
                group_id: group.clone(),
                item_id: item.clone(),
                evidence: Some(evidence.clone()),
            };
            run(db, command, member)?;
            answered(db, "complete-criterion", ticket, member)
        }
        HostedPlanCall::ReopenCriterion {
            ticket,
            revision,
            group,
            item,
            member,
        } => {
            criteria_at_revision(db, ticket, revision)?;
            let command = Commands::ReopenChecklistItem {
                feature_id: ticket.clone(),
                group_id: group.clone(),
                item_id: item.clone(),
            };
            run(db, command, member)?;
            answered(db, "reopen-criterion", ticket, member)
        }
        HostedPlanCall::SetCriterionEvidence {
            ticket,
            revision,
            group,
            item,
            evidence,
            member,
        } => {
            criteria_at_revision(db, ticket, revision)?;
            let command = Commands::SetChecklistEvidence {
                feature_id: ticket.clone(),
                group_id: group.clone(),
                item_id: item.clone(),
                evidence: evidence.clone(),
            };
            run(db, command, member)?;
            answered(db, "set-criterion-evidence", ticket, member)
        }
        read if read.is_read() => Err(HostedPlanError::Invalid("the call is a read".into())),
        _ => {
            hosted_plan::require_shared_records(db)?;
            queue_call(db, composer, attempt, call)
        }
    }
}

/// Store the policy in `plan.yaml`. The first split budget raises that file's format version, which shuts out every
/// `forgectl` that does not know it, so it needs `lock_out`.
fn set_queue_policy(
    db: &mut Database,
    policy: QueuePolicy,
    lock_out: bool,
) -> Result<(), HostedPlanError> {
    policy.require_built()?;
    let QueuePolicy::Serial { split_budget } = policy else {
        return Err(HostedPlanUnsupported::BatchingAfterSerial.into());
    };
    if split_budget.is_some() && db.queue_split_budget.is_none() && !lock_out {
        return Err(HostedPlanError::refused(
            "older_forgectl_locked_out",
            format!(
                "a split budget raises plan.yaml to format version {QUEUE_POLICY_FORMAT_VERSION}: every forgectl without that version, 0.25.0 and older included, still reads this plan and refuses to save it. Send lock_out_older_forgectl: true to accept that"
            ),
        ));
    }
    db.queue_split_budget = split_budget;
    Ok(())
}

/// Take `id` out of the line, give up its claim and note the request on its handoff. The status is left to
/// forgectl's own derivation: a ticket that was in progress by its claim alone reads as specced again.
///
/// Only the ticket's own agent may: another agent's live claim or place in the line is refused.
fn request_withdrawal(
    db: &mut Database,
    id: &str,
    reason: &str,
    member: &str,
) -> Result<(), HostedPlanError> {
    let now = now_secs();
    let feature = &db.features[id];
    let holder = feature.claimed_by.clone();
    if let ClaimState::Held { by, .. } = claim_state(feature, now) {
        // An agent may have claimed the ticket with `forgectl claim`, under its plain name.
        if by != caller(member) && by != member {
            return Err(HostedPlanError::refused(
                "claim_held_by_other",
                format!("{by} holds the claim on {id}"),
            ));
        }
    }
    let waiting = db
        .queue_entry(id)
        .map(|entry| entry.entered_by.clone())
        .or_else(|| db.parked.get(id).map(|parked| parked.entered_by.clone()));
    if let Some(entered_by) = &waiting {
        hosted_plan::require_shared_records(db)?;
        if let Some(other) = entered_by.as_ref().filter(|by| *by != member) {
            return Err(HostedPlanError::refused(
                "entered_by_other",
                format!("{other} entered {id} in the queue"),
            ));
        }
    }
    let request = HostedWithdrawal {
        member: member.to_string(),
        reason: reason.to_string(),
        requested_at: now,
    };
    let handoff = hosted_plan::with_withdrawal(&db.features[id].agent_handoff, &request)?;
    let id_of = || id.to_string();
    run(
        db,
        Commands::SetHandoff {
            id: id_of(),
            handoff,
        },
        member,
    )?;
    if let Some(holder) = holder {
        // As the holder, which was just checked, so no `--force` is needed.
        run_as(
            db,
            Commands::ReleaseClaim {
                id: id_of(),
                force: false,
            },
            &holder,
        )?;
    }
    if waiting.is_some() {
        let dir = std::env::current_dir().map_err(|e| HostedPlanError::Failed(e.to_string()))?;
        queue::leave(db, id, &dir)?;
    }
    Ok(())
}

/// Refuse a handoff that writes a withdrawal request by hand: `request-withdrawal` alone records who asked.
fn no_forged_withdrawal(before: &str, handoff: Option<&String>) -> Result<(), HostedPlanError> {
    let written = handoff.and_then(|text| hosted_plan::withdrawal_of(text));
    if written.is_some() && written != hosted_plan::withdrawal_of(before) {
        return Err(HostedPlanError::Invalid(
            "the field handoff holds a withdrawal request; use request-withdrawal".into(),
        ));
    }
    Ok(())
}

/// Who a forgectl command run for `member` is recorded as.
fn caller(member: &str) -> String {
    format!("hosted:{member}")
}

/// Run one forgectl command on `db`, in memory. The command's own words go to this program's log.
fn run(db: &mut Database, command: Commands, member: &str) -> Result<(), HostedPlanError> {
    run_as(db, command, &caller(member))
}

/// [`run`] under a caller name taken as it is.
fn run_as(db: &mut Database, command: Commands, name: &str) -> Result<(), HostedPlanError> {
    let outcome = forgectl::execute_command(db, command, Some(name), now_secs());
    if outcome.succeeded() {
        return Ok(());
    }
    let detail = format!(
        "forgectl refused the command with exit code {}; its reason is in the adapter's log",
        outcome.exit_code()
    );
    if outcome.exit_code() == EXIT_CAPABILITY {
        return Err(HostedPlanError::Forbidden {
            code: "gate_refused",
            detail,
        });
    }
    Err(HostedPlanError::refused("plan_rule_refused", detail))
}

fn answered(
    db: &mut Database,
    verb: &str,
    ticket: &str,
    member: &str,
) -> Result<Done, HostedPlanError> {
    if let Some(feature) = db.features.get_mut(ticket) {
        // The state a reader sees after the next load, not the one the feature was added with.
        forge_core::recompute_status(feature, now_secs());
    }
    let (_, ticket_now) = hosted_plan::find(db, ticket)?;
    Ok(Done {
        reply: HostedPlanReply::Ticket { ticket: ticket_now },
        subject: format!("{verb} {ticket}"),
        member: member.to_string(),
    })
}

/// Refuse a write whose `revision` is not the ticket's, and one to a ticket that already merged.
fn at_revision(db: &mut Database, id: &str, revision: &str) -> Result<(), HostedPlanError> {
    db.thaw_feature(id).map_err(HostedPlanError::Failed)?;
    let (_, ticket) = hosted_plan::find(db, id)?;
    if ticket.state == HostedState::Merged {
        return Err(HostedPlanError::refused(
            "ticket_merged",
            format!("ticket {id} is merged"),
        ));
    }
    same_revision(&ticket, revision)
}

/// [`at_revision`] for a write to the criteria. A ticket merged with open criteria still takes one: its last tick is
/// what completes it.
fn criteria_at_revision(
    db: &mut Database,
    id: &str,
    revision: &str,
) -> Result<(), HostedPlanError> {
    db.thaw_feature(id).map_err(HostedPlanError::Failed)?;
    let (feature, ticket) = hosted_plan::find(db, id)?;
    if feature.status == FeatureStatus::MergedPendingCriteria {
        return same_revision(&ticket, revision);
    }
    at_revision(db, id, revision)
}

fn same_revision(ticket: &HostedTicket, revision: &str) -> Result<(), HostedPlanError> {
    if ticket.revision != revision {
        return Err(HostedPlanError::StaleRevision {
            ticket: ticket.id.clone(),
            current: ticket.revision.clone(),
        });
    }
    Ok(())
}

fn open_ticket(
    db: &mut Database,
    id: &str,
    branch: &str,
    fields: TicketFields,
    member: &str,
) -> Result<(), HostedPlanError> {
    no_forged_withdrawal("", fields.handoff.as_ref())?;
    if db.features.contains_key(id) {
        return Err(HostedPlanError::refused(
            "ticket_exists",
            format!("ticket {id} already exists"),
        ));
    }
    if branch == db.effective_default_branch() {
        return Err(HostedPlanError::Invalid(format!(
            "branch {branch} is the trunk; a ticket needs a branch of its own"
        )));
    }
    if !forge_git::run_in("git", &["check-ref-format", "--branch", branch], None).exit_ok {
        return Err(HostedPlanError::Invalid(format!(
            "branch {branch:?} is not a usable branch name"
        )));
    }
    let command = Commands::AddFeature {
        id: id.to_string(),
        problem: fields.problem.unwrap_or_default(),
        branch_name: branch.to_string(),
        status: FeatureStatus::Proposed,
        acceptance_criteria: fields.criteria.unwrap_or_default(),
        test_plan: fields.test_plan.unwrap_or_default(),
        agent_handoff: fields.handoff.unwrap_or_default(),
        kind: FeatureKind::Feature,
        // `add-feature --risk` has the same default.
        risk: fields.risk.unwrap_or(5),
        touchpoints: fields.touchpoints.unwrap_or_default(),
        test_surfaces: Vec::new(),
        removed_safety_flag: None,
    };
    run(db, command, member)
}

fn edit_ticket(
    db: &mut Database,
    ticket: &str,
    fields: TicketFields,
    member: &str,
) -> Result<(), HostedPlanError> {
    no_forged_withdrawal(&db.features[ticket].agent_handoff, fields.handoff.as_ref())?;
    let id = || ticket.to_string();
    let commands = [
        fields
            .problem
            .map(|problem| Commands::SetProblem { id: id(), problem }),
        fields
            .criteria
            .map(|criteria| Commands::SetCriteria { id: id(), criteria }),
        fields
            .test_plan
            .map(|steps| Commands::SetTestPlan { id: id(), steps }),
        fields
            .handoff
            .map(|handoff| Commands::SetHandoff { id: id(), handoff }),
        fields.risk.map(|risk| Commands::SetRisk { id: id(), risk }),
        fields
            .touchpoints
            .map(|touchpoints| Commands::SetTouchpoints {
                id: id(),
                touchpoints,
            }),
    ];
    // Nothing is saved until every one of them passed, so a refusal half way leaves the ticket as it was.
    commands
        .into_iter()
        .flatten()
        .try_for_each(|command| run(db, command, member))
}

/// Whether trunk holds work of the ticket `id`, whose branch is at `tip`.
///
/// That trunk holds the tip is not enough. An agent can push one of trunk's own commits, or another ticket's, under this
/// ticket's branch name. Every doubt answers no.
fn trunk_holds_work_of(
    db: &Database,
    store: &Path,
    id: &str,
    tip: &str,
    trunk: &str,
) -> Result<bool, HostedPlanError> {
    let held_by = |commit: &str| forge_git::git_is_ancestor(tip, commit);
    if !held_by(trunk) {
        return Ok(false);
    }
    // The plan saw this very tip while trunk lacked it: `queue-enter` records that, and refuses a branch with no commit
    // of its own. It then reached trunk with another ticket's landing. The queue would have landed it the same way.
    let feature = &db.features[id];
    if feature.branch_sha.as_deref() == Some(tip) && !feature.draft {
        return Ok(true);
    }
    // Else a merge made since the ticket was opened has to have brought it in, and not as another ticket's work.
    let opened = find_noted_commit(store, OPENED_TRAILER, id).map_err(HostedPlanError::Failed)?;
    let Some(then) = opened.as_ref().and_then(|note| note.get(TRUNK_TRAILER)) else {
        return Ok(false);
    };
    if !forge_git::git_is_ancestor(then, trunk) || held_by(then) {
        return Ok(false);
    }
    let log = forge_git::run("git", &["log", "--first-parent", "--format=%H %s", trunk]);
    let line: Vec<(&str, &str)> = log
        .stdout
        .lines()
        .map(|l| l.split_once(' ').unwrap_or((l, "")))
        .collect();
    // Newest first, so the commits that hold the tip come first, and the last of them brought it in.
    let holding = line.partition_point(|(commit, _)| held_by(commit));
    let Some((merge, subject)) = holding.checked_sub(1).map(|last| line[last]) else {
        return Ok(false);
    };
    let landed: Vec<&str> = db
        .batches
        .values()
        .flat_map(|batch| &batch.members)
        .filter(|member| member.merge_commit == merge)
        .map(|member| member.id.as_str())
        .collect();
    let marks_another = subject.starts_with("merge: ")
        && !forge_git::subject_matches(subject, &format!("merge: {id}"));
    Ok(merge != tip && !marks_another && (landed.is_empty() || landed.contains(&id)))
}

/// `force-close --merged`: trunk holds the ticket's work with no gated merge. Everything else would be `--wontfix`, the
/// owner's alone.
fn close_ticket(
    db: &mut Database,
    store: &Path,
    id: &str,
    member: &str,
) -> Result<(), HostedPlanError> {
    let branch = db.features[id].branch_name.clone();
    let trunk = db.effective_default_branch().to_string();
    let tip = forge_git::git_branch_exists(&branch)
        .then(|| forge_git::git_head_sha(&branch))
        .flatten();
    let landed = match &tip {
        Some(tip) => trunk_holds_work_of(db, store, id, tip, &trunk)?,
        None => false,
    };
    if !landed {
        return Err(HostedPlanError::Forbidden {
            code: "close_needs_owner",
            detail: format!(
                "{trunk} holds no work known to be {id}'s from branch {branch}, so closing it would drop the ticket: that is wontfix, which only the owner runs; request-withdrawal asks for it"
            ),
        });
    }
    let command = Commands::ForceClose {
        id: id.to_string(),
        merged: true,
        wontfix: false,
        commit: None,
        reason: format!("closed on the hosted forge by {member}: its branch is on trunk"),
    };
    let outcome = forgectl::execute_command(db, command, Some(&caller(member)), now_secs());
    match outcome.exit_code() {
        0 => Ok(()),
        EXIT_CAPABILITY => Err(HostedPlanError::Forbidden {
            code: "gate_refused",
            detail: "flowd's policy refuses force-close for this program".into(),
        }),
        code => Err(HostedPlanError::Refused {
            code: "close_refused",
            detail: format!(
                "force-close --merged ended with exit code {code}, and nothing changed; its reason is in the adapter's log"
            ),
            retryable: true,
        }),
    }
}

/// The member a composition is recorded under: the queue composes, and no agent asks for it.
const THE_QUEUE: &str = "queue";

fn queue_call(
    db: &mut Database,
    composer: &dyn CandidateComposer,
    attempt: Option<&Attempt<'_>>,
    call: &HostedPlanCall,
) -> Result<Done, HostedPlanError> {
    let now = now_secs();
    let dir = std::env::current_dir().map_err(|e| HostedPlanError::Failed(e.to_string()))?;
    let done = |verb: &str, ticket: &str, member: &str, reply: HostedPlanReply| Done {
        reply,
        subject: format!("{verb} {ticket}"),
        member: member.to_string(),
    };
    let nothing = HostedPlanReply::Done {};
    match call {
        HostedPlanCall::QueueEnter {
            ticket,
            branch_sha,
            entered_by,
        } => {
            let (_, shown) = hosted_plan::find(db, ticket)?;
            if let Some(request) = shown.withdrawal {
                return Err(HostedPlanError::refused(
                    "withdrawal_requested",
                    format!(
                        "{} asked the owner to drop {ticket}; take that line out of its handoff first",
                        request.member
                    ),
                ));
            }
            let position = queue::enter(db, ticket, branch_sha, entered_by, now)?;
            let reply = HostedPlanReply::QueuePosition { position };
            Ok(done("queue-enter", ticket, entered_by, reply))
        }
        HostedPlanCall::QueueLeave { ticket, member } => {
            queue::leave(db, ticket, &dir)?;
            Ok(done("queue-leave", ticket, member, nothing))
        }
        HostedPlanCall::QueuePark { ticket, term, path } => {
            queue::park(db, ticket, term, path, now)?;
            Ok(done("queue-park", ticket, THE_QUEUE, nothing))
        }
        HostedPlanCall::AnswerQuestion {
            ticket,
            term,
            resolution_blob,
            member,
        } => {
            queue::answer(db, ticket, term, resolution_blob, member, &dir, now)?;
            Ok(done("answer-question", ticket, member, nothing))
        }
        HostedPlanCall::ComposeCandidate { ticket } => {
            hosted_plan::find(db, ticket)?;
            let composed = queue::compose(db, composer, ticket, &dir, now)?;
            let reply = HostedPlanReply::Candidate {
                candidate: composed
                    .name
                    .and_then(|name| hosted_plan::candidate_of(db, &name)),
                parked: composed.parked,
                moved: composed.moved,
            };
            Ok(done("compose-candidate", ticket, THE_QUEUE, reply))
        }
        HostedPlanCall::AdmitCandidate {
            ticket,
            candidate_oid,
            member,
            ..
        } => {
            let tickets = admit(db, ticket, candidate_oid, attempt, member, now)?;
            let reply = HostedPlanReply::Landed {
                trunk_oid: candidate_oid.clone(),
                tickets,
            };
            Ok(done("admit-candidate", ticket, member, reply))
        }
        HostedPlanCall::ConfirmLanding {
            ticket,
            candidate_oid,
            member,
            ..
        } => {
            let tickets = confirm_landing(db, ticket, candidate_oid, attempt, now)?;
            let reply = HostedPlanReply::Landed {
                trunk_oid: candidate_oid.clone(),
                tickets,
            };
            Ok(done("confirm-landing", ticket, member, reply))
        }
        HostedPlanCall::ParkFailedRun {
            ticket,
            candidate_oid,
            ..
        } => {
            park_failed_run(db, ticket, candidate_oid, attempt, &dir, now)?;
            Ok(done("park-failed-run", ticket, THE_QUEUE, nothing))
        }
        other => Err(HostedPlanError::Invalid(format!(
            "{other:?} is not a queue call"
        ))),
    }
}

/// The record of `ticket`'s candidate, which has to be `candidate`.
fn candidate_at(
    db: &Database,
    ticket: &str,
    candidate: &str,
) -> Result<BatchRecord, HostedPlanError> {
    let Some(record) = db.batch(&queue::candidate_name(ticket)).cloned() else {
        return Err(HostedPlanError::refused(
            "no_candidate",
            format!("{ticket} has no candidate; compose one"),
        ));
    };
    if record.tip_commit != candidate {
        return Err(HostedPlanError::refused(
            "candidate_replaced",
            format!("the candidate of {ticket} is {} now", record.tip_commit),
        ));
    }
    Ok(record)
}

// Plan: platform-forge-serial-queue (forge plan §4.9 step 8); found by reading: a landing moves two trunks, one after the
//       other
// Intent: the hosted service can finish a landing that was cut off after this trunk moved, also when the receipt is older
//         than the landing window by then.
// Approach: this trunk has to hold the candidate, and the record or flowd itself has to show the pass it landed on. A
//           plan writer alone can fake neither: the record of a pass is not enough without the commit on trunk.
// Status: implemented, compile only, untested. It moves no ref.
/// Say that this plan landed `candidate` before. Returns the tickets that landed.
fn confirm_landing(
    db: &mut Database,
    ticket: &str,
    candidate: &str,
    attempt: Option<&Attempt<'_>>,
    now: u64,
) -> Result<Vec<String>, HostedPlanError> {
    let record = candidate_at(db, ticket, candidate)?;
    let trunk = db.effective_default_branch().to_string();
    if !forge_git::git_is_ancestor(candidate, &trunk) {
        return Err(HostedPlanError::refused(
            "landing_not_begun",
            format!("{trunk} does not hold {candidate}, so no landing of it was cut off here"),
        ));
    }
    if !record.is_green_under(true) {
        take_pass(db, &record, attempt, None, now)?;
    }
    forge_workflow::batch::reconcile_batches(db);
    Ok(record.member_ids())
}

/// Take `ticket` out of the line because flowd says that the run of its candidate failed.
fn park_failed_run(
    db: &mut Database,
    ticket: &str,
    candidate: &str,
    attempt: Option<&Attempt<'_>>,
    dir: &Path,
    now: u64,
) -> Result<(), HostedPlanError> {
    let record = candidate_at(db, ticket, candidate)?;
    let run = match attempt {
        None => queue::adopt_ledger_red(db, &record.name, now)?,
        Some(attempt) => {
            let red = attempt_proof::prove_red(&attempt.pin(&record), &attempt.said, attempt.keys)
                .map_err(|why| HostedPlanError::refused("candidate_not_red", why))?;
            queue::adopt_attempt_red(db, &record.name, &red, now)?
        }
    };
    queue::park_failed(db, ticket, &run, dir, now)
}

/// Land the candidate of `ticket`, which has to be `candidate`. Returns the tickets that landed.
///
/// flowd passed it or it does not land: the verdict comes from flowd's ledger or from a protected attempt this program
/// read from flowd, flowd's policy is asked for `merge-feature`, and trunk moves by compare-and-swap. This is
/// `merge-feature <name> --batch --no-push`.
fn admit(
    db: &mut Database,
    ticket: &str,
    candidate: &str,
    attempt: Option<&Attempt<'_>>,
    member: &str,
    now: u64,
) -> Result<Vec<String>, HostedPlanError> {
    use forge_core::batches::BatchState;
    use forge_workflow::batch;
    let name = queue::candidate_name(ticket);
    let refused = HostedPlanError::refused;
    let record = candidate_at(db, ticket, candidate)?;
    let tickets = record.member_ids();
    if record.state == BatchState::Landed {
        return Ok(tickets);
    }
    let trunk = db.effective_default_branch().to_string();
    if forge_git::git_is_ancestor(candidate, &trunk) {
        // The landing was cut off after trunk moved: only the record of it is missing.
        batch::reconcile_batches(db);
        return Ok(tickets);
    }
    if !queue::still_in_line(db, &record) {
        return Err(refused(
            "line_changed",
            format!("a ticket of this candidate left the line or moved; the queue composes {ticket} again when it is at the head of the line"),
        ));
    }
    take_pass(db, &record, attempt, Some(now), now)?;
    // Plan: forge prototype, checklist "Next, in order" item 1 (found on the demo, 23 December 2026)
    // Intent: a ticket whose branch is behind trunk lands from the queue. The local loop's `branch-behind` keeps a
    //         run off a stale base. Here the candidate is the merge of trunk and the tickets, so the candidate holds
    //         trunk even when a ticket's branch does not, and `run-stale` below refuses one that trunk moved past.
    // Approach: `queue.enter` syncs the branch and records `branch_behind` as of that moment. A candidate that
    //           descends from trunk answers it for every member, so the flag is cleared before the reasons are read.
    //           Before this a ticket that entered after trunk moved got a green candidate that could never land.
    // Status: implemented, compile only, untested. Ran once on the development host's demo.
    if forge_git::git_is_ancestor(&trunk, candidate) {
        for id in &tickets {
            if let Some(feature) = db.features.get_mut(id) {
                feature.branch_behind = false;
            }
        }
    }
    let refusals = batch::batch_refusals(db, &name);
    if !refusals.is_empty() {
        let detail = refusals.join("; ");
        let code = if detail.contains("run-stale") {
            "trunk_moved"
        } else {
            "candidate_not_ready"
        };
        return Err(refused(code, detail));
    }
    let command = Commands::MergeFeature {
        id: name,
        no_push: true,
        batch: true,
    };
    let outcome = forgectl::execute_command(db, command, Some(&caller(member)), now);
    match outcome.exit_code() {
        0 => Ok(tickets),
        EXIT_CAPABILITY => Err(HostedPlanError::Forbidden {
            code: "gate_refused",
            detail: "flowd's policy refuses merge-feature for this program".into(),
        }),
        code => Err(HostedPlanError::Refused {
            code: "admission_refused",
            detail: format!(
                "merge-feature --batch ended with exit code {code}, and trunk did not move; its reason is in the adapter's log"
            ),
            retryable: true,
        }),
    }
}
