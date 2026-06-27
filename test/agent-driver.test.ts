// test/agent-driver.test.ts — the generation PROCESS (CONTRACTS §8/§10, C3/C4/C9).
//
// Exercises agent/driver.ts with the INJECTED runAgent seam (no CLI spawned) and an
// injected validateSpec, so the validate -> one-repair loop, JSON extraction, prompt
// construction (whitelist + seed summary + diagnostics feedback), and resolvePrompt are
// all deterministic and offline. Loud-skip: no skip branches.
import { describe, it, expect } from 'vitest';
import { writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { generateSpec, resolvePrompt } from '../agent/driver';
import type { runAgentCLI } from '../agent/llm-cli';

const SCHEMA = { $defs: { componentName: { enum: ['stack', 'outline', 'text', 'data-table'] } } };

/** A runAgent that yields the given texts in order (last repeats), recording its inputs. */
function scriptedAgent(texts: string[]): {
  run: typeof runAgentCLI;
  prompts: string[];
  systems: string[];
} {
  const prompts: string[] = [];
  const systems: string[] = [];
  let i = 0;
  const run = (async (opts: any) => {
    prompts.push(opts.prompt);
    systems.push(opts.system ?? '');
    const text = texts[Math.min(i, texts.length - 1)];
    i += 1;
    return { text, backend: 'fake', model: 'fake-model', durationMs: 1 };
  }) as unknown as typeof runAgentCLI;
  return { run, prompts, systems };
}

const okValidator = () => ({ ok: true, diagnostics: [] });
function pickyValidator(isOk: (spec: any) => boolean) {
  return (spec: any) => (isOk(spec) ? { ok: true, diagnostics: [] } : { ok: false, diagnostics: [{ kind: 'unknown-component', message: 'bad node', path: 'surfaces.desktop' }] });
}

describe('generateSpec — happy path', () => {
  it('returns a valid spec on the first attempt with backend/model threaded through', async () => {
    const { run } = scriptedAgent(['{"name":"a","runtimeVersion":"1"}']);
    const r = await generateSpec({ prompt: 'add nav', schema: SCHEMA, registry: {}, validateSpec: okValidator, runAgent: run });
    expect(r.valid).toBe(true);
    expect(r.attempts).toBe(1);
    expect(r.spec.name).toBe('a');
    expect(r.backend).toBe('fake');
    expect(r.model).toBe('fake-model');
  });

  it('parses JSON out of fenced/prose output', async () => {
    const { run } = scriptedAgent(['Sure! ```json\n{"name":"b"}\n``` done']);
    const r = await generateSpec({ prompt: 'p', schema: SCHEMA, registry: {}, validateSpec: okValidator, runAgent: run });
    expect(r.valid).toBe(true);
    expect(r.spec.name).toBe('b');
  });
});

describe('generateSpec — validate -> one repair (C9)', () => {
  it('repairs once on diagnostics and feeds them back into the next prompt', async () => {
    const { run, prompts } = scriptedAgent(['{"bad":true}', '{"good":true}']);
    const validate = pickyValidator((s) => s.good === true);
    const r = await generateSpec({ prompt: 'p', schema: SCHEMA, registry: {}, validateSpec: validate, runAgent: run, maxRepairs: 1 });
    expect(r.attempts).toBe(2);
    expect(r.valid).toBe(true);
    expect(r.spec.good).toBe(true);
    // the repair prompt must carry the failed-validation feedback + the diagnostic kind
    expect(prompts).toHaveLength(2);
    expect(prompts[1]).toMatch(/FAILED VALIDATION/);
    expect(prompts[1]).toMatch(/unknown-component/);
  });

  it('gives up after maxRepairs and returns the invalid result (valid:false)', async () => {
    const { run } = scriptedAgent(['{"bad":1}', '{"bad":2}', '{"bad":3}']);
    const validate = pickyValidator(() => false);
    const r = await generateSpec({ prompt: 'p', schema: SCHEMA, registry: {}, validateSpec: validate, runAgent: run, maxRepairs: 1 });
    expect(r.attempts).toBe(2); // 1 + 1 repair
    expect(r.valid).toBe(false);
    expect(r.diagnostics[0].kind).toBe('unknown-component');
  });

  it('maxRepairs:0 makes exactly one attempt', async () => {
    const { run } = scriptedAgent(['{"bad":1}']);
    const r = await generateSpec({ prompt: 'p', schema: SCHEMA, registry: {}, validateSpec: pickyValidator(() => false), runAgent: run, maxRepairs: 0 });
    expect(r.attempts).toBe(1);
    expect(r.valid).toBe(false);
  });

  it('treats unparseable output as a schema diagnostic and repairs', async () => {
    const { run } = scriptedAgent(['no json at all', 'still nothing']);
    const r = await generateSpec({ prompt: 'p', schema: SCHEMA, registry: {}, validateSpec: okValidator, runAgent: run, maxRepairs: 1 });
    expect(r.valid).toBe(false);
    expect(r.attempts).toBe(2);
    expect(r.spec).toBeNull();
    expect(r.diagnostics[0].kind).toBe('schema');
    expect(r.diagnostics[0].message).toMatch(/no parseable JSON/);
  });
});

describe('generateSpec — prompt construction (C3/C4)', () => {
  it('system prompt lists ONLY the schema whitelist and demands JSON-only', async () => {
    const { run, systems } = scriptedAgent(['{"name":"a"}']);
    await generateSpec({ prompt: 'p', schema: SCHEMA, registry: {}, validateSpec: okValidator, runAgent: run });
    expect(systems[0]).toMatch(/stack/);
    expect(systems[0]).toMatch(/outline/);
    expect(systems[0]).toMatch(/data-table/);
    expect(systems[0]).toMatch(/ONLY a single JSON object/);
    expect(systems[0]).toMatch(/NEVER inline literal data/);
  });

  it('user prompt includes the task, the base spec, and a seed summary (not raw values)', async () => {
    const { run, prompts } = scriptedAgent(['{"name":"a"}']);
    await generateSpec({
      prompt: 'TASK_MARKER',
      schema: SCHEMA,
      registry: {},
      validateSpec: okValidator,
      runAgent: run,
      baseSpec: { name: 'baseline-app' },
      seed: { documents: [{ id: 'd1', title: 'Intro', headings: ['h1'] }] },
    });
    expect(prompts[0]).toMatch(/TASK_MARKER/);
    expect(prompts[0]).toMatch(/baseline-app/);
    expect(prompts[0]).toMatch(/documents: 1 item/); // seed summarized by shape, not dumped
    expect(prompts[0]).toMatch(/ids: \[d1\]/);
  });
});

describe('resolvePrompt', () => {
  it('uses an inline prompt (trimmed)', async () => {
    expect(await resolvePrompt({ prompt: '  build it  ' })).toBe('build it');
  });

  it('reads a prompt file (trimmed) and prefers it over an inline prompt', async () => {
    const f = join(tmpdir(), `sf-prompt-${process.pid}-${Math.random().toString(36).slice(2)}.md`);
    await writeFile(f, '# Task\nadd a nav surface\n');
    try {
      expect(await resolvePrompt({ promptFile: f, prompt: 'ignored' })).toBe('# Task\nadd a nav surface');
    } finally {
      await rm(f, { force: true });
    }
  });

  it('throws when neither prompt nor promptFile is given', async () => {
    await expect(resolvePrompt({})).rejects.toThrow(/requires/);
  });
});
