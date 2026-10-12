//! Platform's database schema: one idempotent seed and one declared version, applied by melt-data's
//! master seed (`melt_data::seed`).
//!
//! The seed is a single convergent SQL program. Running it on an empty database, an already
//! seeded one, or one left at an older shape ends in the same schema. A schema change is an edit
//! here and a bump of `SCHEMA_VERSION`, not a new numbered file.
//!
//! Rules this module keeps (docs/engineering-strategy.md, "Database migration policy"). melt-data
//! enforces the mechanical ones before any statement runs:
//! - Schema only. The seed never reads or rewrites row data.
//! - It runs as `superfield-platform seed`, before rollout, and never at application startup.
//! - The version is recorded in the same transaction as the schema.
//! - A column or table is dropped only when it is empty. Nothing is dropped yet.
//! - A database newer than this source is refused, and every versioned operation checks the
//!   version before it runs (`Registry::open`).
//!
//! melt-data's own framework tables (the property graph and the data-move journal) come first. Then
//! Platform's tables, melt-auth's challenge table, the billing catalog and ledger (`billing.rs`),
//! melt-queue's task table, which carries usage events to the ledger, and melt-data's audit log, which
//! the queue's sweep and the Git audit write to. Last, a trigger makes the audit log append-only.

use std::sync::OnceLock;

use melt_data::seed::{Seed, SeedError, Stmt};
use melt_pg::{Connection, PgError};

/// Bump on every schema change.
pub const SCHEMA_VERSION: i32 = 11;

/// Repositories, pairings, agents, claims, and recoveries.
const PLATFORM_DDL: &[&str] = &[
    "create table if not exists repos (
        owner text not null,
        name text not null,
        primary key (owner, name)
    )",
    "alter table repos add column if not exists created_at timestamptz not null default now()",
    "do $$
    begin
        if not exists (select 1 from pg_constraint where conname = 'repos_owner_shape') then
            alter table repos add constraint repos_owner_shape
                check (owner ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$');
        end if;
        if not exists (select 1 from pg_constraint where conname = 'repos_name_shape') then
            alter table repos add constraint repos_name_shape
                check (name ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$');
        end if;
    end $$",
    "create table if not exists pairings (
        address text primary key check (address ~ '^[A-Za-z0-9_-]{43}$'),
        public_key text not null,
        expires_at bigint not null,
        created_at timestamptz not null default now()
    )",
    "alter table pairings add column if not exists claimed_by uuid",
    "alter table pairings add column if not exists claimed_at timestamptz",
];

/// Tables after melt-auth's challenge table, then tenants, which `agents` and `repos` point at.
const IDENTITY_DDL: &[&str] = &[
    "create table if not exists agents (
        agent_id uuid primary key,
        public_key text not null unique,
        pairing_address text not null unique,
        created_at timestamptz not null default now()
    )",
    "create table if not exists claims (
        claim_id uuid primary key,
        pairing_address text not null,
        public_key text not null,
        created_at timestamptz not null default now()
    )",
    "alter table pairings add column if not exists revoked_at timestamptz",
    "create table if not exists recoveries (
        challenge_id uuid primary key,
        agent_id uuid not null,
        pairing_address text not null,
        public_key text not null,
        created_at timestamptz not null default now()
    )",
    "alter table recoveries add column if not exists previous_address text",
    "alter table recoveries add column if not exists completed_at timestamptz",
    // Which pairing address a browser-session challenge was issued for.
    "create table if not exists browser_challenges (
        challenge_id uuid primary key,
        pairing_address text not null,
        created_at timestamptz not null default now()
    )",
    // Tenants (docs/architecture.md, "Tenants and Git ingress"). The first claim creates one; a recovery keeps it.
    "create table if not exists tenants (
        tenant_id uuid primary key,
        created_at timestamptz not null default now()
    )",
    // Null only for an agent enrolled before tenants existed. Its next session gives it one.
    "alter table agents add column if not exists tenant_id uuid references tenants (tenant_id)",
    // Null for the development space, which only bootstrap-minted tokens reach.
    "alter table repos add column if not exists tenant_id uuid references tenants (tenant_id)",
    // A tenant's repository is named by its tenant ID. UUID-shaped owners are reserved for tenants.
    "do $$
    begin
        if not exists (select 1 from pg_constraint where conname = 'repos_tenant_owner') then
            alter table repos add constraint repos_tenant_owner
                check (tenant_id is null or owner = tenant_id::text);
        end if;
        if not exists (select 1 from pg_constraint where conname = 'repos_development_owner') then
            alter table repos add constraint repos_development_owner
                check (tenant_id is not null
                    or owner !~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$');
        end if;
    end $$",
];

/// The audit log keeps every row it is given (docs/architecture.md, "Git audit records"). The application
/// role owns the table, because it runs this seed, so grants alone cannot stop it. These triggers refuse every
/// update, delete, and truncate, whoever sends it.
const AUDIT_APPEND_ONLY_DDL: &[&str] = &[
    "create or replace function audit_log_append_only() returns trigger language plpgsql as $$
    begin
        raise exception 'audit_log is append-only: % is refused', tg_op using errcode = 'insufficient_privilege';
    end $$",
    "do $$
    begin
        if not exists (select 1 from pg_trigger where tgname = 'audit_log_no_change'
                and tgrelid = 'audit_log'::regclass) then
            create trigger audit_log_no_change before update or delete on audit_log
                for each row execute function audit_log_append_only();
        end if;
        if not exists (select 1 from pg_trigger where tgname = 'audit_log_no_truncate'
                and tgrelid = 'audit_log'::regclass) then
            create trigger audit_log_no_truncate before truncate on audit_log
                for each statement execute function audit_log_append_only();
        end if;
    end $$",
];

/// Platform's whole seed, built once.
pub fn seed() -> &'static Seed {
    static SEED: OnceLock<Seed> = OnceLock::new();
    SEED.get_or_init(|| {
        let statements: Vec<Stmt> = PLATFORM_DDL
            .iter()
            // melt-auth's one-time challenge table. Platform owns its schema, so the seed carries it.
            .chain(melt_auth::challenge::CHALLENGE_DDL)
            .chain(IDENTITY_DDL)
            .chain(crate::billing::BILLING_DDL)
            .chain(crate::payments::PAYMENTS_DDL)
            // melt-queue's task table: usage events wait here until the ledger records them.
            .chain(melt_queue::QUEUE_DDL)
            // melt-data's audit log, which melt-queue's sweep writes before it resets a claim, and which
            // records every Git push and fetch (`git_audit`). It lives
            // in the app database for now; a separate audit database and insert-only role are later work.
            .chain(melt_data::audit::AUDIT_DDL)
            .chain(AUDIT_APPEND_ONLY_DDL)
            .map(|sql| Stmt::Sql(sql))
            .collect();
        Seed {
            version: SCHEMA_VERSION,
            statements: Box::leak(statements.into_boxed_slice()),
        }
    })
}

/// Apply the seed. On failure the transaction is rolled back and the error returned.
pub fn apply(conn: &mut Connection) -> Result<(), SeedError> {
    melt_data::seed::apply(conn, seed()).map(|_| ())
}

/// Refuse a database that was not seeded at this source version.
pub fn check(conn: &mut Connection) -> Result<(), String> {
    melt_data::seed::check_version(conn, SCHEMA_VERSION).map_err(|e| e.to_string())
}

/// The version recorded in the database, or `None` when the database has not been seeded.
pub fn recorded_version(conn: &mut Connection) -> Result<Option<i32>, PgError> {
    melt_data::seed::recorded_version(conn)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_seed_passes_melt_datas_checks() {
        melt_data::seed::validate(super::seed()).expect("a valid master seed");
    }
}
