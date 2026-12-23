//! `forgectl-hosted-plan`: one project's plan over loopback HTTP, for Platform (`ctl-hosted-plan-adapter`).
//!
//! Usage: `forgectl-hosted-plan --listen 127.0.0.1:<port> --project <id> --repo <checkout> [--db <store>] [--credential-file <file>] [--share-records] [--sharp <program>] [--remote <name>] [--flowd <https url> --flowd-installation <id> --flowd-trust <pem file> --flowd-credential <file> [--flowd-tls-domain <name>] [--landing-workflow <version> --landing-receipt-keys <id>:<hex>,... [--landing-closed-account-key <id>] [--prototype-only-landing-unprotected-key <id>] [--flowd-runs-credential <file>]]]`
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
//! Its gate runs only in the sandbox launcher that `SHARP_CHECK_SANDBOX` names in this program's environment.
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
    // PROTOTYPE ONLY: see the module's text.
    let mut prototype_unprotected: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--share-records" {
            share_records = true;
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
            "--flowd-tls-domain" => &mut tls_domain,
            "--landing-workflow" => &mut landing,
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
    let flowd =
        match (flowd, installation, trust, credential) {
            (None, None, None, None) if tls_domain.is_none() => None,
            (Some(address), Some(installation), Some(trust), Some(credential)) => Some(
                FlowdCalls::new(&address, &installation, &trust, &credential, tls_domain)?,
            ),
            _ => return Err(
                "--flowd, --flowd-installation, --flowd-trust and --flowd-credential go together"
                    .into(),
            ),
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
            Some(flowd.with_landing_runs(
                &landing,
                &keys,
                closed.as_deref(),
                prototype_unprotected.as_deref(),
                runs.as_deref(),
            )?)
        }
        _ => {
            return Err(
                "--landing-workflow and --landing-receipt-keys go together, and they need --flowd"
                    .into(),
            )
        }
    };
    let remote = remote
        .map(|name: String| Remote::new(&repo, &name))
        .transpose()?;
    std::env::set_current_dir(&repo).map_err(|e| format!("--repo {}: {e}", repo.display()))?;
    let mut service = StoreService::open(&project, db, share_records)?;
    if let Some(program) = sharp {
        service = service.with_composer(Box::new(SharpProgram { program }));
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
