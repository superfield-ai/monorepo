//! Platform's data moves: row changes that run as a background job, never inside the seed
//! (`docs/engineering-strategy.md`, "Database migration policy"; melt-data's `moves`).
//!
//! The moves here re-key billing rows written before billing was keyed by tenant. Such a row holds an agent
//! ID in `tenant_id`. Each move puts the agent's tenant there instead, and a usage row also records the agent
//! in `agent_id`. A row whose agent has no tenant yet is left as it is; reads count it as its agent's
//! tenant's once the agent has one (`billing::TENANT_ROWS`), so balances are right before, during, and after.
//!
//! Every move is journaled in melt-data's `data_moves`, batched by keyset, resumable from its cursor, and
//! idempotent per batch: a batch selects only rows still keyed by an agent ID, so running it twice changes
//! nothing the second time. `superfield-platform moves run` runs them under a short-lived migration role
//! that holds only select and update on the tables involved.

use std::time::Duration;

use melt_core::Redacted;
use melt_data::moves::{self, Batch, DataMove, MoveError, Progress};
use melt_pg::{ConnectOptions, Connection};

/// The schema version that added `usage_ledger.agent_id` and the re-key trigger.
const NEEDS: i32 = 10;
const BATCH: usize = 500;

/// One batch of one table. `sql` takes `$1` (the cursor, or null) and `$2` (the limit) and returns the rows
/// moved, the rows scanned, and the last key scanned.
fn batch(
    c: &mut Connection,
    sql: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Batch, String> {
    let limit_text = limit.to_string();
    let r = c
        .query(sql, &[cursor, Some(&limit_text)])
        .map_err(|e| e.to_string())?;
    let row = r.rows.first().ok_or("the batch returned nothing")?;
    let n = |i: usize| -> u64 { row[i].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0) };
    let (moved, scanned) = (n(0), n(1));
    Ok(Batch {
        rows: moved,
        // Fewer rows than the limit means the end of the table.
        next_cursor: if scanned < limit as u64 {
            None
        } else {
            row[2].clone()
        },
    })
}

fn usage_step(c: &mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String> {
    batch(
        c,
        "with b as (
            select u.entry_id as k, a.tenant_id::text as tenant, u.tenant_id as agent
            from usage_ledger u join agents a on a.agent_id::text = u.tenant_id
            where u.agent_id is null and a.tenant_id is not null
              and ($1::text is null or u.entry_id > $1::uuid)
            order by u.entry_id limit $2::int
        ), m as (
            update usage_ledger u set tenant_id = b.tenant, agent_id = b.agent from b
            where u.entry_id = b.k returning 1
        )
        select (select count(*) from m)::text, (select count(*) from b)::text,
               (select k::text from b order by k desc limit 1)",
        cursor,
        limit,
    )
}

fn credits_step(c: &mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String> {
    batch(
        c,
        "with b as (
            select x.credit_id as k, a.tenant_id::text as tenant
            from balance_credits x join agents a on a.agent_id::text = x.tenant_id
            where a.tenant_id is not null and ($1::text is null or x.credit_id > $1::uuid)
            order by x.credit_id limit $2::int
        ), m as (
            update balance_credits x set tenant_id = b.tenant from b where x.credit_id = b.k returning 1
        )
        select (select count(*) from m)::text, (select count(*) from b)::text,
               (select k::text from b order by k desc limit 1)",
        cursor,
        limit,
    )
}

fn payments_step(c: &mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String> {
    batch(
        c,
        "with b as (
            select x.payment_id as k, a.tenant_id::text as tenant
            from payments x join agents a on a.agent_id::text = x.tenant_id
            where a.tenant_id is not null and ($1::text is null or x.payment_id > $1::uuid)
            order by x.payment_id limit $2::int
        ), m as (
            update payments x set tenant_id = b.tenant from b where x.payment_id = b.k returning 1
        )
        select (select count(*) from m)::text, (select count(*) from b)::text,
               (select k::text from b order by k desc limit 1)",
        cursor,
        limit,
    )
}

/// A tenant keeps one billing link. When it already has one, an agent's old link stays as it is; reads
/// resolve it to the tenant's page anyway.
fn links_step(c: &mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String> {
    batch(
        c,
        "with b as (
            select l.billing_id as k, a.tenant_id::text as tenant
            from billing_links l join agents a on a.agent_id::text = l.tenant_id
            where a.tenant_id is not null and ($1::text is null or l.billing_id > $1)
            order by l.billing_id limit $2::int
        ), pick as (
            select distinct on (tenant) k, tenant from b
            where not exists (select 1 from billing_links o where o.tenant_id = b.tenant)
            order by tenant, k
        ), m as (
            update billing_links l set tenant_id = pick.tenant from pick where l.billing_id = pick.k returning 1
        )
        select (select count(*) from m)::text, (select count(*) from b)::text,
               (select k from b order by k desc limit 1)",
        cursor,
        limit,
    )
}

/// Converge existing repositories that have a tenant but no project into a default project for that tenant.
fn repos_step(c: &mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String> {
    batch(
        c,
        "with b as (
            select r.owner as o, r.name as n, r.tenant_id as tenant
            from repos r
            where r.tenant_id is not null and r.project_id is null
              and ($1::text is null or r.owner || '/' || r.name > $1)
            order by r.owner, r.name limit $2::int
        ), distinct_tenants as (
            select distinct tenant from b
        ), ins as (
            insert into projects (project_id, tenant_id, name)
            select gen_random_uuid(), tenant, 'default'
            from distinct_tenants
            on conflict (tenant_id, name) do update set name = 'default'
            returning project_id, tenant_id
        ), m as (
            update repos r
            set project_id = ins.project_id
            from ins, b
            where r.owner = b.o and r.name = b.n and b.tenant = ins.tenant_id
            returning 1
        )
        select (select count(*) from m)::text, (select count(*) from b)::text,
               (select o || '/' || n from b order by o desc, n desc limit 1)",
        cursor,
        limit,
    )
}

/// The moves, in the order they run.
pub fn all() -> [DataMove; 5] {
    [
        DataMove {
            id: "001_usage_by_tenant",
            schema_version: NEEDS,
            batch_size: BATCH,
            step: usage_step,
        },
        DataMove {
            id: "002_credits_by_tenant",
            schema_version: NEEDS,
            batch_size: BATCH,
            step: credits_step,
        },
        DataMove {
            id: "003_payments_by_tenant",
            schema_version: NEEDS,
            batch_size: BATCH,
            step: payments_step,
        },
        DataMove {
            id: "004_billing_links_by_tenant",
            schema_version: NEEDS,
            batch_size: BATCH,
            step: links_step,
        },
        DataMove {
            id: "005_repos_by_project",
            schema_version: 17,
            batch_size: BATCH,
            step: repos_step,
        },
    ]
}

/// Run every move until it is done, or until `max_batches` per move. Returns each journal row.
pub fn run_all(
    c: &mut Connection,
    moves: &[DataMove],
    throttle: Duration,
    max_batches: Option<u32>,
) -> Result<Vec<Progress>, MoveError> {
    moves::validate(moves)?;
    moves
        .iter()
        .map(|m| moves::run_until_done(c, m, throttle, max_batches))
        .collect()
}

/// The tables the migration role may read and update.
const TABLES: &[&str] = &[
    "usage_ledger",
    "balance_credits",
    "payments",
    "billing_links",
    "agents",
    "repos",
    "projects",
];

/// Run the moves under a migration role that lives for one hour and is dropped afterwards. `admin` connects
/// with the rights to create a role.
pub fn run_scoped(admin: &ConnectOptions, throttle: Duration) -> Result<Vec<Progress>, String> {
    let mut a = Connection::connect(admin).map_err(|e| format!("connect: {e}"))?;
    crate::seed::check(&mut a)?;
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| format!("no randomness: {e}"))?;
    let role = format!("platform_move_{}", hex::encode(&raw[..6]));
    let password = Redacted::new(hex::encode(raw));
    let until = a
        .query(
            "select to_char((now() + interval '1 hour') at time zone 'UTC', 'YYYY-MM-DD HH24:MI:SS') || '+00'",
            &[],
        )
        .map_err(|e| e.to_string())?
        .rows[0][0]
        .clone()
        .ok_or("no time from the database")?;
    for sql in moves::migration_role_sql(&role, &password, &until, TABLES)? {
        a.batch_execute(&sql)
            .map_err(|e| format!("create the migration role: {e}"))?;
    }
    a.batch_execute(&format!("grant insert on projects to {role}"))
        .map_err(|e| format!("grant insert on projects: {e}"))?;
    let scoped = ConnectOptions {
        host: admin.host.clone(),
        port: admin.port,
        user: role.clone(),
        password,
        database: admin.database.clone(),
        timeout: admin.timeout,
        statement_timeout: admin.statement_timeout,
    };
    let result = Connection::connect(&scoped)
        .map_err(|e| format!("connect as the migration role: {e}"))
        .and_then(|mut c| run_all(&mut c, &all(), throttle, None).map_err(|e| e.to_string()));
    let _ = a.batch_execute(&format!("drop owned by {role}; drop role if exists {role}"));
    result
}

/// `superfield-platform moves run|status`.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let opts = crate::registry::options_from_env().ok_or("PLATFORM_DB_* settings are required")?;
    match args {
        [cmd] if cmd == "run" => {
            for p in run_scoped(&opts, Duration::from_millis(50))? {
                println!(
                    "{}: {:?}, {} rows in {} batches",
                    p.id, p.state, p.rows_done, p.batches
                );
            }
            Ok(())
        }
        [cmd] if cmd == "status" => {
            let mut c = Connection::connect(&opts).map_err(|e| format!("connect: {e}"))?;
            for p in moves::status(&mut c).map_err(|e| e.to_string())? {
                println!(
                    "{}: {:?}, {} rows in {} batches",
                    p.id, p.state, p.rows_done, p.batches
                );
            }
            Ok(())
        }
        _ => Err("usage: superfield-platform moves run|status".into()),
    }
}

#[cfg(test)]
mod tests {
    //! The moves on rows written under the agent-ID keying, against a real Postgres seeded by Platform's
    //! master seed.

    use super::*;
    use melt_runtime::testpg::{TestPg, USER};

    fn opts(pg: &TestPg, db: &str) -> ConnectOptions {
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: Redacted::new(pg.password.clone()),
            database: db.into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        }
    }

    fn scalar(c: &mut Connection, sql: &str) -> String {
        c.query(sql, &[]).unwrap().rows[0][0]
            .clone()
            .unwrap_or_default()
    }

    /// The same moves with batches of two, so a run can stop part way.
    fn small() -> Vec<DataMove> {
        all()
            .into_iter()
            .map(|m| DataMove { batch_size: 2, ..m })
            .collect()
    }

    #[test]
    fn rows_keyed_by_agent_move_to_the_tenant_resumably_and_idempotently() {
        let pg = melt_runtime::testpg::start();
        pg.psql("create database moves").unwrap();
        let mut c = Connection::connect(&opts(&pg, "moves")).unwrap();
        crate::seed::apply(&mut c).unwrap();
        let (t, a1, a2, a3) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        // Two agents in one tenant, and one agent with no tenant (no route makes one; the row is written directly).
        // Every billing row below is written as the agent-ID keying wrote it: the agent in tenant_id.
        let mut rows = String::new();
        for (i, agent) in [&a1, &a1, &a1, &a2, &a2, &a3].iter().enumerate() {
            rows.push_str(&format!(
                "insert into usage_ledger (idempotency_key, tenant_id, service, unit, quantity, price_version,
                     unit_price_minor, amount_minor, currency)
                 values ('old-{i}', '{agent}', 'dave', 'reply', 1, 1, 100, 100, 'USD');"
            ));
        }
        let payment = uuid::Uuid::new_v4().to_string();
        c.batch_execute(&format!(
            "insert into tenants (tenant_id) values ('{t}');
             insert into agents (agent_id, public_key, pairing_address, tenant_id) values
                 ('{a1}', 'k1', 'addr-1', '{t}'), ('{a2}', 'k2', 'addr-2', '{t}'), ('{a3}', 'k3', 'addr-3', null);
             insert into price_versions (version, currency) values (1, 'USD');
             insert into prices (price_version, service, unit, unit_price_minor) values (1, 'dave', 'reply', 100);
             {rows}
             insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor, provider, provider_session)
                 values ('{payment}', '{a1}', 'USD', 0, 1000, 1000, 'mock', 's-1');
             insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
                 values ('{a2}', 'USD', 1000, 'payment', '{payment}', 'settle-1');
             insert into billing_links (billing_id, tenant_id) values
                 ('{l1}', '{a1}'), ('{l2}', '{a2}')",
            l1 = "1".repeat(43),
            l2 = "2".repeat(43),
        ))
        .unwrap();
        let balance = |c: &mut Connection| crate::payments::balance(c, &t, "USD").unwrap();
        // Before any move, the tenant's balance already counts its agents' old rows: 1000 - 5 x 100.
        assert_eq!(balance(&mut c), 500);

        // One batch of each move, then stop: a job that was interrupted.
        let partial = run_all(&mut c, &small(), Duration::ZERO, Some(1)).unwrap();
        assert_eq!(partial[0].state, moves::State::Running);
        assert!(partial[0].cursor.is_some());
        assert_eq!(partial[0].rows_done, 2);
        assert_eq!(balance(&mut c), 500, "a half-moved ledger reads the same");

        // Resume from the journal until every move is done.
        let done = run_all(&mut c, &small(), Duration::ZERO, None).unwrap();
        assert!(
            done.iter().all(|p| p.state == moves::State::Done),
            "{done:?}"
        );
        assert_eq!(done[0].rows_done, 5, "five rows had an agent with a tenant");
        assert_eq!(
            scalar(&mut c, &format!("select count(*)::text from usage_ledger where tenant_id = '{t}' and agent_id in ('{a1}', '{a2}')")),
            "5"
        );
        assert_eq!(
            scalar(&mut c, &format!("select count(*)::text from usage_ledger where tenant_id = '{a3}' and agent_id is null")),
            "1",
            "an agent with no tenant keeps its rows until it has one"
        );
        assert_eq!(scalar(&mut c, "select tenant_id from payments"), t);
        assert_eq!(scalar(&mut c, "select tenant_id from balance_credits"), t);
        // A tenant keeps one link; the other old link still opens the tenant's page.
        assert_eq!(
            scalar(
                &mut c,
                &format!("select count(*)::text from billing_links where tenant_id = '{t}'")
            ),
            "1"
        );
        for link in ["1".repeat(43), "2".repeat(43)] {
            assert_eq!(crate::payments::page(&mut c, &link).unwrap().tenant_id, t);
        }
        assert_eq!(balance(&mut c), 500);

        // Idempotent: a done move does nothing, and a fresh journal finds nothing left to move.
        let again = run_all(&mut c, &small(), Duration::ZERO, None).unwrap();
        assert_eq!(again, done);
        c.batch_execute("delete from data_moves").unwrap();
        let fresh = run_all(&mut c, &small(), Duration::ZERO, None).unwrap();
        assert!(fresh.iter().all(|p| p.rows_done == 0), "{fresh:?}");
        assert_eq!(balance(&mut c), 500);

        // The re-key is the only change the ledger allows.
        assert!(c
            .batch_execute("update usage_ledger set quantity = 2")
            .is_err());
        assert!(c
            .batch_execute(&format!("update usage_ledger set tenant_id = '{t}', agent_id = '{a3}' where tenant_id = '{a3}'"))
            .is_err());

        // The job runs under a short-lived migration role, which is gone afterwards.
        c.batch_execute("delete from data_moves").unwrap();
        let scoped = run_scoped(&opts(&pg, "moves"), Duration::ZERO).unwrap();
        assert!(
            scoped.iter().all(|p| p.state == moves::State::Done),
            "{scoped:?}"
        );
        assert_eq!(
            scalar(
                &mut c,
                "select count(*)::text from pg_roles where rolname like 'platform_move_%'"
            ),
            "0"
        );
    }
}
