// studio/mcp-server.ts
//
// STUDIO TOOLING — the Model Context Protocol (MCP) profile server (issue #25;
// docs/protocol.md §8.5, §9, §13). It is the protocol's principal agent-facing
// adoption surface: an off-the-shelf MCP-capable agent can list/read the context
// ladder as resources and drive the app through three tools, with NO bespoke glue
// and NO API key (Decision 7). Like every studio concern it composes ONTO the pure
// framework hub and NEVER opens a second write path (C6): every mutating tool routes
// through the SAME authority-gated session path (`hub.route` → `Session.handle`) the
// browser store uses.
//
// Transport (OQ1, resolved by scout #30): a hand-rolled, minimal, newline-delimited
// JSON-RPC 2.0 dialogue over a byte stream — NOT `@modelcontextprotocol/sdk`. The
// repo posture is minimal-dependency / no-build / keyless, the surface is small
// (initialize, resources/list, resources/read, tools/list, tools/call for 3 tools),
// and the server binds an ALREADY-RUNNING in-process hub session, which the SDK's
// spawn-oriented transport does not model cleanly. NO new runtime dependency is
// added — Node built-ins only.
//
// Scope (OQ2, resolved by scout #30): v1 = rung 3 (`chord-runtime-js/schema.json`) + rung 4
// (the active spec) as READ resources, plus the `observe` tool returning the §6.1
// `AbstractObservation` (adapted from agent/consumer.ts — one shared shape, never a
// second) with §6.3 state-transition evidence. NO browser-attach path for rungs 5-6
// (DOM/screenshot) — that is the §6.2 web surface-class profile, deferred.
//
// Trust boundary (OQ3, resolved by scout #30): the studio INJECTS the per-session
// operator token into the spawned server process; it is held IN-PROCESS and presented
// once at the authority-gated join — it is NEVER a tool-call argument (that would leak
// the secret into transcripts and let a client assert its own authority, which C6/§8/
// §10 forbid). Keyless posture (Decision 7): the operator token is a per-session
// capability secret, not a provider API key — see `apiKeyEnvVars`.

import { readFileSync } from 'node:fs';

import type { SessionHub } from '../server/hub';
import type { Client, Session } from '../server/session';
import type { StudioExt } from './server-ext';
// The §6.1 abstract observation contract is DEFINED ONCE in agent/consumer.ts
// (scout seam #30). The MCP `observe` tool ADAPTS that shape — it never declares a
// second observation/invoke shape.
import type {
  AbstractObservation,
  CapabilityResult,
  Diagnostic,
  StateSnapshot,
} from '../agent/consumer';
// chord-runtime-js/ stays JS (no build step) — keep the .js extension on this import.
import { validateSpec } from '../chord-runtime-js/validator.js';

// ---- ladder resources + protocol tools (docs/protocol.md §8.5, §9) -----------

/**
 * The context-ladder rungs the MCP profile exposes as READ resources (protocol §9):
 * rung 3 (schema rules) and rung 4 (the domain spec). Rungs 5-6 (DOM/screenshot) are
 * the §6.2 web surface-class profile and are deferred (OQ2). These URIs are part of
 * the profile's public contract — documented in protocol.md §8.5 and asserted by CI.
 */
export const MCP_RESOURCE_URIS = {
  /** Rung 3 — `chord-runtime-js/schema.json`: what is LEGAL (the normative schema, §3-§4). */
  schema: 'superfield://ladder/rung3/schema',
  /** Rung 4 — the active domain spec: what IS (the normative wire, §3). */
  spec: 'superfield://ladder/rung4/spec',
} as const;

/**
 * The three protocol tools (protocol §9, §13). `emit-spec` and `apply-action` are
 * WRITES routed through the authority-gated session path (C6); `observe` is a read
 * returning the §6.1 abstract observation. These names are the profile's public
 * contract — documented in protocol.md §8.5 and asserted by CI.
 */
export const MCP_TOOL_NAMES = ['emit-spec', 'apply-action', 'observe'] as const;
export type McpToolName = (typeof MCP_TOOL_NAMES)[number];

// A conservative match for provider-API-key-shaped env var names. The keyless posture
// (Decision 7) forbids the MCP server from depending on ANY of these: it authenticates
// its writes with the studio-injected per-session capability TOKEN, never a model key.
const API_KEY_ENV_RE = /(^|_)(API_?KEY|SECRET_?KEY|ACCESS_?TOKEN)$|_TOKEN$|_KEY$/i;
// Provider-name-scoped keys that do not match the generic suffix rule above.
const API_KEY_ENV_NAMES = new Set([
  'ANTHROPIC_API_KEY',
  'OPENAI_API_KEY',
  'OPENAI_KEY',
  'GEMINI_API_KEY',
  'GOOGLE_API_KEY',
  'GROQ_API_KEY',
  'MISTRAL_API_KEY',
  'COHERE_API_KEY',
]);

/**
 * The names of any provider-API-key-shaped variables present in `env` (Decision 7,
 * keyless posture). The studio spawns the MCP server WITHOUT provider keys; this pure
 * function lets the server self-report (initialize `serverInfo.keyless`) and a test
 * assert the spawned process env carries none. The per-session operator TOKEN is a
 * capability secret injected on a DEDICATED var (`SF_MCP_OPERATOR_TOKEN`) that is
 * deliberately excluded — it is not a provider API key.
 */
export function apiKeyEnvVars(env: Record<string, string | undefined> = {}): string[] {
  const out: string[] = [];
  for (const name of Object.keys(env)) {
    if (name === 'SF_MCP_OPERATOR_TOKEN' || name === 'SF_MCP_GATING_TOKEN') continue;
    if (env[name] == null || env[name] === '') continue;
    if (API_KEY_ENV_NAMES.has(name) || API_KEY_ENV_RE.test(name)) out.push(name);
  }
  return out.sort();
}

// ---- JSON-RPC 2.0 wire types (the minimal subset the profile speaks) ---------

export interface JsonRpcRequest {
  jsonrpc: '2.0';
  id?: string | number | null;
  method: string;
  params?: any;
}

export interface JsonRpcResponse {
  jsonrpc: '2.0';
  id: string | number | null;
  result?: any;
  error?: { code: number; message: string; data?: any };
}

// JSON-RPC standard error codes (only the ones this surface can emit).
const RPC_METHOD_NOT_FOUND = -32601;
const RPC_INVALID_PARAMS = -32602;

const PROTOCOL_VERSION = '2024-11-05';

export interface McpProfileServerOpts {
  hub: SessionHub;
  studio: StudioExt;
  /** The already-running hub session id this server binds. */
  session: string;
  /** The version-of-record fixture the session's active spec is seeded from (first joiner). */
  seed?: string | null;
  /** The bound actor id the server joins as (server-stamped identity, C6). */
  actor?: string;
  /** The privileged role the server claims at join (gated by the injected token, §8.3). */
  role?: string;
  /**
   * The studio-injected per-session operator token, held in-process and presented ONCE
   * at the authority-gated join (OQ3). It is NEVER accepted as a tool-call argument.
   * Absent/wrong on a tokened session => the join is downgraded to `watch` and every
   * write tool is denied with no state change (C6/§10).
   */
  token?: string | null;
  /** Absolute path to `chord-runtime-js/schema.json` (the rung-3 read resource). */
  schemaPath: string;
  /** `chord-runtime-js/registry.js` module (component/capability registry) for observe diagnostics. */
  registry?: any;
  name?: string;
  version?: string;
}

/**
 * A transport-agnostic in-memory client handle bound to one session. The hub speaks to
 * `{ actor, role, send }`; here `send` buffers every framework/studio frame so the MCP
 * tools can read the latest authoritative `state` and the per-op `denied`/`error`
 * verdicts (the SAME frames the browser store consumes over /ws).
 */
class BoundClient implements Client {
  actor: string | null = null;
  role = '';
  sessionId: string | null = null;
  session: Session | null = null;
  frames: any[] = [];
  send(obj: any): void {
    this.frames.push(obj);
  }
}

/**
 * The MCP profile server bound to one already-running hub session. Construct it, then
 * either call {@link McpProfileServer.handle} directly (in-process JSON-RPC) or wire it
 * to a byte stream with {@link serveStdio}. All writes route through `hub.route` — the
 * single authority-gated path (C6); this class adds no second write path.
 */
export class McpProfileServer {
  private readonly opts: Required<Omit<McpProfileServerOpts, 'registry'>> & {
    registry?: any;
  };
  private readonly client = new BoundClient();
  private schema: any;
  private readonly results: CapabilityResult[] = [];
  private joined = false;

  constructor(opts: McpProfileServerOpts) {
    this.opts = {
      hub: opts.hub,
      studio: opts.studio,
      session: opts.session,
      seed: opts.seed ?? null,
      actor: opts.actor ?? `mcp-${opts.session}`,
      role: opts.role ?? 'operator',
      token: opts.token ?? null,
      schemaPath: opts.schemaPath,
      registry: opts.registry,
      name: opts.name ?? 'superfield-mcp-profile',
      version: opts.version ?? '1',
    };
  }

  /**
   * Join the bound session through the authority-gated hub path (§8.3). The injected
   * operator token (if any) rides the join frame; the studio's `beforeJoin` keeps the
   * privileged role only if it authenticates, otherwise DOWNGRADES it to `watch`. The
   * join broadcasts the first authoritative `state`, satisfying observe's availability
   * condition (>=1 state broadcast, OQ2). Idempotent.
   */
  private ensureJoined(): void {
    if (this.joined) return;
    this.joined = true;
    const join: Record<string, any> = {
      t: 'join',
      session: this.opts.session,
      actor: this.opts.actor,
      role: this.opts.role,
    };
    if (this.opts.seed != null && this.opts.seed !== '') join.seed = this.opts.seed;
    // The operator token is presented at join ONLY — never per tool call (OQ3).
    if (this.opts.token != null && this.opts.token !== '') join.token = this.opts.token;
    this.opts.hub.route(this.client, join);
  }

  private loadSchema(): any {
    if (this.schema === undefined) {
      this.schema = JSON.parse(readFileSync(this.opts.schemaPath, 'utf8'));
    }
    return this.schema;
  }

  /** The latest authoritative `state` frame this bound client has received. */
  private latestState(): any | null {
    for (let i = this.client.frames.length - 1; i >= 0; i--) {
      if (this.client.frames[i]?.t === 'state') return this.client.frames[i];
    }
    return null;
  }

  private stateSnapshot(): StateSnapshot {
    const s = this.latestState();
    return {
      spec: (s && s.spec) ?? null,
      documents: (s && s.documents) ?? [],
      nav: (s && s.nav) ?? { docId: null, headingId: null },
      presence: (s && s.presence) ?? [],
    };
  }

  /**
   * Route ONE mutating op through the authority-gated session path (C6) and derive its
   * §6.1 capability result from the frames the server produced: a fresh `state` proves
   * it APPLIED (§6.3 — effect is proven by the broadcast, never by the call returning);
   * a `denied`/`error` frame proves the authority floor refused it. The result is
   * appended to the observation buffer (the non-console surfacing of a verdict, mirroring
   * chord-runtime-js/store.js `results`).
   */
  private routeOp(op: Record<string, any>, capability?: string): CapabilityResult {
    this.ensureJoined();
    const before = this.client.frames.length;
    this.opts.hub.route(this.client, { ...op, session: this.opts.session });
    let result: CapabilityResult = { t: 'applied', op: op.t, capability };
    let sawState = false;
    for (let i = before; i < this.client.frames.length; i++) {
      const f = this.client.frames[i];
      if (f?.t === 'state') sawState = true;
      else if (f?.t === 'denied') result = { t: 'denied', op: f.op ?? op.t, capability, reason: f.reason };
      else if (f?.t === 'error') result = { t: 'error', op: f.op ?? op.t, capability, reason: f.reason };
    }
    // A mutating op that produced no denial/error but also no fresh state is not proven
    // applied (loud honesty, §6.3) — record it as an error rather than a false success.
    if (result.t === 'applied' && !sawState) {
      result = { t: 'error', op: op.t, capability, reason: 'no-state-broadcast' };
    }
    this.results.push(result);
    return result;
  }

  /**
   * The §6.1 abstract observation (state snapshot + capability results + validator
   * diagnostics) with NO §6.2 web-surface members. This is the SAME shape agent/
   * consumer.ts defines — the MCP `observe` tool adapts it, never a second shape (OQ2).
   */
  observe(): AbstractObservation {
    this.ensureJoined();
    const state = this.stateSnapshot();
    let diagnostics: Diagnostic[] = [];
    if (state.spec) {
      const r = validateSpec(state.spec, {
        schema: this.loadSchema(),
        registry: this.opts.registry,
      });
      diagnostics = (r.diagnostics || []).map((d: any) => ({
        kind: d.kind,
        message: d.message,
        path: d.path,
      }));
    }
    return { state, results: [...this.results], diagnostics };
  }

  // ---- JSON-RPC dispatch ---------------------------------------------------

  private resourceList() {
    return {
      resources: [
        {
          uri: MCP_RESOURCE_URIS.schema,
          name: 'Rung 3 — schema rules (chord-runtime-js/schema.json)',
          description: 'What is legal: the normative domain-spec JSON Schema (protocol §3-§4).',
          mimeType: 'application/json',
        },
        {
          uri: MCP_RESOURCE_URIS.spec,
          name: 'Rung 4 — active domain spec',
          description: "What is: the bound session's active domain spec (protocol §3).",
          mimeType: 'application/json',
        },
      ],
    };
  }

  private resourceRead(uri: string) {
    if (uri === MCP_RESOURCE_URIS.schema) {
      return {
        contents: [
          { uri, mimeType: 'application/json', text: JSON.stringify(this.loadSchema()) },
        ],
      };
    }
    if (uri === MCP_RESOURCE_URIS.spec) {
      this.ensureJoined();
      const spec = this.stateSnapshot().spec;
      return {
        contents: [{ uri, mimeType: 'application/json', text: JSON.stringify(spec) }],
      };
    }
    return null; // unknown uri -> caller emits an invalid-params error
  }

  private toolList() {
    return {
      tools: [
        {
          name: 'emit-spec',
          description:
            'Replace the active domain spec (a spec-op). Routes through the authority-gated ' +
            'session path (C6); denied if the bound role lacks entity.save.',
          inputSchema: {
            type: 'object',
            required: ['spec'],
            properties: { spec: { type: 'object' } },
          },
        },
        {
          name: 'apply-action',
          description:
            'Invoke a declared action (a capability intent). v1 supports entity.save actions ' +
            '(a doc-op): target = { docId, patch }. Routes through the authority-gated path (C6).',
          inputSchema: {
            type: 'object',
            required: ['action', 'target'],
            properties: {
              action: { type: 'string' },
              target: { type: 'object' },
            },
          },
        },
        {
          name: 'observe',
          description:
            'Return the protocol §6.1 abstract observation (state snapshot + capability results ' +
            '+ validator diagnostics) with §6.3 state-transition evidence. No pixels/DOM.',
          inputSchema: { type: 'object', properties: {} },
        },
      ],
    };
  }

  /** Look up a declared action's capability from the seeded active spec (presentation). */
  private capabilityOf(action: string): string | undefined {
    const spec = this.stateSnapshot().spec;
    const actions = Array.isArray(spec?.actions) ? spec.actions : [];
    const found = actions.find((a: any) => a && a.name === action);
    return found?.capability;
  }

  private toolCall(name: string, args: any): { content: any[]; isError?: boolean } {
    const wrap = (payload: any, isError = false) => ({
      content: [{ type: 'text', text: JSON.stringify(payload) }],
      ...(isError ? { isError: true } : {}),
    });

    if (name === 'emit-spec') {
      const spec = args?.spec;
      if (!spec || typeof spec !== 'object' || Array.isArray(spec)) {
        return wrap({ error: 'emit-spec requires a { spec } object' }, true);
      }
      const result = this.routeOp({ t: 'spec-op', spec }, 'entity.save');
      return wrap({ result, state: this.stateSnapshot() }, result.t !== 'applied');
    }

    if (name === 'apply-action') {
      const action = args?.action;
      const target = args?.target;
      if (typeof action !== 'string' || !action) {
        return wrap({ error: 'apply-action requires an { action } name' }, true);
      }
      const capability = this.capabilityOf(action);
      // v1: an entity.save action is a doc-op (target = { docId, patch }). Other
      // capabilities are out of the v1 scope (OQ2) and rejected loudly.
      if (capability && capability !== 'entity.save') {
        return wrap(
          { error: `apply-action v1 supports entity.save actions only (got '${capability}')` },
          true,
        );
      }
      if (!target || typeof target !== 'object' || typeof target.docId !== 'string') {
        return wrap({ error: 'apply-action target must be { docId, patch }' }, true);
      }
      const result = this.routeOp(
        { t: 'doc-op', docId: target.docId, patch: target.patch },
        capability ?? 'entity.save',
      );
      return wrap({ result, state: this.stateSnapshot() }, result.t !== 'applied');
    }

    if (name === 'observe') {
      return wrap({ observation: this.observe() });
    }

    return wrap({ error: `unknown tool: ${name}` }, true);
  }

  /**
   * Handle one JSON-RPC request and return its response, or `null` for a notification
   * (a request with no `id`). Unknown methods return a JSON-RPC method-not-found error.
   */
  handle(req: JsonRpcRequest): JsonRpcResponse | null {
    const id = req.id ?? null;
    const isNotification = req.id === undefined || req.id === null;
    const ok = (result: any): JsonRpcResponse | null =>
      isNotification ? null : { jsonrpc: '2.0', id, result };
    const err = (code: number, message: string): JsonRpcResponse | null =>
      isNotification ? null : { jsonrpc: '2.0', id, error: { code, message } };

    switch (req.method) {
      case 'initialize':
        // Bind the session eagerly so an initialized client can observe immediately.
        this.ensureJoined();
        return ok({
          protocolVersion: PROTOCOL_VERSION,
          capabilities: { resources: {}, tools: {} },
          serverInfo: {
            name: this.opts.name,
            version: this.opts.version,
            // Keyless posture (Decision 7): the process env carries NO provider API key.
            keyless: apiKeyEnvVars(process.env).length === 0,
            apiKeyEnvVars: apiKeyEnvVars(process.env),
            boundSession: this.opts.session,
            boundRole: this.client.role,
          },
        });
      case 'notifications/initialized':
        return null; // client -> server notification; nothing to reply
      case 'resources/list':
        return ok(this.resourceList());
      case 'resources/read': {
        const uri = req.params?.uri;
        if (typeof uri !== 'string') return err(RPC_INVALID_PARAMS, 'resources/read requires a uri');
        const read = this.resourceRead(uri);
        if (!read) return err(RPC_INVALID_PARAMS, `unknown resource uri: ${uri}`);
        return ok(read);
      }
      case 'tools/list':
        return ok(this.toolList());
      case 'tools/call': {
        const name = req.params?.name;
        if (typeof name !== 'string') return err(RPC_INVALID_PARAMS, 'tools/call requires a name');
        return ok(this.toolCall(name, req.params?.arguments ?? {}));
      }
      default:
        return err(RPC_METHOD_NOT_FOUND, `method not found: ${req.method}`);
    }
  }
}

// ---- stdio transport (newline-delimited JSON-RPC 2.0 over a byte stream) ------

/**
 * Drive an {@link McpProfileServer} over a newline-delimited JSON-RPC 2.0 byte stream
 * (OQ1). Each inbound line is one request; each response is written as one line. The
 * transport is loopback/stdio only (§8.4) — no network is ever opened. Returns a
 * disposer that detaches the input listener.
 *
 * @param server the bound MCP profile server
 * @param input  a Readable of UTF-8 JSON-RPC lines (e.g. `process.stdin`)
 * @param output a Writable for JSON-RPC response lines (e.g. `process.stdout`)
 */
export function serveStdio(
  server: McpProfileServer,
  input: NodeJS.ReadableStream,
  output: NodeJS.WritableStream,
): () => void {
  let buf = '';
  const onData = (chunk: Buffer | string): void => {
    buf += typeof chunk === 'string' ? chunk : chunk.toString('utf8');
    let nl: number;
    // eslint-disable-next-line no-cond-assign
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      if (!line) continue;
      let req: JsonRpcRequest;
      try {
        req = JSON.parse(line);
      } catch {
        output.write(
          JSON.stringify({
            jsonrpc: '2.0',
            id: null,
            error: { code: -32700, message: 'parse error' },
          }) + '\n',
        );
        continue;
      }
      let res: JsonRpcResponse | null;
      try {
        res = server.handle(req);
      } catch (e: any) {
        res = {
          jsonrpc: '2.0',
          id: req.id ?? null,
          error: { code: -32603, message: `internal error: ${e?.message ?? e}` },
        };
      }
      if (res) output.write(JSON.stringify(res) + '\n');
    }
  };
  input.on('data', onData);
  return () => input.off('data', onData);
}

export default McpProfileServer;
