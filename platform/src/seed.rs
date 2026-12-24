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
//! Platform's tables, melt-auth's challenge and revocation tables, the protected refs (`refs.rs`), the billing catalog and ledger (`billing.rs`), payments
//! (`payments.rs`), the anti-Sybil decision and the advance (`credit.rs`),
//! melt-queue's task table, which carries usage events to the ledger, and melt-data's audit log, which
//! the queue's sweep and the Git audit write to. Last, triggers make the audit log append-only, and its ownership moves to a role the application cannot assume.

use std::sync::OnceLock;

use melt_data::seed::{Seed, SeedError, Stmt};
use melt_pg::{Connection, PgError};

/// Bump on every schema change.
pub const SCHEMA_VERSION: i32 = 40;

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
    // The recovery key a first claim binds, and its challenge (`platform/docs/onboarding.md`, "Recovery-key
    // protocol and provisioning"). Null only for a claim challenge issued before the key was bound at the claim:
    // such a claim never completes.
    "alter table claims add column if not exists recovery_public_key text",
    "alter table claims add column if not exists recovery_challenge_id uuid",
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
    // Nullable for history only. Every route that makes an agent gives it a tenant, and an agent with none gets no
    // session (`claims.rs`, owner decisions of 28 October 2026).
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

/// Tenant recovery authority and single-use challenges.
const RECOVERY_KEYS_DDL: &[&str] = &[
    "create table if not exists tenant_recovery_keys (
        recovery_key_id uuid primary key default gen_random_uuid(),
        tenant_id uuid not null references tenants (tenant_id),
        public_key text not null,
        status text not null check (status in ('active', 'superseded', 'revoked')),
        created_at timestamptz not null default now(),
        activated_at timestamptz not null default now(),
        revoked_at timestamptz
    )",
    "create unique index if not exists tenant_recovery_keys_active
        on tenant_recovery_keys (tenant_id) where status = 'active'",
    // SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: the action check still admits the dead 'provision' and
    // 'revoke'; narrowing it is a schema change under the strategy's database migration policy (keep or migrate).
    "create table if not exists recovery_key_challenges (
        challenge_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        public_key text not null,
        action text not null check (action in ('provision', 'prove', 'rotate', 'revoke', 'enroll', 'restore')),
        target_public_key text,
        created_at timestamptz not null default now()
    )",
    // A database seeded before `restore` existed keeps an older check. Replace it only when it lacks `restore`.
    "do $$
    begin
        if exists (select 1 from pg_constraint where conname = 'recovery_key_challenges_action_check'
                and pg_get_constraintdef(oid) not like '%restore%') then
            alter table recovery_key_challenges drop constraint recovery_key_challenges_action_check;
        end if;
        if not exists (select 1 from pg_constraint where conname = 'recovery_key_challenges_action_check') then
            alter table recovery_key_challenges add constraint recovery_key_challenges_action_check
                check (action in ('provision', 'prove', 'rotate', 'revoke', 'enroll', 'restore'));
        end if;
    end $$",
    // Additional-agent enrollment (`platform/docs/onboarding.md`, "Organization recovery and ownership"): the
    // challenge a new agent signs, which binds the tenant it joins and the pairing address it takes.
    "create table if not exists agent_enrollment_challenges (
        challenge_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        pairing_address text not null,
        public_key text not null,
        created_at timestamptz not null default now()
    )",
    // What the new agent's challenge is for: joining beside the tenant's agents (`enroll`), or replacing all of
    // them after every agent key is lost (`restore`). A proof for one is never a proof for the other.
    "alter table agent_enrollment_challenges add column if not exists purpose text not null default 'enroll'",
    "do $$
    begin
        if not exists (select 1 from pg_constraint where conname = 'agent_enrollment_challenges_purpose') then
            alter table agent_enrollment_challenges add constraint agent_enrollment_challenges_purpose
                check (purpose in ('enroll', 'restore'));
        end if;
    end $$",
    // Key-loss recovery (`platform/docs/onboarding.md`, "Recovery after losing every agent key"). A retired agent
    // keeps its row, so its key and pairing address are never reused, and it reaches nothing.
    "alter table agents add column if not exists retired_at timestamptz",
    // One row per completed restoration: the owner's spent approval, the new agent, and the access it retired.
    "create table if not exists organization_restores (
        challenge_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        agent_id uuid not null references agents (agent_id),
        owner_key_fingerprint text not null,
        retired_agents text not null,
        revoked_addresses text not null,
        completed_at timestamptz not null default now()
    )",
    // Every agent is a member. The owner is the recovery-key holder, never an agent.
    "alter table agents add column if not exists role text not null default 'member'",
    "do $$
    begin
        if not exists (select 1 from pg_constraint where conname = 'agents_role_member') then
            alter table agents add constraint agents_role_member check (role = 'member');
        end if;
    end $$",
    // The grants recorded for each agent at its claim or enrollment: its session scopes. They go with the agent.
    "create table if not exists agent_grants (
        agent_id uuid not null references agents (agent_id) on delete cascade,
        grant_name text not null check (grant_name in ('agent:self', 'repo:create', 'git:read', 'git:write')),
        created_at timestamptz not null default now(),
        primary key (agent_id, grant_name)
    )",
];

/// Projects, service enablement, and repository associations.
const PROJECTS_DDL: &[&str] = &[
    "create table if not exists projects (
        project_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        name text not null,
        created_at timestamptz not null default now(),
        unique (tenant_id, name)
    )",
    "do $$
    begin
        if not exists (select 1 from pg_constraint where conname = 'projects_name_shape') then
            alter table projects add constraint projects_name_shape
                check (name ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$');
        end if;
    end $$",
    "create table if not exists project_services (
        project_id uuid not null references projects (project_id) on delete cascade,
        service text not null check (service in ('audit', 'ci', 'task', 'app', 'deployment')),
        enabled boolean not null default true,
        updated_at timestamptz not null default now(),
        primary key (project_id, service)
    )",
    "alter table repos add column if not exists repo_id uuid default gen_random_uuid()",
    "alter table repos add column if not exists project_id uuid references projects (project_id)",
];

/// melt-queue states the wanted `task_queue` (`melt_data::converge` compares it with the live table). This compiled
/// program does not compare, so it carries what a database seeded by an earlier release still needs.
const QUEUE_CATCH_UP_DDL: &[&str] = &[
    "ALTER TABLE task_queue DROP CONSTRAINT IF EXISTS task_queue_idempotency_key_key",
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS created_by TEXT",
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS traceparent TEXT",
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS parks INTEGER NOT NULL DEFAULT 0 CHECK (parks >= 0)",
    "ALTER TABLE task_queue ADD COLUMN IF NOT EXISTS failures INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0)",
];

/// The two roles that split the audit log's authority (docs/architecture.md, "Git audit records"). Neither can log
/// in. `platform_audit_owner` owns `audit_log`. `platform_app` is the role the application's login is a member of,
/// and it holds INSERT and SELECT on the log only. The seed's runner is the admin, never the application. It is made
/// a member of the owner role for the length of this seed, so it can create and alter the table, and it is removed
/// again by `AUDIT_OWNERSHIP_DDL`.
///
/// Search path (26 November 2026, `pg-rotation-retire-followups-and-qualified-admin-sql`). The admin statements of
/// this seed name every catalog relation, type and operator they use through `pg_catalog`. The application's group
/// may own the database or hold CREATE on a schema, so it can put a schema ahead of `pg_catalog` with `ALTER
/// DATABASE ... SET search_path` and plant a view named `pg_roles` or `pg_trigger` there. An unqualified name
/// would then read the planted rows and skip a role or a trigger the seed means to make.
///
/// Roles are cluster-wide, while the seed's advisory lock is per database. Two seeds of two databases on one
/// cluster can both pass the existence check. The later `create role` then waits for the earlier seed to commit,
/// and fails with `unique_violation` on `pg_authid_rolname_index`, or with `duplicate_object` if the role is
/// already visible. Either means the role now exists, which is all this step needs. Each create catches only
/// those two codes, and only around that one statement, so every other error still fails the seed.
const AUDIT_ROLES_DDL: &[&str] = &[
    "do $$
    begin
        if not exists (select 1 from pg_catalog.pg_roles where rolname operator(pg_catalog.=) 'platform_audit_owner') then
            begin
                create role platform_audit_owner nologin;
            exception when duplicate_object or unique_violation then
                null;
            end;
        end if;
        if not exists (select 1 from pg_catalog.pg_roles where rolname operator(pg_catalog.=) 'platform_app') then
            begin
                create role platform_app nologin;
            exception when duplicate_object or unique_violation then
                null;
            end;
        end if;
    end $$",
    "grant platform_audit_owner to current_user",
];

/// `melt init-host` creates the application's login, `app_rw`, before this seed runs. `platform_app` is this seed's
/// role, so the membership is this seed's to grant. Without it the telemetry collector answers 503, `permission
/// denied for schema episodes`, and stores nothing. A host that did not run init-host has no `app_rw`, and the
/// statement then grants nothing.
const APP_LOGIN_MEMBERSHIP_DDL: &[&str] = &["do $$
    begin
        if exists (select 1 from pg_catalog.pg_roles where rolname operator(pg_catalog.=) 'app_rw') then
            grant platform_app to app_rw;
        end if;
    end $$"];

/// The audit log keeps every row it is given (docs/architecture.md, "Git audit records"). Triggers refuse every
/// update, delete, and truncate, whoever sends them. They are a second layer. The first is ownership: after this
/// seed, the table belongs to a role the application cannot assume, so the application cannot drop a trigger.
const AUDIT_APPEND_ONLY_DDL: &[&str] = &[
    "create or replace function audit_log_append_only() returns trigger language plpgsql as $$
    begin
        raise exception 'audit_log is append-only: % is refused', tg_op using errcode = 'insufficient_privilege';
    end $$",
    "do $$
    begin
        if not exists (select 1 from pg_catalog.pg_trigger where tgname operator(pg_catalog.=) 'audit_log_no_change'
                and tgrelid operator(pg_catalog.=) 'audit_log'::pg_catalog.regclass) then
            create trigger audit_log_no_change before update or delete on audit_log
                for each row execute function audit_log_append_only();
        end if;
        if not exists (select 1 from pg_catalog.pg_trigger where tgname operator(pg_catalog.=) 'audit_log_no_truncate'
                and tgrelid operator(pg_catalog.=) 'audit_log'::pg_catalog.regclass) then
            create trigger audit_log_no_truncate before truncate on audit_log
                for each statement execute function audit_log_append_only();
        end if;
    end $$",
];

/// Hand the audit log to its owner role and give the application INSERT and SELECT. Last in the seed.
const AUDIT_OWNERSHIP_DDL: &[&str] = &[
    // Postgres lets a role take ownership of a table only if it can create in the schema. Only for this step.
    "grant create on schema public to platform_audit_owner",
    "alter table audit_log owner to platform_audit_owner",
    "alter sequence audit_log_id_seq owner to platform_audit_owner",
    "revoke create on schema public from platform_audit_owner",
    "revoke all on audit_log from public",
    "revoke all on audit_log from platform_app",
    "grant select, insert on audit_log to platform_app",
    "revoke all on sequence audit_log_id_seq from public",
    "grant usage on sequence audit_log_id_seq to platform_app",
    "revoke platform_audit_owner from current_user",
];

/// Platform's whole seed, built once.
pub fn seed() -> &'static Seed {
    static SEED: OnceLock<Seed> = OnceLock::new();
    SEED.get_or_init(|| {
        let statements: Vec<Stmt> = PLATFORM_DDL
            .iter()
            // melt-auth's one-time challenge table. Platform owns its schema, so the seed carries it.
            .chain(melt_auth::challenge::CHALLENGE_DDL)
            // melt-auth's revocation table, which the edge's Authenticator reads on every request (`main.rs`).
            .chain(melt_auth::authenticator::AUTH_DDL)
            .chain(IDENTITY_DDL)
            .chain(RECOVERY_KEYS_DDL)
            .chain(PROJECTS_DDL)
            // The refs a repository's owner named as protected (`refs.rs`).
            .chain(crate::refs::REFS_DDL)
            .chain(crate::billing::BILLING_DDL)
            .chain(crate::payments::PAYMENTS_DDL)
            // The pre-alpha grants of fake credit, empty unless the operator turns them on (`pre_alpha.rs`).
            .chain(crate::pre_alpha::DDL)
            // Dave's conversations and turns, keyed by tenant.
            .chain(crate::dave::DAVE_DDL)
            // Service requests (audit, CI, task, deployment), keyed by tenant and idempotency key.
            .chain(crate::requests::DDL)
            // Each admitted request's executor identity and dispatch state (`dispatch.rs`).
            .chain(crate::dispatch::DDL)
            // Each request's cancel and its reconciled outcome (`cancellation.rs`).
            .chain(crate::cancellation::DDL)
            // The verified flowd receipt of each green CI request (`ci_runs.rs`).
            .chain(crate::ci_runs::DDL)
            .chain(crate::credit::CREDIT_DDL)
            .chain(crate::eula::EULA_DDL)
            // Stored company surfaces, their evidence, publications and browser proofs (`surfaces.rs`).
            .chain(crate::surfaces::DDL)
            // Enrolled collectors (deployment and incarnation attribution) and the versioned retention policy
            // (`telemetry.rs`). The `episodes` store itself follows the audit roles, whose `platform_app` it grants.
            .chain(crate::telemetry::DDL)
            // melt-queue's task table: usage events wait here until the ledger records them.
            .chain(melt_queue::QUEUE_DDL)
            .chain(QUEUE_CATCH_UP_DDL)
            // melt-data's audit log, which melt-queue's sweep writes before it resets a claim, and which
            // records every Git push and fetch (`git_audit`). It lives in the app database for now. Its owner is
            // a role the application cannot assume, and the application holds INSERT and SELECT only.
            .chain(AUDIT_ROLES_DDL)
            // The login `melt init-host` made joins `platform_app`, so the collector can write the store below.
            .chain(APP_LOGIN_MEMBERSHIP_DDL)
            // The telemetry store melt-telemetry owns, and the application's grants on it (`telemetry.rs`).
            .chain(melt_telemetry::store::EPISODES_DDL)
            .chain(crate::telemetry::EPISODES_GRANTS)
            .chain(melt_data::audit::AUDIT_DDL)
            .chain(AUDIT_APPEND_ONLY_DDL)
            .chain(AUDIT_OWNERSHIP_DDL)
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
