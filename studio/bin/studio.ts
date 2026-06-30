// studio/bin/studio.ts — `bun run studio` entrypoint (CONTRACTS §10).
//
// The developer-facing way to run the harness: give the agent a prompt, watch it drive,
// preview the result. This orchestrator:
//   1. resolves the prompt (string or prompt.md),
//   2. boots the shared-state server PUBLICLY (0.0.0.0, random high port) and prints the
//      reachable public IP / LAN addresses + the live / watch / preview URLs (C14),
//   3. opens ONE agent actor in a (headless by default) browser and starts a CDP
//      screencast, relaying frames to watch-role clients via the server hub,
//   4. generates a validated domain spec from the prompt (keyless CLI, §8), injects it as
//      a spec-op so it propagates to every actor + the watch surface, and
//   5. on explicit completion publishes the spec to the project's tests/fixtures/ as the
//      version of record (C15), then KEEPS WATCHING until Ctrl-C.
//
// The same modules are importable as a library; this file is the experiment entrypoint.

import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { isAbsolute, join, resolve } from 'node:path';
import { randomBytes } from 'node:crypto';

import { start } from '../../server/index';
import { describeReachable } from '../netinfo';
import { createStudioExt } from '../server-ext';
import { spawnAgentForSession, type SteerLoop } from '../steer-loop';
import { Harness } from '../../testkit/harness';
import { startScreencast } from '../../testkit/screencast';
import { resolvePrompt, generateSpec } from '../../agent/driver';
import { runAgentStream } from '../../agent/llm-cli';
import { publishFixture } from '../../agent/publish';
// fabric/ stays JS (no build step) — keep the .js extension on these imports.
import { validateSpec } from '../../fabric/validator.js';
import * as registry from '../../fabric/registry.js';

// Repo root: studio/bin/ -> ../../ is the repo root.
const REPO_ROOT = fileURLToPath(new URL('../../', import.meta.url));

interface Args {
  prompt?: string;
  promptFile?: string;
  project: string;
  port: number;
  provider?: string;
  model?: string;
  iterations: number;
  publish: boolean;
  publishName: string;
  headful: boolean;
  session: string;
  public: boolean;
}

function parseArgs(argv: string[]): Args {
  const a: Args = {
    project: 'examples/markdown-editor',
    port: 0,
    iterations: 1,
    publish: true,
    publishName: 'baseline',
    headful: false,
    session: 'studio',
    public: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const flag = argv[i];
    const next = () => argv[++i];
    switch (flag) {
      case '--prompt': a.prompt = next(); break;
      case '--prompt-file': a.promptFile = next(); break;
      case '--project': a.project = next(); break;
      case '--port': a.port = Number(next()); break;
      case '--provider': a.provider = next(); break;
      case '--model': a.model = next(); break;
      case '--iterations': a.iterations = Number(next()); break;
      case '--no-publish': a.publish = false; break;
      case '--publish-name': a.publishName = next(); break;
      case '--headful': a.headful = true; break;
      case '--session': a.session = next(); break;
      case '--public': a.public = true; break;
      default:
        console.warn(`[studio] ignoring unknown flag: ${flag}`);
    }
  }
  return a;
}

function urlsFor(host: string, port: number, session: string, token: string) {
  const origin = `http://${host}:${port}`;
  // The live surface is the human OPERATOR (steer + publish capabilities, §10): they
  // direct the agent and commit versions of record rather than hand-writing specs
  // (the agent actor is the `editor` that writes via spec-op). The privileged role
  // carries the session token to authenticate; the watch surface needs none.
  const tok = `&token=${token}`;
  return {
    live: `${origin}/fabric/index.html?session=${session}&actor=you&role=operator${tok}`,
    watch: `${origin}/studio/watch.html?session=${session}`,
    preview: `${origin}/fabric/index.html?session=${session}-preview&actor=you&role=viewer`,
  };
}

async function main(): Promise<void> {
  const args = parseArgs(process.argv.slice(2));
  const projectDir = isAbsolute(args.project) ? args.project : resolve(REPO_ROOT, args.project);
  const S = args.session;

  // 1. Resolve the prompt up front (fail fast if neither --prompt nor --prompt-file).
  const prompt = await resolvePrompt({ prompt: args.prompt, promptFile: args.promptFile });

  // 1b. Mint the per-session authentication secret (Phase 2). It is printed below and
  //     gates any privileged (write/steer/publish) role claim on this session. The
  //     studio's OWN agent actor gets a non-guessable id we VOUCH server-side, so it is
  //     privileged without carrying the token through the (token-less) browser runtime.
  const token = randomBytes(24).toString('hex');
  const agentActor = `agent-${randomBytes(6).toString('hex')}`;

  // 2. Bind loopback by DEFAULT (private); --public binds all interfaces (0.0.0.0).
  //    `server.url` is always loopback-normalized so the local harness/Playwright can
  //    navigate regardless of the bind.
  const host = args.public ? '0.0.0.0' : '127.0.0.1';
  // Serve the studio shell (watch/preview UI) from studio/web at /studio/ — the
  // framework server serves it as a generic mount, never knowing it is "studio" (C17).
  const studioWebDir = join(REPO_ROOT, 'studio', 'web');

  // Compose the studio extension and ARM the auth gate inside `configure`, which the
  // framework runs after the hub is created but BEFORE the socket listens — so there
  // is no window where a connection is accepted with the token/vouch not yet set (§10).
  let studio!: ReturnType<typeof createStudioExt>;
  const server = await start({
    port: args.port,
    host,
    projectDir,
    staticMounts: [{ prefix: '/studio/', dir: studioWebDir }],
    configure: (hub) => {
      // The studio's server half (screencast relay, registry, token boundary) lives
      // entirely in the tooling, composed via hub.use(ext) — never in server/ (C17).
      studio = createStudioExt(hub);
      hub.use(studio);
      // Register the per-session token and vouch our agent actor before listening, so
      // the first connection already faces the armed gate (no unauthenticated window).
      studio.registerToken(S, token);
      studio.vouchActor(S, agentActor);
    },
  });

  const reachable = args.public
    ? await describeReachable({ port: server.port })
    : { publicIp: null as string | null, lan: [] as string[], hosts: ['127.0.0.1'] };
  const displayHost = args.public
    ? reachable.publicIp || reachable.lan[0] || '127.0.0.1'
    : '127.0.0.1';
  const u = urlsFor(displayHost, server.port, S, token);

  console.log('');
  console.log('=============================================================');
  console.log(` Superfield Studio — live (${args.public ? 'public' : 'loopback/private'})`);
  console.log('=============================================================');
  console.log(` project   : ${projectDir}`);
  console.log(` bound     : ${host}:${server.port}`);
  if (args.public) {
    console.log(` public IP : ${reachable.publicIp ?? '(none)'}`);
    console.log(` LAN       : ${reachable.lan.length ? reachable.lan.join(', ') : '(none)'}`);
  }
  console.log(` token     : ${token}`);
  console.log('-------------------------------------------------------------');
  console.log(` live    : ${u.live}`);
  console.log(` watch   : ${u.watch}`);
  console.log(` preview : ${u.preview}`);
  if (!args.public) {
    console.log('-------------------------------------------------------------');
    console.log(' (loopback only — pass --public to bind 0.0.0.0 / share on the LAN)');
  } else if (reachable.hosts.length > 1) {
    console.log('-------------------------------------------------------------');
    console.log(' (reachable on: ' + reachable.hosts.join(', ') + ')');
  }
  console.log('=============================================================');
  console.log('');

  // A studio log line that ALSO relays to every client in the session as `agent-log`
  // (CONTRACTS §5) so the watch shell's CoT/activity panel shows live progress. CoT
  // streaming to all watchers is the accepted exfiltration tradeoff for a dev tool (§8).
  const slog = (level: 'info' | 'warn' | 'error', text: string) => {
    (level === 'error' ? console.error : level === 'warn' ? console.warn : console.log)(`[studio] ${text}`);
    studio.broadcastAgentLog(S, level, text);
  };

  // A streaming generator backend (Phase 4): runAgentStream relays the agent's CoT /
  // token deltas to every watcher as agent-stream as they arrive (§5/§8). It degrades
  // to one-shot when streaming is unavailable. Used as generateSpec's runAgent so the
  // SAME validate -> repair loop is unchanged — only the model call now streams.
  const streamingRunAgent = ((o: any) =>
    runAgentStream(o, (ev) => studio.broadcastAgentStream(S, ev.kind, ev.text))) as typeof import('../../agent/llm-cli').runAgentCLI;

  // 3. Open the agent actor in a (headless by default) browser + start the screencast.
  //    The agent joins as the VOUCHED `agentActor`, so the gate keeps its editor role.
  const harness = await Harness.launch({ baseUrl: server.url, headless: !args.headful });
  const actor = await harness.openActor({ session: S, actor: agentActor, role: 'editor' });
  studio.markAgent(S, 'studio agent');
  await actor.waitFor(() => !!document.body);
  const screencast = await startScreencast(actor, (dataUrl) => studio.broadcastFrame(S, dataUrl));

  // Long-lived cleanup: stop the screencast, close the browser, close the server.
  // `exitCode` starts at 0 (clean) and is bumped to 1 if generation fails, so Ctrl-C
  // after a failed run still exits non-zero (exit-0 ≠ success, §8).
  let stopping = false;
  let exitCode = 0;
  let steerLoop: SteerLoop | null = null;
  const shutdown = async () => {
    if (stopping) return;
    stopping = true;
    console.log('\n[studio] shutting down…');
    steerLoop?.stop(); // abort any in-flight steered generation
    await screencast.stop().catch(() => {});
    await harness.close().catch(() => {});
    await server.close().catch(() => {});
    process.exit(exitCode);
  };
  process.on('SIGINT', () => { void shutdown(); });

  // 4. Load the framework schema + the active project's baseline/seed fixtures.
  const schema = JSON.parse(await readFile(join(REPO_ROOT, 'fabric', 'schema.json'), 'utf8'));
  const fixturesDir = join(projectDir, 'tests', 'fixtures');
  const baseSpec = JSON.parse(await readFile(join(fixturesDir, 'baseline.json'), 'utf8'));
  const seed = JSON.parse(await readFile(join(fixturesDir, 'seed.json'), 'utf8'));

  // 5. Generation loop. Generation errors are LOUD — never exit 0 on failure (§8).
  try {
    for (let iter = 1; iter <= args.iterations; iter++) {
      slog('info', `iteration ${iter}/${args.iterations}: generating spec…`);
      const result = await generateSpec({
        prompt,
        schema,
        registry,
        validateSpec,
        baseSpec,
        seed,
        provider: args.provider,
        model: args.model,
        runAgent: streamingRunAgent, // stream CoT/tokens to watchers (Phase 4)
      });

      if (!result.valid) {
        console.error(
          `[studio] iteration ${iter}: spec did NOT validate after ${result.attempts} attempt(s).`,
        );
        for (const d of result.diagnostics) {
          console.error(`   - [${d?.kind}] ${d?.message}${d?.path ? ` (${d.path})` : ''}`);
        }
        throw new Error(`generation failed to produce a valid spec on iteration ${iter}`);
      }

      const via = result.backend ? ` via ${result.backend}/${result.model}` : '';
      slog('info', `iteration ${iter}: spec valid (${result.attempts} attempt(s)${via}); injecting…`);
      await actor.injectSpec(result.spec);
      const cap = await actor.capture();
      const errCount = (cap.console || []).filter((c: any) => c.type === 'error').length;
      console.log(
        `[studio] iteration ${iter}: injected; ${cap.diagnostics?.length ?? 0} diagnostic(s), ` +
          `${errCount} console error(s).`,
      );

      if (args.publish) {
        const path = await publishFixture({ projectDir, name: args.publishName, spec: result.spec });
        console.log(`[studio] iteration ${iter}: published version of record -> ${path}`);
        if (args.publishName === 'baseline') {
          console.warn(
            `[studio] note: this OVERWROTE the project's 'baseline' fixture (the served starting ` +
              `app the flagship eval + demo depend on). For throwaway runs use --no-publish or ` +
              `--publish-name <name>. Restore the committed baseline with:\n` +
              `         git checkout -- ${path}`,
          );
        }
      } else {
        console.log(`[studio] iteration ${iter}: --no-publish set; nothing written to fixtures.`);
      }
    }
  } catch (err: any) {
    console.error(`[studio] generation error: ${err?.message ?? err}`);
    // Keep the server up so a human can inspect, but signal failure on exit.
    exitCode = 1;
    console.error('[studio] generation failed — server still watching; Ctrl-C to stop (exit 1).');
    return;
  }

  // 6. Steer-driven loop (§10, Phase 3c). An operator `steer` intent cancels the
  //    in-flight generation and restarts it with the steer folded into the delimited
  //    DATA-ONLY task block (foldSteer, §8); the refined spec is injected via the same
  //    harness spec-op path so every actor + the watch surface update. Steering never
  //    mutates authoritative state directly (C6) — it just re-runs generation.
  steerLoop = spawnAgentForSession({
    generate: ({ steers, signal }) =>
      generateSpec({
        prompt,
        steers,
        signal,
        schema,
        registry,
        validateSpec,
        baseSpec,
        seed,
        provider: args.provider,
        model: args.model,
        runAgent: streamingRunAgent, // stream the steered regeneration too (Phase 4)
      }),
    onResult: async (result) => {
      if (!result.valid) {
        slog(
          'warn',
          `steered generation did NOT validate after ${result.attempts} attempt(s); keeping the previous spec.`,
        );
        for (const d of result.diagnostics) {
          console.error(`   - [${d?.kind}] ${d?.message}${d?.path ? ` (${d.path})` : ''}`);
        }
        return;
      }
      const via = result.backend ? ` via ${result.backend}/${result.model}` : '';
      slog('info', `steered: spec valid (${result.attempts} attempt(s)${via}); injecting…`);
      await actor.injectSpec(result.spec);
    },
    onError: (err: any) => slog('error', `steer generation error: ${err?.message ?? err}`),
  });

  // Subscribe to operator steer intents for THIS session (token-gated upstream by the
  // studio ext capability matrix — only studio.steer holders reach the bus, §5/§10).
  studio.onIntent((intent) => {
    if (intent.session !== S || intent.t !== 'steer' || !intent.text) return;
    slog('info', `steer received: ${JSON.stringify(intent.text.slice(0, 120))}`);
    steerLoop!.steer(intent.text);
  });

  // 7. Keep the server + screencast running so humans can watch / preview / steer.
  console.log('[studio] watching — Ctrl-C to stop (send a steer to refine the app).');
}

main().catch((err) => {
  console.error('[studio] fatal:', err?.stack || err?.message || err);
  process.exit(1);
});
