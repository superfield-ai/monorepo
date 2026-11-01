//! Engine evaluation, baseline and promotion seams. Nothing is trained, evaluated, served or promoted;
//! the current Dave engine (`dave.rs`) is unchanged.

// Plan: platform-architecture-evaluation-baselines
// Intent: frozen task contracts and pilot-derived thresholds, with lexical/exact and retrieval-generative
//         baselines and retrieval ablations, reported for quality, false-allow, abstention, calibration,
//         cost and latency on reviewed held-out families.
// Approach: thresholds are frozen by digest before tuning; an insufficient-data or unsupported outcome is
//           reported as such. A resolving rule citation alone never counts as correctness.
// Status: record shape only; no evaluation harness exists here (the research program owns it).
/// A baseline a candidate engine is measured against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Baseline {
    LexicalExact,
    RetrievalGenerative,
    RetrievalAblation { removed: String },
    Candidate { engine: String },
}
/// A reported measure of an evaluation run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Quality,
    FalseAllow,
    Abstention,
    Calibration,
    Cost,
    Latency,
}
/// How one evaluation ended. Too little data, or an unsupported case, is reported as such, never as a pass.
#[derive(Debug, Clone)]
pub enum EvaluationOutcome {
    Measured { report_digest: [u8; 32] },
    InsufficientData { reason: String },
    Unsupported { reason: String },
}
/// The frozen terms of an evaluation: thresholds by digest, held-out families, baselines, metrics, and index revisions.
#[derive(Debug, Clone)]
pub struct EvaluationContract {
    pub frozen_thresholds_digest: [u8; 32],
    pub held_out_families: Vec<String>,
    pub baselines: Vec<Baseline>,
    pub metrics: Vec<Metric>,
    pub model_rule_index_revisions: Vec<String>,
}

// Plan: platform-blueprint-engine-baseline
// Intent: a replaceable pinned retrieval-grounded engine behind the canonical client adapters, with
//         complete tool/stream/error/cancel/usage behavior, measured against the frozen baselines.
// Approach: the current Dave engine stays until explicit promotion; tuning is conditional on a measured gap
//           and an admitted rights-bearing dataset.
// Status: the engine is served by Blueprint (`blueprint/engine/serve.ts`), not by Platform. It speaks the
//         OpenAI-compatible API Dave already calls, so it can stand in as Dave's provider by configuration alone;
//         `tests/dave.rs` runs Dave through it. Nothing here selects it: Dave's configured provider stays the
//         default until `platform-expert-model` promotes an engine. This record is still unused.
/// A pinned candidate engine and the contract it is measured under.
#[derive(Debug, Clone)]
pub struct EngineBaselineIntent {
    pub engine: String,
    pub pinned_index_digest: [u8; 32],
    pub contract: EvaluationContract,
    pub client_compatibility: EvaluationOutcome,
}

// Plan: platform-expert-model
// Intent: promote a pinned Blueprint engine only after the independent gates pass, preserving the Dave
//         public API and a rollback to the prior configured engine.
// Approach: promotion needs measured outcomes for every gate; insufficient evidence leaves the current
//           engine active. Future training uses effective EULA rights (`eula.rs`).
// Status: implemented in the binary's `engine_promotion.rs` (`superfield-platform engine-promote` and
//         `PLATFORM_DAVE_PROMOTION_FILE`); `tests/dave.rs` runs it. This library record is still unused.
/// A proposed promotion of a candidate over the current engine, with the gate outcomes and the rollback engine (Stage 6).
#[derive(Debug, Clone)]
pub struct EnginePromotionIntent {
    pub current_engine: String,
    pub candidate: EngineBaselineIntent,
    pub held_out: EvaluationOutcome,
    pub tenant_isolation: EvaluationOutcome,
    pub rollback_engine: String,
}
