//! Engine evaluation, baseline and promotion seams. Nothing is trained, evaluated, served or promoted;
//! the current Dave engine (`dave.rs`) is unchanged.

// Plan: platform-architecture-evaluation-baselines
// Intent: frozen task contracts and pilot-derived thresholds, with lexical/exact and retrieval-generative
//         baselines and retrieval ablations, reported for quality, false-allow, abstention, calibration,
//         cost and latency on reviewed held-out families.
// Approach: thresholds are frozen by digest before tuning; an insufficient-data or unsupported outcome is
//           reported as such. A resolving rule citation alone never counts as correctness.
// Status: record shape only; no evaluation harness exists here (the research program owns it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Baseline {
    LexicalExact,
    RetrievalGenerative,
    RetrievalAblation { removed: String },
    Candidate { engine: String },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Quality,
    FalseAllow,
    Abstention,
    Calibration,
    Cost,
    Latency,
}
#[derive(Debug, Clone)]
pub enum EvaluationOutcome {
    Measured { report_digest: [u8; 32] },
    InsufficientData { reason: String },
    Unsupported { reason: String },
}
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
// Status: record shape only; no engine is served.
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
// Status: record shape only; no promotion path exists.
#[derive(Debug, Clone)]
pub struct EnginePromotionIntent {
    pub current_engine: String,
    pub candidate: EngineBaselineIntent,
    pub held_out: EvaluationOutcome,
    pub tenant_isolation: EvaluationOutcome,
    pub rollback_engine: String,
}
