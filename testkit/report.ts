// testkit/report.ts
// PART B — two-axis report assembly + pretty printer (architecture §1.3).
//
// Report = {
//   task,
//   variants: [ Variant ]
// }
// Variant = {
//   id,
//   completeness: { gate: "pass"|"fail", score, gates:[{id,pass,detail}], criteria:[{id,pass,evidence}] },
//   quality:      { score, metrics:{...}, judge?:{...} }
// }
//
// Axes are kept SEPARATE (C8 / WP §7.4): gate on completeness, rank on quality.
// `completeness.gate` is "pass" iff the deterministic gates pass AND every executed
// journey criterion passes — i.e. the completeness AXIS holds end to end. Quality
// never affects the gate; the judge (when present) is reported but is ranking-only.

import { mkdir, writeFile } from 'node:fs/promises';

/**
 * makeCompleteness({ gates, criteria }) -> completeness axis object.
 *   gates    : { pass, gates:[...] } from eval/gates.ts
 *   criteria : [{ id, pass, evidence }] from eval/journeys.ts
 */
export function makeCompleteness({ gates, criteria }: { gates?: any; criteria?: any[] }) {
  const gateList = gates?.gates ?? [];
  const gatesPass = gates?.pass === true;
  const crit = criteria ?? [];
  const critPass = crit.length > 0 && crit.every((c) => c.pass);
  const passedCount = crit.filter((c) => c.pass).length;
  const score = crit.length ? Math.round((passedCount / crit.length) * 1000) / 1000 : 0;
  return {
    gate: gatesPass && critPass ? 'pass' : 'fail',
    score,
    gates: { pass: gatesPass, detail: gateList },
    criteria: crit.map((c) => ({ id: c.id, pass: c.pass, evidence: c.evidence })),
  };
}

/** makeQuality({ heuristics, judge }) -> quality axis object (ranking-only). */
export function makeQuality({ heuristics, judge }: { heuristics?: any; judge?: any }) {
  const q: { score: number; metrics: any; judge?: any } = {
    score: heuristics?.score ?? 0,
    metrics: heuristics?.metrics ?? {},
  };
  if (judge) q.judge = judge;
  return q;
}

/** assembleReport({ task, variants }) -> Report */
export function assembleReport({ task, variants }: { task: string; variants: any[] }) {
  const judgeDegraded = variants.some((v) => v?.quality?.judge?.degraded);
  return {
    task,
    generatedAt: new Date().toISOString(),
    degraded: { judge: judgeDegraded },
    variants,
  };
}

const TICK = (b: any) => (b ? 'PASS' : 'FAIL');

/** printReport(report) -> string (also returns it so callers can log/store). */
export function printReport(report: any): string {
  const lines: string[] = [];
  lines.push('================================================================');
  lines.push('  SUPERFIELD STUDIO — FLAGSHIP EVAL · TWO-AXIS REPORT');
  lines.push('================================================================');
  lines.push(`  task: ${report.task}`);
  lines.push(`  generated: ${report.generatedAt}`);
  if (report.degraded?.judge) {
    lines.push('  note: adversarial judge DEGRADED (heuristic-only ranking) — see warnings above.');
  }
  lines.push('');

  for (const v of report.variants) {
    const c = v.completeness ?? {};
    const q = v.quality ?? {};
    lines.push(`---- variant: ${v.id} ` + '-'.repeat(Math.max(0, 44 - v.id.length)));
    // COMPLETENESS axis (the gate)
    lines.push(`  COMPLETENESS  gate=${(c.gate || '?').toUpperCase()}  score=${c.score ?? 0}`);
    const gd = c.gates?.detail ?? [];
    if (gd.length) {
      lines.push(`    deterministic gates (${TICK(c.gates?.pass)}):`);
      for (const g of gd) lines.push(`      [${TICK(g.pass)}] ${g.id}`);
    }
    if ((c.criteria ?? []).length) {
      lines.push('    executed cross-actor criteria:');
      for (const cr of c.criteria) lines.push(`      [${TICK(cr.pass)}] ${cr.id}`);
    }
    // QUALITY axis (ranking only)
    lines.push(`  QUALITY  score=${q.score ?? 0}  (ranking only, never a gate)`);
    const m = q.metrics ?? {};
    for (const key of Object.keys(m)) {
      const mm = m[key];
      const s = typeof mm?.score === 'number' ? ` score=${Math.round(mm.score * 100) / 100}` : '';
      lines.push(`      [${TICK(mm?.pass)}] ${key}${s}`);
    }
    if (q.judge) {
      if (q.judge.degraded) {
        lines.push(`      judge: DEGRADED (${q.judge.reason})`);
      } else {
        lines.push(
          `      judge: ${q.judge.majorityPass ? 'majority PASS' : 'majority FAIL'} ` +
            `(${q.judge.passVotes}/${q.judge.total} panel, score=${q.judge.score}, ${q.judge.model})`,
        );
      }
    }
    lines.push('');
  }

  // ranking by quality among completeness-passing variants
  const ranked = [...report.variants]
    .filter((v) => v.completeness?.gate === 'pass')
    .sort((a, b) => (b.quality?.score ?? 0) - (a.quality?.score ?? 0));
  if (ranked.length) {
    lines.push('  RANKING (completeness-passing variants, by quality):');
    ranked.forEach((v, i) => lines.push(`    ${i + 1}. ${v.id}  quality=${v.quality?.score ?? 0}`));
    lines.push('');
  }
  lines.push('================================================================');

  const out = lines.join('\n');
  console.log(out);
  return out;
}

/** writeReport(report, dir) -> path to report.json (artifacts/ is gitignored). */
export async function writeReport(report: any, dir?: URL | string) {
  const target = dir ?? new URL('../artifacts/', import.meta.url);
  await mkdir(target, { recursive: true });
  const path = new URL('report.json', target instanceof URL ? target : `file://${target}/`);
  await writeFile(path, JSON.stringify(report, replacer, 2), 'utf8');
  return path;
}

// keep report.json JSON-serializable (drop screenshot Buffers etc.)
function replacer(_key: string, value: any) {
  if (Buffer.isBuffer(value)) return `<Buffer ${value.length} bytes>`;
  if (value && value.type === 'Buffer' && Array.isArray(value.data)) return `<Buffer ${value.data.length} bytes>`;
  return value;
}

export default { makeCompleteness, makeQuality, assembleReport, printReport, writeReport };
