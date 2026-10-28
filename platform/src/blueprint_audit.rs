//! Blueprint audit execution seam. No evaluator or model call, finding, score or verdict is produced.
use crate::data_rights::RightsProvenanceRef;

// Plan: platform-blueprint-audit
// Intent: execute a public audit request on its retained exact source with an immutable Blueprint release;
//         persist source/tool/rule/profile versions, evidence, rule ids, locations, severity and confidence.
// Approach: an implementation of main's `executor::Executor` for the `audit` kind. Every rule is either evaluated with its
//           findings or explicitly unevaluated; an unevaluated rule is never reported as passed, and model
//           judgments stay unsupported. Rights provenance comes from `eula::current_rights_provenance`.
// Status: proposed scaffold; no adapter or result writer exists.
#[derive(Debug, Clone)]
pub struct AuditExecutionIntent {
    pub blueprint_release: String,
    pub rules_digest: [u8; 32],
    pub profile: String,
    pub rights: RightsProvenanceRef,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}
#[derive(Debug, Clone)]
pub struct Finding {
    pub rule_id: String,
    pub path: String,
    pub line: Option<u32>,
    pub severity: Severity,
    pub confidence_milli: u16,
    pub evidence_digest: [u8; 32],
}
#[derive(Debug, Clone)]
pub enum RuleOutcome {
    Evaluated {
        rule_id: String,
        findings: Vec<Finding>,
    },
    Unevaluated {
        rule_id: String,
        reason: String,
    },
    ModelJudgmentUnsupported {
        rule_id: String,
    },
}
