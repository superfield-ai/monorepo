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

