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
use forge_core::config::{Config, Overrides};
use forge_core::exit::EXIT_CAPABILITY;
use forge_core::hosted_plan::{
    self, HostedPlanCall, HostedPlanError, HostedPlanReply, HostedPlanRequest,
    HostedPlanUnsupported, HostedState, TicketFields,
};
use forge_core::plan::{find_noted_commit, CommitNote, SaveOutcome};
use forge_core::{Database, FeatureKind, FeatureStatus};
use forgectl::{now_secs, Commands};

/// The trailer that names a hosted call on the plan commit it made.
pub const CALL_TRAILER: &str = "Hosted-Call";
/// The trailer that digests the call, so one `call_id` cannot name two calls.
pub const DIGEST_TRAILER: &str = "Hosted-Digest";
/// The trailer that names the member the hosted service authenticated.
pub const MEMBER_TRAILER: &str = "Hosted-Member";
/// The trailer that holds the reply, for a caller that lost it.
pub const RESULT_TRAILER: &str = "Hosted-Result";

/// How often the one move at the start gives way to another writer.
const SHARE_ATTEMPTS: usize = 20;

type Answer = Result<HostedPlanReply, HostedPlanError>;

/// One project's plan store.
pub struct StoreService {
    project: String,
    flags: Overrides,
    store: PathBuf,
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

    pub fn store(&self) -> &Path {
        &self.store
    }

    /// The store as it is now, under the configuration as it is now.
    fn load(&self) -> Result<Database, HostedPlanError> {
        let config: Config = forge_core::config::resolve_from_process(&self.flags)
            .map_err(HostedPlanError::Failed)?;
        Database::load_with_config(&self.store, config).map_err(HostedPlanError::Failed)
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
        if let Some(earlier) = find_noted_commit(&self.store, CALL_TRAILER, &request.call_id)
            .map_err(HostedPlanError::Failed)?
        {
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
        let mut db = self.load()?;
        let done = apply(&mut db, &request.call)?;
        let result = serde_json::to_string(&done.reply)
            .map_err(|e| HostedPlanError::Failed(e.to_string()))?;
        db.note_next_commit(CommitNote {
            subject: format!("hosted {}", done.subject),
            trailers: vec![
                (CALL_TRAILER.into(), request.call_id.clone()),
                (DIGEST_TRAILER.into(), digest),
                (MEMBER_TRAILER.into(), done.member),
                (RESULT_TRAILER.into(), result),
            ],
        });
        match db.save(&self.store) {
            Ok(()) => Ok(done.reply),
            Err(why) if db.last_save_outcome() == SaveOutcome::Refused => {
                Err(HostedPlanError::LostWrite(why))
            }
            Err(why) => Err(HostedPlanError::Failed(why)),
        }
    }
}

impl PlanService for StoreService {
    fn serve(&self, request: &HostedPlanRequest) -> Answer {
        if request.project != self.project {
            return Err(HostedPlanError::UnknownProject(request.project.clone()));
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

/// What one write did in memory.
struct Done {
    reply: HostedPlanReply,
    subject: String,
    member: String,
}

fn apply(db: &mut Database, call: &HostedPlanCall) -> Result<Done, HostedPlanError> {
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
            close_ticket(db, ticket, member)?;
            Ok(Done {
                reply: HostedPlanReply::Done {},
                subject: format!("close-ticket {ticket}"),
                member: member.clone(),
            })
        }
        HostedPlanCall::ListTickets {}
        | HostedPlanCall::ReadTicket { .. }
        | HostedPlanCall::ReadQueue {} => {
            Err(HostedPlanError::Invalid("the call is a read".into()))
        }
        HostedPlanCall::QueueEnter { .. }
        | HostedPlanCall::QueueLeave { .. }
        | HostedPlanCall::QueuePark { .. }
        | HostedPlanCall::AnswerQuestion { .. } => {
            Err(HostedPlanUnsupported::RecordsAreNodeLocal.into())
        }
    }
}

/// Who a forgectl command run for `member` is recorded as.
fn caller(member: &str) -> String {
    format!("hosted:{member}")
}

/// Run one forgectl command on `db`, in memory. The command's own words go to this program's log.
fn run(db: &mut Database, command: Commands, member: &str) -> Result<(), HostedPlanError> {
    let outcome = forgectl::execute_command(db, command, Some(&caller(member)), now_secs());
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
    if ticket.revision != revision {
        return Err(HostedPlanError::StaleRevision {
            ticket: id.to_string(),
            current: ticket.revision,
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

/// `force-close --merged`: the branch tip is on trunk. Everything else would be `--wontfix`, the owner's alone.
fn close_ticket(db: &mut Database, id: &str, member: &str) -> Result<(), HostedPlanError> {
    let branch = db.features[id].branch_name.clone();
    let trunk = db.effective_default_branch().to_string();
    let landed = forge_git::git_branch_exists(&branch)
        && forge_git::git_head_sha(&branch)
            .is_some_and(|tip| forge_git::git_is_ancestor(&tip, &trunk));
    if !landed {
        return Err(HostedPlanError::Forbidden {
            code: "close_needs_owner",
            detail: format!(
                "branch {branch} has no tip on {trunk}, so closing {id} would drop its work: that is wontfix, which only the owner runs"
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
