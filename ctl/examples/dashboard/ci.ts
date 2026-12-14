/**
 * Reading CI out of forgectl.
 *
 * forgectl records one CI result per feature branch — verdict, head sha and
 * the raw command output — and keeps no run history, so everything here works
 * off the last recorded run per branch. Parsing lives on the server: the raw
 * logs are ~70 KB and the browser only needs the totals and the distinct
 * problems.
 */

/** cargo prints one `test result:` line per test binary. */
export function parseTestTotals(out: string) {
  let suites = 0, passed = 0, failed = 0, ignored = 0;
  for (const m of out.matchAll(/test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored/g)) {
    suites++; passed += +m[1]; failed += +m[2]; ignored += +m[3];
  }
  return { suites, passed, failed, ignored };
}

/* Strip everything that makes two occurrences of the same problem look
   different — paths, line/column, durations, addresses, shas, counts — so the
   same failure on six branches collapses to one row with a count of six. */
export function normalizeCiLine(line: string): string {
  return line
    .trim()
    .replace(/^\s*\d+\s*[|>]\s?/, "")
    .replace(/\/[\w./+-]*\/(?=[\w-]+\.rs\b)/g, "")
    .replace(/(\.rs):\d+(:\d+)?/g, "$1")
    .replace(/\bin \d+(\.\d+)?s\b/g, "in Ns")
    .replace(/\b0x[0-9a-f]{4,}\b/gi, "0x…")
    .replace(/\b[0-9a-f]{7,40}\b/g, "<sha>")
    .replace(/due to \d+ previous errors?/g, "due to N previous errors")
    .replace(/\b\d+ (passed|failed|ignored|warnings? emitted)\b/g, "N $1")
    .replace(/\s+/g, " ")
    .slice(0, 240);
}

const CI_PATTERNS: Array<[RegExp, string]> = [
  [/^test .+ \.\.\. FAILED$/, "test"],
  [/^thread .+ panicked at /, "panic"],
  [/^error\[E\d+\]: /, "compile"],
  [/^error: /, "error"],
  [/^warning: /, "warning"],
];

export function classify(line: string): string | null {
  for (const [re, kind] of CI_PATTERNS) if (re.test(line)) return kind;
  return null;
}

/** One row per distinct problem, with every feature it appeared on. */
export function dedupeCiFailures(runs: Array<{ id: string; output: string }>) {
  const seen = new Map<string, { sig: string; kind: string; count: number; features: string[]; sample: string }>();
  for (const { id, output } of runs) {
    const local = new Set<string>();
    for (const raw of output.split("\n")) {
      const line = raw.trim();
      const kind = classify(line);
      if (!kind) continue;
      const sig = normalizeCiLine(line);
      if (!sig) continue;
      const key = `${kind}\u0000${sig}`;
      let e = seen.get(key);
      if (!e) seen.set(key, (e = { sig, kind, count: 0, features: [], sample: line.slice(0, 400) }));
      e.count++;
      if (!local.has(key)) { local.add(key); e.features.push(id); }
    }
  }
  const rank: Record<string, number> = { test: 0, panic: 1, compile: 2, error: 3, warning: 4 };
  return [...seen.values()].sort(
    (a, b) => b.features.length - a.features.length || rank[a.kind] - rank[b.kind] || b.count - a.count,
  );
}

export type ClaimStateKind = "unclaimed" | "held" | "expired" | "released";

export interface ExportedClaimInput {
  claim_state?: ClaimStateKind;
  claim_reclaimable?: boolean;
  claimed_by?: string | null;
  lease_elapsed?: number | null;
  lease_remaining?: number | null;
  lease_expired_ago?: number | null;
}

export interface ClaimStateResult {
  kind: ClaimStateKind;
  holder: string | null;
  held: boolean;          // true if actively held within lease
  expired: boolean;       // true if lease has elapsed
  reclaimable: boolean;   // true if not actively held
  secsHeld?: number;
  secsRemaining?: number; // only when held
  secsAgo?: number;       // only when expired
}

export type CompletionOutcome = "merged" | "wontfix" | "force-merged" | "force-wontfix";
export type CompletionSource = "established" | "guessed" | "unknown";
export type CompletionResolution = "exact" | "month";

export interface ExportedCompletionInput {
  completed_at?: number | null;
  completion_outcome?: CompletionOutcome | null;
  completion_source?: CompletionSource | null;
  completion_resolution?: CompletionResolution | null;
}

export interface CompletionFact {
  at: number;
  outcome: CompletionOutcome;
  source: CompletionSource;
  resolution: CompletionResolution;
}

/** Read the completion fact forgectl exported; never infer one from git. */
export function completionFromExport(f: ExportedCompletionInput): CompletionFact | null {
  if (
    f.completed_at === undefined &&
    f.completion_outcome === undefined &&
    f.completion_source === undefined &&
    f.completion_resolution === undefined
  ) return null;

  const at = Number(f.completed_at);
  if (!Number.isFinite(at) || at <= 0) {
    throw new Error("forgectl export completion is missing a valid completed_at");
  }
  if (!f.completion_outcome || !["merged", "wontfix", "force-merged", "force-wontfix"].includes(f.completion_outcome)) {
    throw new Error("forgectl export completion is missing a valid completion_outcome");
  }
  if (!f.completion_source || !["established", "guessed", "unknown"].includes(f.completion_source)) {
    throw new Error("forgectl export completion is missing a valid completion_source");
  }
  if (!f.completion_resolution || !["exact", "month"].includes(f.completion_resolution)) {
    throw new Error("forgectl export completion is missing a valid completion_resolution");
  }

  return {
    at,
    outcome: f.completion_outcome,
    source: f.completion_source,
    resolution: f.completion_resolution,
  };
}

/** Month-resolution archive slots do not belong in a precise rolling window. */
export function completionAtForRecent(fact: CompletionFact | null): number | null {
  return fact?.resolution === "exact" ? fact.at : null;
}

// ------------------------------------------------------------------ checklist

/**
 * A feature's structured checklist, as `forgectl export` carries it and as
 * the dashboard renders it. See `crates/core/src/types.rs`'s
 * `ChecklistGroup`/`ChecklistItem` — this is that shape, snake_case straight
 * off serde, plus the two things this client computes rather than forgectl:
 * `progress` and `nextRequired` for an `ordered` group. Neither is a fact
 * forgectl withholds; both are one pass over `items` and are cheaper to do
 * here than to add to every export.
 */
export type ChecklistItemState = "Pending" | "Completed";
export type ChecklistOrdering = "Ordered" | "Unordered";

export interface ExportedChecklistItem {
  id: string;
  text: string;
  state: ChecklistItemState;
  completed_by?: string | null;
  completed_at?: number | null;
  evidence?: string | null;
}

export interface ExportedChecklistGroup {
  id: string;
  title: string;
  ordering: ChecklistOrdering;
  items: ExportedChecklistItem[];
}

export interface ChecklistGroupView {
  id: string;
  title: string;
  ordering: ChecklistOrdering;
  items: ExportedChecklistItem[];
  done: number;
  total: number;
  complete: boolean;
  /** Only meaningful for an `Ordered` group: the id of the one item
   *  `complete-checklist-item` will currently accept, or `null` once every
   *  item is complete. */
  nextRequired: string | null;
}

export interface ExportedChecklistInput {
  checklist?: ExportedChecklistGroup[] | null;
  acceptance_criteria?: string[] | null;
}

/** The fixed group id forgectl's own `legacy_checklist_group` synthesizes
 *  under — `crates/core/src/types.rs::LEGACY_CHECKLIST_GROUP_ID`. Kept in
 *  step by `ci.test.ts` asserting against the same literal forgectl's own
 *  fixtures use. */
export const LEGACY_CHECKLIST_GROUP_ID = "legacy-acceptance-criteria";

/**
 * A feature's checklist for display: `checklist` verbatim, normalized with
 * per-group progress and next-required-item, or — while `checklist` is
 * empty and `acceptance_criteria` is not — the same synthesized default
 * `Unordered` group forgectl's `Feature::effective_checklist` computes on
 * demand. Mirrored here rather than exported pre-computed because forgectl
 * deliberately does not persist that synthesis until an agent actually acts
 * on it (see `FeatureFileV1::into_feature`'s doc comment) — an idle load
 * must not rewrite every feature file with acceptance criteria — and the
 * export is a snapshot of exactly what is on disk.
 */
export function checklistFromExport(f: ExportedChecklistInput): ChecklistGroupView[] {
  const raw = f.checklist ?? [];
  const groups: ExportedChecklistGroup[] =
    raw.length > 0
      ? raw
      : (f.acceptance_criteria ?? []).length > 0
        ? [
            {
              id: LEGACY_CHECKLIST_GROUP_ID,
              title: "Acceptance Criteria (legacy)",
              ordering: "Unordered",
              items: (f.acceptance_criteria ?? []).map((text, i) => ({
                id: `legacy-${i + 1}`,
                text,
                state: "Pending" as const,
              })),
            },
          ]
        : [];

  return groups.map((g) => {
    const done = g.items.filter((i) => i.state === "Completed").length;
    const total = g.items.length;
    const nextPending = g.items.find((i) => i.state !== "Completed") ?? null;
    return {
      id: g.id,
      title: g.title,
      ordering: g.ordering,
      items: g.items,
      done,
      total,
      complete: total > 0 && done === total,
      nextRequired: g.ordering === "Ordered" ? (nextPending?.id ?? null) : null,
    };
  });
}

/** Read forgectl's verdict without copying the lease rules into the client. */
export function claimFromExport(f: ExportedClaimInput): ClaimStateResult {
  const kind = f.claim_state;
  if (!kind || !["unclaimed", "held", "expired", "released"].includes(kind)) {
    throw new Error("forgectl export feature is missing a valid claim_state");
  }
  return {
    kind,
    holder: f.claimed_by ?? null,
    held: kind === "held",
    expired: kind === "expired",
    reclaimable: f.claim_reclaimable ?? kind !== "held",
    secsHeld: f.lease_elapsed ?? undefined,
    secsRemaining: f.lease_remaining ?? undefined,
    secsAgo: f.lease_expired_ago ?? undefined,
  };
}

export function formatDuration(secs: number | undefined | null): string {
  if (secs === undefined || secs === null || isNaN(secs)) return "";
  const s = Math.max(0, Math.floor(secs));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) {
    const remS = s % 60;
    return remS > 0 ? `${m}m ${remS}s` : `${m}m`;
  }
  const h = Math.floor(m / 60);
  const remM = m % 60;
  return remM > 0 ? `${h}h ${remM}m` : `${h}h`;
}

/** Keep the agent name readable without rendering the full node fingerprint. */
export function shortAgentId(id: string | null | undefined): string {
  const value = String(id ?? "");
  return value.replace(/^([0-9a-f]{64})(\/.+)$/i, (_, hash, agent) => `${hash.slice(0, 7)}${agent}`);
}
