//! `forgectl-hosted-plan`: one project's plan over loopback HTTP, for Platform (`ctl-hosted-plan-adapter`).
//!
//! Usage: `forgectl-hosted-plan --listen 127.0.0.1:<port> --project <id> --repo <checkout> [--db <store>] [--credential-file <file>] [--share-records] [--sharp <program> [--sharp-gate-by-queue-run]] [--remote <name>] [--flowd <https url> --flowd-installation <id> --flowd-trust <pem file> (--flowd-credential <file> | --flowd-parent-credential <file>) [--flowd-tls-domain <name>] [(--landing-workflow <version> | --landing-workflow-file <file>) --landing-receipt-keys <id>:<hex>,... [--landing-closed-account-key <id>] [--prototype-only-landing-unprotected-key <id>] [--flowd-runs-credential <file>]]]`
//!
//! `--project` is the hosted service's id for the project. A call that names another one is refused. `--repo` is the
//! code checkout: the program runs there, so forgectl's own configuration names the plan store unless `--db` does.
//!
//! `--credential-file` names a file with a secret that every call must show. The hosted service is configured with the
//! same secret: Platform's setting is `plan_credential_file`. Without it any process on this host that reaches the port
//! can read and write the plan, and the program says so when it starts.
//!
//! `--share-records` moves the plan's queue and batch records into the plan, for every writer. It is one way, and it
//! needs every `forgectl` on the plan to be new enough. The queue calls are refused until it was given once.
//!
//! `--sharp` names the `sharp` program that merges the tickets of a candidate. Without it plain Git merges them, and
//! every text conflict is a question. Its first composition has Git refuse pushes to Sharp's own refs in the checkout.
//! Its gate runs only in the sandbox launcher that `SHARP_CHECK_SANDBOX` names in this program's environment. With no
//! launcher Sharp refuses a tree that has a gate (`sandbox_unavailable`), and the queue's answer says so
//! (`composition_failed`). Nothing composes in Sharp's place.
//!
//! `--sharp-gate-by-queue-run` (forge prototype, 23 December 2026, deduced from forge plan section 4.9 step 6: "The
//! queue tests trunk, plus the tickets ahead, plus this ticket. Sharp merges.") asks Sharp to run no gate. flowd's run of
//! the candidate is the gate then: a candidate lands only on flowd's pass of that very commit, so it needs `--flowd`.
//! Off by default. Compile only, untested. It ran once on the development host's demo.
//!
//! `--remote` names a Git remote of the checkout: the hosted service's, where agents push. The queue then reads their
//! branches from it and pushes each candidate's branch to it. The remote's credential is the checkout's own. Without it
//! nothing is fetched or pushed.
//!
//! `--flowd` names the flowd v2 listener that registers this project's workflows. The three flags beside it are then
//! required: its installation id, the certificate it is trusted by, and the credential of the session its policy
//! names. The project has the same id in flowd. Without `--flowd` the workflow calls are refused. It is not read from
//! the `flowd.*` configuration, because `flowd.endpoint` there turns off the `flowd.socket` that admits a candidate.
//!
//! `--flowd-parent-credential` takes the place of `--flowd-credential` (forge prototype plan, owner decision 21 of
//! 23 December 2026). Its file holds the token of a session that may delegate. This program never makes a project
//! call with that token. Before its first flowd call it asks flowd for a child session bound to `--project`, with
//! the actions `operation.read`, `server.info` and `workflow.register`, and makes every call under the child. The
//! child's token stays in memory. When flowd says the child is unknown, expired or revoked, the program asks for a
//! new one and makes the call again. flowd's `hosted_projects` rule in its `policy.yaml` names the parent session,
//! and then lets each child register for and read its own project alone. Compile only, untested.
//!
//! `--landing-workflow-file` takes the place of `--landing-workflow` (the same decision). Its file holds one
//! workflow version, and is read at each use, so the project's landing workflow can be chosen and changed while this
//! program runs. While the file is missing or empty no landing workflow is chosen: a call that names an attempt is
//! refused as `landing_workflow_not_chosen`. A call that names none is judged by the run ledger, as before.
//!
//! `--landing-workflow` names the one registered workflow whose protected attempt admits a candidate, by its version. A
//! caller may then name the attempt that tested its candidate. This program reads that attempt from flowd and verifies
//! its receipt with the keys of `--landing-receipt-keys`, so the candidate runs once and not twice. flowd has to let this
//! program's session read the project's attempts: an `attempt_readers` entry in its `policy.yaml`. Without that entry
//! flowd shows an attempt only to the session that began it, so `--flowd-runs-credential` then names the credential of
//! `flowd_platform_executor`'s session. A call that names no attempt is still judged by `flowd.socket`'s run ledger, and
//! that socket's policy is asked before every landing.
//!
//! `--landing-closed-account-key` names one of those keys, by its id. An attempt of a `protected-closed-account` install
//! then counts when that key signed it. Without it only a `protected` install counts. Platform has the same setting of its
//! own, `PLATFORM_CI_CLOSED_ACCOUNT_KEY`, and a landing needs both.

//!
//! `--prototype-only-landing-unprotected-key` is for the forge prototype only and is no product setting (forge prototype
//! plan, owner decisions 12 and 14, and the owner's answer of 23 December 2026: "we don't need protected install nor
//! dedicated ci host"). It names one of the receipt keys, by its id. An attempt of a `developer` install, a flowd that is
//! not protected, then counts when that key signed it. Every other check stays: the attempt, the commit, the workflow,
//! the signature, the policy, the trunk and the age. Without the flag such an attempt is refused, as before. The program
//! says at its start that the flag is set. Platform has its own setting for the same receipt,
//! `prototype_only_accept_unprotected_flowd_receipt`, and a landing needs both.

use std::path::PathBuf;
use std::sync::Arc;

use forge_ci::hosted_plan_adapter::{parse_listen, serve, Credential};
use forge_hosted_plan::{FlowdCalls, Remote, StoreService};
use forge_workflow::hosted_queue::SharpProgram;

fn main() {
    if let Err(e) = run() {
        eprintln!("forgectl-hosted-plan: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let (mut listen, mut project, mut repo, mut db, mut sharp) = (None, None, None, None, None);
    let (mut flowd, mut installation, mut trust, mut credential, mut tls_domain) =
        (None, None, None, None, None);
    let (mut remote, mut share_records, mut shown) = (None, false, None);
    let (mut landing, mut keys, mut closed, mut runs) = (None, None, None, None);
    // Owner decision 21 (23 December 2026): see the module's text. Compile only, untested.
    let (mut parent, mut landing_file): (Option<String>, Option<String>) = (None, None);
    // PROTOTYPE ONLY: see the module's text.
    let mut prototype_unprotected: Option<String> = None;
    // Forge prototype, 23 December 2026: see the module's text.
    let mut sharp_gate_by_queue_run = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--share-records" {
            share_records = true;
            continue;
        }
        if a == "--sharp-gate-by-queue-run" {
            sharp_gate_by_queue_run = true;
            continue;
        }
        let slot = match a.as_str() {
            "--listen" => &mut listen,
            "--project" => &mut project,
            "--repo" => &mut repo,
            "--db" => &mut db,
            "--sharp" => &mut sharp,
            "--remote" => &mut remote,
            "--credential-file" => &mut shown,
            "--flowd" => &mut flowd,
            "--flowd-installation" => &mut installation,
            "--flowd-trust" => &mut trust,
            "--flowd-credential" => &mut credential,
            "--flowd-parent-credential" => &mut parent,
            "--flowd-tls-domain" => &mut tls_domain,
            "--landing-workflow" => &mut landing,
            "--landing-workflow-file" => &mut landing_file,
            "--landing-receipt-keys" => &mut keys,
            "--landing-closed-account-key" => &mut closed,
            "--prototype-only-landing-unprotected-key" => &mut prototype_unprotected,
            "--flowd-runs-credential" => &mut runs,
            other => return Err(format!("unknown argument {other}")),
        };
        *slot = Some(args.next().ok_or(format!("{a} needs a value"))?);
    }
    // Before anything is opened: an address that is not loopback is refused whatever else is wrong.
    let addr = parse_listen(&listen.ok_or("--listen <loopback addr:port> is required")?)?;
    let project = project.ok_or("--project <id> is required")?;
    let repo = PathBuf::from(repo.ok_or("--repo <checkout> is required")?);
    // Relative to where the caller stands, not to the checkout.
    let db = db
        .map(|db| std::path::absolute(&db).map_err(|e| format!("--db {db}: {e}")))
        .transpose()?;
    let shown = shown
        .map(|file: String| {
            Credential::from_file(&file).map_err(|e| format!("--credential-file: {e}"))
        })
        .transpose()?;
    let sharp = sharp
        .map(|p| std::fs::canonicalize(&p).map_err(|e| format!("--sharp {p}: {e}")))
        .transpose()?;
    let flowd = match (flowd, installation, trust, credential, parent) {
        (None, None, None, None, None) if tls_domain.is_none() => None,
        (Some(address), Some(installation), Some(trust), Some(credential), None) => Some(
            FlowdCalls::new(&address, &installation, &trust, &credential, tls_domain)?,
        ),
        (Some(address), Some(installation), Some(trust), None, Some(parent)) => {
            Some(FlowdCalls::with_parent(
                &address,
                &installation,
                &trust,
                &parent,
                tls_domain,
                &project,
            )?)
        }
        _ => return Err(
            "--flowd, --flowd-installation, --flowd-trust and exactly one of --flowd-credential and --flowd-parent-credential go together"
                .into(),
        ),
    };
    // Which of the two names the landing workflow: `Ok` the version itself, `Err` the file that holds it.
    let landing = match (landing, landing_file) {
        (Some(_), Some(_)) => {
            return Err("--landing-workflow and --landing-workflow-file exclude each other".into())
        }
        (Some(version), None) => Some(Ok(version)),
        (None, Some(file)) => Some(Err(file)),
        (None, None) => None,
    };
    let flowd = match (flowd, landing, keys) {
        (flowd, None, None)
            if runs.is_none() && closed.is_none() && prototype_unprotected.is_none() =>
        {
            flowd
        }
        (Some(flowd), Some(landing), Some(keys)) => {
            if let Some(id) = &prototype_unprotected {
                eprintln!(
                    "forgectl-hosted-plan: PROTOTYPE ONLY: an attempt of a flowd that is not protected admits a candidate when the key {id} signed its receipt"
                );
            }
            let (closed, unprotected) = (closed.as_deref(), prototype_unprotected.as_deref());
            let runs = runs.as_deref();
            Some(match landing {
                Ok(version) => {
                    flowd.with_landing_runs(&version, &keys, closed, unprotected, runs)?
                }
                Err(file) => {
                    flowd.with_landing_runs_from_file(&file, &keys, closed, unprotected, runs)?
                }
            })
        }
        _ => {
            return Err(
                "--landing-workflow or --landing-workflow-file, and --landing-receipt-keys go together, and they need --flowd"
                    .into(),
            )
        }
    };
    if sharp_gate_by_queue_run && (sharp.is_none() || flowd.is_none()) {
        return Err(
            "--sharp-gate-by-queue-run needs --sharp and --flowd: flowd's run of the candidate is the gate then"
                .into(),
        );
    }
    let remote = remote
        .map(|name: String| Remote::new(&repo, &name))
        .transpose()?;
    std::env::set_current_dir(&repo).map_err(|e| format!("--repo {}: {e}", repo.display()))?;
    let mut service = StoreService::open(&project, db, share_records)?;
    if let Some(program) = sharp {
        if sharp_gate_by_queue_run {
            eprintln!(
                "forgectl-hosted-plan: Sharp composes and runs no gate of its own: flowd's run of a candidate is its gate"
            );
        } else if std::env::var_os("SHARP_CHECK_SANDBOX").is_none() {
            eprintln!(
                "forgectl-hosted-plan: SHARP_CHECK_SANDBOX is not set: Sharp refuses to compose a tree that has a gate (sandbox_unavailable)"
            );
        }
        service = service.with_composer(Box::new(SharpProgram {
            program,
            gate_by_caller: sharp_gate_by_queue_run,
        }));
    }
    if let Some(remote) = remote {
        service = service.with_remote(remote);
    }
    if let Some(flowd) = flowd {
        service = service.with_flowd(flowd);
    }
    let store = service.store().display().to_string();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("bind {addr}: {e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        eprintln!("forgectl-hosted-plan: listening on {addr}, project {project}, plan {store}");
        if shown.is_none() {
            eprintln!(
                "forgectl-hosted-plan: no --credential-file: any process on this host that reaches {addr} can read and write this plan"
            );
        }
        serve(Arc::new(service), shown, listener).await;
        Ok(())
    })
}
