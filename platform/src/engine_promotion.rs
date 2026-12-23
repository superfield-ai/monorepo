//! Promoting a pinned Blueprint engine over Dave's configured engine (`platform-expert-model`,
//! `platform/docs/onboarding.md` "Promoting the Blueprint engine").
//!
//! `superfield-platform engine-promote` reads the frozen harness's report (`blueprint/evaluate_baselines.ts
//! --json`), the engine's manifest, and the candidate's address, and judges the report again here. It writes a
//! promotion record only when every gate passes. `PLATFORM_DAVE_PROMOTION_FILE` points Dave at the record, and
//! [`load`] judges the record again at every start.
//!
//! **Rules this module keeps.**
//! - Promotion needs a measured pass on every gate: integrity (frozen thresholds, no held-out training, tenant
//!   isolation), held-out coverage, quality, false allow, missing facts (abstention), latency, cost, and agent
//!   compatibility through both clients. Only calibration may answer `not_applicable`, for a model that exposes no
//!   probability. A gate that is missing, `insufficient_data`, `unsupported`, `fail`, or `refused` refuses the
//!   promotion, and the configured engine stays active.
//! - The report is not trusted for its own verdict. The thresholds must be the frozen ones by digest
//!   ([`FROZEN_THRESHOLDS_SHA256`]). Quality must be outcome correctness: a quality gate measured on citations is
//!   refused with `citation_is_not_correctness`. Any rule in a scenario's context from another source, or a pooled
//!   index, refuses with `cross_source_context`. A report whose own verdict disagrees is refused.
//! - The engine is pinned. The judged model's revision must be `ENGINE+UPSTREAM@INDEX12` for the candidate's
//!   engine and index, and Dave refuses any answer whose `system_fingerprint` is not that index's.
//! - The prior engine is the one `PLATFORM_DAVE_*` configures, named in the record. Rolling back is unsetting
//!   `PLATFORM_DAVE_PROMOTION_FILE`. A record that names another prior engine refuses to start: there is no
//!   implicit fallback.
//! - Dave's public API, billing identity, and authority do not change with the engine. This module chooses only
//!   which OpenAI-compatible endpoint answers: the edge, the grants, and the ledger are `dave.rs`'s.
//! - Tuning is optional. An untuned engine needs no dataset. A tuned engine's manifest names a Platform model
//!   record; it is promoted only when every tenant whose data its dataset admitted granted training, unwithdrawn,
//!   both when the dataset was admitted and when the model was trained (`dataset_rights_not_effective`
//!   otherwise). A withdrawal after training does not retire the model, so it does not refuse the promotion.

use std::path::Path;

use melt_pg::Connection;
use serde_json::{json, Value};

use crate::dave::EngineConfig;

/// The promotion record's format.
pub const FORMAT: &str = "dave-engine-promotion/1";
/// The harness report format this module judges.
pub const REPORT_FORMAT: &str = "eval-report/1";
/// The frozen thresholds' digest, the one `blueprint/docs/research-program.md` ("Frozen thresholds") pins.
/// A report under any other thresholds decides no promotion. A new freeze changes both together.
pub const FROZEN_THRESHOLDS_SHA256: &str =
    "ff65888924d1b11e8748aa922bad8755a3630494d855a83129b08361f23f6030";
/// The harness's ID for the engine run as its retrieval-generative generator (`engine/decide.ts`).
pub const ENGINE_MODEL_ID: &str = "retrieval-generative";
/// The gates in the report's `gates`, every one required.
pub const REPORT_GATES: &[&str] = &[
    "integrity",
    "held_out_coverage",
    "quality",
    "false_allow",
    "missing_facts",
    "calibration",
    "agent_compatibility",
];
/// The gates in the report's `operations`, every one required.
pub const OPERATION_GATES: &[&str] = &["latency", "cost"];
/// The one gate that may not apply: a model that exposes no probability exposes no confidence.
const MAY_NOT_APPLY: &[&str] = &["calibration"];
/// The engine manifest's format (`blueprint/engine/engine.json`).
const MANIFEST_FORMAT: &str = "blueprint-engine/1";

/// One reason a promotion is refused: a code and what it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: String,
    pub detail: String,
}

fn refusal(code: &str, detail: impl Into<String>) -> Refusal {
    Refusal {
        code: code.to_string(),
        detail: detail.into(),
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// The engine proposed in place of the configured one.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// Where Dave reaches it.
    pub engine: EngineConfig,
    /// The Blueprint engine's name from its manifest, such as `blueprint-agent-v0`.
    pub blueprint_engine: String,
    /// The SHA-256 of the release index the engine serves, the one `BLUEPRINT_ENGINE_INDEX_SHA256` pins.
    pub index_sha256: String,
    /// The model the harness judged: `ENGINE+UPSTREAM@INDEX12`.
    pub model_version: String,
    /// The manifest's `tuning`: null for the untuned baseline.
    pub tuning: Value,
}

impl Candidate {
    /// The `system_fingerprint` the engine answers with on this index (`blueprint/engine/openai.ts`).
    pub fn fingerprint(&self) -> String {
        format!("bp_{}", &self.index_sha256[..16])
    }

    fn to_json(&self) -> Value {
        json!({
            "provider": self.engine.provider,
            "base_url": self.engine.base_url,
            "model": self.engine.model,
            "api_key_file": self.engine.api_key_file,
            "blueprint_engine": self.blueprint_engine,
            "index_sha256": self.index_sha256,
            "model_version": self.model_version,
            "tuning": self.tuning,
        })
    }

    fn from_json(v: &Value) -> Result<Candidate, String> {
        let s = |k: &str| {
            v[k].as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("the promotion record's candidate has no {k}"))
        };
        let candidate = Candidate {
            engine: EngineConfig {
                provider: s("provider")?,
                base_url: s("base_url")?,
                model: s("model")?,
                api_key_file: v["api_key_file"].as_str().map(str::to_string),
            }
            .checked("the promoted engine's")?,
            blueprint_engine: s("blueprint_engine")?,
            index_sha256: s("index_sha256")?,
            model_version: s("model_version")?,
            tuning: v["tuning"].clone(),
        };
        if !is_sha256(&candidate.index_sha256) {
            return Err("the promotion record's index_sha256 is not a SHA-256".into());
        }
        Ok(candidate)
    }
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn engine_json(e: &EngineConfig) -> Value {
    json!({ "provider": e.provider, "base_url": e.base_url, "model": e.model })
}

/// The revision the harness records for the engine on `index_sha256` (`blueprint/engine/decide.ts`).
pub fn model_version(engine: &str, upstream_model: &str, index_sha256: &str) -> String {
    format!(
        "{engine}+{upstream_model}@{}",
        &index_sha256[..12.min(index_sha256.len())]
    )
}

/// Judge `report` for `candidate`. Empty means every gate passed and the engine may be promoted.
pub fn judge(report: &Value, candidate: &Candidate) -> Vec<Refusal> {
    let mut out = Vec::new();
    if report["format"] != REPORT_FORMAT {
        return vec![refusal(
            "invalid_report",
            format!("format {}, not {REPORT_FORMAT}", report["format"]),
        )];
    }
    if !report["evaluation_digest"].as_str().is_some_and(is_sha256) {
        out.push(refusal("invalid_report", "no evaluation_digest"));
    }

    // The frozen thresholds, by digest, with no refusal of their own.
    let thresholds = &report["inputs"]["thresholds"];
    if thresholds["sha256"].as_str() != Some(FROZEN_THRESHOLDS_SHA256) {
        out.push(refusal(
            "thresholds_not_frozen",
            format!(
                "the report ran under thresholds sha256:{}, not the frozen sha256:{FROZEN_THRESHOLDS_SHA256}",
                thresholds["sha256"].as_str().unwrap_or("none")
            ),
        ));
    }
    if let Some(r) = thresholds["refusals"].as_array().filter(|r| !r.is_empty()) {
        out.push(refusal(
            "thresholds_not_frozen",
            format!(
                "the harness refused its thresholds: {}",
                Value::Array(r.clone())
            ),
        ));
    }

    // Tenant isolation: each source is indexed alone.
    if report["inputs"]["index_scope"] != "per-source" {
        out.push(refusal(
            "cross_source_context",
            format!(
                "index scope {}, not per-source: one tenant's rules could enter another's context",
                report["inputs"]["index_scope"]
            ),
        ));
    }

    // The engine is pinned: the model judged is this engine on this index.
    let want = model_version(
        &candidate.blueprint_engine,
        model_upstream(&candidate.model_version),
        &candidate.index_sha256,
    );
    if !is_sha256(&candidate.index_sha256) || candidate.model_version != want {
        out.push(refusal(
            "engine_not_pinned",
            format!(
                "the candidate's model version {} is not {} on index sha256:{}",
                candidate.model_version, candidate.blueprint_engine, candidate.index_sha256
            ),
        ));
    }
    let judged = report["models"]
        .as_array()
        .and_then(|ms| ms.iter().find(|m| m["id"] == ENGINE_MODEL_ID));
    match judged {
        None => out.push(refusal(
            "insufficient_data",
            format!("the report did not run {ENGINE_MODEL_ID}: no generator was configured"),
        )),
        Some(m) if m["revision"].as_str() != Some(candidate.model_version.as_str()) => {
            out.push(refusal(
                "engine_not_pinned",
                format!(
                    "the report judged {}, not {}",
                    m["revision"].as_str().unwrap_or("an unnamed model"),
                    candidate.model_version
                ),
            ))
        }
        Some(_) => {}
    }

    let gates = &report["gates"][ENGINE_MODEL_ID];
    let ops = &report["operations"][ENGINE_MODEL_ID];
    // Quality is outcome correctness, never a resolving citation.
    if gates["quality"].is_object()
        && gates["quality"]["observed"]["metric"].as_str() != Some("outcome_correct")
    {
        out.push(refusal(
            "citation_is_not_correctness",
            format!(
                "quality was measured as {}, not outcome correctness",
                gates["quality"]["observed"]["metric"]
            ),
        ));
    }
    // Any rule from another source in a scenario's context.
    if let Some(leaks) = gates["integrity"]["observed"]["cross_source_context"]
        .as_array()
        .filter(|l| !l.is_empty())
    {
        out.push(refusal(
            "cross_source_context",
            format!(
                "context from another source: {}",
                Value::Array(leaks.clone())
            ),
        ));
    }
    for (name, gate) in REPORT_GATES
        .iter()
        .map(|g| (*g, &gates[*g]))
        .chain(OPERATION_GATES.iter().map(|g| (*g, &ops[*g])))
    {
        let outcome = gate["outcome"].as_str();
        match outcome {
            Some("pass") => {}
            Some("not_applicable") if MAY_NOT_APPLY.contains(&name) => {}
            None => out.push(refusal(
                "insufficient_data",
                format!("the report holds no {name} gate"),
            )),
            Some(o) => {
                let code = match o {
                    "fail" | "insufficient_data" | "unsupported" | "refused" => o,
                    _ => "insufficient_data",
                };
                out.push(refusal(
                    code,
                    format!(
                        "{name}: {o} ({})",
                        gate["reason"].as_str().unwrap_or("no reason given")
                    ),
                ));
            }
        }
    }

    // The harness's own verdict must agree with this one.
    let own = &report["promotion"][ENGINE_MODEL_ID];
    if out.is_empty() && own["promoted"] != true {
        out.push(refusal(
            "report_inconsistent",
            format!(
                "every gate passes here, but the harness refused: {}",
                own["blocking"]
            ),
        ));
    }
    out
}

/// The upstream model named in `ENGINE+UPSTREAM@INDEX12`, or the whole string when it has no such shape.
fn model_upstream(version: &str) -> &str {
    version
        .split_once('+')
        .and_then(|(_, rest)| rest.rsplit_once('@'))
        .map(|(up, _)| up)
        .unwrap_or(version)
}

/// Whether every tenant whose data a tuned engine's dataset admitted granted training, unwithdrawn, when the
/// dataset was admitted and when the model was trained. Null tuning, the untuned baseline, needs no dataset.
/// On success, the rights provenance the record keeps.
pub fn tuning_rights(c: &mut Connection, tuning: &Value) -> Result<Value, Vec<Refusal>> {
    if tuning.is_null() {
        return Ok(json!({ "tuning": "none", "datasets": [] }));
    }
    let pm = &tuning["platform_model"];
    let (Some(model_id), Some(dataset_id)) = (pm["model_id"].as_str(), pm["dataset_id"].as_str())
    else {
        return Err(vec![refusal(
            "tuning_without_admitted_dataset",
            "the tuned engine names no Platform model record",
        )]);
    };
    if !tuning["measured_gap"]["evaluation_digest"]
        .as_str()
        .is_some_and(is_sha256)
    {
        return Err(vec![refusal(
            "tuning_without_measured_gap",
            "no evaluation report names the gate tuning closes",
        )]);
    }
    let db = |e: melt_pg::PgError| vec![refusal("database_error", e.to_string())];
    let rows = c
        .query(
            "select m.status, m.dataset_id::text, m.created_at::text, d.created_at::text, d.admitted_items::text,
                    d.manifest_sha256
             from trained_models m join dataset_manifests d on d.dataset_id = m.dataset_id
             where m.model_id = $1::uuid",
            &[Some(model_id)],
        )
        .map_err(db)?
        .rows;
    let Some(row) = rows.first() else {
        return Err(vec![refusal(
            "tuning_without_admitted_dataset",
            format!("no Platform model {model_id}"),
        )]);
    };
    let (status, ds, trained_at, admitted_at) = (
        row[0].as_deref().unwrap_or(""),
        row[1].as_deref().unwrap_or(""),
        row[2].clone().unwrap_or_default(),
        row[3].clone().unwrap_or_default(),
    );
    let mut out = Vec::new();
    if ds != dataset_id {
        out.push(refusal(
            "tuning_without_admitted_dataset",
            format!("model {model_id} was trained on dataset {ds}, not {dataset_id}"),
        ));
    }
    if status != "valid" {
        out.push(refusal(
            "tuning_rights_not_effective",
            format!("model {model_id} is {status}"),
        ));
    }
    let admitted: Vec<Value> = row[4]
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let contributors: std::collections::BTreeSet<String> = admitted
        .iter()
        .filter_map(|a| a["tenant_id"].as_str().map(str::to_ascii_lowercase))
        .collect();
    let mut lineage = Vec::new();
    for t in &contributors {
        for (when, at) in [("admitted", &admitted_at), ("trained", &trained_at)] {
            let granted = c
                .query(
                    "select exists (select 1 from eula_acceptances where tenant_id = $1::uuid
                         and accepted_at <= $2::timestamptz
                         and (withdrawn_at is null or withdrawn_at > $2::timestamptz))::text",
                    &[Some(t.as_str()), Some(at.as_str())],
                )
                .map_err(db)?
                .rows;
            if granted.first().and_then(|r| r[0].as_deref()) != Some("true") {
                out.push(refusal(
                    "dataset_rights_not_effective",
                    format!(
                        "dataset {ds} holds data of tenant {t}, which granted no unwithdrawn training right when the dataset was {when} ({at})"
                    ),
                ));
            }
        }
        lineage.push(json!({ "tenant_id": t, "granted_at_admission": admitted_at, "granted_at_training": trained_at }));
    }
    if !out.is_empty() {
        return Err(out);
    }
    Ok(json!({
        "tuning": "platform_model",
        "model_id": model_id,
        "dataset_id": ds,
        "dataset_manifest_sha256": row[5],
        "verification": "granted_unwithdrawn_at_admission_and_training",
        "contributors": lineage,
    }))
}

/// A promotion record: the configured engine it replaces, the candidate, the report it was judged on, and the
/// tuning rights it was admitted under.
#[derive(Debug, Clone)]
pub struct Record {
    pub prior: EngineConfig,
    pub candidate: Candidate,
    pub report: Value,
    pub rights: Value,
}

impl Record {
    pub fn to_json(&self) -> Value {
        json!({
            "format": FORMAT,
            "prior": engine_json(&self.prior),
            "candidate": self.candidate.to_json(),
            "evaluation_digest": self.report["evaluation_digest"],
            "rights": self.rights,
            "report": self.report,
        })
    }
}

/// Read and judge a promotion record at start. It must name `configured` as its prior engine, and its report
/// must pass every gate again. Any failure is an error: the server refuses to start.
pub fn load(path: &Path, configured: &EngineConfig) -> Result<Record, String> {
    let host = melt_core::mount::host_path_env(path);
    let text = std::fs::read_to_string(&host)
        .map_err(|e| format!("PLATFORM_DAVE_PROMOTION_FILE {}: {e}", path.display()))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("PLATFORM_DAVE_PROMOTION_FILE {}: {e}", path.display()))?;
    if v["format"] != FORMAT {
        return Err(format!(
            "PLATFORM_DAVE_PROMOTION_FILE is not a {FORMAT} record"
        ));
    }
    let prior = &v["prior"];
    if prior != &engine_json(configured) {
        return Err(format!(
            "the promotion record replaces {prior}, not the configured engine {}: a rollback target must be the configured engine",
            engine_json(configured)
        ));
    }
    let candidate = Candidate::from_json(&v["candidate"])?;
    let report = v["report"].clone();
    if report["evaluation_digest"] != v["evaluation_digest"] {
        return Err("the promotion record's report is not the one it was judged on".into());
    }
    let refusals = judge(&report, &candidate);
    if !refusals.is_empty() {
        return Err(format!(
            "the promotion record does not pass its gates, so the configured engine stays: {}",
            join(&refusals)
        ));
    }
    let rights = v["rights"].clone();
    let tuned = !candidate.tuning.is_null();
    let verified = rights["verification"] == "granted_unwithdrawn_at_admission_and_training"
        && rights["model_id"] == candidate.tuning["platform_model"]["model_id"];
    if tuned && !verified {
        return Err("the promoted engine is tuned, and the record holds no rights check of its Platform model".into());
    }
    Ok(Record {
        prior: configured.clone(),
        candidate,
        report,
        rights,
    })
}

fn join(r: &[Refusal]) -> String {
    r.iter()
        .map(|r| r.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

const USAGE: &str =
    "usage: superfield-platform engine-promote --report FILE --manifest FILE --index-sha256 HEX \
--provider NAME --base-url URL --model ID [--api-key-file FILE] --out FILE";

/// `superfield-platform engine-promote`. The prior engine is the one `PLATFORM_DAVE_*` configures. A tuned
/// engine needs `MELT_DB_*` for its rights check. Exits non-zero, writing nothing, on any refusal.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mut flags = std::collections::BTreeMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let Some(name) = a.strip_prefix("--") else {
            return Err(format!("{USAGE}\nunexpected argument {a}"));
        };
        let value = it
            .next()
            .ok_or_else(|| format!("{USAGE}\n--{name} needs a value"))?;
        flags.insert(name.to_string(), value.clone());
    }
    let need = |k: &str| {
        flags
            .get(k)
            .cloned()
            .ok_or_else(|| format!("{USAGE}\n--{k} is required"))
    };
    let read = |k: &str| -> Result<Value, String> {
        let p = need(k)?;
        let text = std::fs::read_to_string(&p).map_err(|e| format!("--{k} {p}: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("--{k} {p}: {e}"))
    };
    let prior = EngineConfig::from_env()?.ok_or(
        "the prior engine must be configured explicitly in PLATFORM_DAVE_*: a promotion needs an engine to roll back to",
    )?;
    let report = read("report")?;
    let manifest = read("manifest")?;
    if manifest["format"] != MANIFEST_FORMAT {
        return Err(format!("--manifest is not a {MANIFEST_FORMAT} manifest"));
    }
    let blueprint_engine = manifest["engine"]
        .as_str()
        .ok_or("--manifest names no engine")?
        .to_string();
    let index_sha256 = need("index-sha256")?.to_ascii_lowercase();
    let engine = EngineConfig {
        provider: need("provider")?,
        base_url: need("base-url")?,
        model: need("model")?,
        api_key_file: flags.get("api-key-file").cloned(),
    }
    .checked("the candidate engine's")?;
    if engine == prior {
        return Err("the candidate is the configured engine already".into());
    }
    let judged = report["models"]
        .as_array()
        .and_then(|ms| ms.iter().find(|m| m["id"] == ENGINE_MODEL_ID))
        .and_then(|m| m["revision"].as_str())
        .unwrap_or("")
        .to_string();
    let candidate = Candidate {
        engine,
        model_version: model_version(&blueprint_engine, model_upstream(&judged), &index_sha256),
        blueprint_engine,
        index_sha256,
        tuning: manifest["tuning"].clone(),
    };
    let out = need("out")?;
    let mut refusals = judge(&report, &candidate);
    let rights = if candidate.tuning.is_null() {
        json!({ "tuning": "none", "datasets": [] })
    } else {
        let opts = crate::registry::options_from_env()
            .ok_or("a tuned engine's rights check needs MELT_DB_*")?;
        let mut c = Connection::connect(&opts).map_err(|e| format!("connect: {e:?}"))?;
        match tuning_rights(&mut c, &candidate.tuning) {
            Ok(r) => r,
            Err(r) => {
                refusals.extend(r);
                Value::Null
            }
        }
    };
    if !refusals.is_empty() {
        return Err(format!(
            "promotion refused; the configured engine {} stays active: {}",
            prior.model,
            join(&refusals)
        ));
    }
    let record = Record {
        prior,
        candidate,
        report,
        rights,
    };
    std::fs::write(&out, format!("{:#}\n", record.to_json()))
        .map_err(|e| format!("--out {out}: {e}"))?;
    println!(
        "promoted {} over {}: set PLATFORM_DAVE_PROMOTION_FILE={out} and restart; unset it and restart to roll back",
        record.candidate.model_version, record.prior.model
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn candidate() -> Candidate {
        Candidate {
            engine: EngineConfig {
                provider: "blueprint".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "blueprint-agent-v0".into(),
                api_key_file: None,
            },
            blueprint_engine: "blueprint-agent-v0".into(),
            index_sha256: INDEX.into(),
            model_version: model_version("blueprint-agent-v0", "up-1", INDEX),
            tuning: Value::Null,
        }
    }

    /// A report in the harness's shape where every gate passes. No real model passes today: this exercises the
    /// judge, not a measurement.
    pub fn passing_report(version: &str) -> Value {
        let pass = |metric: Option<&str>| {
            let mut g = json!({ "outcome": "pass", "reason": "test" });
            if let Some(m) = metric {
                g["observed"] = json!({ "metric": m });
            }
            g
        };
        json!({
            "format": REPORT_FORMAT,
            "evaluation_digest": "a".repeat(64),
            "inputs": {
                "thresholds": { "sha256": FROZEN_THRESHOLDS_SHA256, "refusals": [] },
                "index_scope": "per-source",
            },
            "models": [{ "id": ENGINE_MODEL_ID, "revision": version }],
            "gates": { ENGINE_MODEL_ID: {
                "integrity": { "outcome": "pass", "observed": { "refusals": [], "cross_source_context": [] }, "reason": "test" },
                "held_out_coverage": pass(None),
                "quality": pass(Some("outcome_correct")),
                "false_allow": pass(None),
                "missing_facts": pass(None),
                "calibration": { "outcome": "not_applicable", "reason": "no probability" },
                "agent_compatibility": pass(None),
            }},
            "operations": { ENGINE_MODEL_ID: { "latency": pass(None), "cost": pass(None) } },
            "promotion": { ENGINE_MODEL_ID: { "promoted": true, "blocking": [] } },
        })
    }

    fn codes(r: &[Refusal]) -> Vec<&str> {
        r.iter().map(|r| r.code.as_str()).collect()
    }

    #[test]
    fn a_report_passing_every_gate_promotes() {
        let c = candidate();
        assert_eq!(judge(&passing_report(&c.model_version), &c), vec![]);
    }

    #[test]
    fn insufficient_unsupported_failed_or_missing_gates_refuse_promotion() {
        let c = candidate();
        for (gate, outcome) in [
            ("held_out_coverage", "insufficient_data"),
            ("quality", "fail"),
            ("agent_compatibility", "unsupported"),
            ("integrity", "refused"),
            ("false_allow", "not_applicable"),
        ] {
            let mut r = passing_report(&c.model_version);
            r["gates"][ENGINE_MODEL_ID][gate]["outcome"] = outcome.into();
            let refused = judge(&r, &c);
            assert!(!refused.is_empty(), "{gate} {outcome} promoted");
            assert!(
                refused.iter().any(|x| x.detail.starts_with(gate)),
                "{refused:?}"
            );
        }
        let mut r = passing_report(&c.model_version);
        r["operations"][ENGINE_MODEL_ID]["cost"]["outcome"] = "unsupported".into();
        assert_eq!(codes(&judge(&r, &c)), ["unsupported"]);
        let mut r = passing_report(&c.model_version);
        r["gates"][ENGINE_MODEL_ID]
            .as_object_mut()
            .unwrap()
            .remove("missing_facts");
        assert_eq!(codes(&judge(&r, &c)), ["insufficient_data"]);
        // No generator ran: nothing judged the engine.
        let mut r = passing_report(&c.model_version);
        r["models"] = json!([]);
        assert!(codes(&judge(&r, &c)).contains(&"insufficient_data"));
    }

    #[test]
    fn defeat_citation_resolution_in_place_of_correctness_refuses() {
        let c = candidate();
        let mut r = passing_report(&c.model_version);
        r["gates"][ENGINE_MODEL_ID]["quality"]["observed"]["metric"] = "citation_support".into();
        assert_eq!(codes(&judge(&r, &c)), ["citation_is_not_correctness"]);
    }

    #[test]
    fn defeat_a_tenant_context_leak_refuses() {
        let c = candidate();
        let mut r = passing_report(&c.model_version);
        r["gates"][ENGINE_MODEL_ID]["integrity"]["observed"]["cross_source_context"] =
            json!(["ci-1: WEB-001 from web-src"]);
        assert_eq!(codes(&judge(&r, &c)), ["cross_source_context"]);
        let mut r = passing_report(&c.model_version);
        r["inputs"]["index_scope"] = "pooled".into();
        assert_eq!(codes(&judge(&r, &c)), ["cross_source_context"]);
    }

    #[test]
    fn unfrozen_thresholds_an_unpinned_engine_or_a_disagreeing_report_refuse() {
        let c = candidate();
        let mut r = passing_report(&c.model_version);
        r["inputs"]["thresholds"]["sha256"] = "b".repeat(64).into();
        assert_eq!(codes(&judge(&r, &c)), ["thresholds_not_frozen"]);
        let r = passing_report(&model_version(
            "blueprint-agent-v0",
            "up-1",
            &"c".repeat(64),
        ));
        assert_eq!(codes(&judge(&r, &c)), ["engine_not_pinned"]);
        let mut other = c.clone();
        other.index_sha256 = "d".repeat(64);
        assert!(
            codes(&judge(&passing_report(&c.model_version), &other)).contains(&"engine_not_pinned")
        );
        let mut r = passing_report(&c.model_version);
        r["promotion"][ENGINE_MODEL_ID]["promoted"] = false.into();
        assert_eq!(codes(&judge(&r, &c)), ["report_inconsistent"]);
    }

    #[test]
    fn the_frozen_digest_is_the_one_the_research_program_pins() {
        let doc = std::fs::read_to_string(
            Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .join("../blueprint/docs/research-program.md"),
        )
        .unwrap();
        assert!(
            doc.contains(&format!(
                "Frozen thresholds digest: `sha256:{FROZEN_THRESHOLDS_SHA256}`"
            )),
            "the research program pins another digest"
        );
        let file = std::fs::read(
            Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .join("../blueprint/evaluation/thresholds.json"),
        )
        .unwrap();
        use sha2::Digest as _;
        assert_eq!(
            hex::encode(sha2::Sha256::digest(&file)),
            FROZEN_THRESHOLDS_SHA256
        );
    }

    #[test]
    fn a_record_must_replace_the_configured_engine_and_pass_again_at_start() {
        let dir = std::env::temp_dir().join(format!("promotion-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("promotion.json");
        let prior = EngineConfig {
            provider: "fake".into(),
            base_url: "http://127.0.0.1:8/v1".into(),
            model: "m-1".into(),
            api_key_file: None,
        };
        let c = candidate();
        let record = Record {
            prior: prior.clone(),
            candidate: c.clone(),
            report: passing_report(&c.model_version),
            rights: json!({ "tuning": "none" }),
        };
        std::fs::write(&path, record.to_json().to_string()).unwrap();
        let loaded = load(&path, &prior).unwrap();
        assert_eq!(loaded.candidate, c);
        assert_eq!(loaded.candidate.fingerprint(), "bp_0123456789abcdef");

        // Another configured engine is not the record's rollback target.
        let mut other = prior.clone();
        other.model = "m-2".into();
        assert!(load(&path, &other).unwrap_err().contains("rollback target"));

        // A record edited to a failed gate refuses to start.
        let mut v = record.to_json();
        v["report"]["gates"][ENGINE_MODEL_ID]["quality"]["outcome"] = "fail".into();
        std::fs::write(&path, v.to_string()).unwrap();
        assert!(load(&path, &prior).unwrap_err().contains("quality: fail"));

        // A tuned engine needs the rights check of its model.
        let mut v = record.to_json();
        v["candidate"]["tuning"] = json!({ "platform_model": { "model_id": "x" } });
        std::fs::write(&path, v.to_string()).unwrap();
        assert!(load(&path, &prior).unwrap_err().contains("rights check"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_promoted_engine_answer_needs_the_pinned_fingerprint() {
        let doc = json!({ "system_fingerprint": "bp_0123456789abcdef" });
        assert!(crate::dave::check_fingerprint(&doc, Some("bp_0123456789abcdef")).is_ok());
        assert!(crate::dave::check_fingerprint(&doc, Some("bp_ffffffffffffffff")).is_err());
        assert!(crate::dave::check_fingerprint(&json!({}), Some("bp_0123456789abcdef")).is_err());
        assert!(crate::dave::check_fingerprint(&json!({}), None).is_ok());
    }
}
