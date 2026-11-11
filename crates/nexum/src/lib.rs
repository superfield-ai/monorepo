// SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: Nexum (about 4,895 source lines) has no dependent
// crate and no `use nexum` outside this crate; the owner records keep (name consumer and milestone), flag, or delete in
// docs/engineering-strategy.md, and a delete is filed as its own feature removing crates/nexum and its workspace member.
//! Nexum component — Rust ingestion and query layer on the shared substrate.
//!
//! This crate implements:
//!
//! - The **parse→embed→store ingestion pipeline** for the Nexum knowledge-graph
//!   component (`ingest`, `parse`, `dedup`, `links` modules).
//! - The **query layer** for full-text, semantic (pgvector HNSW), graph
//!   (recursive CTE), and hybrid searches (`query` module).
//! - The **causal-chain query** for error diagnosis — traverses
//!   error → session → user → requirement → code in a single call
//!   (`causal_chain` module, issue #382).
//! - The **runtime-signal feeder** — projects a deployed app's errors and
//!   health signals (`forge.runtime_signals`, read through `runtime_signal`) into `nexum.entities` /
//!   `nexum.relations`, joined to the deployment that produced them, so an
//!   agent can reach from a production signal to its requirement and code
//!   (`runtime_signal_projection` module, issue #708).
//!
//! All operations run in-process against the shared Postgres instance via
//! the caller's pool and the governed 384-dim embedding model via the in-crate
//! [`embed`] module (a pure-Rust `candle` BERT embedder).
//!
//! # Pipeline overview
//!
//! 1. **Parse** — split a document into typed blocks (`parse` module).
//! 2. **Dedup** — SHA-256 content hash each block (`dedup` module).
//! 3. **Embed** — produce 384-dim vectors via [`embed::Embedder`] (`ingest` module).
//! 4. **Store** — write blocks, version, and links to the shared Postgres pool
//!    on the caller's pool (`ingest` module).
//! 5. **Link** — extract structural citation links between blocks (`links` module).
//!
//! # Query overview
//!
//! - [`query::fulltext_search`] — `plainto_tsquery` full-text search.
//! - [`query::semantic_search`] — pgvector HNSW ANN search with cosine distance.
//! - [`query::graph_search`] — recursive CTE graph traversal (not AGE).
//! - [`query::hybrid_search`] — semantic seed + one-hop graph expansion.
//! - [`causal_chain::error_to_cause_chain`] — error-to-cause chain for agent diagnosis.
//! - [`decision_chain::decision_to_requirement_chain`] — decision/change → requirement
//!   traceability for the read-only auditor query surface (issue #719).
//!
//! # Integration seam
//!
//! Mount via `superfield::mount_nexum()` in the binary entrypoint once the
//! component exposes its service interface.
//!
//! See `docs/architecture.md` §Nexum and §Single-Instance Database Schema Layout.

pub mod ai_link;
pub mod causal_chain;
pub mod decision_chain;
pub mod dedup;
pub mod embed;
pub mod ingest;
pub mod links;
pub mod merge_deployment_nodes;
pub mod parse;
pub mod query;
pub mod runtime_signal;
pub mod runtime_signal_projection;
#[cfg(any(test, feature = "testpg"))]
pub mod testdb;

pub use ai_link::{classify_pair, process_ai_links, AiLinkError};
pub use causal_chain::{error_to_cause_chain, CausalChain, CausalChainError, ChainNode};
pub use decision_chain::{decision_to_requirement_chain, DecisionChain, DecisionChainError};
pub use ingest::{ingest_document, IngestError, IngestOptions, IngestResult};
pub use parse::{parse_document, Block, BlockType, Format};
pub use query::{
    edge_semantic_search, fulltext_search, graph_search, hybrid_search, semantic_search,
    BlockResult, DocRef, EdgeBlockRef, EdgeProbe, EdgeResult, EdgeSemanticOptions, FullTextOptions,
    GraphOptions, GraphResult, HybridOptions, QueryError, SemanticOptions,
};
pub use runtime_signal_projection::{
    project_runtime_signal, ProjectedSignal, ProjectionError, DEPLOYMENT_ENTITY_TYPE,
    OBSERVED_ON_RELATION, SIGNAL_ENTITY_TYPE,
};
