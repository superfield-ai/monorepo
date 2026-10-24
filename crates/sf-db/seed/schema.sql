-- Superfield master seed: the one idempotent, convergent schema program for the appliance.
--
-- This file replaces the numbered per-component migration chain (kept under
-- crates/sf-db/tests/legacy_chain as a test fixture only). A schema change is an edit
-- here plus a bump of SCHEMA_VERSION in src/migrate.rs, not a new numbered file.
--
-- Rules (docs/engineering-strategy.md, "Database migration policy"):
--   * Schema only. Nothing here reads or rewrites row data.
--   * Every statement converges: it is safe on an empty database, an already-seeded one, and a
--     database built by the old numbered chain.
--   * A column or table is dropped only when it is empty, and the seed aborts if it is not.
--
-- Sections follow component dependency order: sf-db, sf-auth, nexum, orchestrator. The
-- cross-cutting workspace-isolation policies come after every component table they cover exists.
-- Sharp keeps no Postgres store (crates/sharp/docs/git-backed-design.md §14). The seed creates no
-- `sharp` schema, and leaves the retired `sharp` tables of an older database where they are.

-- ======================================================================
-- sf-db: 0001_workspaces.sql
-- ======================================================================
-- Migration: 0001_workspaces.sql
-- Owner: sf-db crate (shared substrate)
-- Schema: public (workspace identity is cross-component)
--
-- Creates the `workspaces` table — the tenant identity anchor.
-- All per-workspace tables will carry `workspace_id UUID NOT NULL REFERENCES workspaces(id)`.
--
-- STUB — Phase: Substrate foundations (issue #426 scout)
-- This file defines the boundary interface so that:
--   - Issue #429 (workspace_id threading) can add FKs to nexum.*, sharp.*, auth.*.
--   - Issue #430 (RLS policies) can reference workspaces in policy expressions.
--
-- Currently `auth.sessions` and `auth.app_installations` already carry
-- `workspace_id UUID NOT NULL` without a FK because this table did not yet
-- exist. Once this migration is applied, those columns should be back-filled
-- with FK constraints (tracked in issue #429).
--
-- See docs/scouts/426-postgres-schema-map.md §workspace_id Column Status
-- and docs/architecture.md §Single-Instance Database Schema Layout.

CREATE TABLE IF NOT EXISTS workspaces (
    id          UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    slug        TEXT        NOT NULL UNIQUE,    -- human-readable identifier
    display_name TEXT       NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    suspended   BOOLEAN     NOT NULL DEFAULT FALSE
);

-- ======================================================================
-- sf-db: 0002_substrate_backups.sql
-- ======================================================================
-- Migration: 0002_substrate_backups
-- Creates the substrate schema and the backups event table used by PgBackup.
--
-- The substrate schema is owned by the operations layer; component crates
-- should not write to it directly — use the SubstrateBackup seam instead.

CREATE SCHEMA IF NOT EXISTS substrate;

CREATE TABLE IF NOT EXISTS substrate.backups (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    completed_at TIMESTAMPTZ NOT NULL,
    location     TEXT NOT NULL,
    outcome      TEXT NOT NULL,
    start_lsn    TEXT
);

-- ======================================================================
-- sf-db: workspace_id threading (the old 0003) is not part of the seed.
-- ======================================================================
-- The old chain ran it before any nexum, sharp, or auth table existed, so on every real database
-- it created nothing and dropped its own helper. It was order dependent: it acted only on tables
-- that happened to exist when it ran, so replaying it over an existing database would have added
-- NOT NULL and foreign keys that a fresh database never had. The workspace_id columns come from
-- the cross-cutting workspace-isolation section below.

-- ======================================================================
-- sf-db: 0004_change_lifecycle.sql
-- ======================================================================
-- Migration: 0004_change_lifecycle.sql
-- Owner: sf-db crate (substrate / Forge governance)
-- Schema: forge — the autonomous change loop and governance entities.
--
-- Creates the Change lifecycle state machine store required by PRD US13 and
-- Constraint §9 (the validation gate). Every change traverses
--   draft → validating → awaiting-approval → merged | rejected | abandoned
-- and cannot reach `merged` without a recorded passing validation run plus any
-- policy-required approval (PRD §6).
--
-- Tables:
--   forge.changes          — one row per proposed change, carrying its current
--                            lifecycle state.
--   forge.validation_runs  — validation runs recorded against a change
--                            (queued → running → passed | failed, PRD §6). A
--                            `passed` run is the merge precondition for the
--                            validation gate.
--
-- Design notes:
--   - CHECK constraints pin the legal state vocabulary at the database level so
--     an out-of-vocabulary state is rejected by Postgres as well as by the
--     application-layer transition table in `crates/sf-db/src/change.rs`.
--   - workspace_id is the tenant key (matches issue #429 threading) with an FK
--     to public.workspaces(id).
--   - Every object is created IF NOT EXISTS so the file is idempotent and safe
--     to re-run (matches the migration-runner contract in migrate.rs).
--
-- Issue: #707
-- Depends on: 0001_workspaces.sql (public.workspaces)
--
-- See docs/architecture.md §Change Lifecycle and Validation Gate.

CREATE SCHEMA IF NOT EXISTS forge;

-- ---------------------------------------------------------------------------
-- forge.changes — the Change lifecycle state machine.
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS forge.changes (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id UUID NOT NULL REFERENCES public.workspaces(id),
    -- Human-readable title / summary of the proposed change.
    title        TEXT NOT NULL,
    -- Current lifecycle state (PRD §6). The CHECK pins the legal vocabulary.
    state        TEXT NOT NULL DEFAULT 'draft'
                 CHECK (state IN (
                     'draft',
                     'validating',
                     'awaiting-approval',
                     'merged',
                     'rejected',
                     'abandoned'
                 )),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS changes_workspace_state_idx
    ON forge.changes (workspace_id, state);

-- ---------------------------------------------------------------------------
-- forge.validation_runs — validation runs recorded against a change.
--
-- A run progresses queued → running → passed | failed (PRD §6). A `passed`
-- run is the precondition the validation gate enforces before a change may
-- reach `merged`.
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS forge.validation_runs (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    change_id    UUID NOT NULL REFERENCES forge.changes(id) ON DELETE CASCADE,
    workspace_id UUID NOT NULL REFERENCES public.workspaces(id),
    -- Validation-run lifecycle state (PRD §6).
    state        TEXT NOT NULL DEFAULT 'queued'
                 CHECK (state IN ('queued', 'running', 'passed', 'failed')),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS validation_runs_change_state_idx
    ON forge.validation_runs (change_id, state);

-- ======================================================================
-- sf-db: 0005_policy_engine.sql
-- ======================================================================
-- Migration: 0005_policy_engine.sql
-- Owner: sf-db crate (substrate / Forge governance)
-- Schema: forge — the autonomous change loop and governance entities.
--
-- Creates the Policy store required by PRD US4 and §6. An Owner defines policies
-- that govern which changes ship autonomously and which require human approval
-- (PRD §3 — "Sets policy: what risk level may ship without human review, and what
-- requires sign-off"). Every policy traverses the PRD §6 lifecycle
--   drafted → active → revised → retired
-- and carries a risk threshold the change-merge path consults before merging
-- (PRD Constraint §9 — "no change above the policy-defined risk threshold may
-- ship without human approval").
--
-- Tables:
--   forge.policies — one row per policy version, carrying its current lifecycle
--                    state, its risk threshold (0..=100), and whether changes at
--                    or below the threshold ship autonomously. At most one policy
--                    per workspace may be `active` at a time (partial unique
--                    index), so the merge gate has a single policy to consult.
--
-- Design notes:
--   - CHECK constraints pin the legal state vocabulary and the threshold range at
--     the database level so out-of-vocabulary values are rejected by Postgres as
--     well as by the application-layer transition table in
--     `crates/sf-db/src/policy.rs`.
--   - workspace_id is the tenant key (matches issue #429 threading) with an FK to
--     public.workspaces(id).
--   - The partial unique index `policies_one_active_per_workspace_idx` enforces
--     the single-active-policy invariant the merge gate relies on.
--   - Every object is created IF NOT EXISTS so the file is idempotent and safe to
--     re-run (matches the migration-runner contract in migrate.rs).
--
-- Issue: #716
-- Depends on: 0001_workspaces.sql (public.workspaces), 0004_change_lifecycle.sql
--             (forge schema).
--
-- See docs/architecture.md §Change Lifecycle and Validation Gate (the policy risk
-- evaluation noted there as "tracked separately").

CREATE SCHEMA IF NOT EXISTS forge;

-- ---------------------------------------------------------------------------
-- forge.policies — the Policy lifecycle and risk-threshold store.
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS forge.policies (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id    UUID NOT NULL REFERENCES public.workspaces(id),
    -- Human-readable name / summary of the policy.
    name            TEXT NOT NULL,
    -- Current lifecycle state (PRD §6). The CHECK pins the legal vocabulary.
    state           TEXT NOT NULL DEFAULT 'drafted'
                    CHECK (state IN (
                        'drafted',
                        'active',
                        'revised',
                        'retired'
                    )),
    -- The risk threshold (0..=100). A change whose risk is at or below this
    -- value may ship autonomously when `autonomous` is true; anything above the
    -- threshold is always held for human approval (PRD Constraint §9).
    risk_threshold  INTEGER NOT NULL
                    CHECK (risk_threshold >= 0 AND risk_threshold <= 100),
    -- Whether changes at or below the threshold ship autonomously (true) or are
    -- always held for approval (false — an approval-only policy).
    autonomous      BOOLEAN NOT NULL DEFAULT false,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- At most one `active` policy per workspace, so the merge gate consults a single
-- authoritative policy. Non-active rows are unconstrained (historic versions).
CREATE UNIQUE INDEX IF NOT EXISTS policies_one_active_per_workspace_idx
    ON forge.policies (workspace_id)
    WHERE state = 'active';

CREATE INDEX IF NOT EXISTS policies_workspace_state_idx
    ON forge.policies (workspace_id, state);

-- ======================================================================
-- sf-db: 0006_criterion_verdicts.sql
-- ======================================================================
-- Migration: 0006_criterion_verdicts.sql
-- Owner: sf-db crate (substrate / Forge governance)
-- Schema: forge — the autonomous change loop and governance entities.
--
-- Adds the additive per-criterion verdict-row seam pinned (documentation +
-- compile-time key only) by dev-scout issue #869 in
-- `crates/sf-db/src/change.rs`'s "Per-criterion verdict-row seam" module doc
-- comment, and implemented for real by issue #861 (executable acceptance
-- criteria — docs/eval-design.md sequencing item 1).
--
-- forge.validation_runs gains a nullable `criterion_node_id` column:
--   - NULL (every row inserted before this migration, and every row a caller
--     that does not know about criteria ever inserts) means "change-level
--     aggregate run" — unchanged pre-#861 semantics.
--   - Non-NULL means "this row is the verdict for one AcceptanceCriterion
--     node (nexum.project_nodes.id) belonging to the change", one row per
--     criterion per execution (see [`crate::change::record_criterion_validation_run`]).
--
-- Design notes:
--   - NO FOREIGN KEY to nexum.project_nodes(id) is added, despite the #869
--     stub's doc comment describing one. The in-process migration runner
--     (`crates/sf-db/src/migrate.rs`) applies component directories in a
--     fixed dependency order: sf-db -> sf-auth -> nexum ->
--     orchestrator. This migration lives in the sf-db component, which is
--     applied BEFORE the nexum component — so on a fresh database,
--     `nexum.project_nodes` does not exist yet when this file runs, and a
--     forward FK would fail migration on first boot. Referential integrity
--     for `criterion_node_id` is therefore enforced at the application layer
--     (the sf-loop criterion executor always resolves the id from an
--     existing AcceptanceCriterion node before recording a verdict), not by
--     a database constraint. This is a deliberate #861 scoping decision —
--     see the corresponding note in `crates/sf-db/src/change.rs`.
--   - Every object is created IF NOT EXISTS / via a guarded ALTER so the file
--     is idempotent and safe to re-run (matches the migration-runner
--     contract in migrate.rs).
--
-- Issue: #861
-- Depends on: 0004_change_lifecycle.sql (forge.validation_runs).
--
-- See docs/eval-design.md §"The missing primitive: executable acceptance
-- criteria" and docs/architecture.md §Change Lifecycle and Validation Gate.

ALTER TABLE forge.validation_runs
    ADD COLUMN IF NOT EXISTS criterion_node_id UUID;

-- Distinct-criterion / latest-row lookups (has_passing_validation's
-- AND-aggregation, and #862's future latest-verdict read path) both filter on
-- (change_id, criterion_node_id) and order by created_at, so index that shape.
CREATE INDEX IF NOT EXISTS validation_runs_criterion_idx
    ON forge.validation_runs (change_id, criterion_node_id)
    WHERE criterion_node_id IS NOT NULL;

-- ======================================================================
-- sf-db: runtime_signals (owned by sf-db from schema version 4)
-- ======================================================================
-- Production runtime errors and behavioral signals from deployed apps, one row per signal, keyed by
-- the commit id of the deployed change and optionally by the deployment that produced it.
--
-- signal_kind: 'error' | 'crash' | 'health_failure' | 'behavior'
--
-- Sharp created this table as `sharp.runtime_signals`, linked to a row of `sharp.episodes`. Sharp
-- keeps no Postgres store now (crates/sharp/docs/git-backed-design.md §14). Its episodes are git
-- refs, so a signal names the commit instead. sf-db owns the table in its `forge` schema, and
-- `sf_db::runtime_signal` is its writer and reader.
--
-- An existing `sharp.runtime_signals` moves by SET SCHEMA. The rows stay where they are, with their
-- indexes, constraints and policies, and nothing reads or rewrites them. Older rows keep the
-- episode id they were written with, so `episode_id` stays as a plain nullable column. Its foreign
-- key goes, because the seed no longer creates `sharp.episodes`. The retired `sharp` tables
-- themselves are left untouched: the seed neither creates nor drops them.
--
-- See docs/adr-schema-boundary.md and docs/architecture.md §Daemon Lifecycle.

CREATE SCHEMA IF NOT EXISTS forge;

DO $$
BEGIN
    IF to_regclass('sharp.runtime_signals') IS NOT NULL
       AND to_regclass('forge.runtime_signals') IS NULL THEN
        ALTER TABLE sharp.runtime_signals SET SCHEMA forge;
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS forge.runtime_signals (
    id              UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id    UUID        NOT NULL,
    -- The git commit id (hex) of the deployed change. NULL only on rows written before the move.
    commit_id       TEXT,
    -- The Sharp episode a row written before the move was linked to. New rows leave it NULL.
    episode_id      UUID,
    -- deployment_id is an opaque string (e.g. GitHub Deployment ID or an image tag) that
    -- identifies the deployment that produced this signal. NULL when the deployment is unknown.
    deployment_id   TEXT,
    signal_kind     TEXT        NOT NULL
                                CHECK (signal_kind IN ('error', 'crash', 'health_failure', 'behavior')),
    -- source identifies where the signal came from (e.g. "pod/api-server", "healthz").
    source          TEXT        NOT NULL,
    -- message is the raw error message, log line, or behavioral description.
    message         TEXT        NOT NULL,
    -- payload holds structured context (stack traces, labels, k8s metadata).
    payload         JSONB       NOT NULL DEFAULT '{}',
    recorded_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- A moved table: the commit key is new, and the episode link loses its NOT NULL and its foreign
-- key. A table cut before sharp's 0008 gains its workspace. Each step is schema only.
ALTER TABLE forge.runtime_signals ADD COLUMN IF NOT EXISTS commit_id TEXT;
ALTER TABLE forge.runtime_signals ALTER COLUMN episode_id DROP NOT NULL;
ALTER TABLE forge.runtime_signals DROP CONSTRAINT IF EXISTS runtime_signals_episode_id_fkey;
DROP INDEX IF EXISTS forge.runtime_signals_episode_id_idx;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM information_schema.columns
        WHERE table_schema = 'forge'
          AND table_name   = 'runtime_signals'
          AND column_name  = 'workspace_id'
    ) THEN
        ALTER TABLE forge.runtime_signals
            ADD COLUMN workspace_id UUID NOT NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1
        FROM information_schema.table_constraints
        WHERE constraint_type = 'FOREIGN KEY'
          AND table_schema    = 'forge'
          AND table_name      = 'runtime_signals'
          AND constraint_name = 'fk_runtime_signals_workspace_id'
    ) THEN
        ALTER TABLE forge.runtime_signals
            ADD CONSTRAINT fk_runtime_signals_workspace_id
            FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id);
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS runtime_signals_commit_id_idx
    ON forge.runtime_signals (commit_id)
    WHERE commit_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS runtime_signals_deployment_id_idx
    ON forge.runtime_signals (deployment_id)
    WHERE deployment_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS runtime_signals_kind_idx
    ON forge.runtime_signals (signal_kind);
CREATE INDEX IF NOT EXISTS runtime_signals_workspace_id_idx
    ON forge.runtime_signals (workspace_id);

-- ======================================================================
-- sf-auth: 0001_auth_schema.sql
-- ======================================================================
-- Migration: 0001_auth_schema.sql
-- Owner: sf-auth crate (Auth component)
-- Schema: auth
--
-- Creates the `auth` PostgreSQL schema and its core tables.
-- All statements are idempotent.
--
-- See docs/architecture.md §Single-Instance Database Schema Layout.

-- 1. Schema ------------------------------------------------------------------

CREATE SCHEMA IF NOT EXISTS auth;

-- 2. sessions ----------------------------------------------------------------
-- Stores issued sessions.  Validated on each request; the row carries
-- the workspace + user + role context applied to the connection via
-- SET LOCAL app.current_principal_id so that per-schema RLS policies fire.
--
-- The table never holds a bearer token. token_hash is the SHA-256 of the
-- token's 16 bytes, computed by sf_auth::session::hash_token.

CREATE TABLE IF NOT EXISTS auth.sessions (
    token_hash   BYTEA       PRIMARY KEY CHECK (octet_length(token_hash) = 32),
    workspace_id UUID        NOT NULL,
    user_id      UUID        NOT NULL,
    -- Seven PRD §3 roles. The two legacy names ('admin', 'member') remain
    -- accepted so sessions issued before the full role model keep validating;
    -- sf_auth::session::parse_role maps them onto 'owner'/'collaborator'.
    role         TEXT        NOT NULL CHECK (role IN (
                     'owner', 'requestor', 'steerer', 'collaborator',
                     'agent', 'auditor', 'viewer',
                     'admin', 'member'
                 )),
    issued_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at   TIMESTAMPTZ NOT NULL,
    revoked      BOOLEAN     NOT NULL DEFAULT FALSE
);

-- Older databases keyed sessions on the plaintext token. The seed drops that
-- column and adds token_hash in its place. A column is dropped only when it is
-- empty, so the seed aborts while any plaintext session row remains. Row
-- security is turned off for the emptiness check. A role that cannot bypass it
-- then gets an error, never a falsely empty table.
DO $sessions_token_hash$
DECLARE
    prior_row_security TEXT := current_setting('row_security');
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = 'auth' AND table_name = 'sessions' AND column_name = 'token'
    ) THEN
        PERFORM set_config('row_security', 'off', true);
        IF EXISTS (SELECT 1 FROM auth.sessions) THEN
            RAISE EXCEPTION 'auth.sessions holds plaintext session tokens. '
                'Delete those rows, then run the seed again. '
                'Every session must be issued again afterwards.';
        END IF;
        PERFORM set_config('row_security', prior_row_security, true);
        ALTER TABLE auth.sessions DROP COLUMN token;
        ALTER TABLE auth.sessions
            ADD COLUMN token_hash BYTEA PRIMARY KEY CHECK (octet_length(token_hash) = 32);
    END IF;
END
$sessions_token_hash$;

-- Index: look up sessions by (workspace_id, user_id) for auditing and
-- forced-logout of all sessions for a given user.
CREATE INDEX IF NOT EXISTS auth_sessions_workspace_user
    ON auth.sessions (workspace_id, user_id);

-- Index: prune expired sessions efficiently.
CREATE INDEX IF NOT EXISTS auth_sessions_expires_at
    ON auth.sessions (expires_at)
    WHERE NOT revoked;

-- 3. oauth_tokens ------------------------------------------------------------
-- Stores OAuth tokens issued during the GitHub device flow or IdP federation.
-- Stub table — columns will be extended during the auth port.

CREATE TABLE IF NOT EXISTS auth.oauth_tokens (
    id           UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id      UUID        NOT NULL,
    provider     TEXT        NOT NULL,
    access_token TEXT        NOT NULL,
    refresh_token TEXT,
    expires_at   TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- 4. app_installations -------------------------------------------------------
-- Records GitHub App installations for workspace → repo mapping.
-- Stub table — extended during the auth port.

CREATE TABLE IF NOT EXISTS auth.app_installations (
    id              UUID    PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id    UUID    NOT NULL,
    installation_id BIGINT  NOT NULL UNIQUE,
    account_login   TEXT    NOT NULL,
    account_type    TEXT    NOT NULL CHECK (account_type IN ('User', 'Organization')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- ======================================================================
-- sf-auth: 0002_role_model.sql
-- ======================================================================
-- Migration: 0002_role_model.sql
-- Owner: sf-auth crate (Auth component)
-- Schema: auth
--
-- Widens the auth.sessions.role CHECK constraint to the full seven-role PRD §3
-- model (issue #711). Fresh installs already get the widened constraint from
-- 0001_auth_schema.sql; this migration brings databases that applied the
-- original three-role constraint up to date.
--
-- The two legacy names ('admin', 'member') remain accepted so sessions issued
-- before the full role model keep validating; sf_auth::session::parse_role
-- maps them onto 'owner'/'collaborator'.
--
-- All statements are idempotent.
--
-- See docs/prd.md §3 User Roles and docs/architecture.md
-- §Single-Instance Database Schema Layout.

ALTER TABLE auth.sessions
    DROP CONSTRAINT IF EXISTS sessions_role_check;

ALTER TABLE auth.sessions
    ADD CONSTRAINT sessions_role_check CHECK (role IN (
        'owner', 'requestor', 'steerer', 'collaborator',
        'agent', 'auditor', 'viewer',
        'admin', 'member'
    ));

-- ======================================================================
-- nexum: 0001_nexum_schema.sql
-- ======================================================================
-- Migration: 0001_nexum_schema.sql
-- Owner: nexum crate (Nexum knowledge-graph component)
-- Schema: nexum
--
-- Creates the `nexum` PostgreSQL schema and its core tables.
-- All statements are idempotent (CREATE ... IF NOT EXISTS throughout).
--
-- Phase: Substrate foundations (issues #426 scout, #431 fold AGE into single instance)
-- This file defines the boundary interface so that:
--   - The unified migration runner (#428) can apply it at startup.
--   - workspace_id threading (#429) can add the column here.
--   - RLS policies (#430) can target nexum.* tables.
--   - The TypeScript nexum repo migration can be cross-referenced.
--
-- This schema places all tables in the `nexum` schema.  All Rust source files
-- (ingest.rs, query.rs, causal_chain.rs) and integration tests use fully-qualified
-- `nexum.<table>` references (issue #431 completed this migration).
--
-- See docs/scouts/426-postgres-schema-map.md §Integration Points and Risks for
-- the gap analysis between TypeScript `public` tables and these `nexum.*` tables.
--
-- See docs/architecture.md §Schema namespace assignment and §Migration ownership.

-- 1. Schema ------------------------------------------------------------------

CREATE SCHEMA IF NOT EXISTS nexum;

-- 2. Extensions --------------------------------------------------------------
-- The vector extension is required for embedding columns.
-- pgcrypto provides gen_random_uuid().
-- These must be installed on the shared Postgres instance before this migration runs.

CREATE EXTENSION IF NOT EXISTS "pgcrypto";
CREATE EXTENSION IF NOT EXISTS "vector";

-- 3. corpora -----------------------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.corpora (
    id          UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    name        TEXT        NOT NULL,
    description TEXT,
    meta        JSONB,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 4. documents ---------------------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.documents (
    id                 UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    corpus_id          UUID        REFERENCES nexum.corpora(id),
    title              TEXT        NOT NULL,
    source_path        TEXT,
    source_format      TEXT        CHECK (source_format IN ('pdf', 'docx', 'markdown')),
    current_version_id UUID,       -- FK set after first version inserted; see constraint below
    external_id        TEXT,
    meta               JSONB,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS documents_corpus_id_idx
    ON nexum.documents (corpus_id);
CREATE INDEX IF NOT EXISTS documents_corpus_id_external_id_idx
    ON nexum.documents (corpus_id, external_id);

-- 5. document_versions -------------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.document_versions (
    id          UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    doc_id      UUID        NOT NULL REFERENCES nexum.documents(id),
    version_num INTEGER     NOT NULL,
    label       TEXT,
    status      TEXT        NOT NULL DEFAULT 'pending'
                            CHECK (status IN ('pending', 'parsed', 'embedded', 'done', 'error')),
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    meta        JSONB,
    UNIQUE (doc_id, version_num)
);

-- Deferred FK from documents.current_version_id → document_versions.id
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM information_schema.table_constraints
        WHERE constraint_name = 'fk_current_version_nexum'
          AND table_name = 'documents'
          AND table_schema = 'nexum'
    ) THEN
        ALTER TABLE nexum.documents
            ADD CONSTRAINT fk_current_version_nexum
            FOREIGN KEY (current_version_id) REFERENCES nexum.document_versions(id)
            DEFERRABLE INITIALLY DEFERRED;
    END IF;
END $$;

-- 6. blocks ------------------------------------------------------------------
-- Content-addressed; unchanged blocks are shared across versions.

CREATE TABLE IF NOT EXISTS nexum.blocks (
    id              UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    doc_id          UUID        NOT NULL REFERENCES nexum.documents(id),
    content         TEXT        NOT NULL,
    content_hash    TEXT        NOT NULL,       -- SHA-256 of content; used for dedup on re-ingest
    block_type      TEXT        NOT NULL,       -- paragraph, heading, list_item, table
    level           INTEGER,                    -- heading depth; NULL for non-headings
    line_start      INTEGER,
    line_end        INTEGER,
    eid             TEXT,                       -- Akoma Ntoso eId if source is AKN
    parent_block_id UUID        REFERENCES nexum.blocks(id),
    -- 384-dim governed embedding (all-MiniLM-L6-v2).
    -- See issue #432 (embedding governance) and docs/scouts/426-postgres-schema-map.md.
    embedding       vector(384),
    tsv             TSVECTOR GENERATED ALWAYS AS (to_tsvector('english', content)) STORED,
    meta            JSONB
);

CREATE INDEX IF NOT EXISTS blocks_doc_content_hash_idx
    ON nexum.blocks (doc_id, content_hash);
CREATE INDEX IF NOT EXISTS blocks_embedding_hnsw_idx
    ON nexum.blocks USING hnsw (embedding vector_cosine_ops);
CREATE INDEX IF NOT EXISTS blocks_tsv_gin_idx
    ON nexum.blocks USING gin (tsv);
CREATE INDEX IF NOT EXISTS blocks_parent_block_id_idx
    ON nexum.blocks (parent_block_id);

-- 7. version_blocks ----------------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.version_blocks (
    version_id  UUID        NOT NULL REFERENCES nexum.document_versions(id),
    block_id    UUID        NOT NULL REFERENCES nexum.blocks(id),
    seq         INTEGER     NOT NULL,
    PRIMARY KEY (version_id, block_id)
);

CREATE INDEX IF NOT EXISTS version_blocks_block_id_idx
    ON nexum.version_blocks (block_id);
CREATE UNIQUE INDEX IF NOT EXISTS version_blocks_version_seq_idx
    ON nexum.version_blocks (version_id, seq);

-- 8. links -------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.links (
    id            UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    src           UUID        NOT NULL REFERENCES nexum.blocks(id),
    dst           UUID        NOT NULL REFERENCES nexum.blocks(id),
    layer         TEXT        NOT NULL
                              CHECK (layer IN ('structural', 'semantic', 'ai')),
    rel_type      TEXT,
    weight        FLOAT       NOT NULL DEFAULT 1.0,
    confirmed     BOOLEAN,
    provenance    JSONB       NOT NULL,
    -- Stub: 384-dim edge embedding, populated by issue #75 / #431.
    -- NULL for all rows until the edge encoder is wired.
    edge_embedding vector(384),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS links_src_idx       ON nexum.links (src);
CREATE INDEX IF NOT EXISTS links_dst_idx       ON nexum.links (dst);
CREATE INDEX IF NOT EXISTS links_src_layer_idx ON nexum.links (src, layer);
CREATE INDEX IF NOT EXISTS links_dst_layer_idx ON nexum.links (dst, layer);
CREATE INDEX IF NOT EXISTS links_edge_embedding_hnsw_idx
    ON nexum.links USING hnsw (edge_embedding vector_cosine_ops);

-- 9. entities and relations --------------------------------------------------
-- Used by the causal-chain query (crates/nexum/src/causal_chain.rs).
-- causal_chain.rs uses nexum.entities and nexum.relations (updated in issue #431).

CREATE TABLE IF NOT EXISTS nexum.entities (
    id          UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    type        TEXT        NOT NULL,       -- error, session, user, requirement, code
    properties  JSONB       NOT NULL DEFAULT '{}',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS nexum.relations (
    id          UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    source_id   UUID        NOT NULL REFERENCES nexum.entities(id),
    target_id   UUID        NOT NULL REFERENCES nexum.entities(id),
    type        TEXT        NOT NULL,       -- caused_in, initiated_by, fulfills, implemented_by
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS relations_source_id_idx ON nexum.relations (source_id);
CREATE INDEX IF NOT EXISTS relations_target_id_idx ON nexum.relations (target_id);

-- Every relation carries the workspace that owns it (schema version 2). The runtime-signal
-- projection (crates/nexum/src/runtime_signal_projection.rs) and the causal and decision chains
-- write it. The column is nullable, so the seed converges a database that already holds rows
-- without reading or rewriting them.
ALTER TABLE nexum.relations ADD COLUMN IF NOT EXISTS workspace_id UUID;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM information_schema.table_constraints
        WHERE constraint_type = 'FOREIGN KEY'
          AND table_schema    = 'nexum'
          AND table_name      = 'relations'
          AND constraint_name = 'fk_relations_workspace_id'
    ) THEN
        ALTER TABLE nexum.relations
            ADD CONSTRAINT fk_relations_workspace_id
            FOREIGN KEY (workspace_id) REFERENCES public.workspaces(id);
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS relations_workspace_id_idx ON nexum.relations (workspace_id);

-- 10. corpus_access ----------------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.corpus_access (
    entity_id   UUID        NOT NULL REFERENCES nexum.entities(id),
    corpus_id   UUID        NOT NULL REFERENCES nexum.corpora(id),
    scopes      TEXT[]      NOT NULL DEFAULT '{}',
    PRIMARY KEY (entity_id, corpus_id)
);

-- 11. job_queue --------------------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.job_queue (
    id          UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    job_type    TEXT        NOT NULL,
    payload     JSONB       NOT NULL,
    status      TEXT        NOT NULL DEFAULT 'pending'
                            CHECK (status IN ('pending', 'running', 'done', 'failed')),
    attempts    INTEGER     NOT NULL DEFAULT 0,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS job_queue_pending_idx
    ON nexum.job_queue (job_type, status, created_at)
    WHERE status = 'pending';

-- ======================================================================
-- nexum: 0002_project_graph.sql
-- ======================================================================
-- Migration: 0002_project_graph.sql
-- Owner: nexum crate (Nexum knowledge-graph component)
-- Schema: nexum
--
-- Adds the project management graph layer to the Nexum schema.
-- All statements are idempotent (CREATE ... IF NOT EXISTS, DO $$ guards).
--
-- Phase: Project management graph (issue #493)
--
-- Design: project nodes are stored as typed extensions of nexum.blocks with a
-- node_type column. The graph edges use nexum.links with project: prefixed
-- rel_type values. This avoids duplicating the block storage model and allows
-- the existing recursive CTE traversal infrastructure to traverse project edges.
--
-- Node types: Issue, Feature, RequiredTest, AcceptanceCriterion, PullRequest
--
-- Edge types (rel_type values in nexum.links):
--   project:issue_has_feature
--   project:feature_has_required_test
--   project:feature_has_acceptance_criterion
--   project:pr_resolves_issue
--
-- See docs/architecture.md §Nexum — project management graph.
-- See docs/milestone-1.md §4.6.

-- 1. project_nodes table -----------------------------------------------------
-- Stores typed project-management nodes. Each row references a block in
-- nexum.blocks (for content addressability) and carries project-specific
-- metadata: node_type, state, and an optional external reference (e.g. GitHub
-- issue number or PR number).

CREATE TABLE IF NOT EXISTS nexum.project_nodes (
    id              UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    -- The nexum.blocks row that holds this node's textual content.
    block_id        UUID        NOT NULL REFERENCES nexum.blocks(id),
    -- Discriminator: one of Issue, Feature, RequiredTest,
    -- AcceptanceCriterion, PullRequest.
    node_type       TEXT        NOT NULL
                                CHECK (node_type IN (
                                    'Issue',
                                    'Feature',
                                    'RequiredTest',
                                    'AcceptanceCriterion',
                                    'PullRequest'
                                )),
    -- Lifecycle state; updated by loop steps.
    -- open → in_progress → validated → closed
    state           TEXT        NOT NULL DEFAULT 'open'
                                CHECK (state IN (
                                    'open',
                                    'in_progress',
                                    'validated',
                                    'closed'
                                )),
    -- Optional external reference, e.g. GitHub issue number "493" or
    -- PR number "498". Free text — no foreign key to an external system.
    external_ref    TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS project_nodes_block_id_idx
    ON nexum.project_nodes (block_id);

CREATE INDEX IF NOT EXISTS project_nodes_node_type_idx
    ON nexum.project_nodes (node_type);

CREATE INDEX IF NOT EXISTS project_nodes_state_idx
    ON nexum.project_nodes (state);

-- 2. One-PR-per-issue constraint via unique partial index ---------------------
-- Enforces that each PullRequest node is linked to at most one Issue via
-- 'project:pr_resolves_issue'. The unique constraint is on (src, rel_type)
-- so a given PR block can only appear as src once for this edge type.
--
-- This index is partial: it only covers rows where rel_type starts with
-- 'project:pr_resolves_issue'. The enforcement is additionally applied in
-- the Rust link_pr_to_issue() function (which checks dst uniqueness for the
-- PR node).

CREATE UNIQUE INDEX IF NOT EXISTS links_pr_resolves_issue_unique_src_idx
    ON nexum.links (src)
    WHERE rel_type = 'project:pr_resolves_issue';

-- 3. General project-edge index ----------------------------------------------
-- Fast lookup of all project edges by rel_type prefix.

CREATE INDEX IF NOT EXISTS links_project_rel_type_idx
    ON nexum.links (rel_type)
    WHERE rel_type LIKE 'project:%';

-- ======================================================================
-- nexum: 0003_page_revisions.sql
-- ======================================================================
-- Migration: 0003_page_revisions.sql
-- Owner: nexum crate (Nexum knowledge-graph component)
-- Schema: nexum
--
-- Creates the `nexum.page_revisions` table used by:
--   - Issue #490 (seed document ingestion): writes a page revision after
--     each successful ingestion of a named page document.
--   - Issue #491 (gardening loop engine): persists computed page revisions
--     on each gardening cycle.
--
-- All statements are idempotent (CREATE ... IF NOT EXISTS, DO $$ guards).
--
-- # Table design
--
-- A page_revision row represents a point-in-time snapshot of a named page's
-- rendered content.  The gardening loop re-inserts a new row on each cycle;
-- callers read the latest row by (page_name, ingested_at DESC).
--
-- # Idempotency
--
-- The write path uses INSERT without ON CONFLICT because the loop engine
-- intends to append new revisions on each pass.  De-duplication at the
-- page-query layer is done by selecting the latest revision.
--
-- # Workspace scoping
--
-- Every row carries workspace_id so that per-workspace RLS policies and
-- application-layer filters work correctly.  workspace_id must be a non-nil
-- UUID that exists in public.workspaces(id).
--
-- Phase: Headless gardening appliance (issues #490, #491)
-- Depends on: crates/sf-db/migrations/0001_workspaces.sql (public.workspaces)
--             crates/nexum/migrations/0001_nexum_schema.sql (nexum schema)
--
-- See docs/architecture.md §Nexum — page-revision schema.

-- 1. page_revisions table ----------------------------------------------------

CREATE TABLE IF NOT EXISTS nexum.page_revisions (
    id           UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id UUID        NOT NULL REFERENCES public.workspaces(id),
    page_name    TEXT        NOT NULL,
    content      TEXT        NOT NULL,
    provenance   TEXT        NOT NULL DEFAULT '',
    ingested_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Index for reading latest revision by (workspace_id, page_name).
CREATE INDEX IF NOT EXISTS page_revisions_workspace_page_idx
    ON nexum.page_revisions (workspace_id, page_name, ingested_at DESC);

-- ======================================================================
-- nexum: 0004_acceptance_assertions.sql
-- ======================================================================
-- Migration: 0004_acceptance_assertions.sql
-- Owner: nexum crate (Nexum knowledge-graph component)
-- Schema: nexum
--
-- Adds the executable-assertion definition layer to AcceptanceCriterion
-- nodes (docs/eval-design.md §"The missing primitive: executable acceptance
-- criteria"). Prior to this migration, nexum.project_nodes rows of
-- node_type = 'AcceptanceCriterion' carry only a title (via the backing
-- nexum.blocks row) — the criterion is not machine-readable and cannot gate
-- anything. This migration adds a typed, CHECK-constrained assertion_kind
-- column plus a JSONB assertion_params column so a criterion can carry a
-- kind ('http-probe', 'playwright', 'required-test' per
-- crates/sf-db/src/project_graph.rs's AssertionKind/AssertionSpec, dev-scout
-- issue #869) and its typed parameters.
--
-- Phase: Executable acceptance criteria (issue #860)
-- Depends on: 0002_project_graph.sql (nexum.project_nodes)
--
-- Idempotent: guarded ADD COLUMN / ADD CONSTRAINT (DO $$ blocks), matching
-- the convention of the runtime_signals workspace block in the sf-db section above.
--
-- Out of scope (see issue #860 "Out of scope"): executing assertions,
-- CLI/Studio surfacing, sf-loop derivation writing assertion data, and any
-- eval-tier gating on results.
--
-- See docs/architecture.md §Nexum — project management graph.
-- See docs/eval-design.md §"The missing primitive: executable acceptance criteria".

-- 1. assertion_kind / assertion_params columns -------------------------------
--
-- Both columns are nullable: only AcceptanceCriterion nodes carry an
-- assertion, and even AcceptanceCriterion nodes may exist without one today
-- (assertion attachment is a distinct write from criterion creation per the
-- extended insert_acceptance_criterion write path). The pairing CHECK below
-- enforces that the two columns are set or unset together, so a row can
-- never carry a kind with no parameters or parameters with no kind.

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM information_schema.columns
        WHERE table_schema = 'nexum'
          AND table_name   = 'project_nodes'
          AND column_name  = 'assertion_kind'
    ) THEN
        ALTER TABLE nexum.project_nodes
            ADD COLUMN assertion_kind TEXT;
    END IF;

    IF NOT EXISTS (
        SELECT 1
        FROM information_schema.columns
        WHERE table_schema = 'nexum'
          AND table_name   = 'project_nodes'
          AND column_name  = 'assertion_params'
    ) THEN
        ALTER TABLE nexum.project_nodes
            ADD COLUMN assertion_params JSONB;
    END IF;
END $$;

-- 2. Vocabulary CHECK on assertion_kind ---------------------------------------
--
-- Mirrors the AssertionKind enum's serde kebab-case wire values exactly
-- (crates/sf-db/src/project_graph.rs). NULL is allowed (no assertion
-- attached yet).

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM information_schema.table_constraints
        WHERE constraint_schema = 'nexum'
          AND table_name        = 'project_nodes'
          AND constraint_name   = 'project_nodes_assertion_kind_check'
    ) THEN
        ALTER TABLE nexum.project_nodes
            ADD CONSTRAINT project_nodes_assertion_kind_check
            CHECK (assertion_kind IS NULL OR assertion_kind IN (
                'http-probe',
                'playwright',
                'required-test'
            ));
    END IF;
END $$;

-- 3. Pairing CHECK: kind and params are set or unset together -----------------

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM information_schema.table_constraints
        WHERE constraint_schema = 'nexum'
          AND table_name        = 'project_nodes'
          AND constraint_name   = 'project_nodes_assertion_pairing_check'
    ) THEN
        ALTER TABLE nexum.project_nodes
            ADD CONSTRAINT project_nodes_assertion_pairing_check
            CHECK (
                (assertion_kind IS NULL AND assertion_params IS NULL)
                OR (assertion_kind IS NOT NULL AND assertion_params IS NOT NULL)
            );
    END IF;
END $$;

-- 4. Node-type CHECK: only AcceptanceCriterion nodes may carry an assertion ---
--
-- Keeps the assertion schema attached exactly where issue #860's "Behaviour"
-- section scopes it ("attached to Feature nodes via AcceptanceCriterion").

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM information_schema.table_constraints
        WHERE constraint_schema = 'nexum'
          AND table_name        = 'project_nodes'
          AND constraint_name   = 'project_nodes_assertion_node_type_check'
    ) THEN
        ALTER TABLE nexum.project_nodes
            ADD CONSTRAINT project_nodes_assertion_node_type_check
            CHECK (assertion_kind IS NULL OR node_type = 'AcceptanceCriterion');
    END IF;
END $$;

-- 5. Index for filtering criteria by assertion kind ---------------------------

CREATE INDEX IF NOT EXISTS project_nodes_assertion_kind_idx
    ON nexum.project_nodes (assertion_kind)
    WHERE assertion_kind IS NOT NULL;

-- ======================================================================
-- cross-cutting: rls_workspace_isolation
-- ======================================================================
-- Per-workspace row level security on every workspace-keyed table. It runs after every component
-- table exists. The old chain carried it as sharp/0009_rls_workspace_isolation, because sharp was
-- the last component directory. Sharp keeps no Postgres store now, so the section stands on its
-- own here, and the retired sharp tables are not in its list.
--
-- SESSION CONTRACT:
--   Policies are keyed on the PostgreSQL session variable `app.workspace_id`,
--   set per-transaction via `SET LOCAL app.workspace_id = '<uuid>'`. The Rust
--   `sf_db::acquire_with_workspace_id` helper sets both `app.workspace_id` and
--   the legacy `app.current_principal_id`. `current_setting('app.workspace_id',
--   true)` returns NULL when no context is set, so an unscoped connection sees
--   no workspace-keyed rows (fail-closed).
--
-- ADMIN BYPASS:
--   A `superfield_admin` role with the BYPASSRLS attribute is (idempotently)
--   created so migrations and background jobs can touch every row regardless of
--   workspace. BYPASSRLS is the only mechanism immune to FORCE ROW LEVEL
--   SECURITY; a PERMISSIVE bypass policy cannot replicate it.
--
-- SELF-SUFFICIENCY:
--   The section ensures the `workspace_id UUID` column exists on each target
--   table before enabling RLS. The column is compared as text
--   (`workspace_id::text = current_setting('app.workspace_id', true)`) because
--   the session variable is always text.
--
-- IDEMPOTENCY:
--   PostgreSQL has no `CREATE POLICY IF NOT EXISTS`. Each policy is therefore
--   dropped (`DROP POLICY IF EXISTS`) and recreated, so re-running the section
--   re-converges without error. Column/role creation is guarded by existence
--   checks.
--
-- References:
--   - docs/architecture.md §Cross-component joins and RLS scoping
--   - Issue #710 (apply on the appliance boot path)
-- ---------------------------------------------------------------------------

SET search_path TO public;

-- ---------------------------------------------------------------------------
-- Privileged BYPASSRLS role for migrations / background jobs.
-- ---------------------------------------------------------------------------
DO $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'superfield_admin') THEN
    CREATE ROLE superfield_admin BYPASSRLS NOLOGIN;
  ELSE
    ALTER ROLE superfield_admin BYPASSRLS;
  END IF;
END
$$;

-- ---------------------------------------------------------------------------
-- Apply per-workspace RLS to every existing workspace-keyed table.
--
-- For each table that exists:
--   1. ensure a `workspace_id UUID` column is present,
--   2. ENABLE + FORCE row level security,
--   3. (re)create the four CRUD policies keyed on app.workspace_id.
--
-- Tables that do not exist yet are skipped with a NOTICE so the file is safe
-- on a partial/substrate-only database.
-- ---------------------------------------------------------------------------
DO $$
DECLARE
  tbl  TEXT;
  schemaname TEXT;
  tablename  TEXT;
BEGIN
  FOREACH tbl IN ARRAY ARRAY[
    -- forge schema (autonomous change loop, sf-db/0004_change_lifecycle, and runtime signals)
    'forge.runtime_signals',
    'forge.changes',
    'forge.validation_runs',
    -- nexum schema
    'nexum.corpora',
    'nexum.documents',
    'nexum.document_versions',
    'nexum.blocks',
    'nexum.links',
    'nexum.entities',
    'nexum.job_queue',
    'nexum.relations',
    -- auth schema
    'auth.sessions',
    'auth.app_installations'
  ]
  LOOP
    IF to_regclass(tbl) IS NULL THEN
      RAISE NOTICE 'rls_workspace_isolation: % does not exist yet, skipping.', tbl;
      CONTINUE;
    END IF;

    schemaname := split_part(tbl, '.', 1);
    tablename  := split_part(tbl, '.', 2);

    -- (1) Ensure the tenant key column exists (self-sufficient on the appliance
    --     path where sf-db/0003 threading ran before these tables existed).
    IF NOT EXISTS (
      SELECT 1 FROM information_schema.columns
      WHERE table_schema = schemaname
        AND table_name   = tablename
        AND column_name  = 'workspace_id'
    ) THEN
      EXECUTE format('ALTER TABLE %s ADD COLUMN workspace_id UUID', tbl);
      RAISE NOTICE 'rls_workspace_isolation: added workspace_id column to %.', tbl;
    END IF;

    -- (2) Enable + force RLS.
    EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', tbl);
    EXECUTE format('ALTER TABLE %s FORCE ROW LEVEL SECURITY', tbl);

    -- (3) (Re)create the four CRUD policies. DROP-then-CREATE because Postgres
    --     has no CREATE POLICY IF NOT EXISTS.
    EXECUTE format('DROP POLICY IF EXISTS rls_workspace_select ON %s', tbl);
    EXECUTE format(
      $f$
        CREATE POLICY rls_workspace_select ON %s
          AS PERMISSIVE FOR SELECT
          USING (workspace_id::text = current_setting('app.workspace_id', true))
      $f$, tbl);

    EXECUTE format('DROP POLICY IF EXISTS rls_workspace_insert ON %s', tbl);
    EXECUTE format(
      $f$
        CREATE POLICY rls_workspace_insert ON %s
          AS PERMISSIVE FOR INSERT
          WITH CHECK (workspace_id::text = current_setting('app.workspace_id', true))
      $f$, tbl);

    EXECUTE format('DROP POLICY IF EXISTS rls_workspace_update ON %s', tbl);
    EXECUTE format(
      $f$
        CREATE POLICY rls_workspace_update ON %s
          AS PERMISSIVE FOR UPDATE
          USING (workspace_id::text = current_setting('app.workspace_id', true))
          WITH CHECK (workspace_id::text = current_setting('app.workspace_id', true))
      $f$, tbl);

    EXECUTE format('DROP POLICY IF EXISTS rls_workspace_delete ON %s', tbl);
    EXECUTE format(
      $f$
        CREATE POLICY rls_workspace_delete ON %s
          AS PERMISSIVE FOR DELETE
          USING (workspace_id::text = current_setting('app.workspace_id', true))
      $f$, tbl);

    RAISE NOTICE 'rls_workspace_isolation: policies applied to %.', tbl;
  END LOOP;
END
$$;

-- ======================================================================
-- orchestrator: 0001_gardening_cursor.sql
-- ======================================================================
-- Migration: orchestrator/0001_gardening_cursor
-- Owner: orchestrator (gardening loop engine — issue #491)
-- Phase: Headless gardening appliance
--
-- Creates the orchestrator schema and the gardening_cursor table used by the
-- gardening loop engine to record its resumable position in the knowledge-base
-- improvement pipeline.
--
-- STUB — Phase: Headless gardening appliance (issue #494 scout)
-- This file stubs the schema boundary so that:
--   - Issue #491 (gardening loop engine) can write cursor rows from day one.
--   - The migration smoke check (SELECT 1 FROM orchestrator.gardening_cursor
--     LIMIT 0) passes in CI without requiring the loop engine to be running.
--
-- # Schema design rationale
--
-- The orchestrator schema is separate from the component schemas (nexum,
-- auth, substrate) because the gardening loop engine is a cross-cutting concern:
-- it reads from nexum.*, writes page revisions via sf-db, and updates its own
-- cursor. Isolation prevents schema-level permission collisions.
--
-- # gardening_cursor table
--
-- One row per workspace (keyed on workspace_id). The loop engine updates the
-- row after each successful gardening step. Fields:
--
--   workspace_id UUID NOT NULL  — tenant scoping (FK to public.workspaces)
--   step_name    TEXT NOT NULL  — name of the last completed step, e.g.
--                                 "research", "reconcile", "write"
--   cursor_token TEXT           — opaque continuation token (e.g. Nexum block
--                                 ID or ISO-8601 timestamp); NULL means start
--                                 from the beginning
--   updated_at   TIMESTAMPTZ    — when this row was last written
--
-- # Idempotency
--
-- All DDL statements use IF NOT EXISTS so the file is safe to re-run and
-- compatible with both fresh databases and incremental migration runners.
--
-- # Relationship to other migrations
--
-- Depends on: crates/sf-db/migrations/0001_workspaces.sql (public.workspaces)
-- Referenced by: issue #491 (loop engine writes cursor rows)
-- Related: issue #490 (seed ingest may reset the cursor on first run)
--
-- See docs/architecture.md §Daemon Lifecycle and §Single-Instance Database
-- Schema Layout for the canonical schema map.

-- ---------------------------------------------------------------------------
-- orchestrator schema
-- ---------------------------------------------------------------------------

CREATE SCHEMA IF NOT EXISTS orchestrator;

-- ---------------------------------------------------------------------------
-- gardening_cursor table
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS orchestrator.gardening_cursor (
    -- Tenant identity — one cursor row per workspace.
    workspace_id  UUID        NOT NULL,

    -- The last gardening step that completed successfully for this workspace.
    -- Populated values (defined by issue #491): 'research' | 'reconcile' |
    -- 'write' | 'link' | 'summarise'.  NULL means no step has completed yet.
    step_name     TEXT,

    -- Opaque continuation token that the loop engine passes to the next step
    -- so it can resume from where it left off (e.g. a Nexum document_version
    -- UUID or an ISO-8601 timestamp string).  NULL means start from scratch.
    cursor_token  TEXT,

    -- Wall-clock timestamp of the last successful update.  Set by the loop
    -- engine via `DEFAULT now()` on INSERT and explicit UPDATE on subsequent
    -- writes.
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),

    -- Primary key: one cursor row per workspace.
    CONSTRAINT pk_gardening_cursor PRIMARY KEY (workspace_id)
);

-- Index supporting per-workspace cursor lookups (also the PK, but explicit
-- for clarity with future partial indexes on step_name).
CREATE INDEX IF NOT EXISTS gardening_cursor_workspace_id_idx
    ON orchestrator.gardening_cursor (workspace_id);
