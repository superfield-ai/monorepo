//! The worker's sweep of the build stores: it binds each configured store to its trunk, meters what the store holds and
//! frees what no live commit uses (`superfield_platform::forge::build_store`, `platform/docs/billing.md`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use melt_core::ActorKind;
use melt_pg::{Connection, PgError, Pool};
use serde_json::json;
use superfield_platform::forge::build_store::{live_set, StoreSource};
use superfield_platform::forge::code::{CodeReader, GitCodeReader};
use superfield_platform::forge::config::ForgeConfig;
use superfield_platform::forge::{ForgeError, ProjectRef, RepoRef, ReposRoot};
use uuid::Uuid;

use crate::billing;
use crate::registry::AuditRow;

/// Who frees a store's entries.
const ACTOR: &str = "system:forge-build-store";

// Plan: platform-forge-build-store (forge plan §4.7 items 7 and 9)
// Intent: a store is metered and freed with no agent asking for either.
// Approach: one thread in the worker, which holds the repositories and the database. Metering comes first, so bytes
//           that were there for the hour are counted before they are freed. A store that fails is logged and does
//           not stop the others. A missing price stops metering and never stops freeing.
// Status: implemented, compile only, untested. Off until the forge's configuration has `build_store`.
/// Sweep every configured store now and then again after each interval, for as long as the worker lives. It does
/// nothing when the forge's configuration has no `build_store`.
pub fn spawn_sweep(pool: Pool, forge: Arc<ForgeConfig>, repos: PathBuf) {
    let Ok(every) = forge.build_store().map(|s| s.sweep_every) else {
        return;
    };
    let code = GitCodeReader {
        repos: ReposRoot(repos),
    };
    std::thread::spawn(move || loop {
        for project in forge.build_store_projects() {
            if let Err(e) = sweep(&pool, &forge, &code, project) {
                eprintln!("forge: build store of project {project}: {e}");
            }
        }
        std::thread::sleep(every);
    });
}

fn connection(pool: &Pool) -> Result<melt_pg::Pooled, String> {
    pool.get(Duration::from_secs(5)).map_err(|e| e.to_string())
}

/// The project's tenant, and the repository its configuration names when that is still the project's.
fn source(
    c: &mut Connection,
    forge: &ForgeConfig,
    id: Uuid,
) -> Result<(ProjectRef, RepoRef), String> {
    let found = c
        .query(
            "select tenant_id::text from projects where project_id = $1::uuid",
            &[Some(&id.to_string())],
        )
        .map_err(|e| e.to_string())?;
    let tenant = found
        .rows
        .first()
        .and_then(|row| Uuid::parse_str(row[0].as_deref()?).ok())
        .ok_or("no such project")?;
    let project = ProjectRef {
        tenant,
        project: id,
    };
    let name = forge.repository(&project).map_err(|e| e.to_string())?;
    let held = c
        .query(
            "select 1 from repos where project_id = $1::uuid and tenant_id = $2::uuid and name = $3",
            &[Some(&id.to_string()), Some(&tenant.to_string()), Some(name)],
        )
        .map_err(|e| e.to_string())?;
    if held.rows.is_empty() {
        return Err(format!("{name} is not a repository of the project"));
    }
    let repo = RepoRef {
        tenant,
        name: name.to_string(),
    };
    Ok((project, repo))
}

fn sweep(pool: &Pool, forge: &ForgeConfig, code: &GitCodeReader, id: Uuid) -> Result<(), String> {
    let said = |e: ForgeError| e.to_string();
    let (project, repo) = source(&mut *connection(pool)?, forge, id)?;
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
    let metered =
        billing::meter_stored_bytes(&mut *connection(pool)?, &store, project.tenant, hour);
    if let Err(e) = metered {
        eprintln!(
            "forge: build store of tenant {}: not metered: {e}",
            project.tenant
        );
    }
    // No connection is held while the plan service answers.
    let plan = forge.plan(&project).map_err(said)?;
    let freed = store
        .free(|| live_set(code, plan, &project, &repo))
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
