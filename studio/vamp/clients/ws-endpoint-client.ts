// vamp/clients/ws-endpoint-client.ts — the built-in WS `ConformanceClientFactory`
// the runner's `--endpoint <ws-url>` flag dispatches to with no `--client` module
// (chord/REFACTOR-PLAN.md "Vamp runner --endpoint contract", dev-scout #70 seam D8;
// built out by issue #72's chord-server-rs cross-language milestone).
//
// Grades ANY server that speaks chord/frames.md's `/ws` core — not just
// chord-server-rs — over a REAL WebSocket connection: no in-process shortcut, no
// reference-validator reuse. For each vector it:
//
//   1. Opens a fresh `/ws` connection, joins a UNIQUE session with the `editor`
//      role (the flagship project's baseline grants it `entity.save` — see
//      DRIVING_ROLE below), and drives a REAL `spec-op` carrying `vector.spec`,
//      reading the resulting `state` frames off the wire (chord/frames.md
//      §4.1/§4.3/§8/§3.2). This proves the connection is live and the target
//      server's session/frame layer actually accepts this vector's traffic —
//      never scraped from a DOM, never faked.
//   2. Derives the verdict-level observation — classes (a) `verdict` + (b)
//      `diagnosticKinds` (chord/conformance/VECTOR-FORMAT.md §5) — from the SAME
//      server's companion `POST /chord/validate` HTTP endpoint. That endpoint is
//      an ADDITIVE, non-normative route (like `/healthz` and the static
//      `/chord/*` artifact routes already are) — NOT a `/ws` frame, so it adds no
//      vocabulary to the frames.md wire-frame contract, which governs the `/ws`
//      protocol only (§1.1). This is what makes the grade a genuine cross-language
//      proof: the verdict is computed by the SERVER's OWN validator
//      (chord-server-rs's `validate_spec`, issue #71) and read back over the
//      wire — never recomputed by this TypeScript client (unlike
//      vamp/clients/verdict-client.ts, which deliberately runs the REFERENCE
//      validator with no wire at all).
//
// Classes (c) accessibility / (d) capabilityIntents / (e) propagation are
// intentionally omitted — this client participates on the wire only at the
// join/spec-op/state level, not full a11y probing or executed cross-actor
// journeys. Per the grader's absent-field rule (VECTOR-FORMAT.md §2.6), it is
// therefore graded only against vectors whose expected halves assert (a)+(b) —
// the verdict-level profile under chord/conformance/vectors/verdict/.
//
// Loud-fail (test-coverage policy): any wire error, a `denied`/`error` reply to
// the driving frames, or a non-2xx `/chord/validate` response REJECTS the
// vector's `observe()` call — the runner records that as a per-vector client
// error, never a silent pass.

import { createHmac } from 'node:crypto';
import { readFileSync } from 'node:fs';

import { WebSocket } from 'ws';

import type { ConformanceClient, ConformanceClientFactory, Vector } from '../conformance-runner';
import type { SemanticObservation } from '../observation';

/**
 * The role the driving `join` binds. The flagship markdown-editor project —
 * the default active project every reference/independent Chord server boots
 * with (server/index.ts, chord-server-rs) — declares an
 * `editor` role holding `entity.save` (baseline.json `roles.editor`), so the
 * driving `spec-op` is never itself denied by the authority gate (chord/
 * frames.md §6). Denial would be a client-under-test failure unrelated to
 * verdict grading, so this client avoids it by construction.
 */
const DRIVING_ROLE = 'editor';

const DRIVE_TIMEOUT_MS = 10_000;

/** `ws://host:port/ws` -> `http://host:port` (drops the trailing `/ws`). */
function httpOriginFromWsUrl(wsUrl: string): string {
  return wsUrl.replace(/^ws/, 'http').replace(/\/ws\/?$/, '');
}

let sessionCounter = 0;

/**
 * A join ticket for (session, actor, role), when `CHORD_JOIN_TICKET_KEY_FILE`
 * names the key the server under test verifies tickets with (chord/frames.md
 * §4.1.1). chord-server-rs binds only a ticket's role and refuses a join
 * without one, so this client acts as the app that holds the key. With no key
 * the join carries no ticket, as before.
 */
function joinTicket(session: string, actor: string, role: string): string | undefined {
  const path = process.env.CHORD_JOIN_TICKET_KEY_FILE;
  if (!path) return undefined;
  const key = readFileSync(path, 'utf8').trim();
  const exp = Math.floor(Date.now() / 1000) + 120;
  const payload = Buffer.from(JSON.stringify({ session, actor, role, exp }), 'utf8');
  const mac = createHmac('sha256', key).update(payload).digest('hex');
  return `${payload.toString('hex')}.${mac}`;
}

/**
 * Drive one real `/ws` round trip for `vector`: join (a fresh session so
 * concurrent vectors never collide), then `spec-op` the vector's spec, and
 * resolve once the spec-op's own `state` broadcast is observed. Rejects on
 * any transport error or a `denied`/`error` reply to either driving frame.
 */
function driveOverWs(wsUrl: string, vector: Vector): Promise<void> {
  return new Promise((resolve, reject) => {
    const session = `ws-endpoint-${Date.now()}-${sessionCounter++}`;
    const ws = new WebSocket(wsUrl);
    let joined = false;
    let settled = false;

    const timer = setTimeout(() => {
      finish(new Error(`ws-endpoint-client: timed out driving vector "${vector.name}" over ${wsUrl}`));
    }, DRIVE_TIMEOUT_MS);

    function finish(err?: Error) {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try {
        ws.close();
      } catch {
        /* best-effort */
      }
      if (err) reject(err);
      else resolve();
    }

    ws.on('error', (err: Error) => finish(err));

    ws.on('open', () => {
      const ticket = joinTicket(session, 'A', DRIVING_ROLE);
      ws.send(JSON.stringify({ t: 'join', session, actor: 'A', role: DRIVING_ROLE, ...(ticket ? { ticket } : {}) }));
    });

    ws.on('message', (data: Buffer) => {
      let frame: any;
      try {
        frame = JSON.parse(data.toString());
      } catch {
        finish(new Error(`ws-endpoint-client: non-JSON frame from server for vector "${vector.name}"`));
        return;
      }
      if (frame && (frame.t === 'error' || frame.t === 'denied')) {
        finish(
          new Error(
            `ws-endpoint-client: server refused the driving frame for vector "${vector.name}": ${JSON.stringify(frame)}`,
          ),
        );
        return;
      }
      if (!frame || frame.t !== 'state') return;
      if (!joined) {
        joined = true;
        ws.send(JSON.stringify({ t: 'spec-op', session, spec: vector.spec }));
        return;
      }
      // The second state frame is the spec-op's own rebroadcast.
      finish();
    });
  });
}

/**
 * Ask the server's own validator (over HTTP, on the same origin) for the
 * verdict-level observation of `spec`. Never recomputes validation locally.
 */
async function fetchVerdictObservation(httpOrigin: string, vector: Vector): Promise<SemanticObservation> {
  const res = await fetch(`${httpOrigin}/chord/validate`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(vector.spec),
  });
  if (!res.ok) {
    throw new Error(
      `ws-endpoint-client: POST /chord/validate returned HTTP ${res.status} for vector "${vector.name}"`,
    );
  }
  const body = (await res.json()) as { verdict?: string; diagnosticKinds?: string[] };
  if (body.verdict !== 'accept' && body.verdict !== 'reject') {
    throw new Error(
      `ws-endpoint-client: /chord/validate returned an invalid verdict for vector "${vector.name}": ${JSON.stringify(body)}`,
    );
  }
  return {
    verdict: body.verdict,
    diagnosticKinds: [...(body.diagnosticKinds ?? [])].sort(),
  };
}

const wsEndpointClientFactory: ConformanceClientFactory = {
  open(opts: { serverUrl?: string } = {}): ConformanceClient {
    const wsUrl = opts.serverUrl;
    if (!wsUrl) {
      throw new Error('ws-endpoint-client: requires --endpoint <ws-url> (serverUrl was not supplied)');
    }
    const httpOrigin = httpOriginFromWsUrl(wsUrl);
    return {
      async observe(vector: Vector): Promise<SemanticObservation> {
        // 1. Drive a REAL /ws join + spec-op + state round trip — proves the
        //    session/frame layer is live and accepts this vector's spec.
        await driveOverWs(wsUrl, vector);
        // 2. Derive (a)+(b) from the server's own validator, read over HTTP.
        return fetchVerdictObservation(httpOrigin, vector);
      },
    };
  },
};

export default wsEndpointClientFactory;
