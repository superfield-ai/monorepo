//! Platform's database schema: one idempotent seed and one declared version.
//!
//! The seed is a single convergent SQL program. Running it on an empty database, an already
//! seeded one, or one left at an older shape ends in the same schema. A schema change is an edit
//! here and a bump of `SCHEMA_VERSION`, not a new numbered file.
//!
//! Rules this module keeps (docs/engineering-strategy.md, "Database migration policy"):
//! - Schema only. The seed never reads or rewrites row data.
//! - It runs as `superfield-platform seed`, before rollout, and never at application startup.
//! - The version is recorded in the same transaction as the schema.
//! - A column or table is dropped only when it is empty. Nothing is dropped yet. When a drop
//!   is added, it must first check for rows and abort the seed if there are any.
//! - A database newer than this source is refused, and every versioned operation checks the
//!   version before it runs (`Registry::open`).

use melt_pg::{Connection, PgError};

/// Bump on every schema change.
pub const SCHEMA_VERSION: i32 = 4;

/// Advisory lock key, so two seeds never run at once.
const LOCK_KEY: i64 = 7_101_001;

pub fn seed_sql() -> String {
    let v = SCHEMA_VERSION;
    // melt-auth's one-time challenge table. Platform owns its schema, so the seed carries it.
    let challenge_ddl = melt_auth::challenge::CHALLENGE_DDL.join(";\n");
    format!(
        r#"
begin;
select pg_advisory_xact_lock({LOCK_KEY});
create table if not exists schema_meta (
    id boolean primary key default true check (id),
    version integer not null
);
do $$
begin
    if exists (select 1 from schema_meta where version > {v}) then
        raise exception 'database schema is newer than this seed (source version {v})';
    end if;
end $$;
create table if not exists repos (
    owner text not null,
    name text not null,
    primary key (owner, name)
);
alter table repos add column if not exists created_at timestamptz not null default now();
do $$
begin
    if not exists (select 1 from pg_constraint where conname = 'repos_owner_shape') then
        alter table repos add constraint repos_owner_shape
            check (owner ~ '^[A-Za-z0-9][A-Za-z0-9._-]{{0,63}}$');
    end if;
    if not exists (select 1 from pg_constraint where conname = 'repos_name_shape') then
        alter table repos add constraint repos_name_shape
            check (name ~ '^[A-Za-z0-9][A-Za-z0-9._-]{{0,63}}$');
    end if;
end $$;
create table if not exists pairings (
    address text primary key check (address ~ '^[A-Za-z0-9_-]{{43}}$'),
    public_key text not null,
    expires_at bigint not null,
    created_at timestamptz not null default now()
);
alter table pairings add column if not exists claimed_by uuid;
alter table pairings add column if not exists claimed_at timestamptz;
{challenge_ddl};
create table if not exists agents (
    agent_id uuid primary key,
    public_key text not null unique,
    pairing_address text not null unique,
    created_at timestamptz not null default now()
);
create table if not exists claims (
    claim_id uuid primary key,
    pairing_address text not null,
    public_key text not null,
    created_at timestamptz not null default now()
);
alter table pairings add column if not exists revoked_at timestamptz;
create table if not exists recoveries (
    challenge_id uuid primary key,
    agent_id uuid not null,
    pairing_address text not null,
    public_key text not null,
    created_at timestamptz not null default now()
);
alter table recoveries add column if not exists previous_address text;
alter table recoveries add column if not exists completed_at timestamptz;
insert into schema_meta (id, version) values (true, {v})
    on conflict (id) do update set version = excluded.version;
commit;
"#
    )
}

/// Apply the seed. On failure the transaction is rolled back and the error returned.
pub fn apply(conn: &mut Connection) -> Result<(), PgError> {
    match conn.batch_execute(&seed_sql()) {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = conn.batch_execute("rollback");
            Err(e)
        }
    }
}

/// The version recorded in the database, or `None` when the database has not been seeded.
pub fn recorded_version(conn: &mut Connection) -> Result<Option<i32>, PgError> {
    let exists = conn.query("select to_regclass('schema_meta') is not null", &[])?;
    if exists.rows[0][0].as_deref() != Some("t") {
        return Ok(None);
    }
    let r = conn.query("select version from schema_meta where id", &[])?;
    Ok(r.rows
        .first()
        .and_then(|row| row[0].as_deref())
        .and_then(|v| v.parse().ok()))
}
