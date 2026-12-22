//! `forgectl-hosted-plan`: one project's plan over loopback HTTP, for Platform (`ctl-hosted-plan-adapter`).
//!
//! Usage: `forgectl-hosted-plan --listen 127.0.0.1:<port> --project <id> --repo <checkout> [--db <store>] [--share-records] [--sharp <program>]`
//!
//! `--project` is the hosted service's id for the project. A call that names another one is refused. `--repo` is the
//! code checkout: the program runs there, so forgectl's own configuration names the plan store unless `--db` does.
//!
//! `--share-records` moves the plan's queue and batch records into the plan, for every writer. It is one way, and it
//! needs every `forgectl` on the plan to be new enough. The queue calls are refused until it was given once.
//!
//! `--sharp` names the `sharp` program that merges the tickets of a candidate. Without it plain Git merges them, and
//! every text conflict is a question.

use std::path::PathBuf;
use std::sync::Arc;

use forge_ci::hosted_plan_adapter::{parse_listen, serve};
use forge_hosted_plan::StoreService;
use forge_workflow::hosted_queue::SharpProgram;

fn main() {
    if let Err(e) = run() {
        eprintln!("forgectl-hosted-plan: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let (mut listen, mut project, mut repo, mut db, mut sharp) = (None, None, None, None, None);
    let mut share_records = false;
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
    let sharp = sharp
        .map(|p| std::fs::canonicalize(&p).map_err(|e| format!("--sharp {p}: {e}")))
        .transpose()?;
    std::env::set_current_dir(&repo).map_err(|e| format!("--repo {}: {e}", repo.display()))?;
    let mut service = StoreService::open(&project, db, share_records)?;
    if let Some(program) = sharp {
        service = service.with_composer(Box::new(SharpProgram { program }));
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
        serve(Arc::new(service), listener).await;
        Ok(())
    })
}
