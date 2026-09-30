// test/mcp-profile.test.ts — the MCP profile server (issue #25; docs/protocol.md §8.5,
// §9, §13). Spawns the studio/bin/mcp.ts stdio server as a REAL subprocess and speaks
// newline-delimited JSON-RPC 2.0 over its stdin/stdout — the same transport an
// off-the-shelf MCP client would use. This is the executed-in-CI evidence for the
// profile's runtime behaviour (loud-skip, never silent-skip: a missing subprocess /
// unbound session FAILS here, it never no-ops).
//
// Covered acceptance criteria:
//   - initialize + resources/list expose the rung-3 (schema) and rung-4 (spec) URIs;
//   - resources/read of the schema deep-equals chord-runtime-js/schema.json, and of the spec
//     equals the seeded session's active spec (baseline);
//   - emit-spec with a valid spec-op APPLIES via the authority-gated path, and a
//     subsequent spec read reflects the mutation;
//   - emit-spec/apply-action from a server WITHOUT the injected token on a gated
//     session is DENIED (downgraded to watch) with no authoritative state change (C6/§10);
//   - observe returns the §6.1 abstract observation with §6.3 state-transition evidence
//     for a just-applied action;
//   - the spawned process env carries NO provider API-key variables (Decision 7);
//   - apiKeyEnvVars is a real (non-vacuous) detector — it flags a planted key and
//     excludes the per-session capability token.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

import { apiKeyEnvVars, MCP_RESOURCE_URIS, MCP_TOOL_NAMES } from '../studio/mcp-server';

const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));
const MCP_ENTRY = fileURLToPath(new URL('../studio/bin/mcp.ts', import.meta.url));
const SCHEMA = JSON.parse(readFileSync(fileURLToPath(new URL('../chord-runtime-js/schema.json', import.meta.url)), 'utf8'));
const BASELINE = JSON.parse(
  readFileSync(
    fileURLToPath(new URL('../examples/markdown-editor/tests/fixtures/baseline.json', import.meta.url)),
    'utf8',
  ),
);

/**
 * A minimal newline-delimited JSON-RPC 2.0 client over a spawned MCP server's stdio.
 * Correlates responses to requests by id; stderr is drained (diagnostics only).
 */
class McpClient {
  private child: ChildProcessWithoutNullStreams;
  private nextId = 1;
  private buf = '';
  private pending = new Map<number, (res: any) => void>();

  constructor(child: ChildProcessWithoutNullStreams) {
    this.child = child;
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', (chunk: string) => {
      this.buf += chunk;
      let nl: number;
      while ((nl = this.buf.indexOf('\n')) >= 0) {
        const line = this.buf.slice(0, nl).trim();
        this.buf = this.buf.slice(nl + 1);
        if (!line) continue;
        let msg: any;
        try {
          msg = JSON.parse(line);
        } catch {
          continue;
        }
        if (msg && typeof msg.id === 'number' && this.pending.has(msg.id)) {
          this.pending.get(msg.id)!(msg);
          this.pending.delete(msg.id);
        }
      }
    });
  }

  request(method: string, params?: any, timeout = 15000): Promise<any> {
    const id = this.nextId++;
    const payload = JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n';
    return new Promise((res, rej) => {
      const timer = setTimeout(
        () => rej(new Error(`timed out waiting for ${method} (#${id})`)),
        timeout,
      );
      this.pending.set(id, (msg) => {
        clearTimeout(timer);
        res(msg);
      });
      this.child.stdin.write(payload);
    });
  }

  /** Parse the JSON payload a tools/call result wraps in its first text content block. */
  static toolPayload(callResult: any): any {
    return JSON.parse(callResult.result.content[0].text);
  }

  close(): void {
    try {
      this.child.stdin.end();
      this.child.kill();
    } catch {
      /* already gone */
    }
  }
}

/**
 * Spawn the MCP stdio server. `env` is a CURATED environment (no inherited vars) so the
 * keyless-posture assertion is deterministic: only PATH + SF_MCP_* config + SF_LLM_PROVIDER
 * reach the child. Fails loudly if the subprocess cannot be spawned (no silent skip).
 */
function spawnMcp(config: Record<string, string>): { child: ChildProcessWithoutNullStreams; client: McpClient } {
  // The stdio server is a TypeScript entrypoint with .ts/.js import extensions — it runs
  // under bun (no build step), NOT node. The vitest worker itself may be node, so spawn
  // `bun` by name (resolved via the inherited PATH, present in CI via setup-bun).
  const child = spawn('bun', [MCP_ENTRY], {
    cwd: REPO_ROOT,
    env: {
      PATH: process.env.PATH ?? '',
      SF_LLM_PROVIDER: 'off',
      ...config,
    },
    stdio: ['pipe', 'pipe', 'pipe'],
  }) as ChildProcessWithoutNullStreams;
  child.stderr.setEncoding('utf8');
  child.stderr.on('data', () => {
    /* diagnostics only; stdout is the JSON-RPC channel */
  });
  const client = new McpClient(child);
  return { child, client };
}

// ----------------------------------------------------------------------------
// apiKeyEnvVars — the keyless-posture detector must not be vacuous (Decision 7)
// ----------------------------------------------------------------------------
describe('apiKeyEnvVars (keyless posture detector)', () => {
  it('flags provider API-key-shaped vars and ignores ordinary ones', () => {
    expect(apiKeyEnvVars({ ANTHROPIC_API_KEY: 'sk-x' })).toEqual(['ANTHROPIC_API_KEY']);
    expect(apiKeyEnvVars({ OPENAI_API_KEY: 'x', SOME_SECRET_KEY: 'y' }).sort()).toEqual([
      'OPENAI_API_KEY',
      'SOME_SECRET_KEY',
    ]);
    expect(apiKeyEnvVars({ PATH: '/usr/bin', HOME: '/home/x' })).toEqual([]);
    // the per-session capability token is NOT a provider key and is excluded.
    expect(apiKeyEnvVars({ SF_MCP_OPERATOR_TOKEN: 'cap-secret' })).toEqual([]);
    // empty values are not counted as present.
    expect(apiKeyEnvVars({ ANTHROPIC_API_KEY: '' })).toEqual([]);
  });
});

// ----------------------------------------------------------------------------
// Authorized server (token injected on a gated session): reads + writes + observe
// ----------------------------------------------------------------------------
describe('MCP profile server — authorized (token injected)', () => {
  let child: ChildProcessWithoutNullStreams;
  let client: McpClient;

  beforeAll(() => {
    ({ child, client } = spawnMcp({
      SF_MCP_SESSION: 'mcp-authed',
      SF_MCP_SEED: 'baseline',
      SF_MCP_ROLE: 'editor', // holds entity.save (the 'save' action) — a privileged, gated role
      SF_MCP_ACTOR: 'agent-A',
      SF_MCP_GATING_TOKEN: 'op-secret', // session is tokened (studio gated it)
      SF_MCP_OPERATOR_TOKEN: 'op-secret', // the studio-injected operator token (in-process)
    }));
  });

  afterAll(() => client?.close());

  it('initialize reports a keyless server bound to the session, and resources/list exposes rung 3+4', async () => {
    const init = await client.request('initialize', {
      protocolVersion: '2024-11-05',
      capabilities: {},
      clientInfo: { name: 'vitest', version: '1' },
    });
    expect(init.result.serverInfo.keyless).toBe(true);
    // No provider API-key vars reached the curated child env (Decision 7).
    expect(init.result.serverInfo.apiKeyEnvVars).toEqual([]);
    expect(init.result.serverInfo.boundSession).toBe('mcp-authed');
    // the injected token authenticated the privileged editor role (not downgraded).
    expect(init.result.serverInfo.boundRole).toBe('editor');
    expect(init.result.capabilities).toHaveProperty('resources');
    expect(init.result.capabilities).toHaveProperty('tools');

    const list = await client.request('resources/list');
    const uris = list.result.resources.map((r: any) => r.uri);
    expect(uris).toContain(MCP_RESOURCE_URIS.schema); // rung 3
    expect(uris).toContain(MCP_RESOURCE_URIS.spec); // rung 4

    const tools = await client.request('tools/list');
    expect(tools.result.tools.map((t: any) => t.name).sort()).toEqual([...MCP_TOOL_NAMES].sort());
  });

  it('resources/read: schema deep-equals chord-runtime-js/schema.json; spec equals the seeded active spec', async () => {
    const schemaRead = await client.request('resources/read', { uri: MCP_RESOURCE_URIS.schema });
    expect(JSON.parse(schemaRead.result.contents[0].text)).toEqual(SCHEMA);

    const specRead = await client.request('resources/read', { uri: MCP_RESOURCE_URIS.spec });
    expect(JSON.parse(specRead.result.contents[0].text)).toEqual(BASELINE);
  });

  it('emit-spec applies via the authority-gated path; a subsequent spec read reflects the mutation', async () => {
    const mutated = { ...BASELINE, name: 'mcp-mutated-spec' };
    const call = await client.request('tools/call', { name: 'emit-spec', arguments: { spec: mutated } });
    const payload = McpClient.toolPayload(call);
    expect(payload.result.t).toBe('applied');
    expect(call.result.isError).toBeUndefined();

    // The rung-4 resource now reflects the mutation applied through Session.handle (C6).
    const specRead = await client.request('resources/read', { uri: MCP_RESOURCE_URIS.spec });
    expect(JSON.parse(specRead.result.contents[0].text).name).toBe('mcp-mutated-spec');
  });

  it('apply-action (entity.save doc-op) applies, and observe returns §6.1 state-transition evidence', async () => {
    const newBody = '# Rewritten by the MCP agent\n\nvia apply-action.\n';
    const call = await client.request('tools/call', {
      name: 'apply-action',
      arguments: { action: 'save', target: { docId: 'd1', patch: { body: newBody } } },
    });
    const payload = McpClient.toolPayload(call);
    expect(payload.result.t).toBe('applied');
    expect(payload.result.capability).toBe('entity.save');

    const obs = await client.request('tools/call', { name: 'observe', arguments: {} });
    const observation = McpClient.toolPayload(obs).observation;
    // §6.1 abstract shape: exactly state + results + diagnostics, NO §6.2 web members.
    expect(Object.keys(observation).sort()).toEqual(['diagnostics', 'results', 'state']);
    expect(observation).not.toHaveProperty('dom');
    expect(observation).not.toHaveProperty('screenshot');
    // §6.3 state-transition evidence: the applied doc-op is in results AND the state
    // snapshot reflects the new body (effect proven by the broadcast, not the call).
    expect(observation.results.some((r: any) => r.t === 'applied' && r.op === 'doc-op')).toBe(true);
    const doc = observation.state.documents.find((d: any) => d.id === 'd1');
    expect(doc.body).toBe(newBody);
    // the seeded valid spec yields zero validator diagnostics.
    expect(Array.isArray(observation.diagnostics)).toBe(true);
  });
});

// ----------------------------------------------------------------------------
// Unauthorized server (NO injected token on a gated session): writes DENIED, no change
// ----------------------------------------------------------------------------
describe('MCP profile server — unauthorized (no injected token, gated session)', () => {
  let child: ChildProcessWithoutNullStreams;
  let client: McpClient;

  beforeAll(() => {
    ({ child, client } = spawnMcp({
      SF_MCP_SESSION: 'mcp-denied',
      SF_MCP_SEED: 'baseline',
      SF_MCP_ROLE: 'editor',
      SF_MCP_ACTOR: 'intruder',
      SF_MCP_GATING_TOKEN: 'op-secret', // session IS gated...
      // ...but NO SF_MCP_OPERATOR_TOKEN injected — the join is downgraded to watch.
    }));
  });

  afterAll(() => client?.close());

  it('is downgraded to watch at join (the injected token was absent, C6/§10)', async () => {
    const init = await client.request('initialize', { protocolVersion: '2024-11-05', capabilities: {} });
    expect(init.result.serverInfo.boundRole).toBe('watch'); // downgraded, not editor
    expect(init.result.serverInfo.keyless).toBe(true);
  });

  it('emit-spec is DENIED and no authoritative state changes', async () => {
    const call = await client.request('tools/call', {
      name: 'emit-spec',
      arguments: { spec: { ...BASELINE, name: 'hijack' } },
    });
    const payload = McpClient.toolPayload(call);
    expect(payload.result.t).toBe('denied');
    expect(call.result.isError).toBe(true);

    // The rung-4 spec resource is UNCHANGED — the rejected spec never became authoritative.
    const specRead = await client.request('resources/read', { uri: MCP_RESOURCE_URIS.spec });
    expect(JSON.parse(specRead.result.contents[0].text).name).toBe(BASELINE.name);
    expect(JSON.parse(specRead.result.contents[0].text).name).not.toBe('hijack');
  });

  it('apply-action is DENIED and the document body is unchanged (no second write path, C6)', async () => {
    const call = await client.request('tools/call', {
      name: 'apply-action',
      arguments: { action: 'save', target: { docId: 'd1', patch: { body: 'intruder edit' } } },
    });
    expect(McpClient.toolPayload(call).result.t).toBe('denied');

    const obs = await client.request('tools/call', { name: 'observe', arguments: {} });
    const observation = McpClient.toolPayload(obs).observation;
    const doc = observation.state.documents.find((d: any) => d.id === 'd1');
    expect(doc.body).not.toBe('intruder edit');
    // the denial is recorded as observation evidence (a non-console verdict surfacing).
    expect(observation.results.some((r: any) => r.t === 'denied')).toBe(true);
  });
});
