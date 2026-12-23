//! Sharp as the queue's composer, run as a program: `sharp compose-candidate`.

// Plan: ctl-serial-queue-for-hosted-plan and sharp-forge-compose-candidate (forge plan §4.5)
// Intent: the hosted queue settles by meaning what Git cannot settle by text, and forgectl still owns the queue.
// Approach: ctl may not link Sharp (`scripts/product-deps.toml`), so the request and the report are JSON over
//           stdin and stdout. The report is checked like any composer's (`check_report`). Sharp has Git refuse pushes
//           to its own refs in this checkout before it composes. A checkout that already holds such a ref is refused.
// Status: implemented, compile only, untested. `forgectl-hosted-plan --sharp <program>` turns it on, and
//         `forgectl queue-split --sharp <program>` splits what it composed. Without the flag the composer is plain
//         Git. The caller waits for Sharp's gate, which has a time limit of its own. The gate runs only in the sandbox
//         that `SHARP_CHECK_SANDBOX` names in this program's environment, and Sharp refuses without one.
//         `gate_by_caller` (forge prototype, 23 December 2026) asks Sharp to run no gate, because the queue's own
//         flowd run of the candidate is the gate. It ran once on the development host's demo.
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use super::{CandidateComposer, CandidateReport, CandidateRequest, MemberOutcome, OpenTerm};

/// The `sharp` program at this path.
#[derive(Debug, Clone)]
pub struct SharpProgram {
    pub program: PathBuf,
    /// The caller runs the gate on the candidate itself, so Sharp is asked to run none (`"gate": "caller"`). The
    /// hosted plan sets it only when a candidate lands on flowd's pass of that candidate and on nothing else
    /// (`forgectl-hosted-plan --sharp-gate-by-queue-run`). `false` leaves the gate to Sharp, which refuses with
    /// `sandbox_unavailable` when its environment names no sandbox launcher.
    pub gate_by_caller: bool,
}

impl CandidateComposer for SharpProgram {
    fn name(&self) -> &'static str {
        "sharp"
    }

    fn compose(&self, request: &CandidateRequest) -> Result<CandidateReport, String> {
        let members: Vec<Value> = request
            .members
            .iter()
            .map(
                |m| json!({"ticket": m.ticket, "branch_ref": m.branch_ref, "head_oid": m.head_oid}),
            )
            .collect();
        let mut body = json!({
            "trunk_ref": request.trunk_ref,
            "trunk_oid": request.trunk_oid,
            "members": members,
            "answers": request.answers,
            // The plan keeps which member gave each answer (`TermAnswer`).
            "answered_by": "forgectl hosted queue",
        });
        if self.gate_by_caller {
            body["gate"] = json!("caller");
        }
        let failed = |why: String| format!("{}: {why}", self.program.display());
        let mut child = Command::new(&self.program)
            .arg("--repo")
            .arg(&request.repo)
            .arg("compose-candidate")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed(e.to_string()))?;
        // Sharp reads the whole request before it writes, so this cannot block on a full pipe.
        let sent = match child.stdin.take() {
            Some(mut stdin) => stdin.write_all(body.to_string().as_bytes()),
            None => Ok(()),
        };
        let out = child
            .wait_with_output()
            .map_err(|e| failed(e.to_string()))?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            // Sharp's own refusal, said in full: nothing composed this candidate in its place.
            if why.contains("sandbox_unavailable") {
                return Err(failed(format!(
                    "sandbox_unavailable: Sharp's gate needs the sandbox launcher that SHARP_CHECK_SANDBOX names, and \
                     this plan service has none, so no candidate was composed. The operator of this server sets one, \
                     or starts the plan service with --sharp-gate-by-queue-run. ({})",
                    why.trim()
                )));
            }
            return Err(failed(format!("{}: {}", out.status, why.trim())));
        }
        sent.map_err(|e| failed(e.to_string()))?;
        let report = serde_json::from_slice(&out.stdout).map_err(|e| failed(e.to_string()))?;
        parse(request, &report).map_err(failed)
    }
}

fn text(value: &Value, key: &str) -> Result<String, String> {
    value[key]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("the report has no {key}"))
}

fn parse(request: &CandidateRequest, report: &Value) -> Result<CandidateReport, String> {
    let rows = report["members"]
        .as_array()
        .ok_or("the report has no members")?;
    let mut members = Vec::new();
    for row in rows {
        let ticket = row[0].as_str().ok_or("a member has no ticket")?;
        members.push((ticket.to_string(), outcome(ticket, &row[1])?));
    }
    let mut candidate_oid = report["candidate_oid"].as_str().map(str::to_string);
    // Sharp names no candidate when trunk holds every merged ticket already. Then trunk is the candidate.
    if candidate_oid.is_none() && members.iter().any(|(_, o)| *o == MemberOutcome::Merged) {
        candidate_oid = Some(request.trunk_oid.clone());
    }
    Ok(CandidateReport {
        trunk_oid: text(report, "trunk_oid")?,
        candidate_oid,
        members,
    })
}

fn outcome(ticket: &str, value: &Value) -> Result<MemberOutcome, String> {
    match value.as_str() {
        Some("merged") => return Ok(MemberOutcome::Merged),
        // No file's text answers this. A new commit on the branch takes the ticket back in.
        Some("no-common-ancestor") => {
            let key = ["sharp", "no-common-ancestor", ticket].map(str::to_string);
            return Ok(MemberOutcome::Question {
                terms: vec![OpenTerm {
                    term: forge_core::evidence_reuse::digest_lines(key.to_vec()),
                    path: "(the branch shares no commit with trunk)".into(),
                }],
            });
        }
        _ => {}
    }
    if let Some(terms) = value["question"]["terms"].as_array() {
        let terms = terms
            .iter()
            .map(|t| {
                Ok(OpenTerm {
                    term: text(t, "term")?,
                    path: text(t, "path")?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if terms.is_empty() {
            return Err(format!("ticket {ticket} has a question with no term"));
        }
        return Ok(MemberOutcome::Question { terms });
    }
    if value["moved"].is_object() {
        return Ok(MemberOutcome::Moved {
            observed_oid: value["moved"]["observed_oid"].as_str().map(str::to_string),
        });
    }
    Err(format!(
        "ticket {ticket} has an outcome this build does not know: {value}"
    ))
}
