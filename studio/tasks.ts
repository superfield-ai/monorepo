// studio/tasks.ts — STUDIO TOOLING: multi-session task manifest + concurrency pool
// (CONTRACTS §10 `--tasks`/`--concurrency`, Decision 18/19). Pure and transport-free
// so it is unit-testable WITHOUT booting a server or a browser (test/tasks.test.ts):
// studio/bin/studio.ts reads the manifest file, hands the text here, and drives the
// resulting task list through `mapWithConcurrency`.
//
// A manifest describes many PROMPTS to run as concurrent sessions against the ONE
// active project (the server has a single fixturesDir, §1); each task varies the
// prompt, not the project. Malformed input FAILS LOUD (no silent skip / no false
// green, test-coverage policy) — a bad manifest never quietly runs zero tasks.

import { isAbsolute, resolve } from 'node:path';

/** One normalized studio task = one concurrent session (its own token + watch URL). */
export interface StudioTask {
  // Unique session id (also the registry key + watch `?session=`). Derived from the
  // task's `id` if given, else `${idBase}-${n}`; de-duplicated across the manifest.
  id: string;
  // Human label shown in the session registry (markAgent). Defaults to the id.
  label: string;
  // Exactly one of prompt / promptFile is set (promptFile resolved to an absolute path).
  prompt?: string;
  promptFile?: string;
  // Whether to write the version-of-record fixture on completion (C15); per-task
  // overridable, else the run-wide default.
  publish: boolean;
  // Fixture base name to publish under (C15); per-task overridable, else the default.
  publishName: string;
}

/** Defaults a manifest task inherits when it does not override them. */
export interface TaskDefaults {
  idBase: string; // session id stem for tasks without an explicit id (e.g. 'studio')
  publish: boolean;
  publishName: string;
  // Directory the manifest lives in — relative `promptFile` paths resolve against it.
  baseDir: string;
}

/**
 * Parse a manifest's TEXT into a raw task array. Accepts three shapes so a manifest is
 * easy to hand-author:
 *   - a JSON array:            `[ {…}, {…} ]`
 *   - an object with `tasks`:  `{ "tasks": [ {…} ] }`
 *   - JSONL (one JSON object per non-blank line), which also tolerates a leading
 *     `[`/`]` array framing so a pretty-printed array with one-object-per-line still
 *     parses — but the primary contract is one object per line.
 * Throws (LOUD) on unparseable input or a non-array/tasks-less top level.
 */
export function parseManifestText(text: string): any[] {
  const trimmed = (text ?? '').trim();
  if (!trimmed) throw new Error('[studio/tasks] manifest is empty');

  // Try whole-document JSON first (array or { tasks: [...] }).
  try {
    const doc = JSON.parse(trimmed);
    if (Array.isArray(doc)) return doc;
    if (doc && typeof doc === 'object' && Array.isArray(doc.tasks)) return doc.tasks;
    throw new Error(
      '[studio/tasks] manifest JSON must be an array or an object with a `tasks` array',
    );
  } catch (err) {
    // Not a single JSON document — fall through to JSONL (one object per line).
    if (err instanceof Error && err.message.startsWith('[studio/tasks]')) throw err;
  }

  const rows: any[] = [];
  const lines = trimmed.split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    let line = lines[i].trim();
    if (!line) continue;
    // Tolerate array framing / trailing commas so a pretty-printed array-per-line works.
    if (line === '[' || line === ']') continue;
    line = line.replace(/,\s*$/, '');
    if (!line) continue;
    try {
      rows.push(JSON.parse(line));
    } catch {
      throw new Error(`[studio/tasks] manifest line ${i + 1} is not valid JSON: ${line}`);
    }
  }
  if (!rows.length) throw new Error('[studio/tasks] manifest contained no tasks');
  return rows;
}

/**
 * Normalize raw manifest rows into {@link StudioTask}s: fill defaults, resolve
 * `promptFile` paths against the manifest dir, assign + de-duplicate session ids, and
 * VALIDATE that each task carries exactly one prompt source. Throws (LOUD) on any
 * malformed task so a typo never silently drops a session.
 */
export function normalizeTasks(rows: any[], defaults: TaskDefaults): StudioTask[] {
  if (!Array.isArray(rows) || rows.length === 0) {
    throw new Error('[studio/tasks] manifest has no tasks');
  }
  const seen = new Set<string>();
  const tasks: StudioTask[] = [];
  rows.forEach((raw, i) => {
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
      throw new Error(`[studio/tasks] task ${i + 1} is not an object`);
    }
    const hasPrompt = typeof raw.prompt === 'string' && raw.prompt.trim();
    const hasFile = typeof raw.promptFile === 'string' && raw.promptFile.trim();
    if (!hasPrompt && !hasFile) {
      throw new Error(`[studio/tasks] task ${i + 1} needs a \`prompt\` or \`promptFile\``);
    }
    if (hasPrompt && hasFile) {
      throw new Error(
        `[studio/tasks] task ${i + 1} sets BOTH \`prompt\` and \`promptFile\` — pick one`,
      );
    }

    // Session id: explicit `id` (validated), else a stable `${idBase}-${n}` stem.
    let id: string;
    if (typeof raw.id === 'string' && raw.id.trim()) {
      id = raw.id.trim();
    } else {
      id = `${defaults.idBase}-${i + 1}`;
    }
    if (seen.has(id)) {
      throw new Error(`[studio/tasks] duplicate task id '${id}' (task ${i + 1})`);
    }
    seen.add(id);

    const promptFile = hasFile
      ? isAbsolute(raw.promptFile)
        ? raw.promptFile
        : resolve(defaults.baseDir, raw.promptFile)
      : undefined;

    tasks.push({
      id,
      label: typeof raw.label === 'string' && raw.label.trim() ? raw.label.trim() : id,
      prompt: hasPrompt ? raw.prompt.trim() : undefined,
      promptFile,
      publish: typeof raw.publish === 'boolean' ? raw.publish : defaults.publish,
      publishName:
        typeof raw.publishName === 'string' && raw.publishName.trim()
          ? raw.publishName.trim()
          : defaults.publishName,
    });
  });
  return tasks;
}

/** Parse + normalize in one step (the studio bin path). */
export function parseManifest(text: string, defaults: TaskDefaults): StudioTask[] {
  return normalizeTasks(parseManifestText(text), defaults);
}

/** Outcome of one worker in {@link mapWithConcurrency} — success value or the error. */
export type PoolResult<R> =
  | { status: 'fulfilled'; value: R; index: number }
  | { status: 'rejected'; reason: unknown; index: number };

/**
 * Run `worker` over `items` with at most `concurrency` in flight at once, preserving
 * input order in the result array. NEVER rejects: a worker that throws is captured as a
 * `rejected` result so one failed session cannot abort the whole batch (the caller
 * decides how to surface failures — LOUDLY, per the test-coverage policy). `concurrency`
 * is clamped to `[1, items.length]`.
 */
export async function mapWithConcurrency<T, R>(
  items: T[],
  concurrency: number,
  worker: (item: T, index: number) => Promise<R>,
): Promise<PoolResult<R>[]> {
  const results: PoolResult<R>[] = new Array(items.length);
  if (items.length === 0) return results;
  const limit = Math.max(1, Math.min(Math.floor(concurrency) || 1, items.length));

  let next = 0;
  async function runOne(): Promise<void> {
    while (true) {
      const index = next++;
      if (index >= items.length) return;
      try {
        const value = await worker(items[index], index);
        results[index] = { status: 'fulfilled', value, index };
      } catch (reason) {
        results[index] = { status: 'rejected', reason, index };
      }
    }
  }

  await Promise.all(Array.from({ length: limit }, () => runOne()));
  return results;
}

export default { parseManifest, parseManifestText, normalizeTasks, mapWithConcurrency };
