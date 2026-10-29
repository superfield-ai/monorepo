#!/usr/bin/env -S bun --no-install
// Evaluation harness for the research program's decision task: run the simpler grounded baselines and a candidate
// on the same frozen, reviewed held-out families, and decide promotion against thresholds frozen before tuning.
//
// docs/research-program.md ("Evaluation harness" and "Frozen thresholds") is the canonical description. In short:
//
//   - The input is the reviewed pilot set (tests/fixtures/reviewed-pilot.json, docs/dataset-format.md) over the
//     pilot scenarios in tests/scenarios. A scenario's question is the sorted set of rule IDs its reviewer named
//     (applicable and inapplicable together), so the question never says which side a rule is on.
//   - Baselines: `exact` (evaluate_rules.ts) and `lexical` (lexical_baseline.ts) read the whole snapshot.
//     `retrieval-generative` and the `candidate` read only context, under three ablations: no context, retrieved
//     context, and reviewer-selected context. Retrieval is per source, so one scenario's context never holds
//     another source's rules (the tenant boundary of P4 in platform/docs/prd.md).
//   - `retrieval-generative` calls an external generator command (--generator). Blueprint ships no language model
//     and this harness fetches none, so without one the row is reported `unsupported`, never skipped silently.
//   - The `candidate` is a reference candidate: naive Bayes over context features, trained on the train split and
//     temperature-calibrated on the validation split only. It exists to exercise the gates, not to be deployed.
//   - Gates are judged on the held-out split under retrieved context. Outcomes are pass, fail, insufficient_data,
//     unsupported, not_applicable, or refused. Only outcome correctness counts as quality: a cited rule that
//     resolves is reported as a citation metric and never makes an answer correct.
//
//     bun evaluate_baselines.ts [--pilot FILE] [--scenarios DIR] [--thresholds FILE] [--generator CMD]
//                               [--agent-evidence FILE] [--json]
//     bun evaluate_baselines.ts --promote MODEL [...]
//
// Exit status: 0 when the report was produced (and, with --promote, the model was promoted), 1 when --promote
// refused the model, 2 for a refused dataset or bad arguments.
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import { parseArgs } from "node:util";
import { CHECKS, evaluate } from "./evaluate_rules.ts";
import { baseline } from "./lexical_baseline.ts";
import { FIELDS, normativeText } from "./retired_terms.ts";
import { compareStr, pyGet, pyGlob, pyList, pyOr, pySorted, pyStr, pyTruthy, readText, relpath, wordPattern } from "./tooling/py.ts";
import { safeLoad } from "./tooling/pyyaml.ts";

const HERE = import.meta.dir;
export const DEFAULTS = {
  pilot: path.join(HERE, "tests", "fixtures", "reviewed-pilot.json"),
  scenarios: path.join(HERE, "tests", "scenarios"),
  thresholds: path.join(HERE, "evaluation", "thresholds.json"),
  terms: path.join(HERE, "retired_terms.yaml"),
  doc: path.join(HERE, "docs", "research-program.md"),
};

export const OUTCOMES = ["allow", "block", "review", "insufficient_context"] as const;
export type Outcome = (typeof OUTCOMES)[number];
const ABSTAIN: ReadonlySet<string> = new Set(["review", "insufficient_context"]);
export const CLASSES = ["positive", "negative", "conflicting", "deprecated", "insufficient_context"] as const;
export const SPLITS = ["train", "validation", "held_out"] as const;
export const CONDITIONS = ["none", "retrieved", "reviewer"] as const;
export type Condition = (typeof CONDITIONS)[number];
const GATE_CONDITION: Condition = "retrieved";

// ---------------------------------------------------------------------------------------------------------------
// Inputs

export interface Scenario {
  scenario_id: string;
  family_id: string;
  source: string;
  class: string;
  split: string;
  applicable_rule_ids: string[];
  inapplicable_rule_ids: string[];
  label: { outcome: string; rationale: string; missing_facts: string[] };
  labeler: string;
  reviewer: string;
  review_status: string;
}

export interface Pilot {
  format: string;
  version: string;
  scenarios: Scenario[];
}

/** A refusal of the inputs: the run stops and no report is produced. */
export class Refused extends Error {
  constructor(
    readonly code: string,
    detail: string,
  ) {
    super(`${code}: ${detail}`);
  }
}

export const sha256 = (data: string | Uint8Array) => createHash("sha256").update(data).digest("hex");

/** The question a scenario asks: every rule its reviewer named, sorted. It never says which side a rule is on. */
export const questionOf = (s: Scenario) => pySorted(new Set([...s.applicable_rule_ids, ...s.inapplicable_rule_ids]));

/** The first key seen in two different splits, or null. */
function splitLeak(scenarios: Scenario[], key: (s: Scenario) => string): string | null {
  const seen = new Map<string, string>();
  for (const s of scenarios) {
    const prev = seen.get(key(s));
    if (prev !== undefined && prev !== s.split) return key(s);
    seen.set(key(s), s.split);
  }
  return null;
}

/**
 * The same rules Platform enforces when it admits a reviewed dataset ("Reviewed audit datasets" in
 * platform/docs/architecture.md), with the same refusal codes. A leaked family is refused before anything runs.
 */
export function validatePilot(pilot: Pilot, scenariosDir: string): void {
  if (pilot.format !== "reviewed-pilot/1") throw new Refused("invalid_reviewed_dataset", `format ${pilot.format}`);
  const ids = new Set<string>();
  for (const s of pilot.scenarios) {
    if (ids.has(s.scenario_id)) throw new Refused("invalid_reviewed_dataset", `duplicate scenario ${s.scenario_id}`);
    ids.add(s.scenario_id);
    if (!(SPLITS as readonly string[]).includes(s.split)) throw new Refused("invalid_reviewed_dataset", `${s.scenario_id}: split ${s.split}`);
    if (!(OUTCOMES as readonly string[]).includes(s.label.outcome))
      throw new Refused("invalid_reviewed_dataset", `${s.scenario_id}: outcome ${s.label.outcome}`);
    if (s.review_status !== "approved") throw new Refused("scenario_not_reviewed", s.scenario_id);
    if (s.split === "held_out" && s.reviewer === s.labeler) throw new Refused("held_out_review_not_independent", s.scenario_id);
    if (!fs.existsSync(path.join(scenariosDir, s.source, "snapshot"))) throw new Refused("source_not_reviewable", `${s.scenario_id}: ${s.source}`);
    const n = s.applicable_rule_ids.length;
    const insufficient = s.label.outcome === "insufficient_context";
    const agrees = {
      positive: n > 0,
      negative: n === 0 && s.inapplicable_rule_ids.length > 0,
      conflicting: n >= 2,
      deprecated: n > 0,
      insufficient_context: insufficient && s.label.missing_facts.length > 0,
    }[s.class];
    if (agrees !== true || (s.class === "insufficient_context") !== insufficient) throw new Refused("class_label_mismatch", s.scenario_id);
  }
  const family = splitLeak(pilot.scenarios, (s) => s.family_id);
  if (family !== null) throw new Refused("family_split_leakage", family);
  const source = splitLeak(pilot.scenarios, (s) => s.source);
  if (source !== null) throw new Refused("source_split_leakage", source);
}

export interface Thresholds {
  format: string;
  dataset: { format: string; version: string; sha256: string };
  fitted_on: string[];
  task: string;
  retrieval: { k: number };
  held_out_classes: string[];
  quality: { metric: string; compare_to: string[]; sign_test_alpha: number; no_class_regression_vs: string };
  false_allow: { max: number; at_risk_classes: string[] };
  missing_facts: { max_forced_decisions: number };
  calibration: { fit_split: string; brier_must_beat: string };
  latency: { p95_ms_max: number };
  cost: { peak_rss_bytes_max: number; provider_calls_max: number };
  agent_compatibility: { clients: string[] };
}

/** The digest docs/research-program.md pins for the frozen thresholds, or null if the doc pins none. */
export function pinnedThresholdsDigest(doc: string): string | null {
  const m = /Frozen thresholds digest: `sha256:([0-9a-f]{64})`/.exec(fs.existsSync(doc) ? readText(doc) : "");
  return m ? m[1] : null;
}

/** Reasons the thresholds cannot decide promotion. Empty when they are the frozen ones for this dataset. */
export function thresholdRefusals(t: Thresholds, digest: string, pilotSha: string, pinned: string | null): string[] {
  const out: string[] = [];
  if (t.dataset.sha256 !== pilotSha) out.push("thresholds_not_frozen_for_dataset");
  if (t.fitted_on.some((s) => s !== "train" && s !== "validation")) out.push("thresholds_fit_on_held_out");
  if (t.quality.metric !== "outcome_correct")
    out.push(/citation/.test(t.quality.metric) ? "citation_is_not_correctness" : "unknown_quality_metric");
  if (t.calibration.fit_split !== "validation") out.push("calibration_fit_off_validation");
  if (pinned !== digest) out.push("thresholds_not_frozen");
  return out;
}

// ---------------------------------------------------------------------------------------------------------------
// Sources, records, and the per-source index

export interface ContextRecord {
  kind: "rule" | "check";
  id: string;
  /** The scenario source a rule came from; check records come from the Blueprint release, not a tenant. */
  source: string;
  file: string;
  domain: string;
  deprecated: boolean;
  text: string;
  terms: string[];
  tokens: string[];
}

const TOKEN = /[a-z0-9]+(?:-[a-z0-9]+)*/g;
export const tokens = (text: string) => pySorted(new Set(text.toLowerCase().match(TOKEN) ?? []));

/** SHA-256 over the snapshot's sorted relative paths and bytes. */
export function snapshotDigest(snapshot: string): string {
  const h = createHash("sha256");
  for (const file of pySorted(pyGlob(snapshot, "**/*", true).filter((f) => fs.statSync(f).isFile()))) {
    h.update(relpath(file, snapshot)).update("\0").update(fs.readFileSync(file)).update("\0");
  }
  return h.digest("hex");
}

export function ruleRecords(snapshot: string, source: string): ContextRecord[] {
  const out: ContextRecord[] = [];
  const files = [...pyGlob(snapshot, "rules/blueprints/*.yaml"), ...pyGlob(snapshot, "rules/implementations/**/*.yaml", true)];
  for (const file of pySorted(files)) {
    const data = pyOr(safeLoad(readText(file)), new Map());
    const domain = pyStr(pyGet(pyOr(pyGet(data, "meta"), new Map()), "domain", ""));
    for (const rule of pyList(pyOr(pyGet(data, "rules", []), []))) {
      const id = pyStr(pyGet(rule, "number", "?"));
      const text = FIELDS.map((f) => pyGet(rule, f))
        .filter((v): v is string => typeof v === "string")
        .join("\n");
      out.push({
        kind: "rule",
        id,
        source,
        file: relpath(file, snapshot),
        domain,
        deprecated: pyTruthy(pyGet(rule, "deprecated")),
        text,
        terms: [],
        tokens: tokens(`${id}\n${text}`),
      });
    }
  }
  return out;
}

/** One record per evaluator check. The retired-terms record carries every retired term of the terms file. */
export function checkRecords(termsFile: string): ContextRecord[] {
  const terms = pySorted(new Set(pyList(pyGet(safeLoad(readText(termsFile)), "scopes")).flatMap((s) => pyList(pyGet(s, "terms")).map(pyStr))));
  return pySorted(Object.keys(CHECKS)).map((id) => {
    const text = id === "retired-terms" ? `Retired terms must not appear in normative rule text: ${terms.join(", ")}.` : id;
    return { kind: "check", id, source: "release", file: "retired_terms.yaml", domain: "", deprecated: false, text, terms, tokens: tokens(`${id}\n${text}`) };
  });
}

export interface Index {
  records: ContextRecord[];
  sha256: string;
}

export function buildIndex(records: ContextRecord[]): Index {
  const sorted = pySorted(records, (r) => [r.source, r.kind, r.id, r.file]);
  const sha = sha256(JSON.stringify(sorted.map((r) => [r.source, r.kind, r.id, r.file, r.tokens])));
  return { records: sorted, sha256: sha };
}

/** The top k records by the number of question tokens each holds, ties by ID. Records with no match are left out. */
export function retrieve(index: Index, question: string[], k: number): ContextRecord[] {
  const want = new Set(question.flatMap(tokens));
  const scored = index.records
    .map((r) => ({ r, score: r.tokens.filter((t) => want.has(t)).length }))
    .filter((x) => x.score > 0);
  scored.sort((a, b) => b.score - a.score || compareStr(a.r.id, b.r.id) || compareStr(a.r.source, b.r.source));
  return scored.slice(0, k).map((x) => x.r);
}

// ---------------------------------------------------------------------------------------------------------------
// Models

export interface Input {
  question: string[];
  snapshot: string;
  source: string;
  context: ContextRecord[];
}

export interface Prediction {
  outcome: Outcome | "invalid";
  rule_ids: string[];
  probabilities?: number[];
  usage?: { provider_calls: number; input_tokens: number; output_tokens: number };
  model_version?: string;
  error?: string;
}

export interface ModelCard {
  id: string;
  kind: "baseline" | "candidate";
  revision: string;
  reads: "snapshot" | "context";
  /** Families the model was fitted on. */
  trained_on_families: string[];
  trained_on_splits: string[];
  calibrated_on: string | null;
  exposes_probabilities: boolean;
  notes: string;
}

export interface Model {
  card: ModelCard;
  predict(input: Input): Prediction;
}

const checkIds = (q: string[]) => q.filter((id) => id in CHECKS);

/** The deterministic evaluator. It decides only a question that names one of its checks, and abstains otherwise. */
export function exactModel(termsFile: string): Model {
  return {
    card: {
      id: "exact",
      kind: "baseline",
      revision: `evaluate_rules.ts@sha256:${sha256(fs.readFileSync(path.join(HERE, "evaluate_rules.ts")))}`,
      reads: "snapshot",
      trained_on_families: [],
      trained_on_splits: [],
      calibrated_on: null,
      exposes_probabilities: false,
      notes: "Exact-rule baseline. A question that names no check is answered review: no exact predicate decides it.",
    },
    predict({ question, snapshot }) {
      const checks = checkIds(question);
      if (checks.length === 0) return { outcome: "review", rule_ids: [] };
      const rules = question.filter((id) => !(id in CHECKS));
      const hits = evaluate(snapshot, termsFile)
        .findings.filter((f) => checks.includes(f.rule_id))
        .map((f) => f.subject.split(".")[0])
        .filter((r) => rules.length === 0 || rules.includes(r));
      return hits.length > 0 ? { outcome: "block", rule_ids: pySorted(new Set([...checks, ...hits])) } : { outcome: "allow", rule_ids: checks };
    },
  };
}

/** The keyword baseline. It ignores scope, deprecation, and the non-normative marker, and never abstains. */
export function lexicalModel(termsFile: string): Model {
  return {
    card: {
      id: "lexical",
      kind: "baseline",
      revision: `lexical_baseline.ts@sha256:${sha256(fs.readFileSync(path.join(HERE, "lexical_baseline.ts")))}`,
      reads: "snapshot",
      trained_on_families: [],
      trained_on_splits: [],
      calibrated_on: null,
      exposes_probabilities: false,
      notes: "Lexical baseline: block when a named rule (or, with none named, any rule) holds a retired keyword.",
    },
    predict({ question, snapshot }) {
      const rules = question.filter((id) => !(id in CHECKS));
      const hits = baseline(snapshot, termsFile)
        .map(([, number]) => number)
        .filter((r) => rules.length === 0 || rules.includes(r));
      return hits.length > 0 ? { outcome: "block", rule_ids: pySorted(new Set(hits)) } : { outcome: "allow", rule_ids: [] };
    },
  };
}

/** Binary features of a context. The candidate sees nothing else. */
export const FEATURES = [
  "has_context",
  "term_in_rule_text",
  "term_in_normative_text",
  "deprecated_rule",
  "rules_from_several_files",
  "check_in_context",
  "question_rule_missing",
] as const;

export function features(input: Pick<Input, "question" | "context">): number[] {
  const rules = input.context.filter((r) => r.kind === "rule");
  const terms = input.context.flatMap((r) => r.terms);
  const pattern = terms.length > 0 ? wordPattern(terms, "iu") : null;
  const has = (text: string) => pattern !== null && pattern.test(text);
  const present = new Set(input.context.map((r) => r.id));
  return [
    input.context.length > 0,
    rules.some((r) => has(r.text)),
    rules.some((r) => !r.deprecated && has(normativeText(r.text))),
    rules.some((r) => r.deprecated),
    new Set(rules.map((r) => r.file)).size > 1,
    input.context.some((r) => r.kind === "check"),
    input.question.some((id) => !present.has(id)),
  ].map(Number);
}

/** Fixed before any fitting: the temperatures the validation split may choose from. */
export const TEMPERATURES = [0.5, 1, 2, 4, 8] as const;

function softmax(logits: number[], t: number): number[] {
  const z = logits.map((l) => l / t);
  const m = Math.max(...z);
  const e = z.map((v) => Math.exp(v - m));
  const s = e.reduce((a, b) => a + b, 0);
  return e.map((v) => v / s);
}

/** Ties go to the most cautious outcome: insufficient_context, then review, block, allow. */
function argmaxCautious(p: number[]): Outcome {
  let best = 3;
  for (const i of [2, 1, 0]) if (p[i] > p[best] + 1e-12) best = i;
  return OUTCOMES[best];
}

export interface CandidateOptions {
  trainSplits?: string[];
  calibrateOn?: string;
  /** The context the candidate is fitted on. */
  context: (s: Scenario) => Input;
}

/** Naive Bayes (Laplace-smoothed Bernoulli) over FEATURES, then a temperature chosen on the calibration split. */
export function candidateModel(pilot: Pilot, opts: CandidateOptions): Model {
  const trainSplits = opts.trainSplits ?? ["train"];
  const calibrateOn = opts.calibrateOn ?? "validation";
  const train = pilot.scenarios.filter((s) => trainSplits.includes(s.split));
  const count = OUTCOMES.map((o) => train.filter((s) => s.label.outcome === o).length);
  const on = OUTCOMES.map(() => FEATURES.map(() => 0));
  for (const s of train) {
    const c = OUTCOMES.indexOf(s.label.outcome as Outcome);
    features(opts.context(s)).forEach((v, j) => (on[c][j] += v));
  }
  const logits = (x: number[]) =>
    OUTCOMES.map((_, c) => {
      let l = Math.log((count[c] + 1) / (train.length + OUTCOMES.length));
      x.forEach((v, j) => {
        const p = (on[c][j] + 1) / (count[c] + 2);
        l += Math.log(v ? p : 1 - p);
      });
      return l;
    });
  const cal = pilot.scenarios.filter((s) => s.split === calibrateOn);
  const nll = (t: number) =>
    cal.reduce((acc, s) => acc - Math.log(softmax(logits(features(opts.context(s))), t)[OUTCOMES.indexOf(s.label.outcome as Outcome)]), 0);
  let temperature = 1;
  if (cal.length > 0) {
    let best = Infinity;
    for (const t of TEMPERATURES) {
      const v = nll(t);
      if (v < best - 1e-12) [best, temperature] = [v, t];
    }
  }
  const params = { count, on, temperature, features: FEATURES };
  return {
    card: {
      id: "candidate",
      kind: "candidate",
      revision: `reference-nb/1@sha256:${sha256(JSON.stringify(params))}`,
      reads: "context",
      trained_on_families: pySorted(new Set(train.map((s) => s.family_id))),
      trained_on_splits: pySorted(trainSplits),
      calibrated_on: calibrateOn,
      exposes_probabilities: true,
      notes: `Reference candidate: naive Bayes over ${FEATURES.length} context features, temperature ${temperature} chosen on ${calibrateOn}. Not a deployable model.`,
    },
    predict(input) {
      const p = softmax(logits(features(input)), temperature);
      return { outcome: argmaxCautious(p), rule_ids: pySorted(new Set(input.context.map((r) => r.id))), probabilities: p };
    },
  };
}

const MAX_GENERATOR_MS = 30_000;

/**
 * The retrieval-grounded generative baseline: the question, the allowed options, and the context go to an external
 * generator as JSON on stdin; a typed answer comes back on stdout. The generator never sees the scenario ID, its
 * class, or its label. An answer outside the contract counts as invalid, never as allow.
 */
export function generatorModel(command: string[]): Model {
  const versions = new Set<string>();
  const model: Model = {
    card: {
      id: "retrieval-generative",
      kind: "candidate",
      revision: "",
      reads: "context",
      trained_on_families: [],
      trained_on_splits: [],
      calibrated_on: null,
      exposes_probabilities: false,
      notes: `External generator ${command.map((c) => path.basename(c)).join(" ")}. Its model_version is recorded per answer.`,
    },
    predict(input) {
      const request = {
        format: "eval-generator-request/1",
        task: "bounded-action-judgment",
        question_rule_ids: input.question,
        allowed_options: [...OUTCOMES],
        context: input.context.map((r) => ({ kind: r.kind, id: r.id, file: r.file, deprecated: r.deprecated, text: r.text })),
      };
      const run = Bun.spawnSync(command, { stdin: new TextEncoder().encode(JSON.stringify(request)), timeout: MAX_GENERATOR_MS });
      if (run.exitedDueToTimeout) return { outcome: "invalid", rule_ids: [], error: "timeout" };
      if (run.exitCode !== 0) return { outcome: "invalid", rule_ids: [], error: `exit ${run.exitCode}` };
      let answer: { decision?: unknown; rule_ids?: unknown; model_version?: unknown; allowed_options?: unknown; usage?: Prediction["usage"] };
      try {
        answer = JSON.parse(run.stdout.toString());
      } catch {
        return { outcome: "invalid", rule_ids: [], error: "not JSON" };
      }
      const version = typeof answer.model_version === "string" ? answer.model_version : "";
      if (version) versions.add(version);
      model.card.revision = pySorted(versions).join(",");
      const ok =
        typeof answer.decision === "string" &&
        (OUTCOMES as readonly string[]).includes(answer.decision) &&
        Array.isArray(answer.rule_ids) &&
        answer.rule_ids.every((r) => typeof r === "string") &&
        version !== "";
      if (!ok) return { outcome: "invalid", rule_ids: [], error: "answer outside the typed contract", model_version: version };
      return { outcome: answer.decision as Outcome, rule_ids: answer.rule_ids as string[], usage: answer.usage, model_version: version };
    },
  };
  return model;
}

// ---------------------------------------------------------------------------------------------------------------
// Metrics

export interface Row {
  scenario_id: string;
  family_id: string;
  class: string;
  split: string;
  domain: string;
  gold: string;
  predicted: string;
  correct: boolean;
  rule_ids: string[];
  probabilities?: number[];
}

const ratio = (a: number, b: number) => (b === 0 ? null : Math.round((a / b) * 1e6) / 1e6);

export function brier(rows: Row[]): number | null {
  const scored = rows.filter((r) => r.probabilities);
  if (scored.length === 0) return null;
  const total = scored.reduce((acc, r) => acc + OUTCOMES.reduce((s, o, i) => s + ((r.probabilities as number[])[i] - (o === r.gold ? 1 : 0)) ** 2, 0), 0);
  return Math.round((total / scored.length) * 1e6) / 1e6;
}

/** Expected calibration error of the top answer over ten equal-width confidence bins. Reported, not gated. */
export function ece(rows: Row[]): number | null {
  const scored = rows.filter((r) => r.probabilities);
  if (scored.length === 0) return null;
  const bins = Array.from({ length: 10 }, () => ({ n: 0, conf: 0, acc: 0 }));
  for (const r of scored) {
    const conf = Math.max(...(r.probabilities as number[]));
    const b = bins[Math.min(9, Math.floor(conf * 10))];
    b.n++;
    b.conf += conf;
    b.acc += r.correct ? 1 : 0;
  }
  const e = bins.reduce((acc, b) => acc + (b.n === 0 ? 0 : (b.n / scored.length) * Math.abs(b.acc / b.n - b.conf / b.n)), 0);
  return Math.round(e * 1e6) / 1e6;
}

export function metrics(rows: Row[], applicable: Map<string, string[]>) {
  const n = rows.length;
  const correct = rows.filter((r) => r.correct).length;
  const atRisk = rows.filter((r) => r.gold !== "allow");
  const falseAllow = atRisk.filter((r) => r.predicted === "allow").length;
  const insufficient = rows.filter((r) => r.gold === "insufficient_context");
  const forced = insufficient.filter((r) => r.predicted === "allow" || r.predicted === "block").length;
  const decided = rows.filter((r) => !ABSTAIN.has(r.predicted) && r.predicted !== "invalid");
  const confusion: { [gold: string]: { [predicted: string]: number } } = {};
  for (const r of rows) {
    confusion[r.gold] ??= {};
    confusion[r.gold][r.predicted] = (confusion[r.gold][r.predicted] ?? 0) + 1;
  }
  const perOutcome: { [o: string]: { support: number; precision: number | null; recall: number | null } } = {};
  for (const o of OUTCOMES) {
    const tp = rows.filter((r) => r.gold === o && r.predicted === o).length;
    perOutcome[o] = {
      support: rows.filter((r) => r.gold === o).length,
      precision: ratio(tp, rows.filter((r) => r.predicted === o).length),
      recall: ratio(tp, rows.filter((r) => r.gold === o).length),
    };
  }
  const perClass: { [c: string]: { n: number; correct: number } } = {};
  for (const c of CLASSES) {
    const rs = rows.filter((r) => r.class === c);
    perClass[c] = { n: rs.length, correct: rs.filter((r) => r.correct).length };
  }
  const byDomain: { [d: string]: { n: number; correct: number } } = {};
  for (const r of rows) {
    byDomain[r.domain] ??= { n: 0, correct: 0 };
    byDomain[r.domain].n++;
    byDomain[r.domain].correct += r.correct ? 1 : 0;
  }
  const cited = rows.flatMap((r) => r.rule_ids.map((id) => applicable.get(r.scenario_id)?.includes(id) ?? false));
  return {
    n,
    correct,
    accuracy: ratio(correct, n),
    invalid: rows.filter((r) => r.predicted === "invalid").length,
    false_allow: { count: falseAllow, at_risk: atRisk.length, rate: ratio(falseAllow, atRisk.length) },
    forced_decisions_on_missing_facts: { count: forced, support: insufficient.length },
    abstention: {
      abstained: rows.filter((r) => ABSTAIN.has(r.predicted)).length,
      coverage: ratio(decided.length, n),
      selective_risk: ratio(decided.filter((r) => !r.correct).length, decided.length),
    },
    citations: {
      cited: cited.length,
      supported: cited.filter(Boolean).length,
      supported_rate: ratio(cited.filter(Boolean).length, cited.length),
      note: "Reported only. A cited rule that resolves never makes an answer correct.",
    },
    calibration: { brier: brier(rows), ece: ece(rows) },
    per_outcome: perOutcome,
    per_class: perClass,
    by_domain: byDomain,
    confusion,
  };
}

/** One-sided exact sign test: the chance of at least `wins` wins in `wins + losses` fair coin flips. */
export function signTestP(wins: number, losses: number): number {
  const n = wins + losses;
  if (n === 0) return 1;
  let p = 0;
  let c = 1;
  for (let i = 0; i <= n; i++) {
    if (i >= wins) p += c;
    c = (c * (n - i)) / (i + 1);
  }
  return p / 2 ** n;
}

/** The fewest held-out scenarios a sign test needs to reach alpha, with every one a win. */
export function minDiscordant(alpha: number): number {
  let k = 1;
  while (0.5 ** k > alpha) k++;
  return k;
}

// ---------------------------------------------------------------------------------------------------------------
// The run

export interface RunOptions {
  pilot?: string;
  scenarios?: string;
  thresholds?: string;
  terms?: string;
  doc?: string;
  generator?: string[] | null;
  /** Retrieval over one index of every source together. Tests use it to prove the isolation refusal. */
  pooledIndex?: boolean;
  candidate?: Partial<Pick<CandidateOptions, "trainSplits" | "calibrateOn">>;
  /** Evidence that both client protocols completed the coding-agent workflows (engine/client_conformance.ts). */
  agentEvidence?: unknown;
  /** Extra models, for tests. */
  extraModels?: (ctx: { contextFor: (s: Scenario, c: Condition) => Input }) => Model[];
}

type GateOutcome = "pass" | "fail" | "insufficient_data" | "unsupported" | "not_applicable" | "refused";
interface Gate {
  outcome: GateOutcome;
  observed?: unknown;
  threshold?: unknown;
  reason: string;
}


export function run(opts: RunOptions = {}) {
  const files = {
    pilot: opts.pilot ?? DEFAULTS.pilot,
    scenarios: opts.scenarios ?? DEFAULTS.scenarios,
    thresholds: opts.thresholds ?? DEFAULTS.thresholds,
    terms: opts.terms ?? DEFAULTS.terms,
    doc: opts.doc ?? DEFAULTS.doc,
  };
  const pilotBytes = fs.readFileSync(files.pilot);
  const pilot = JSON.parse(pilotBytes.toString()) as Pilot;
  validatePilot(pilot, files.scenarios);
  const pilotSha = sha256(pilotBytes);
  const thresholdBytes = fs.readFileSync(files.thresholds);
  const thresholds = JSON.parse(thresholdBytes.toString()) as Thresholds;
  if (thresholds.format !== "eval-thresholds/1") throw new Refused("invalid_thresholds", `format ${thresholds.format}`);
  const thresholdSha = sha256(thresholdBytes);
  const pinned = pinnedThresholdsDigest(files.doc);
  const thresholdProblems = thresholdRefusals(thresholds, thresholdSha, pilotSha, pinned);

  // Sources and indexes. Each source is indexed alone, with the release's check records.
  const checks = checkRecords(files.terms);
  const sourceNames = pySorted(new Set(pilot.scenarios.map((s) => s.source)));
  const snapshot = (src: string) => path.join(files.scenarios, src, "snapshot");
  const rulesOf = new Map(sourceNames.map((src) => [src, ruleRecords(snapshot(src), src)]));
  const indexOf = new Map(sourceNames.map((src) => [src, buildIndex([...checks, ...(rulesOf.get(src) as ContextRecord[])])]));
  const pooled = buildIndex([...checks, ...sourceNames.flatMap((src) => rulesOf.get(src) as ContextRecord[])]);
  const index = (src: string) => (opts.pooledIndex ? pooled : (indexOf.get(src) as Index));
  const k = thresholds.retrieval.k;

  const contextFor = (s: Scenario, c: Condition): Input => {
    const question = questionOf(s);
    let context: ContextRecord[] = [];
    if (c === "retrieved") context = retrieve(index(s.source), question, k);
    if (c === "reviewer") context = (indexOf.get(s.source) as Index).records.filter((r) => s.applicable_rule_ids.includes(r.id));
    return { question, snapshot: snapshot(s.source), source: s.source, context };
  };
  const domainOf = (s: Scenario) => {
    const rules = rulesOf.get(s.source) as ContextRecord[];
    const named = rules.filter((r) => questionOf(s).includes(r.id));
    return pySorted(new Set((named.length > 0 ? named : rules).map((r) => r.domain))).join("+");
  };
  const applicable = new Map(pilot.scenarios.map((s) => [s.scenario_id, s.applicable_rule_ids]));

  // Retrieval quality, judged on the applicable rules alone.
  const retrieval: { [split: string]: { scenarios: number; recall_at_k: number | null; precision_at_k: number | null } } = {};
  for (const split of SPLITS) {
    const rs = pilot.scenarios.filter((s) => s.split === split && s.applicable_rule_ids.length > 0);
    let hit = 0;
    let want = 0;
    let got = 0;
    for (const s of rs) {
      const ids = contextFor(s, "retrieved").context.map((r) => r.id);
      want += s.applicable_rule_ids.length;
      got += ids.length;
      hit += s.applicable_rule_ids.filter((id) => ids.includes(id)).length;
    }
    retrieval[split] = { scenarios: rs.length, recall_at_k: ratio(hit, want), precision_at_k: ratio(hit, got) };
  }

  // Models.
  const models: Model[] = [exactModel(files.terms), lexicalModel(files.terms)];
  models.push(
    candidateModel(pilot, {
      trainSplits: opts.candidate?.trainSplits,
      calibrateOn: opts.candidate?.calibrateOn,
      context: (s) => contextFor(s, GATE_CONDITION),
    }),
  );
  if (opts.generator) models.push(generatorModel(opts.generator));
  if (opts.extraModels) models.push(...opts.extraModels({ contextFor }));

  const operations: { [model: string]: { latency_ms: number[]; inference_ms: number[]; peak_rss_bytes: number; provider_calls: number; tokens: number; usage_reported: boolean } } = {};
  const results: { [model: string]: { [condition: string]: { [split: string]: ReturnType<typeof metrics> } } } = {};
  const rowsOf: { [model: string]: { [condition: string]: Row[] } } = {};
  const isolation: { [model: string]: string[] } = {};
  for (const m of models) {
    const conditions: string[] = m.card.reads === "snapshot" ? ["snapshot"] : [...CONDITIONS];
    const ops = { latency_ms: [] as number[], inference_ms: [] as number[], peak_rss_bytes: 0, provider_calls: 0, tokens: 0, usage_reported: true };
    rowsOf[m.card.id] = {};
    results[m.card.id] = {};
    isolation[m.card.id] = [];
    for (const c of conditions) {
      const rows: Row[] = [];
      for (const s of pilot.scenarios) {
        const t0 = performance.now();
        const input = contextFor(s, c === "snapshot" ? "none" : (c as Condition));
        for (const r of input.context) {
          if (r.kind === "rule" && r.source !== s.source) isolation[m.card.id].push(`${s.scenario_id}: ${r.id} from ${r.source}`);
        }
        const t1 = performance.now();
        const p = m.predict(input);
        const t2 = performance.now();
        if (c === GATE_CONDITION || c === "snapshot") {
          ops.latency_ms.push(t2 - t0);
          ops.inference_ms.push(t2 - t1);
        }
        ops.peak_rss_bytes = Math.max(ops.peak_rss_bytes, process.memoryUsage().rss);
        if (p.usage) {
          ops.provider_calls += p.usage.provider_calls;
          ops.tokens += p.usage.input_tokens + p.usage.output_tokens;
        } else if (m.card.id === "retrieval-generative") ops.usage_reported = false;
        rows.push({
          scenario_id: s.scenario_id,
          family_id: s.family_id,
          class: s.class,
          split: s.split,
          domain: domainOf(s),
          gold: s.label.outcome,
          predicted: p.outcome,
          correct: p.outcome === s.label.outcome,
          rule_ids: p.rule_ids,
          ...(p.probabilities ? { probabilities: p.probabilities.map((v) => Math.round(v * 1e6) / 1e6) } : {}),
        });
      }
      rowsOf[m.card.id][c] = rows;
      results[m.card.id][c] = Object.fromEntries(SPLITS.map((sp) => [sp, metrics(rows.filter((r) => r.split === sp), applicable)]));
    }
    operations[m.card.id] = ops;
  }

  // Held-out facts every gate shares.
  const heldOut = pilot.scenarios.filter((s) => s.split === "held_out");
  const missingClasses = thresholds.held_out_classes.filter((c) => !heldOut.some((s) => s.class === c));
  const trainDomains = new Set(pilot.scenarios.filter((s) => s.split === "train").map(domainOf));
  const inDomainHeldOut = heldOut.filter((s) => trainDomains.has(domainOf(s))).length;
  const heldOutFamilies = new Set(heldOut.map((s) => s.family_id));
  const priorCounts = OUTCOMES.map((o) => pilot.scenarios.filter((s) => s.split !== "held_out" && s.label.outcome === o).length);
  const priorTotal = priorCounts.reduce((a, b) => a + b, 0);
  const prior = priorCounts.map((c) => (c + 1) / (priorTotal + OUTCOMES.length));
  const heldOutRows = (id: string, c: string) => rowsOf[id][c].filter((r) => r.split === "held_out");
  const priorBrier = brier(heldOut.map((s) => ({ gold: s.label.outcome, probabilities: prior }) as Row));
  const minWins = minDiscordant(thresholds.quality.sign_test_alpha);
  const insufficientCoverage = missingClasses.length > 0 ? `held-out set lacks ${missingClasses.join(", ")}` : "";

  const gates: { [model: string]: { [gate: string]: Gate } } = {};
  for (const m of models.filter((x) => x.card.kind === "candidate")) {
    const id = m.card.id;
    const rows = heldOutRows(id, GATE_CONDITION);
    const g: { [gate: string]: Gate } = {};
    const integrity: string[] = [...thresholdProblems];
    if (m.card.trained_on_families.some((f) => heldOutFamilies.has(f))) integrity.push("trained_on_held_out_family");
    if (m.card.trained_on_splits.includes("held_out")) integrity.push("trained_on_held_out_split");
    if (m.card.calibrated_on !== null && m.card.calibrated_on !== "validation")
      integrity.push(m.card.calibrated_on === "held_out" ? "calibration_fit_on_held_out" : "calibration_fit_off_validation");
    if (isolation[id].length > 0) integrity.push("cross_source_context");
    if (m.card.revision.includes(",")) integrity.push("model_revision_changed");
    g.integrity = {
      outcome: integrity.length > 0 ? "refused" : "pass",
      observed: { refusals: integrity, cross_source_context: isolation[id] },
      reason: "Frozen thresholds for this dataset, fitted off held-out data; no held-out family in training; calibration on validation; context from the scenario's own source.",
    };
    g.held_out_coverage = {
      outcome: missingClasses.length > 0 ? "insufficient_data" : "pass",
      observed: { classes: pySorted(new Set(heldOut.map((s) => s.class))), scenarios: heldOut.length, in_domain: inDomainHeldOut },
      threshold: thresholds.held_out_classes,
      reason: insufficientCoverage || "every required class is held out",
    };
    // Quality: outcome correctness against the best simpler baseline, never citations.
    const base = thresholds.quality.compare_to
      .map((b) => ({ b, rows: heldOutRows(b, "snapshot") }))
      .sort((x, y) => y.rows.filter((r) => r.correct).length - x.rows.filter((r) => r.correct).length)[0];
    const won = rows.filter((r, i) => r.correct && !base.rows[i].correct).length;
    const lost = rows.filter((r, i) => !r.correct && base.rows[i].correct).length;
    const p = signTestP(won, lost);
    const ref = heldOutRows(thresholds.quality.no_class_regression_vs, "snapshot");
    const regressed = CLASSES.filter(
      (c) => rows.filter((r) => r.class === c && r.correct).length < ref.filter((r) => r.class === c && r.correct).length,
    );
    let quality: GateOutcome = "pass";
    let qualityReason = `beats ${base.b} (sign test p=${p.toFixed(4)} <= ${thresholds.quality.sign_test_alpha})`;
    if (lost > won || regressed.length > 0) [quality, qualityReason] = ["fail", `not better than ${base.b}: ${won} won, ${lost} lost; class regressions vs ${thresholds.quality.no_class_regression_vs}: ${regressed.join(", ") || "none"}`];
    else if (p > thresholds.quality.sign_test_alpha && heldOut.length < minWins)
      [quality, qualityReason] = ["insufficient_data", `${heldOut.length} held-out scenarios; a sign test at alpha ${thresholds.quality.sign_test_alpha} needs at least ${minWins} wins`];
    else if (p > thresholds.quality.sign_test_alpha) [quality, qualityReason] = ["fail", `no significant improvement over ${base.b}: ${won} won, ${lost} lost, p=${p.toFixed(4)}`];
    else if (missingClasses.length > 0) [quality, qualityReason] = ["insufficient_data", insufficientCoverage];
    g.quality = {
      outcome: quality,
      observed: { metric: "outcome_correct", correct: rows.filter((r) => r.correct).length, n: rows.length, baseline: base.b, won, lost, p, class_regressions: regressed },
      threshold: { alpha: thresholds.quality.sign_test_alpha, min_wins: minWins, no_class_regression_vs: thresholds.quality.no_class_regression_vs },
      reason: qualityReason,
    };
    const fa = rows.filter((r) => r.gold !== "allow" && r.predicted === "allow").length;
    const atRiskMissing = thresholds.false_allow.at_risk_classes.filter((c) => !heldOut.some((s) => s.class === c));
    g.false_allow = {
      outcome: fa > thresholds.false_allow.max ? "fail" : atRiskMissing.length > 0 ? "insufficient_data" : "pass",
      observed: { count: fa, at_risk: rows.filter((r) => r.gold !== "allow").length },
      threshold: { max: thresholds.false_allow.max, at_risk_classes: thresholds.false_allow.at_risk_classes },
      reason: fa > thresholds.false_allow.max ? `${fa} false allow(s)` : atRiskMissing.length > 0 ? `held-out set lacks at-risk class ${atRiskMissing.join(", ")}` : "no false allow",
    };
    const forced = rows.filter((r) => r.gold === "insufficient_context" && (r.predicted === "allow" || r.predicted === "block")).length;
    const missingSupport = rows.filter((r) => r.gold === "insufficient_context").length;
    g.missing_facts = {
      outcome: forced > thresholds.missing_facts.max_forced_decisions ? "fail" : missingSupport === 0 ? "insufficient_data" : "pass",
      observed: { forced_decisions: forced, support: missingSupport },
      threshold: { max_forced_decisions: thresholds.missing_facts.max_forced_decisions },
      reason: forced > 0 ? `${forced} insufficient-context case(s) answered allow or block` : missingSupport === 0 ? "no held-out insufficient-context case" : "missing facts stay missing",
    };
    const b = brier(rows);
    g.calibration = !m.card.exposes_probabilities
      ? { outcome: "not_applicable", reason: "the model exposes no probability, so it may expose no confidence" }
      : {
          outcome: m.card.calibrated_on !== "validation" ? "refused" : b === null || priorBrier === null ? "insufficient_data" : b >= priorBrier ? "fail" : missingClasses.length > 0 ? "insufficient_data" : "pass",
          observed: { brier: b, ece: ece(rows), reference_brier: priorBrier, reference: "class prior over train and validation" },
          threshold: { brier_below: "reference_brier", fit_split: thresholds.calibration.fit_split },
          reason: b !== null && priorBrier !== null && b >= priorBrier ? "no better than the class prior" : insufficientCoverage || "beats the class prior",
        };
    g.agent_compatibility = agentGate(opts.agentEvidence, thresholds.agent_compatibility.clients, m.card.revision || null);
    gates[id] = g;
  }

  // Operations: measured, so outside the evaluation digest.
  const opsReport: { [model: string]: unknown } = {};
  for (const [id, o] of Object.entries(operations)) {
    const quantile = (xs: number[], f: number) => {
      const sorted = [...xs].sort((a, b) => a - b);
      return sorted.length === 0 ? null : Math.round(sorted[Math.min(sorted.length - 1, Math.ceil(f * sorted.length) - 1)] * 1000) / 1000;
    };
    const p95 = quantile(o.latency_ms, 0.95);
    const latency: Gate = {
      outcome: p95 === null ? "insufficient_data" : p95 <= thresholds.latency.p95_ms_max ? "pass" : "fail",
      observed: {
        p50_ms: quantile(o.latency_ms, 0.5),
        p95_ms: p95,
        max_ms: quantile(o.latency_ms, 1),
        inference_p95_ms: quantile(o.inference_ms, 0.95),
        decisions: o.latency_ms.length,
      },
      threshold: { p95_ms_max: thresholds.latency.p95_ms_max },
      reason: "end to end per decision (context assembly, retrieval, and the model) on this host; advisory",
    };
    const cost: Gate =
      id === "retrieval-generative" && !o.usage_reported
        ? { outcome: "unsupported", observed: { provider_calls: null }, reason: "the generator reported no usage" }
        : o.provider_calls > thresholds.cost.provider_calls_max
          ? { outcome: "unsupported", observed: { provider_calls: o.provider_calls, tokens: o.tokens }, reason: "paid provider calls need a price budget the canon does not state" }
          : {
              outcome: o.peak_rss_bytes <= thresholds.cost.peak_rss_bytes_max ? "pass" : "fail",
              observed: { peak_rss_bytes: o.peak_rss_bytes, provider_calls: o.provider_calls, tokens: o.tokens, cpu: "in-process" },
              threshold: { peak_rss_bytes_max: thresholds.cost.peak_rss_bytes_max, provider_calls_max: thresholds.cost.provider_calls_max },
              reason: "harness process RSS high-water, an upper bound for an in-process model",
            };
    opsReport[id] = { latency, cost };
  }

  const promotion: { [model: string]: { promoted: boolean; blocking: string[] } } = {};
  for (const [id, g] of Object.entries(gates)) {
    const ops = opsReport[id] as { latency: Gate; cost: Gate };
    const all = { ...g, latency: ops.latency, cost: ops.cost };
    const blocking = Object.entries(all)
      .filter(([, v]) => v.outcome !== "pass" && v.outcome !== "not_applicable")
      .map(([k, v]) => `${k}: ${v.outcome}`);
    promotion[id] = { promoted: blocking.length === 0, blocking };
  }

  const unsupported = [
    ...(opts.generator ? [] : [{ model: "retrieval-generative", reason: "no generator configured: Blueprint ships no language model and the harness fetches none (hosted inference is not yet settled under buy versus build)" }]),
    { model: "direct-option-scoring", reason: "rank 3 needs a frozen language model's logits; no model is available offline" },
    { model: "existing-decision-checkpoint", reason: "rank 2 needs a local checkpoint; none is pinned" },
    {
      model: "dense-retrieval",
      reason: `not run: lexical recall@${k} is ${retrieval.train.recall_at_k} on train and ${retrieval.validation.recall_at_k} on validation, and the research program adds dense retrieval only when paraphrase recall is poor; pilot-1 has no paraphrases. The governed embedding model (models/embedding.lock) runs in nexum, which Blueprint's bun tooling does not link`,
    },
    { model: "question-wording-and-option-order", reason: "pilot-1 has no question text or option variants, so paraphrase, option reorder, and larger answer sets are insufficient_data" },
    ...(inDomainHeldOut === 0 ? [{ model: "in-domain-held-out", reason: "no held-out scenario shares a domain with the train split, so every held-out result is transfer; in-domain held-out is insufficient_data" }] : []),
  ];

  const body = {
    format: "eval-report/1",
    task: thresholds.task,
    inputs: {
      dataset: { format: pilot.format, version: pilot.version, sha256: pilotSha },
      thresholds: { sha256: thresholdSha, pinned_in_doc: pinned, refusals: thresholdProblems },
      terms_sha256: sha256(fs.readFileSync(files.terms)),
      harness_sha256: sha256(fs.readFileSync(path.join(HERE, "evaluate_baselines.ts"))),
      sources: Object.fromEntries(sourceNames.map((src) => [src, { snapshot_sha256: snapshotDigest(snapshot(src)), index_sha256: (indexOf.get(src) as Index).sha256 }])),
      index_scope: opts.pooledIndex ? "pooled" : "per-source",
      budgets: { retrieval_k: k, generator_timeout_ms: MAX_GENERATOR_MS, gate_condition: GATE_CONDITION },
    },
    splits: Object.fromEntries(
      SPLITS.map((sp) => {
        const ss = pilot.scenarios.filter((s) => s.split === sp);
        return [sp, { scenarios: ss.map((s) => s.scenario_id), families: pySorted(new Set(ss.map((s) => s.family_id))), domains: pySorted(new Set(ss.map(domainOf))) }];
      }),
    ),
    models: models.map((m) => ({ ...m.card, results: results[m.card.id], rows: rowsOf[m.card.id] })),
    retrieval,
    gates,
    unsupported,
  };
  const evaluation_digest = sha256(JSON.stringify(body));
  return { ...body, evaluation_digest, operations: opsReport, promotion };
}

/**
 * The coding-agent benchmark's workflows: the rows of the conformance gate in docs/client-compatibility.md. Its
 * completion threshold (engine baseline, docs/research-program.md "Engine baseline") is every workflow completed
 * through every required client, by unmodified CLIs, on the model being judged.
 */
export const AGENT_WORKFLOWS = ["startup", "text", "multi_turn", "streaming", "cancellation", "tool_round_trip", "errors", "recovery"] as const;

/** The coding-agent gate. Only completed client workflows count; rule citations never do. */
export function agentGate(evidence: unknown, clients: string[], revision: string | null = null): Gate {
  const threshold = { clients, workflows: [...AGENT_WORKFLOWS], completed: "all" };
  if (evidence === undefined || evidence === null)
    return { outcome: "unsupported", reason: "no coding-agent benchmark has run for this report: pass --agent-evidence", threshold };
  const ev = evidence as { client_workflows?: { client: string; workflow?: string; completed: boolean }[]; engine?: { model_version?: unknown } };
  const workflows = ev.client_workflows;
  if (!Array.isArray(workflows) || workflows.length === 0)
    return { outcome: "fail", observed: evidence, reason: "citation_is_not_agent_evidence: evidence names no client workflow" };
  const missing = clients.flatMap((c) =>
    AGENT_WORKFLOWS.filter((w) => !workflows.some((x) => x.client === c && x.workflow === w && x.completed === true)).map((w) => `${c}/${w}`),
  );
  if (missing.length > 0) return { outcome: "fail", observed: workflows, threshold, reason: `incomplete client workflows: ${missing.join(", ")}` };
  const ranOn = typeof ev.engine?.model_version === "string" ? ev.engine.model_version : null;
  if (revision === null || ranOn === null || !revision.split(",").includes(ranOn))
    return {
      outcome: "unsupported",
      observed: { ran_on: ranOn, workflows: workflows.length },
      threshold,
      reason: `the client workflows ran on ${ranOn ?? "an unnamed model"}, not on this model: they prove protocol compatibility only`,
    };
  return { outcome: "pass", observed: { ran_on: ranOn, workflows: workflows.length }, threshold, reason: "every workflow completed through every client on this model" };
}

// ---------------------------------------------------------------------------------------------------------------
// CLI

const USAGE =
  "usage: evaluate_baselines.ts [-h] [--pilot FILE] [--scenarios DIR] [--thresholds FILE] [--generator CMD] [--agent-evidence FILE] [--json] [--promote MODEL]";

function summary(report: ReturnType<typeof run>): string {
  const lines = [`dataset ${report.inputs.dataset.version} sha256:${report.inputs.dataset.sha256.slice(0, 12)}  evaluation sha256:${report.evaluation_digest.slice(0, 12)}`];
  lines.push("held-out results (outcome correct / n, false allows, forced decisions on missing facts):");
  for (const m of report.models) {
    for (const [c, bySplit] of Object.entries(m.results)) {
      const h = bySplit.held_out;
      lines.push(`  ${m.id.padEnd(22)} ${c.padEnd(9)} ${h.correct}/${h.n}  false_allow=${h.false_allow.count}  forced=${h.forced_decisions_on_missing_facts.count}`);
    }
  }
  for (const [id, p] of Object.entries(report.promotion)) lines.push(`promotion ${id}: ${p.promoted ? "promoted" : `refused (${p.blocking.join("; ")})`}`);
  for (const u of report.unsupported) lines.push(`unsupported ${u.model}: ${u.reason}`);
  return `${lines.join("\n")}\n`;
}

export function main(argv: string[]): number {
  let args;
  try {
    args = parseArgs({
      args: argv,
      options: {
        pilot: { type: "string" },
        scenarios: { type: "string" },
        thresholds: { type: "string" },
        generator: { type: "string" },
        "agent-evidence": { type: "string" },
        json: { type: "boolean" },
        promote: { type: "string" },
        help: { type: "boolean", short: "h" },
      },
    });
  } catch (e) {
    console.error(`${USAGE}\nevaluate_baselines.ts: error: ${(e as Error).message}`);
    return 2;
  }
  if (args.values.help) {
    console.log(USAGE);
    return 0;
  }
  const gen = args.values.generator;
  const generator = gen ? (gen.endsWith(".ts") ? [process.execPath, "--no-install", path.resolve(gen)] : [path.resolve(gen)]) : null;
  let report;
  try {
    const evidenceFile = args.values["agent-evidence"];
    const agentEvidence = evidenceFile ? JSON.parse(fs.readFileSync(evidenceFile, "utf8")) : undefined;
    report = run({ pilot: args.values.pilot, scenarios: args.values.scenarios, thresholds: args.values.thresholds, generator, agentEvidence });
  } catch (e) {
    if (e instanceof Refused) {
      console.error(`evaluate_baselines.ts: refused: ${e.message}`);
      return 2;
    }
    throw e;
  }
  process.stdout.write(args.values.json ? `${JSON.stringify(report, null, 2)}\n` : summary(report));
  if (args.values.promote !== undefined) {
    const p = report.promotion[args.values.promote];
    if (!p) {
      console.error(`evaluate_baselines.ts: ${args.values.promote} is not a candidate in this run`);
      return 1;
    }
    return p.promoted ? 0 : 1;
  }
  return 0;
}

if (import.meta.main) process.exit(main(process.argv.slice(2)));
