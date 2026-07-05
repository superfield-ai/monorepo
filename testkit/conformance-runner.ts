// testkit/conformance-runner.ts — the STANDALONE transport-level conformance runner.
//
// Canonical docs: docs/protocol.md §10 (conformance, assertion classes (a)-(e), the
// never-literal rule), §10.1 (the frozen expected-observation half), §6 (the
// observation channel), §8.1 (the /ws join + spec-op transport). This is the
// executable gate behind the whitepaper §4.7 "falsifiable second-client" milestone:
// a client written in ANY language is graded purely through the wire, against the
// same golden vectors and the same semantic grader the reference harness uses.
//
// What it is:
//   - A CLI (`bun testkit/conformance-runner.ts --vectors <dir> --client <module>`)
//     and a library (`runConformance`) that, for every golden vector in a directory,
//     FEEDS the spec half to a client over the protocol's own transport, COLLECTS the
//     client's upstream observation (§6), GRADES it against the expected-observation
//     half at the SEMANTIC level (§10 (a)-(e) — via the SHARED testkit/grading.ts
//     `gradeObservation`, the one grader the in-process harness also uses), and EXITS
//     non-zero with a per-vector report on any failure OR when zero vectors execute.
//
// Boundary contract (issue #23 AC): this module imports NOTHING from `fabric/` and
// NOTHING from the client under test. It speaks to a client only through the
// `ConformanceClient` port below; a concrete client adapter is provided by the
// caller (the CLI dynamic-imports it by path; a test injects it directly). A
// dependency-boundary test statically walks this file's imports and fails on any
// `fabric/` or client-internal specifier — keeping the runner language-neutral.
//
// Loud-fail (test-coverage policy): a missing/empty vector directory, a client that
// reports no observation, and any graded failure ALL produce a non-zero exit and a
// named report entry. There is no silent-green path.

import { readdir, readFile } from 'node:fs/promises';
import { join, isAbsolute, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

import { gradeObservation, type ExpectedObservation, type GradeResult } from './grading';
import { findDomLiteral, type SemanticObservation } from './observation';

// -----------------------------------------------------------------------------
// The client port. A conformance client is anything that can, over the protocol's
// transport, be shown a spec and report its upstream semantic observation (§6 /
// §10.1). The runner NEVER constructs one — it is handed a factory, so the runner
// stays free of any client-specific import (the boundary AC).
// -----------------------------------------------------------------------------

/** One golden vector: the spec half + the recorded expected-observation half. */
export interface Vector {
  /** vector name, from the `<name>.expected.json` file (e.g. "baseline"). */
  name: string;
  /** the spec half (`<name>.json`) fed to the client over the wire (§8.1). */
  spec: Record<string, any>;
  /** the recorded expected-observation half (`<name>.expected.json`, §10.1). */
  expected: ExpectedObservation;
}

/**
 * A client under conformance test, driven ONLY through the wire. `observe` must
 * feed `vector.spec` to the client over the protocol transport (/ws join + spec-op
 * per §8.1, or spec injection for a pure renderer) and return the client's upstream
 * semantic observation (§6) projected to the §10.1 shape — never scraped from DOM.
 */
export interface ConformanceClient {
  observe(vector: Vector): Promise<SemanticObservation> | SemanticObservation;
  close?(): Promise<void> | void;
}

/** Opens a wire connection to a client and yields the driven session. */
export interface ConformanceClientFactory {
  open(opts: { serverUrl?: string }): Promise<ConformanceClient> | ConformanceClient;
}

// -----------------------------------------------------------------------------
// The per-vector + overall report (machine-readable, §10).
// -----------------------------------------------------------------------------

export interface VectorReport {
  name: string;
  pass: boolean;
  /** per-class §10 (a)-(e) grades. */
  classes: GradeResult['classes'];
  /** the §10 assertion classes that FAILED, by id — the named failure the CLI prints. */
  failedClasses: string[];
  /** set if the client's observation leaked a DOM literal / pixel value (§10 / C12). */
  domLiteral?: { path: string; value: string; why: string };
  /** set if observing the client threw (a loud client error is a vector failure). */
  error?: string;
}

export interface ConformanceReport {
  ok: boolean;
  vectorsExecuted: number;
  vectors: VectorReport[];
  /** a machine code when the run failed for a structural reason, not a graded diff. */
  reason?: 'zero-vectors' | 'graded-failure' | 'client-error';
  vectorDir: string;
}

// -----------------------------------------------------------------------------
// Vector loading — a golden vector is a `<name>.json` spec half paired with a
// `<name>.expected.json` observation half in the same directory. Files without an
// expected half (e.g. a bare seed fixture) are NOT vectors and are ignored.
// -----------------------------------------------------------------------------

const EXPECTED_SUFFIX = '.expected.json';

/**
 * Load every golden vector from `dir`. Returns `[]` for a missing or empty
 * directory (the caller loud-fails on zero vectors — never a silent green). A
 * `<name>.expected.json` with no sibling `<name>.json` spec half is a hard error.
 */
export async function loadVectors(dir: string): Promise<Vector[]> {
  let entries: string[];
  try {
    entries = await readdir(dir);
  } catch {
    return []; // missing directory => zero vectors => loud-fail downstream.
  }
  const names = entries
    .filter((f) => f.endsWith(EXPECTED_SUFFIX))
    .map((f) => f.slice(0, -EXPECTED_SUFFIX.length))
    .sort();

  const vectors: Vector[] = [];
  for (const name of names) {
    const expected = JSON.parse(await readFile(join(dir, `${name}${EXPECTED_SUFFIX}`), 'utf8'));
    let spec: Record<string, any>;
    try {
      spec = JSON.parse(await readFile(join(dir, `${name}.json`), 'utf8'));
    } catch {
      throw new Error(
        `[conformance-runner] vector "${name}" has an expected-observation half but no spec half ` +
          `(${name}.json missing in ${dir})`,
      );
    }
    vectors.push({ name, spec, expected });
  }
  return vectors;
}

// -----------------------------------------------------------------------------
// The run.
// -----------------------------------------------------------------------------

export interface RunOptions {
  vectorDir: string;
  client: ConformanceClient;
}

/**
 * Grade `client` against every vector in `vectorDir`. Pure orchestration over the
 * client port + the shared grader; performs no transport itself (the client owns
 * the wire). Loud-fails (ok:false) when zero vectors execute, when the client
 * throws or reports a DOM literal, or when any assertion class fails to grade.
 */
export async function runConformance({ vectorDir, client }: RunOptions): Promise<ConformanceReport> {
  const vectors = await loadVectors(vectorDir);
  const reports: VectorReport[] = [];

  for (const v of vectors) {
    try {
      const observed = await client.observe(v);
      // Never-literal structural guard (§10 / C12): a client that leaks DOM markup or
      // pixels into a semantic field fails the vector regardless of the field values.
      const domLiteral = findDomLiteral(observed) ?? undefined;
      const grade = gradeObservation(observed, v.expected);
      const failedClasses = grade.classes.filter((c) => c.pass !== true).map((c) => c.id);
      reports.push({
        name: v.name,
        pass: grade.pass && !domLiteral,
        classes: grade.classes,
        failedClasses,
        domLiteral,
      });
    } catch (err: any) {
      reports.push({
        name: v.name,
        pass: false,
        classes: [],
        failedClasses: [],
        error: err?.message ?? String(err),
      });
    }
  }

  if (typeof client.close === 'function') await client.close();

  const vectorsExecuted = reports.length;
  const allPass = vectorsExecuted > 0 && reports.every((r) => r.pass);
  let reason: ConformanceReport['reason'];
  if (vectorsExecuted === 0) reason = 'zero-vectors';
  else if (reports.some((r) => r.error)) reason = 'client-error';
  else if (!allPass) reason = 'graded-failure';

  return { ok: allPass, vectorsExecuted, vectors: reports, reason, vectorDir };
}

// -----------------------------------------------------------------------------
// Human-readable report — printed to stderr; the JSON report goes to stdout so the
// runner composes into scripts. Both name the failed §10 assertion class per vector.
// -----------------------------------------------------------------------------

export function formatReport(report: ConformanceReport): string {
  const lines: string[] = [];
  lines.push(
    `conformance: ${report.ok ? 'PASS' : 'FAIL'} — ${report.vectorsExecuted} vector(s) executed` +
      (report.reason ? ` [${report.reason}]` : ''),
  );
  for (const v of report.vectors) {
    if (v.pass) {
      lines.push(`  ✓ ${v.name}`);
      continue;
    }
    if (v.error) {
      lines.push(`  ✗ ${v.name} — client error: ${v.error}`);
      continue;
    }
    if (v.domLiteral) {
      lines.push(`  ✗ ${v.name} — DOM/pixel literal @ ${v.domLiteral.path}: ${v.domLiteral.why}`);
    }
    for (const c of v.classes) {
      if (c.pass !== true) lines.push(`  ✗ ${v.name} — §10(${c.id}) ${c.detail}`);
    }
  }
  if (report.vectorsExecuted === 0) {
    lines.push(`  ✗ no golden vectors found in ${report.vectorDir} (loud-fail, never a silent green)`);
  }
  return lines.join('\n');
}

// -----------------------------------------------------------------------------
// CLI. `--client <module>` is dynamic-imported (a runtime specifier, so the static
// import boundary stays clean) and must default-export a ConformanceClientFactory.
// -----------------------------------------------------------------------------

export interface CliArgs {
  vectorDir?: string;
  clientModule?: string;
  serverUrl?: string;
  /**
   * dev-scout (#70) seam: the external-endpoint contract recorded in
   * chord/REFACTOR-PLAN.md ("Vamp runner --endpoint contract") — `--endpoint
   * <ws-url>` grades a booted server directly over its `/ws` endpoint (chord/
   * frames.md) with NO `--client` module, for a non-JS server such as
   * chord-server-rs (#72). Parsed here as a STUB: the built-in verdict-level WS
   * client this flag will dispatch to is a follow-up implementation task (a
   * prerequisite of #72, not this scout); see the loud "not yet implemented"
   * path in `runCli` below.
   */
  endpoint?: string;
}

export function parseArgs(argv: string[]): CliArgs {
  const args: CliArgs = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--vectors') args.vectorDir = argv[++i];
    else if (a === '--client') args.clientModule = argv[++i];
    else if (a === '--server') args.serverUrl = argv[++i];
    else if (a === '--endpoint') args.endpoint = argv[++i];
  }
  return args;
}

/**
 * Run the CLI: resolve the client factory (dynamic import of `--client`), grade the
 * `--vectors` directory, print the report, and return the process exit code (0 =
 * conformant, 1 = any failure or zero vectors). Injectable `client`/`log` keep it
 * unit-testable without spawning a process.
 */
export async function runCli(
  argv: string[],
  deps: { client?: ConformanceClient; log?: (s: string) => void; out?: (s: string) => void } = {},
): Promise<{ code: number; report: ConformanceReport }> {
  const args = parseArgs(argv);
  const log = deps.log ?? ((s: string) => process.stderr.write(s + '\n'));
  const out = deps.out ?? ((s: string) => process.stdout.write(s + '\n'));
  const vectorDir = args.vectorDir ?? '';

  if (!vectorDir) {
    log('[conformance-runner] usage: --vectors <dir> --client <module> [--server <url>] | --vectors <dir> --endpoint <ws-url>');
    return { code: 1, report: { ok: false, vectorsExecuted: 0, vectors: [], reason: 'zero-vectors', vectorDir } };
  }

  let client = deps.client;
  if (!client) {
    // dev-scout (#70) stub: `--endpoint <ws-url>` is the recorded external-endpoint
    // seam (chord/REFACTOR-PLAN.md "Vamp runner --endpoint contract") for grading a
    // booted server directly over /ws with no `--client` module — the shape #72
    // (chord-server-rs over the wire) needs. The built-in verdict-level WS client it
    // dispatches to is a follow-up implementation task, not this scout's scope,
    // so this loud-fails rather than silently no-op-passing.
    if (args.endpoint && !args.clientModule) {
      log(
        `[conformance-runner] --endpoint ${args.endpoint} is a recorded seam (chord/REFACTOR-PLAN.md) with no ` +
          'built-in WS client wired yet; pass --client <module> instead until that follow-up implementation lands',
      );
      return { code: 1, report: { ok: false, vectorsExecuted: 0, vectors: [], reason: 'client-error', vectorDir } };
    }
    if (!args.clientModule) {
      log('[conformance-runner] --client <module> is required (a module default-exporting a ConformanceClientFactory)');
      return { code: 1, report: { ok: false, vectorsExecuted: 0, vectors: [], reason: 'client-error', vectorDir } };
    }
    // `import()` resolves relative/bare specifiers against THIS module's URL, so a
    // cwd-relative path like `testkit/clients/verdict-client.ts` (the documented
    // invocation) would fail. Resolve non-absolute, non-`file:`, path-like specifiers
    // against process.cwd() first; leave absolute paths and bare package specifiers
    // (no path separator) untouched so `import()` can resolve them normally.
    const m = args.clientModule;
    const spec =
      isAbsolute(m) || m.startsWith('file:') || !(m.includes('/') || m.includes('\\'))
        ? m
        : pathToFileURL(resolve(process.cwd(), m)).href;
    const mod: any = await import(spec);
    const factory: ConformanceClientFactory = mod?.default ?? mod;
    client = await factory.open({ serverUrl: args.serverUrl });
  }

  const report = await runConformance({ vectorDir, client });
  out(JSON.stringify(report));
  log(formatReport(report));
  return { code: report.ok ? 0 : 1, report };
}

// Direct invocation (`bun testkit/conformance-runner.ts ...`). Guarded so importing
// this module for the library API never triggers a process exit.
if ((import.meta as any).main) {
  runCli(process.argv.slice(2)).then(({ code }) => process.exit(code));
}

export default { runConformance, loadVectors, runCli, formatReport, parseArgs };
