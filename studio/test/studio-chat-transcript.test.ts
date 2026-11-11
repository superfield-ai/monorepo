// test/studio-chat-transcript.test.ts — issue #4 operator<->agent chat transcript.
//
// STUDIO TOOLING (protocol §8.2/§13; architecture §5, C6/C14). Covers the transcript feature end to
// end against the REAL server + the REAL studio shell:
//
//   (1) HEADLESS-CHROMIUM SEND PATH — boot the real server (studio ext composed +
//       token armed), serve studio/web/app.html, join as an operator holding a valid
//       studio.steer token, type a message, submit, and assert exactly one `chat`
//       intent frame carrying the typed text reached the server (studio.intentsFor).
//
//   (2) XSS SAFETY — feed an AGENT-ORIGIN chat line whose text is an HTML/script
//       payload into the transcript and assert it renders as a TEXT NODE: the line's
//       lastChild is a text node whose textContent is the raw payload verbatim,
//       querySelector('img') within the panel is null, and the injected script never
//       ran (window.__xss stays undefined). Untrusted agent text is NEVER HTML (§8).
//
//   (3) CAPABILITY + C6 (ws-level) — a chat send from a role lacking studio.steer is
//       answered with a `denied` frame and records NO intent; a co-joined actor sees
//       the mirrored chat-mirror frame but NEVER an authoritative `state` broadcast.
//
// LOUD-SKIP (test-coverage policy): there is NO skip branch. If Chromium or the server
// is unavailable, these tests THROW and FAIL — a missing runtime resource can never
// produce a false green. No forgectl CI gate runs the studio vitest suite.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { chromium, type Browser } from 'playwright';
import { WebSocket } from 'ws';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { createStudioExt, type StudioExt } from '../studio/server-ext';

const studioWebDir = fileURLToPath(new URL('../studio/web/', import.meta.url));

const TOKEN = 'chat-e2e-token';

let server: any;
let studio: StudioExt;
let browser: Browser;
let base: string;
let wsBase: string;

beforeAll(async () => {
  // Boot the real server with the studio shell mounted at /studio/ AND the studio
  // extension composed + the per-session token armed BEFORE listening (§10). This is
  // the production wiring (bin/studio.ts) minus the browser/model harness.
  server = await start({
    port: 0,
    staticMounts: [{ prefix: '/studio/', dir: studioWebDir }],
    configure: (hub) => {
      studio = createStudioExt(hub);
      hub.use(studio);
      studio.registerToken('chat-e2e', TOKEN);
    },
  });
  base = server.url;
  wsBase = server.url.replace(/^http/, 'ws') + '/ws';
  // Real headless Chromium — no skip path; a missing browser FAILS here.
  browser = await chromium.launch({ headless: true });
});

afterAll(async () => {
  if (browser) await browser.close();
  if (server) await server.close();
});

/** Open a raw ws client that buffers every decoded frame in `client.frames`. */
function open(): Promise<any> {
  const ws = new WebSocket(wsBase);
  const frames: any[] = [];
  ws.on('message', (d: any) => {
    try {
      frames.push(JSON.parse(d.toString()));
    } catch {
      /* ignore non-JSON */
    }
  });
  const client = { ws, frames, send: (o: any) => ws.send(JSON.stringify(o)) };
  return new Promise((resolve, reject) => {
    ws.on('open', () => resolve(client));
    ws.on('error', reject);
  });
}

/** Poll a client's buffered frames until `pred` matches one (or time out -> fail). */
async function waitFrame(
  client: any,
  pred: (f: any) => boolean,
  { timeout = 5000, interval = 25 }: { timeout?: number; interval?: number } = {},
) {
  const startT = Date.now();
  while (Date.now() - startT < timeout) {
    const hit = client.frames.find(pred);
    if (hit) return hit;
    await new Promise((r) => setTimeout(r, interval));
  }
  throw new Error(
    'timed out waiting for frame; got: ' +
      JSON.stringify(client.frames.map((f: any) => f.t)),
  );
}

// ----------------------------------------------------------------------------
// (1) headless-Chromium operator send path (AC1)
// ----------------------------------------------------------------------------
describe('operator chat send path (headless Chromium, real server)', () => {
  it(
    'an operator typing a message emits exactly one `chat` intent carrying the text',
    async () => {
      const session = 'chat-e2e';
      const page = await browser.newPage();
      try {
        // SCOUT(studio-token-gate-origin-and-baseline) TEST: pass the token in the fragment (here and in the OP2 test below).
        await page.goto(
          `${base}/studio/app.html?session=${session}&actor=OP&token=${TOKEN}`,
        );
        // Controls enable only once the control socket has JOINED (operator role kept
        // because the token authenticated) — proves the gated join succeeded.
        await page.waitForFunction(
          () => !(document.getElementById('chatBtn') as HTMLButtonElement).disabled,
          undefined,
          { timeout: 10000 },
        );

        const text = 'please use a tree, not a flat list';
        await page.fill('#chatText', text);
        await page.click('#chatBtn');

        // The server RECORDS the chat intent on the bus (no outbound ack by design).
        const startT = Date.now();
        while (
          studio.intentsFor(session).filter((i) => i.t === 'chat').length < 1 &&
          Date.now() - startT < 8000
        ) {
          await new Promise((r) => setTimeout(r, 25));
        }
        const chats = studio.intentsFor(session).filter((i) => i.t === 'chat');
        expect(chats).toHaveLength(1);
        expect(chats[0]).toMatchObject({ t: 'chat', actor: 'OP', text });

        // The operator's own line round-trips back via the chat-mirror frame and is
        // rendered in the transcript (no optimistic local echo — server-decided order).
        await page.waitForFunction(
          (t) => (document.getElementById('transcriptLog') as HTMLElement).textContent!.includes(t),
          text,
          { timeout: 8000 },
        );
      } finally {
        await page.close();
      }
    },
    60000,
  );
});

// ----------------------------------------------------------------------------
// (2) XSS safety — agent-origin chat line rendered as a TEXT NODE (AC2)
// ----------------------------------------------------------------------------
describe('XSS safety: agent-origin chat text is a text node, never HTML', () => {
  it(
    'an <img onerror> payload renders verbatim as text and never executes',
    async () => {
      const session = 'chat-e2e';
      const payload = '<img src=x onerror=window.__xss=1>';
      const page = await browser.newPage();
      try {
        await page.goto(
          `${base}/studio/app.html?session=${session}&actor=OP2&token=${TOKEN}`,
        );
        await page.waitForFunction(
          () => !(document.getElementById('chatBtn') as HTMLButtonElement).disabled,
          undefined,
          { timeout: 10000 },
        );

        // Inject an AGENT-ORIGIN chat reply straight through the client-mirror seam
        // (the exact primitive an agent reply uses) so it arrives at the joined page.
        studio.broadcastToClients(session, {
          t: 'chat-mirror',
          session,
          actor: 'agent',
          text: payload,
          at: Date.now(),
        });

        // Wait until a transcript line carries the payload as its textContent.
        await page.waitForFunction(
          (p) => {
            const log = document.getElementById('transcriptLog');
            return !!log && log.textContent!.includes(p);
          },
          payload,
          { timeout: 8000 },
        );

        const result = await page.evaluate((p) => {
          const log = document.getElementById('transcriptLog')!;
          const lines = log.querySelectorAll('.xline');
          const last = lines[lines.length - 1] as HTMLElement;
          const lastChild = last.lastChild as ChildNode;
          return {
            lineCount: lines.length,
            lastNodeType: lastChild ? lastChild.nodeType : -1,
            lastText: lastChild ? lastChild.textContent : null,
            imgInPanel: log.querySelector('img') !== null,
            xss: (window as any).__xss,
          };
        }, payload);

        // The payload is a TEXT node whose text is the RAW payload — not parsed HTML.
        expect(result.lastNodeType).toBe(3); // Node.TEXT_NODE
        expect(result.lastText).toBe(payload);
        // No <img> element was ever created from the payload...
        expect(result.imgInPanel).toBe(false);
        // ...and therefore the injected onerror script never ran.
        expect(result.xss).toBeUndefined();
      } finally {
        await page.close();
      }
    },
    60000,
  );

  it(
    'watch.html renders the mirrored chat line VIEW-ONLY as a text node (XSS-safe)',
    async () => {
      // The watch surface is view-only (C14) but still shows the transcript. It joins
      // as a watch-role client, so a mirrored chat-mirror frame reaches it too. Prove
      // its transcript also renders untrusted agent text as a text node (never HTML).
      const session = 'chat-watch-xss';
      const payload = '<svg onload=window.__xss=1></svg>';
      const page = await browser.newPage();
      try {
        await page.goto(`${base}/studio/watch.html?session=${session}`);
        // Wait until the watch socket has JOINED (the session appears in the hub), so a
        // broadcast actually fans out to this page.
        const joinDeadline = Date.now() + 10000;
        while (!server.hub.sessions.get(session) && Date.now() < joinDeadline) {
          await new Promise((r) => setTimeout(r, 25));
        }

        // Re-broadcast the agent chat reply until the view-only transcript paints
        // (covers the race between the socket join completing and the fan-out).
        const deadline = Date.now() + 8000;
        let painted = false;
        while (Date.now() < deadline && !painted) {
          studio.broadcastToClients(session, {
            t: 'chat-mirror',
            session,
            actor: 'agent',
            text: payload,
            at: Date.now(),
          });
          painted = await page
            .waitForFunction(
              (p) => {
                const log = document.getElementById('txLog');
                return !!log && log.textContent!.includes(p);
              },
              payload,
              { timeout: 500 },
            )
            .then(() => true)
            .catch(() => false);
        }
        expect(painted).toBe(true);

        const result = await page.evaluate((p) => {
          const log = document.getElementById('txLog')!;
          const lines = log.querySelectorAll('.tx-line');
          const last = lines[lines.length - 1] as HTMLElement;
          const lastChild = last.lastChild as ChildNode;
          return {
            lastNodeType: lastChild ? lastChild.nodeType : -1,
            lastText: lastChild ? lastChild.textContent : null,
            svgInPanel: log.querySelector('svg') !== null,
            xss: (window as any).__xss,
          };
        }, payload);

        expect(result.lastNodeType).toBe(3); // text node
        expect(result.lastText).toBe(payload);
        expect(result.svgInPanel).toBe(false);
        expect(result.xss).toBeUndefined();
      } finally {
        await page.close();
      }
    },
    60000,
  );
});

// ----------------------------------------------------------------------------
// (3) capability gate + C6 non-authoritative (ws-level, AC3 + AC4)
// ----------------------------------------------------------------------------
describe('chat capability gate + non-authoritative mirror (C6)', () => {
  it('a watch-role client is DENIED a chat send and records no intent (AC3)', async () => {
    const session = 'chat-denied-watch'; // untokened; watch lacks studio.steer anyway
    const w = await open();
    w.send({ t: 'join', session, actor: 'WX', role: 'watch' });
    await waitFrame(w, (f) => f.t === 'state');

    w.send({ t: 'chat', session, text: 'let me talk to the agent' });
    const denied = await waitFrame(w, (f) => f.t === 'denied');
    expect(denied.op).toBe('chat');
    expect(String(denied.reason)).toMatch(/studio\.steer/);
    // no chat intent was recorded for a role lacking the capability.
    expect(studio.intentsFor(session)).toHaveLength(0);
    w.ws.close();
  });

  it('a tokenless operator on a tokened session is downgraded and DENIED chat (AC3)', async () => {
    const session = 'chat-e2e'; // tokened in beforeAll
    const op = await open();
    // tokenless operator claim -> beforeJoin downgrades to watch -> chat denied.
    op.send({ t: 'join', session, actor: 'NOPE', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');
    const before = studio.intentsFor(session).length;

    op.send({ t: 'chat', session, text: 'sneaky chat' });
    const denied = await waitFrame(op, (f) => f.t === 'denied');
    expect(denied.op).toBe('chat');
    // the downgraded (tokenless) claim recorded no new intent.
    expect(studio.intentsFor(session).length).toBe(before);
    op.ws.close();
  });

  it('a chat intent mirrors to co-joined clients but NEVER broadcasts state (AC4/C6)', async () => {
    const session = 'chat-mirror-c6';
    studio.registerToken(session, 'MIRROR-TOKEN');
    const op = await open();
    const w = await open();
    op.send({ t: 'join', session, actor: 'OPER', role: 'operator', token: 'MIRROR-TOKEN' });
    w.send({ t: 'join', session, actor: 'WATCH', role: 'watch' });
    await waitFrame(op, (f) => f.t === 'state');
    await waitFrame(w, (f) => f.t === 'state');

    op.frames.length = 0;
    w.frames.length = 0;
    op.send({ t: 'chat', session, text: 'hello everyone' });

    // BOTH clients (incl. the observe-only watcher) receive the mirrored chat line...
    const a = await waitFrame(op, (f) => f.t === 'chat-mirror');
    const b = await waitFrame(w, (f) => f.t === 'chat-mirror');
    expect(a).toMatchObject({ t: 'chat-mirror', actor: 'OPER', text: 'hello everyone', session });
    expect(b).toMatchObject({ t: 'chat-mirror', text: 'hello everyone' });
    // the mirror frame carries ONLY the {t, session, actor, text, at} shape (no docs/spec).
    expect(Object.keys(a).sort()).toEqual(['actor', 'at', 'session', 't', 'text']);

    // ...and NO authoritative state frame was produced by the chat (C6).
    await new Promise((r) => setTimeout(r, 150));
    expect(op.frames.find((f: any) => f.t === 'state')).toBeUndefined();
    expect(w.frames.find((f: any) => f.t === 'state')).toBeUndefined();

    op.ws.close();
    w.ws.close();
  });
});
