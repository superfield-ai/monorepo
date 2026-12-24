//! The worker's care for the build stores: it binds each configured store to its trunk, fills it from one build of each
//! trunk commit, meters what it holds and frees what no live commit uses (`superfield_platform::forge::build_store`, `platform/docs/billing.md`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use melt_core::ActorKind;
use melt_pg::{PgError, Pool};
use serde_json::json;
use superfield_platform::forge::build_cache::{
    require_storage_price, StoragePrice, STORAGE_SERVICE, STORAGE_UNIT, TRUNK_BUILD_UNIT,
};
use superfield_platform::forge::build_store::{
    live_set, BuildEnd, StoreSource, TenantStore, JOB_STORE_REPLACED, PROGRAM_REFUSED,
};
use superfield_platform::forge::code::{CodeReader, GitCodeReader};
use superfield_platform::forge::config::ForgeConfig;
use superfield_platform::forge::trunk_build::{RunningReads, TrunkBuild, TrunkJobs};
use superfield_platform::forge::{ForgeError, ProjectRef, RepoRef, ReposRoot};
use uuid::Uuid;

use crate::billing;
use crate::forge_worker::configured_project;
use crate::payments;
use crate::registry::AuditRow;

/// Who frees a store's entries.
const ACTOR: &str = "system:forge-build-store";

/// The time between two looks at the job that builds trunk.
const LOOK_EVERY: Duration = Duration::from_secs(30);

// Plan: platform-forge-build-store (forge plan §4.7 items 1 to 7 and 9)
// Intent: a store is filled, metered and freed with no agent asking for any of it.
// Approach: one thread in the worker, which holds the repositories and the database. Metering comes first, so bytes
//           that were there for the hour are counted before they are freed. A store that fails is logged and does
//           not stop the others. A missing price stops filling and metering, and never stops freeing. The same thread
//           steps the job that builds trunk, so nothing frees a store between a build's opening and its record. ctl's
//           program may take minutes, so no database connection is held while it runs.
// Status: implemented, compile only, untested. Off until the forge's configuration has `build_store`. No job starts
//         until it has `build_store.jobs` too.
/// Sweep every configured store now and then again after each interval, for as long as the worker lives. It does
/// nothing when the forge's configuration has no `build_store`.
pub fn spawn_sweep(
    pool: Pool,
    forge: Arc<ForgeConfig>,
    repos: PathBuf,
    admitter: crate::requests::Admitter,
) {
    let Ok((every, builds, by_flowd)) = forge
        .build_store()
        .map(|s| (s.sweep_every, s.jobs.is_some(), s.flowd_builds.is_some()))
    else {
        return;
    };
    let code = GitCodeReader {
        repos: ReposRoot(repos),
    };
    std::thread::spawn(move || {
        let mut swept: Option<Instant> = None;
        // A build that waits for the same reason says it once.
        let mut said: BTreeMap<Uuid, String> = BTreeMap::new();
        let mut refused = Refused::new();
        let mut reads = RunningReads::default();
        loop {
            if by_flowd {
                for project in forge.build_store_projects() {
                    match flowd_step(&pool, &forge, &code, &admitter, project) {
                        Ok(()) => {
                            said.remove(&project);
                        }
                        Err(why) if said.get(&project) != Some(&why) => {
                            eprintln!("forge: build store of project {project}, by flowd: {why}");
                            said.insert(project, why);
                        }
                        Err(_) => {}
                    }
                }
            }
            if builds {
                for project in forge.build_store_projects() {
                    match step(&pool, &forge, &code, project, &mut refused, &mut reads) {
                        Ok(()) => {
                            said.remove(&project);
                        }
                        Err(why) if said.get(&project) != Some(&why) => {
                            eprintln!("forge: trunk build of project {project}: {why}");
                            said.insert(project, why);
                        }
                        Err(_) => {}
                    }
                }
            }
            if swept.is_none_or(|at| at.elapsed() >= every) {
                swept = Some(Instant::now());
                for project in forge.build_store_projects() {
                    if let Err(e) = sweep(&pool, &forge, &code, project) {
                        eprintln!("forge: build store of project {project}: {e}");
                    }
                }
            }
            std::thread::sleep(if builds || by_flowd {
                LOOK_EVERY.min(every)
            } else {
                every
            });
        }
    });
}

fn connection(pool: &Pool) -> Result<melt_pg::Pooled, String> {
    pool.get(Duration::from_secs(5)).map_err(|e| e.to_string())
}

fn sweep(pool: &Pool, forge: &ForgeConfig, code: &GitCodeReader, id: Uuid) -> Result<(), String> {
    let said = |e: ForgeError| e.to_string();
    let (project, repo) = configured_project(&mut *connection(pool)?, forge, id)?;
    let store = forge.build_store().map_err(said)?.tenant(project.tenant);
    let trunk = code.trunk(&repo).map_err(said)?;
    store
        .bind(&StoreSource {
            repos: &code.repos,
            repo: &repo,
            trunk_ref: &trunk.ref_name,
        })
        .map_err(said)?;
    let hour = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs()
        / 3600;
    if let Err(e) = meter(pool, &store, project.tenant, hour) {
        eprintln!(
            "forge: build store of tenant {}: not metered: {e}",
            project.tenant
        );
    }
    // No connection is held while the plan service answers.
    let plan = forge.plan(&project).map_err(said)?;
    let freed = store
        .free(|| live_set(code, plan.as_ref(), &project, &repo))
        .map_err(said)?;
    if freed.freed == 0 {
        return Ok(());
    }
    let row = AuditRow {
        action: "forge.cache.free".into(),
        actor_id: ACTOR.into(),
        actor_kind: ActorKind::System,
        resource_type: "tenant".into(),
        resource_id: project.tenant.to_string(),
        detail: Some(
            json!({ "tenant_id": project.tenant.to_string(), "entries": freed.freed,
                             "bytes": freed.freed_bytes }),
        ),
    };
    connection(pool)?
        .transaction::<_, PgError>(|tx| row.write(tx))
        .map_err(|e| format!("freed {} entries, not audited: {e}", freed.freed))
}

/// Meter the store for `hour`. The bytes are counted first, with no connection and no lock on the price versions.
fn meter(pool: &Pool, store: &TenantStore<'_>, tenant: Uuid, hour: u64) -> Result<(), String> {
    // With no price nothing is counted.
    storage_price(&mut *connection(pool)?)?;
    let sample = billing::StorageSample::take(store).map_err(text)?;
    billing::meter_stored_bytes(&mut *connection(pool)?, store, tenant, hour, sample)
        .map(|_| ())
        .map_err(text)
}

// ---- The build of trunk ----

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The commit of each project whose last build ended with no job, and when. What refused it rarely changes in one look, so
/// the same commit waits for one sweep interval. A restart forgets it.
type Refused = BTreeMap<Uuid, (String, Instant)>;

/// Bring the build of trunk one step on: settle the job that is under way, or start one for a commit never built.
fn step(
    pool: &Pool,
    forge: &ForgeConfig,
    code: &GitCodeReader,
    id: Uuid,
    refused: &mut Refused,
    reads: &mut RunningReads,
) -> Result<(), String> {
    let (project, repo) = configured_project(&mut *connection(pool)?, forge, id)?;
    let settings = forge.build_store().map_err(text)?;
    let Some(jobs) = &settings.jobs else {
        return Ok(());
    };
    let tenant = project.tenant;
    let store = settings.tenant(tenant);
    if let Some(mut build) = store.read_job::<TrunkBuild>().map_err(text)? {
        let end = match build.end {
            Some(end) => end,
            None => {
                let Some(end) = jobs.ended(&store, tenant, &build, reads).map_err(text)? else {
                    return Ok(());
                };
                build.end = Some(end);
                store.write_job(&build).map_err(text)?;
                end
            }
        };
        settle(pool, jobs, &store, tenant, &build, end)?;
        if end == BuildEnd::NeverStarted {
            refused.insert(id, (build.commit, Instant::now()));
        }
        return Ok(());
    }
    // Both prices are known before anything runs: nothing runs unbilled (`platform/docs/billing.md`).
    let trunk = code.trunk(&repo).map_err(text)?;
    if let Some((commit, at)) = refused.get(&id) {
        if *commit == trunk.oid && at.elapsed() < settings.sweep_every {
            return Ok(());
        }
    }
    let source = StoreSource {
        repos: &code.repos,
        repo: &repo,
        trunk_ref: &trunk.ref_name,
    };
    {
        let mut c = connection(pool)?;
        storage_price(&mut c)?;
        payable(&mut c, tenant)?;
    }
    jobs.place_store(&store, tenant).map_err(text)?;
    store.bind(&source).map_err(text)?;
    if store.has_trunk_build(&trunk.oid).map_err(text)? {
        return Ok(());
    }
    let agent = whose(
        &mut *connection(pool)?,
        &project,
        &repo,
        &trunk.ref_name,
        &trunk.oid,
    )?;
    let mut build = jobs.new_build(&trunk.oid, agent);
    store.write_job(&build).map_err(text)?;
    // A failure from here on leaves the record, and the next look settles it.
    let checkout = jobs.prepare(&source, &build).map_err(text)?;
    build.reservation = Some(hold(pool, tenant, &build.id, jobs.lease_secs())?);
    store.write_job(&build).map_err(text)?;
    jobs.launch(&store, &source, &checkout, &mut build, reads)
        .map_err(text)
}

/// Close an ended build, bill it when it passed, copy its crates into the store and remove what is left of its job.
/// Each part may be repeated, so a crash between two of them is made good by the next look.
fn settle(
    pool: &Pool,
    jobs: &TrunkJobs,
    store: &TenantStore<'_>,
    tenant: Uuid,
    build: &TrunkBuild,
    end: BuildEnd,
) -> Result<(), String> {
    let mut passed = end == BuildEnd::Passed;
    let mut why = None;
    if store.has_build(&build.id).map_err(text)? {
        match store.close_build(&build.id, end) {
            // Nobody can say what this build used. It fills nothing and is not billed. ctl keeps it as unsettled, so
            // nothing is freed while its commit is live.
            Err(ForgeError::Failed { code, detail })
                if code == PROGRAM_REFUSED || code == JOB_STORE_REPLACED =>
            {
                why = Some(format!("{code}: {detail}"));
                passed = false;
            }
            closed => closed.map_err(text)?,
        }
    }
    let mut added = None;
    if passed {
        bill(pool, tenant, build)?;
        let price = storage_price(&mut *connection(pool)?);
        match price.and_then(|p| store.warm(&build.id, &p).map_err(text)) {
            Ok(bytes) => added = Some(bytes),
            // Trunk moved while the job ran, most often. The next commit has a build of its own.
            Err(e) => why = Some(e),
        }
    } else if let Some(reservation) = &build.reservation {
        payments::release(&mut *connection(pool)?, reservation).map_err(text)?;
    }
    jobs.clean(store, tenant, build).map_err(text)?;
    let row = AuditRow {
        action: "forge.cache.warm".into(),
        actor_id: ACTOR.into(),
        actor_kind: ActorKind::System,
        resource_type: "tenant".into(),
        resource_id: tenant.to_string(),
        detail: Some(
            json!({ "tenant_id": tenant.to_string(), "build": build.id, "commit": build.commit,
                    "agent": build.agent, "passed": passed, "job_started": end != BuildEnd::NeverStarted,
                    "added_bytes": added, "why": why }),
        ),
    };
    connection(pool)?
        .transaction::<_, PgError>(|tx| row.write(tx))
        .map_err(text)?;
    store.clear_job().map_err(text)
}

fn storage_price(c: &mut melt_pg::Connection) -> Result<StoragePrice, String> {
    let version = billing::version_pricing(c, STORAGE_SERVICE, STORAGE_UNIT).map_err(text)?;
    require_storage_price(version).map_err(text)
}

/// Whether the tenant can pay for one build of trunk now. It holds nothing.
fn payable(c: &mut melt_pg::Connection, tenant: Uuid) -> Result<(), String> {
    match payments::admit(
        c,
        "",
        &tenant.to_string(),
        STORAGE_SERVICE,
        TRUNK_BUILD_UNIT,
    )
    .map_err(text)?
    {
        payments::Admission::Admitted => Ok(()),
        payments::Admission::PaymentRequired(_) => {
            Err("payment_required: the tenant's balance does not cover a build".to_string())
        }
    }
}

fn usage_key(build: &str) -> String {
    format!("{TRUNK_BUILD_UNIT}:{build}")
}

/// Hold the price of one build of trunk against the tenant's balance.
fn hold(pool: &Pool, tenant: Uuid, build: &str, secs: u64) -> Result<String, String> {
    let mut c = connection(pool)?;
    c.batch_execute("begin").map_err(text)?;
    let reserved = payments::reserve(
        &mut c,
        "",
        &tenant.to_string(),
        STORAGE_SERVICE,
        TRUNK_BUILD_UNIT,
        &usage_key(build),
        payments::Hold::Lease(Duration::from_secs(secs)),
    );
    match reserved {
        Ok(payments::Reserved::Held(id)) => {
            c.batch_execute("commit").map_err(text)?;
            Ok(id)
        }
        other => {
            let _ = c.batch_execute("rollback");
            Err(other.map_or_else(text, |_| {
                "payment_required: the tenant's balance does not cover a build".to_string()
            }))
        }
    }
}

/// Record one passed build of trunk in the ledger, once, and end its hold.
fn bill(pool: &Pool, tenant: Uuid, build: &TrunkBuild) -> Result<(), String> {
    let mut c = connection(pool)?;
    c.batch_execute("begin").map_err(text)?;
    let billed = billing::record(
        &mut c,
        &billing::UsageEvent {
            idempotency_key: usage_key(&build.id),
            tenant_id: tenant.to_string(),
            agent_id: build.agent.clone(),
            service: STORAGE_SERVICE.to_string(),
            unit: TRUNK_BUILD_UNIT.to_string(),
            quantity: 1,
            model: None,
        },
    )
    .map_err(text)
    .and_then(|_| match &build.reservation {
        Some(id) => payments::settle(&mut c, id).map(|_| ()).map_err(text),
        None => Ok(()),
    });
    if billed.is_ok() {
        c.batch_execute("commit").map(|_| ()).map_err(text)
    } else {
        let _ = c.batch_execute("rollback");
        billed
    }
}

/// The agent whose work trunk's commit is: the one a CI run of the commit was filed for, else the one that pushed it to
/// trunk, as the first push of a repository is. A commit nobody answers for is not built, because its usage would name
/// no agent.
fn whose(
    c: &mut melt_pg::Connection,
    project: &ProjectRef,
    repo: &RepoRef,
    trunk_ref: &str,
    commit: &str,
) -> Result<Uuid, String> {
    let tenant = project.tenant.to_string();
    let tested = c
        .query(
            "select agent_id::text from service_requests
             where tenant_id = $1::uuid and repository = $2 and commit_sha = $3 and kind = 'ci'
             order by created_at limit 1",
            &[Some(&tenant), Some(&repo.name), Some(commit)],
        )
        .map_err(text)?;
    let found = |rows: &melt_pg::Rows| {
        let agent = rows.rows.first()?.first()?.as_deref()?;
        Uuid::parse_str(agent.strip_prefix("agent:").unwrap_or(agent)).ok()
    };
    if let Some(agent) = found(&tested) {
        return Ok(agent);
    }
    let pushed = json!([{ "ref": trunk_ref, "new": commit }]).to_string();
    let git = format!("{}.git", repo.name);
    let pushes = c
        .query(
            "select actor_id from audit_log
             where action = 'git.push' and resource_type = 'git_repository' and actor_kind = 'agent'
               and detail->>'tenant' = $1 and split_part(resource_id, '/', 2) in ($2, $3)
               and detail->>'outcome' = 'succeeded' and detail->'refs' @> $4::jsonb
             order by id desc limit 1",
            &[Some(&tenant), Some(&repo.name), Some(&git), Some(&pushed)],
        )
        .map_err(text)?;
    found(&pushes).ok_or_else(|| {
        format!("forge_trunk_commit_names_no_agent: no agent tested or pushed {commit}")
    })
}

// ---- The builds flowd runs (prototype) ----

/// The `operation` of the run that builds trunk for the store.
const TRUNK_OPERATION: &str = "build-store-trunk";

/// The build of trunk that waits for its run, kept in the store's `trunk-job.json`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct FlowdTrunkBuild {
    id: String,
    commit: String,
    workflow_version: String,
    agent: String,
}

// Plan: forge build checklist, "Next, in order", item 3 (forge plan §4.7 items 4, 5 and 9)
// Intent: with `build_store.flowd_builds`, trunk fills the store with no agent asking, a ticket's job only borrows
//         from it, and every build is counted.
// Approach: each look counts the attempts that ended and removes their own stores. For a commit of trunk that was
//           never built it opens a build through ctl's program on a clean checkout, offers the build's own store
//           to flowd as the warm slot of that commit and the landing workflow, and files one ordinary CI run of it
//           under the agent whose work the commit is. When that run succeeded, the program's own `warm` copies the
//           store in. It refuses a commit trunk no longer names. The run is billed as every CI run is, so no
//           `trunk-build` unit is billed here. Stored bytes are metered by the sweep.
// Status: prototype only, compile only, untested. It ran on the forge demo on 23 December 2026. Not covered: an
//         agent's own run of trunk's commit and the landing workflow may take the warm slot first. It runs the same
//         commands on the same tree, so what it compiles is what Platform's run would. Platform then warms when its
//         own run succeeded, and does not wait for the other.
fn flowd_step(
    pool: &Pool,
    forge: &ForgeConfig,
    code: &GitCodeReader,
    admitter: &crate::requests::Admitter,
    id: Uuid,
) -> Result<(), String> {
    use superfield_platform::forge::build_store::NewBuild;
    use superfield_platform::forge::tickets::PlanStore;

    let (project, repo) = configured_project(&mut *connection(pool)?, forge, id)?;
    let settings = forge.build_store().map_err(text)?;
    let Some(flowd) = &settings.flowd_builds else {
        return Ok(());
    };
    let tenant = project.tenant;
    let store = settings.tenant(tenant);
    let trunk = code.trunk(&repo).map_err(text)?;
    let source = StoreSource {
        repos: &code.repos,
        repo: &repo,
        trunk_ref: &trunk.ref_name,
    };
    // No price, no store: nothing may add bytes that nobody meters (`platform/docs/billing.md`).
    storage_price(&mut *connection(pool)?)?;
    store.bind(&source).map_err(text)?;

    // The attempts that ended. A commit that an open ticket's branch names is that ticket's.
    let plan = forge.plan(&project).map_err(text)?;
    let heads: BTreeMap<String, String> = plan
        .open_tickets(&project)
        .map_err(text)?
        .into_iter()
        .filter_map(|t| Some((code.head_oid(&repo, &t.branch).ok()?, t.id)))
        .collect();
    store
        .settle_flowd_jobs(flowd.settle_after, &|commit| heads.get(commit).cloned())
        .map_err(text)?;

    let workflow = forge.landing_workflow(&project).map_err(text)?;
    let submission = |build: &FlowdTrunkBuild| crate::requests::Submission {
        agent: build.agent.clone(),
        kind: crate::requests::Kind::Ci,
        idempotency_key: format!("build-store-trunk:{}", build.id),
        repository: repo.name.clone(),
        commit_sha: build.commit.clone(),
        param: TRUNK_OPERATION.to_string(),
        workflow_digest: None,
        workflow_version: Some(build.workflow_version.clone()),
        force_full_run: false,
        origin: String::new(),
        caller_scopes: Vec::new(),
        tenant_override: None,
    };
    if let Some(build) = store.read_job::<FlowdTrunkBuild>().map_err(text)? {
        // The run of the build that is under way. The same key files nothing twice.
        let filed = crate::requests::admit(admitter, pool, submission(&build), None);
        let end = match &filed {
            Ok((_, doc)) => match doc["status"].as_str() {
                Some("succeeded") => BuildEnd::Passed,
                Some("failed" | "cancelled" | "expired") => BuildEnd::Failed,
                _ => return Ok(()),
            },
            // Refused before anything ran, such as a balance that does not cover a run.
            Err(_) => BuildEnd::Failed,
        };
        store.close_warm_slot(&build.commit).map_err(text)?;
        let mut why = match &filed {
            Err((status, doc)) => Some(format!(
                "the run was not filed: {status} {}",
                doc["error"].as_str().unwrap_or("with no reason")
            )),
            Ok(_) => None,
        };
        let mut added = None;
        if store.has_build(&build.id).map_err(text)? {
            store.close_build(&build.id, end).map_err(text)?;
            if end == BuildEnd::Passed {
                let price = storage_price(&mut *connection(pool)?)?;
                match store.warm(&build.id, &price) {
                    Ok(bytes) => added = Some(bytes),
                    // Trunk moved while the run was under way, most often. The next commit has a build of its own.
                    Err(e) => why = Some(e.to_string()),
                }
            }
            let ticket = landed_ticket(&mut *connection(pool)?, &project, &build.commit)?;
            store
                .log_trunk_build(&build.id, ticket, added)
                .map_err(text)?;
        }
        let row = AuditRow {
            action: "forge.cache.warm".into(),
            actor_id: ACTOR.into(),
            actor_kind: ActorKind::System,
            resource_type: "tenant".into(),
            resource_id: tenant.to_string(),
            detail: Some(
                json!({ "tenant_id": tenant.to_string(), "build": build.id, "commit": build.commit,
                    "agent": build.agent, "passed": end == BuildEnd::Passed, "by": "flowd",
                    "added_bytes": added, "why": why }),
            ),
        };
        connection(pool)?
            .transaction::<_, PgError>(|tx| row.write(tx))
            .map_err(text)?;
        return store.clear_job().map_err(text);
    }
    if store.has_trunk_build(&trunk.oid).map_err(text)? {
        return Ok(());
    }
    let agent = whose(
        &mut *connection(pool)?,
        &project,
        &repo,
        &trunk.ref_name,
        &trunk.oid,
    )?;
    let build = FlowdTrunkBuild {
        id: format!("trunk-{}", Uuid::new_v4()),
        commit: trunk.oid.clone(),
        workflow_version: workflow.as_str().to_string(),
        agent: agent.to_string(),
    };
    submission(&build).check()?;
    // A clean checkout of the commit, for the program's own look at it. flowd makes the job's checkout itself.
    let checkout = store
        .scratch_checkout(&source, &build.id, &build.commit)
        .map_err(text)?;
    let opened = store.open_build(
        &source,
        &NewBuild {
            id: build.id.clone(),
            commit: build.commit.clone(),
            ticket: None,
            agent,
            job_store: None,
        },
        &checkout,
    );
    let _ = std::fs::remove_dir_all(&checkout);
    opened.map_err(text)?;
    store.write_job(&build).map_err(text)?;
    store
        .offer_warm_slot(&build.commit, &build.workflow_version, &build.id)
        .map_err(text)?;
    // Filed at the next look too, under the same key, so a failure here loses nothing.
    crate::requests::admit(admitter, pool, submission(&build), None)
        .map(|_| ())
        .map_err(|(status, doc)| {
            format!(
                "the run of trunk {} was not filed: {status} {}",
                build.commit,
                doc["error"].as_str().unwrap_or("with no reason")
            )
        })
}

/// The ticket whose landing made `commit` trunk's, from the landing's own audit row. `None` for a commit that was
/// pushed, as the first commit of a repository is.
fn landed_ticket(
    c: &mut melt_pg::Connection,
    project: &ProjectRef,
    commit: &str,
) -> Result<Option<String>, String> {
    let found = c
        .query(
            "select detail->>'ticket' from audit_log
             where action = 'forge.queue.landed' and resource_type = 'project' and resource_id = $1
               and result = 'allowed' and detail->>'tenant_id' = $2 and detail->>'trunk_oid' = $3
             order by id desc limit 1",
            &[
                Some(&project.project.to_string()),
                Some(&project.tenant.to_string()),
                Some(commit),
            ],
        )
        .map_err(text)?;
    Ok(found.rows.first().and_then(|row| row.first()?.clone()))
}
