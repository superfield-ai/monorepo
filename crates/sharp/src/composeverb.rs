//! `sharp compose-candidate`: [`crate::forge::compose_candidate`] for a queue that may not link Sharp
//! (`docs/git-backed-design.md` §2.4).

// Plan: sharp-forge-compose-candidate and ctl-serial-queue-for-hosted-plan (`docs/prototypes/forge-prototype-plan.md` §4.5, "Division")
// Intent: forgectl owns the queue and Sharp only merges. ctl links no Sharp crate (`scripts/product-deps.toml`),
//         so it runs this verb and reads one JSON report.
// Approach: the request comes on stdin. Its answers are the queue's own record, by term. Sharp needs the three
//           sides of a term to keep an answer, and only a composition gives them, so the verb composes, keeps the
//           answers that fit an open term, and composes again. It moves no branch.
//           The queue's checkout is no server, and nothing readied it for plain pushes. So the verb closes pushes to
//           Sharp's own refs there first, once: a checkout that already holds such a ref is refused by name.
//           `"gate": "caller"` in the request says that the caller runs the gate on the candidate itself. Sharp then
//           runs no command and needs no sandbox, and the report names the gate it owes. Without that field Sharp
//           runs the gate, and refuses with `sandbox_unavailable` when no launcher is named.
// Status: implemented, compile only, untested. Its callers are `forgectl-hosted-plan --sharp` and
//         `forgectl queue-split --sharp`.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use clap::{ArgMatches, Command};
use serde::Deserialize;
use serde_json::Value;

use crate::cargo_check::SandboxedCheck;
use crate::error::SharpError;
use crate::forge::{
    self, Answer, CandidateMember, CandidateRequest, ForgeError, ForgeUnsupported, MemberOutcome,
    OpenTerm,
};
use crate::gitlib::{self, ObjectId, Repo};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    trunk_ref: String,
    trunk_oid: String,
    members: Vec<CandidateMember>,
    /// The blob that settles each answered term.
    #[serde(default)]
    answers: BTreeMap<String, String>,
    /// Who keeps the record of the answers. Required with an answer.
    #[serde(default)]
    answered_by: String,
    /// Who runs the gate on the candidate. `sharp` when the request does not say.
    #[serde(default)]
    gate: GateBy,
}

/// Who runs the gate on the candidate.
#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum GateBy {
    /// Sharp, in the sandbox that `SHARP_CHECK_SANDBOX` names. With none the verb refuses.
    #[default]
    Sharp,
    /// The caller, with a check of its own on the candidate, before it lands it. Sharp runs no command, and the
    /// report names the gate it owes (`gate_owed`).
    Caller,
}

pub fn command() -> Command {
    Command::new("compose-candidate").about(
        "One commit of trunk plus several branches, for a merge queue: a JSON request on stdin, a report on \
         stdout. It moves no branch. It has git refuse pushes to sharp's own refs in this repository",
    )
}

pub fn run(_: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| SharpError::Usage(format!("stdin: {e}")))?;
    let asked: Request =
        serde_json::from_str(&text).map_err(|e| SharpError::Usage(format!("request: {e}")))?;
    let request = CandidateRequest {
        repo: repo.git_dir().to_path_buf(),
        trunk_ref: asked.trunk_ref,
        trunk_oid: asked.trunk_oid,
        members: asked.members,
    };
    forge::prepare_plain_push(&request.repo).map_err(named)?;
    let runner = SandboxedCheck::from_env();
    let mut kept = BTreeSet::new();
    loop {
        let report = match asked.gate {
            GateBy::Sharp => forge::compose_candidate(&request, &runner),
            GateBy::Caller => forge::compose_candidate_gate_by_caller(&request),
        }
        .map_err(named)?;
        let mut again = false;
        for (_, outcome) in &report.members {
            let MemberOutcome::Question { terms } = outcome else {
                continue;
            };
            for term in terms {
                let Some(blob) = asked.answers.get(&term.term) else {
                    continue;
                };
                if kept.insert(term.term.clone()) {
                    again |= keep(repo, &request.repo, term, blob, &asked.answered_by)?;
                }
            }
        }
        // Each round keeps a term no round kept before, so the rounds end.
        if !again {
            return serde_json::to_value(&report).map_err(|e| SharpError::Protocol(e.to_string()));
        }
    }
}

/// Keep one answer. `false` when a text cannot settle the term, which then stays a question.
fn keep(
    repo: &Repo,
    dir: &Path,
    term: &OpenTerm,
    blob: &str,
    answered_by: &str,
) -> Result<bool, SharpError> {
    let id = ObjectId::from_hex(blob)
        .map_err(|e| SharpError::Usage(format!("answer to {}: {e}", term.term)))?;
    let answer = Answer {
        term: term.clone(),
        content: gitlib::read_blob(repo, id)?,
        answered_by: answered_by.to_string(),
    };
    match forge::answer(dir, &answer) {
        Ok(_) => Ok(true),
        Err(ForgeError::Unsupported(ForgeUnsupported::NotAnsweredByText(_))) => Ok(false),
        Err(e) => Err(named(e)),
    }
}

fn named(e: ForgeError) -> SharpError {
    match e {
        ForgeError::Request(why) => SharpError::Usage(why),
        ForgeError::NoSandbox(why) => SharpError::SandboxUnavailable(why),
        ForgeError::Repository(why) => SharpError::Git(why),
        e @ (ForgeError::Unsupported(_) | ForgeError::GateDidNotRun(_)) => {
            SharpError::Refused(e.to_string())
        }
    }
}
