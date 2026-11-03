-- nexum test seed: the schema nexum's database tests need, owned by nexum.
--
-- It is applied once per test binary into a template (src/testdb.rs), on an empty database. It is not a
-- migration: the appliance's master seed (crates/sf-db/seed/schema.sql) stays the production schema. This file
-- holds only what nexum reads and writes: the `public.workspaces` tenant root, the `nexum` schema, and
-- `forge.runtime_signals` for the runtime-signal projection. It has no row level security, because the tests
-- connect as the cluster superuser.
--
-- Keep the nexum section in step with the nexum section of the master seed. The test `seed_has_the_nexum_tables`
-- in src/testdb.rs fails when a table nexum reads or writes is missing here.

CREATE EXTENSION IF NOT EXISTS "pgcrypto";
CREATE EXTENSION IF NOT EXISTS "vector";

CREATE TABLE IF NOT EXISTS public.workspaces (
    id           UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    slug         TEXT        NOT NULL UNIQUE,
    display_name TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    suspended    BOOLEAN     NOT NULL DEFAULT FALSE
);

CREATE SCHEMA IF NOT EXISTS forge;

CREATE TABLE IF NOT EXISTS forge.runtime_signals (
    id              UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id    UUID        NOT NULL REFERENCES public.workspaces(id),
    commit_id       TEXT,
    episode_id      UUID,
    deployment_id   TEXT,
    signal_kind     TEXT        NOT NULL
                                CHECK (signal_kind IN ('error', 'crash', 'health_failure', 'behavior')),
    source          TEXT        NOT NULL,
    message         TEXT        NOT NULL,
    payload         JSONB       NOT NULL DEFAULT '{}',
    recorded_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS runtime_signals_commit_id_idx
    ON forge.runtime_signals (commit_id)
    WHERE commit_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS runtime_signals_deployment_id_idx
    ON forge.runtime_signals (deployment_id)
    WHERE deployment_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS runtime_signals_workspace_id_idx
    ON forge.runtime_signals (workspace_id);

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
-- workspace_id on every nexum table
-- ======================================================================
-- The master seed adds the tenant key in its row-level-security section. This seed has no row level security, so
-- it adds the same nullable column here, and nexum.relations and nexum.page_revisions already carry theirs.
ALTER TABLE nexum.corpora           ADD COLUMN IF NOT EXISTS workspace_id UUID;
ALTER TABLE nexum.documents         ADD COLUMN IF NOT EXISTS workspace_id UUID;
ALTER TABLE nexum.document_versions ADD COLUMN IF NOT EXISTS workspace_id UUID;
ALTER TABLE nexum.blocks            ADD COLUMN IF NOT EXISTS workspace_id UUID;
ALTER TABLE nexum.links             ADD COLUMN IF NOT EXISTS workspace_id UUID;
ALTER TABLE nexum.entities          ADD COLUMN IF NOT EXISTS workspace_id UUID;
ALTER TABLE nexum.job_queue         ADD COLUMN IF NOT EXISTS workspace_id UUID;

-- ======================================================================
-- One deployment node per deployment per workspace
-- ======================================================================
-- project_runtime_signal creates deployment nodes with INSERT ... ON CONFLICT DO NOTHING against this index.
-- Database migration policy (docs/engineering-strategy.md): the seed is schema only and never rewrites row data.
-- Existing duplicate deployment nodes therefore abort the rollout here, before the index, with a named error.
-- The offline merge of those duplicates is the plan feature nexum-merge-duplicate-deployment-nodes.
DO $$
DECLARE
    duplicate_nodes BIGINT;
BEGIN
    IF to_regclass('nexum.deployment_entity_unique_idx') IS NULL THEN
        SELECT COALESCE(SUM(n - 1), 0) INTO duplicate_nodes
        FROM (
            SELECT count(*) AS n
            FROM   nexum.entities
            WHERE  type = 'deployment' AND workspace_id IS NOT NULL
            GROUP  BY workspace_id, properties ->> 'deployment_id'
            HAVING count(*) > 1
        ) dup;
        IF duplicate_nodes > 0 THEN
            RAISE EXCEPTION
                'nexum seed aborted: % duplicate deployment node(s) in nexum.entities block the unique index '
                'deployment_entity_unique_idx; merge them with the offline data move '
                'nexum-merge-duplicate-deployment-nodes, then rerun the seed', duplicate_nodes;
        END IF;
    END IF;
END $$;

CREATE UNIQUE INDEX IF NOT EXISTS deployment_entity_unique_idx
    ON nexum.entities (workspace_id, (properties ->> 'deployment_id'))
    WHERE type = 'deployment';
