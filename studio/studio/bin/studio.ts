// studio/bin/studio.ts — `bun run studio` entrypoint (protocol §13).
//
// The developer-facing way to run the harness: give the agent a prompt, watch it drive,
// preview the result. This orchestrator:
//   1. resolves the task list (ONE prompt from --prompt/--prompt-file, or MANY from a
//      --tasks manifest run --concurrency at a time),
//   2. boots the shared-state server (loopback by default; --public binds 0.0.0.0) and
//      prints, per session, the reachable addresses + the live / watch / preview URLs (C14),
//   3. for EACH session opens one agent actor in a (headless by default) browser, starts a
//      CDP screencast relayed to that session's watchers, generates a validated domain spec
//      from the prompt (keyless CLI, §8), injects it as a spec-op so it propagates to every
//      actor + the watch surface, and
//   4. on explicit completion publishes the spec to the project's tests/fixtures/ as the
//      version of record (C15), then KEEPS WATCHING (+ steering) until Ctrl-C.
//
// The same modules are importable as a library; this file is the experiment entrypoint.

import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { dirname, isAbsolute, join, resolve } from 'node:path';

import { start } from '../../server/index';
import { describeReachable } from '../netinfo';
import { createStudioExt, mintSessionCredentials } from '../server-ext';
import { spawnAgentForSession, type SteerLoop } from '../steer-loop';
import { spawnPublishOnCommit, type PublishLoop } from '../publish-loop';
import { dispatchStudioIntent } from '../intent-dispatch';
import { parseManifest, mapWithConcurrency, type StudioTask } from '../tasks';
import { Harness } from '../../vamp/harness';
import { startScreencast } from '../../vamp/screencast';
import { resolvePrompt, generateSpec } from '../../agent/driver';
import { runAgentStream } from '../../agent/llm-cli';
import { publishFixture } from '../../agent/publish';
// chord-runtime-js/ stays JS (no build step) — keep the .js extension on these imports.
import { validateSpec } from '../../chord-runtime-js/validator.js';
import * as registry from '../../chord-runtime-js/registry.js';

// Repo root: studio/bin/ -> ../../ is the repo root.
const REPO_ROOT = fileURLToPath(new URL('../../', import.meta.url));

interface Args {
  prompt?: string;
  promptFile?: string;
  tasks?: string;
  concurrency?: number;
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

// Exported for offline unit coverage (test/tooling-helpers.test.ts): these are the
// pure orchestration helpers — argument parsing, URL construction, task resolution —
// with no server/browser side effects, so a test drives them directly without booting.
export function parseArgs(argv: string[]): Args {
  const a: Args = {
    project: 'examples/markdown-editor',
    port: 0,
    iterations: 1,
    publish: true,
    // SCOUT(studio-token-gate-origin-and-baseline) EDIT: the default publish target is `baseline`, the file every new
    // session freezes authority from (SUITE-2); either default to a non-authority name or have publishFixture refuse a
    // spec whose `roles` or `actions` differ from the pinned baseline.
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
      case '--tasks': a.tasks = next(); break;
      case '--concurrency': a.concurrency = Number(next()); break;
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

export function urlsFor(host: string, port: number, session: string, token: string) {
  const origin = `http://${host}:${port}`;
  // The operator's home is the isomorphic app wrapper (Phase 6, §10): it embeds the live
  // app, toggles to any saved checkpoint (seeded via join `seed`), and carries the
  // steer + commit controls. The token authenticates the privileged operator role over
  // the wrapper's control socket; the watch surface needs none. `preview` is now a bare
  // read-only view of the SAME live session (no `-preview` session hack) — the wrapper's
  // checkpoint picker covers saved versions of record.
  // SCOUT(studio-token-gate-origin-and-baseline) EDIT: move the token out of the query string into the URL fragment
  // (`#token=...`), which studio/web/app.html reads once and clears with history.replaceState (SUITE-15).
  return {
    live: `${origin}/studio/app.html?session=${session}&actor=you&token=${token}`,
    watch: `${origin}/studio/watch.html?session=${session}`,
    preview: `${origin}/chord-client-js/index.html?session=${session}&actor=you&role=viewer`,
  };
}

// ---- per-session runtime (id + minted secrets), computed BEFORE the server boots so
//      every token/vouch is registered in start({configure}) before the socket listens
//      (no unauthenticated window, §10). ------------------------------------------------
interface SessionRuntime {
  task: StudioTask;
  token: string;
  // SCOUT(studio-token-gate-origin-and-baseline) ADD: a `vouch: string` field, the one-time secret the agent joins
  // with (set where the up-front sessions vouch their agent, and from the ForkResult in onFork).
  agentActor: string;
  // A runtime FORK (issue #6): an EDITABLE session seeded from a checkpoint AFTER boot.
  // The seed IS its starting point, so it SKIPS the initial from-prompt generation loop
  // — it still opens the vouched agent actor + screencast and attaches the steer/commit
  // loops so the operator can refine + publish it. Absent => an up-front session.
  fork?: { seed: string };
}

// ---- shared context every session's runSession() closes over ------------------------
interface StudioContext {
  server: Awaited<ReturnType<typeof start>>;
  studio: ReturnType<typeof createStudioExt>;
  harness: Harness;
  schema: any;
  baseSpec: any;
  seed: any;
  projectDir: string;
  provider?: string;
  model?: string;
  iterations: number;
  // Live handles tracked for shutdown (each session pushes its own).
  screencasts: Array<{ stop(): Promise<void> }>;
  steerLoops: SteerLoop[];
  publishLoops: PublishLoop[];
}

/**
 * Bring up + drive ONE session end-to-end (the per-session work formerly inlined in
 * main): open the vouched agent actor, start its screencast, run the generation loop,
 * publish, then wire the steer-driven loop + intent subscription. Every session is
 * isolated — its frames/intents never cross to another (test/studio-ext.test.ts) — so
 * many of these run concurrently under the pool. THROWS on generation failure so the
 * pool records it (exit-0 ≠ success, §8); the actor/screencast stay up for inspection.
 */
async function runSession(ctx: StudioContext, rt: SessionRuntime): Promise<void> {
  const S = rt.task.id;
  const prompt = await resolvePrompt({ prompt: rt.task.prompt, promptFile: rt.task.promptFile });

  // A studio log line that ALSO relays to every client in the session as `agent-log`
  // (protocol §8.2) so the watch shell's CoT/activity panel shows live progress. CoT
  // streaming to all watchers is the accepted exfiltration tradeoff for a dev tool (architecture §5 Decision 7).
  const slog = (level: 'info' | 'warn' | 'error', text: string) => {
    (level === 'error' ? console.error : level === 'warn' ? console.warn : console.log)(
      `[studio ${S}] ${text}`,
    );
    ctx.studio.broadcastAgentLog(S, level, text);
  };

  // A streaming generator backend (Phase 4): runAgentStream relays the agent's CoT /
  // token deltas to THIS session's watchers as agent-stream as they arrive (§5/§8). It
  // degrades to one-shot when streaming is unavailable. Used as generateSpec's runAgent
  // so the SAME validate -> repair loop is unchanged — only the model call now streams.
  const streamingRunAgent = ((o: any) =>
    runAgentStream(o, (ev) => ctx.studio.broadcastAgentStream(S, ev.kind, ev.text))) as typeof import('../../agent/llm-cli').runAgentCLI;

  // Open the agent actor in a (headless by default) browser + start the screencast.
  // The agent joins as the VOUCHED `agentActor`, so the gate keeps its editor role.
  // SCOUT(studio-token-gate-origin-and-baseline) EDIT: open the agent actor with the one-time vouch secret minted for this
  // session, not on the strength of its actor name.
  const actor = await ctx.harness.openActor({ session: S, actor: rt.agentActor, role: 'editor' });
  ctx.studio.markAgent(S, rt.task.label);
  await actor.waitFor(() => !!document.body);
  const screencast = await startScreencast(actor, (dataUrl) => ctx.studio.broadcastFrame(S, dataUrl));
  ctx.screencasts.push(screencast); // tracked for shutdown even if generation throws below

  // A FORK (issue #6) seeds its active spec from a checkpoint via the join `seed` path
  // (server forkSession → hub.getOrCreate), so it SKIPS the initial from-prompt
  // generation that would overwrite that seed. It still attaches the steer/commit loops
  // below so the operator refines + publishes from the seeded starting point.
  if (rt.fork) {
    slog(
      'info',
      `forked editable session seeded from '${rt.fork.seed}' — steer to refine, commit to publish.`,
    );
  }

  // Generation loop. Generation errors are LOUD — never exit 0 on failure (§8).
  for (let iter = 1; !rt.fork && iter <= ctx.iterations; iter++) {
    slog('info', `iteration ${iter}/${ctx.iterations}: generating spec…`);
    const result = await generateSpec({
      prompt,
      schema: ctx.schema,
      registry,
      validateSpec,
      baseSpec: ctx.baseSpec,
      seed: ctx.seed,
      provider: ctx.provider,
      model: ctx.model,
      runAgent: streamingRunAgent, // stream CoT/tokens to watchers (Phase 4)
    });

    if (!result.valid) {
      for (const d of result.diagnostics) {
        console.error(`   - [${d?.kind}] ${d?.message}${d?.path ? ` (${d.path})` : ''}`);
      }
      // THROW so the pool records this session as failed (the run exits non-zero) while
      // the actor/screencast stay live for a human to inspect. Other sessions continue.
      throw new Error(
        `[studio ${S}] iteration ${iter}: spec did NOT validate after ${result.attempts} attempt(s)`,
      );
    }

    const via = result.backend ? ` via ${result.backend}/${result.model}` : '';
    slog('info', `iteration ${iter}: spec valid (${result.attempts} attempt(s)${via}); injecting…`);
    await actor.injectSpec(result.spec);
    const cap = await actor.capture();
    const errCount = (cap.console || []).filter((c: any) => c.type === 'error').length;
    console.log(
      `[studio ${S}] iteration ${iter}: injected; ${cap.diagnostics?.length ?? 0} diagnostic(s), ` +
        `${errCount} console error(s).`,
    );

    if (rt.task.publish) {
      // SCOUT(studio-token-gate-origin-and-baseline) EDIT: the agent's spec is written here, roles included; this must
      // not be able to change the authority the next session freezes (SUITE-2).
      const path = await publishFixture({ projectDir: ctx.projectDir, name: rt.task.publishName, spec: result.spec });
      console.log(`[studio ${S}] iteration ${iter}: published version of record -> ${path}`);
      if (rt.task.publishName === 'baseline') {
        console.warn(
          `[studio ${S}] note: this OVERWROTE the project's 'baseline' fixture (the served ` +
            `starting app the flagship eval + demo depend on). For throwaway runs use ` +
            `--no-publish or --publish-name <name>. Restore the committed baseline with:\n` +
            `         git checkout -- ${path}`,
        );
      }
    } else {
      console.log(`[studio ${S}] iteration ${iter}: --no-publish set; nothing written to fixtures.`);
    }
  }

  // Steer-driven loop (§10, Phase 3c). An operator `steer` intent cancels the in-flight
  // generation and restarts it with the steer folded into the delimited DATA-ONLY task
  // block (foldSteer, §8); the refined spec is injected via the same harness spec-op path
  // so every actor + the watch surface update. Steering never mutates authoritative state
  // directly (C6) — it just re-runs generation.
  const steerLoop = spawnAgentForSession({
    generate: ({ steers, signal }) =>
      generateSpec({
        prompt,
        steers,
        signal,
        schema: ctx.schema,
        registry,
        validateSpec,
        baseSpec: ctx.baseSpec,
        seed: ctx.seed,
        provider: ctx.provider,
        model: ctx.model,
        runAgent: streamingRunAgent, // stream the steered regeneration too (Phase 4)
      }),
    onResult: async (result) => {
      if (!result.valid) {
        slog('warn', `steered generation did NOT validate after ${result.attempts} attempt(s); keeping the previous spec.`);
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
  ctx.steerLoops.push(steerLoop);

  // Publish-back loop (§10, Phase 6, C15). An operator `commit` intent promotes THIS
  // session's CURRENT authoritative spec to a git-tracked version of record. The server
  // never writes fixtures — it records the intent and this subscriber performs the write
  // via agent/publish.ts. Reading the authoritative spec + writing a file never mutates
  // authoritative state (C6). Commits are serialized so two rapid ones cannot interleave.
  const publishLoop = spawnPublishOnCommit({
    publish: async ({ name }) => {
      const session = ctx.server.hub.sessions.get(S);
      if (!session) throw new Error(`session '${S}' is no longer live`);
      const publishName = name && name.trim() ? name.trim() : rt.task.publishName;
      // SCOUT(studio-token-gate-origin-and-baseline) EDIT: an operator commit writes the live spec here; same rule, it
      // must not widen the authority baseline (SUITE-2).
      const path = await publishFixture({ projectDir: ctx.projectDir, name: publishName, spec: session.spec });
      return path;
    },
    onPublished: (path, { name }) => {
      slog('info', `operator commit: published version of record -> ${path}`);
      const publishName = name && name.trim() ? name.trim() : rt.task.publishName;
      if (publishName === 'baseline') {
        console.warn(
          `[studio ${S}] note: commit OVERWROTE the 'baseline' fixture (the served starting ` +
            `app). Commit under a name to keep the baseline: pass a checkpoint name from the ` +
            `wrapper, or restore with: git checkout -- ${path}`,
        );
      }
    },
    onError: (err: any) => slog('error', `commit publish failed: ${err?.message ?? err}`),
  });
  ctx.publishLoops.push(publishLoop);

  // Subscribe to operator intents for THIS session (token-gated upstream by the studio
  // ext capability matrix — steer needs studio.steer, commit needs studio.publish, §5/§10).
  // Routing lives in the single documented dispatch seam (studio/intent-dispatch.ts) so
  // parallel operator-interaction features extend DISJOINT branches; behaviour is
  // unchanged (steer -> steerLoop.steer, commit -> publishLoop.commit).
  ctx.studio.onIntent((intent) =>
    dispatchStudioIntent(intent, { session: S, steerLoop, publishLoop, log: slog }),
  );

  slog('info', 'watching — send a steer to refine the app, or commit to publish it.');
}

/** Build the task list: a --tasks manifest, else ONE implicit task from --prompt(-file). */
export async function resolveTasks(args: Args): Promise<StudioTask[]> {
  const defaults = {
    idBase: args.session,
    publish: args.publish,
    publishName: args.publishName,
    baseDir: process.cwd(),
  };
  if (args.tasks) {
    const manifestPath = isAbsolute(args.tasks) ? args.tasks : resolve(process.cwd(), args.tasks);
    const text = await readFile(manifestPath, 'utf8');
    // promptFile paths in a manifest resolve relative to the MANIFEST's dir.
    return parseManifest(text, { ...defaults, baseDir: dirname(manifestPath) });
  }
  // Single-session mode: fail fast if neither --prompt nor --prompt-file. Reuse the
  // normalizer so the one implicit task carries the same defaults/validation.
  const one = args.promptFile ? { promptFile: args.promptFile } : { prompt: args.prompt };
  return parseManifest(JSON.stringify([{ id: args.session, ...one }]), defaults);
}

async function main(): Promise<void> {
  const args = parseArgs(process.argv.slice(2));
  const projectDir = isAbsolute(args.project) ? args.project : resolve(REPO_ROOT, args.project);

  // 1. Resolve the task list up front (fail fast on a bad manifest / missing prompt) and
  //    mint each session's authentication secret. The token gates any privileged
  //    (write/steer/publish) role on that session; the studio's OWN agent actor gets a
  //    non-guessable id we VOUCH server-side, so it is privileged without carrying the
  //    token through the (token-less) browser runtime.
  const tasks = await resolveTasks(args);
  const runtimes: SessionRuntime[] = tasks.map((task) => ({
    task,
    // Single-sourced credential minting (server-ext.mintSessionCredentials): the
    // up-front path shares the EXACT token entropy/format and agent-actor format as
    // the runtime fork path, so a security-parameter change can never update one and
    // miss the other.
    // SCOUT(studio-token-gate-origin-and-baseline) EDIT: this spread gives no vouch secret; the secret is minted
    // by `vouchConnection` where the agent is vouched, so add the `vouch` field there.
    ...mintSessionCredentials(),
  }));

  // 2. Bind loopback by DEFAULT (private); --public binds all interfaces (0.0.0.0).
  const host = args.public ? '0.0.0.0' : '127.0.0.1';
  const studioWebDir = join(REPO_ROOT, 'studio', 'web');

  // Compose the studio extension and ARM the auth gate for EVERY session inside
  // `configure`, which the framework runs after the hub is created but BEFORE the socket
  // listens — so there is no window where a connection is accepted with a token/vouch not
  // yet set (§10).
  let studio!: ReturnType<typeof createStudioExt>;
  const server = await start({
    port: args.port,
    host,
    projectDir,
    staticMounts: [{ prefix: '/studio/', dir: studioWebDir }],
    configure: (hub) => {
      studio = createStudioExt(hub);
      hub.use(studio);
      for (const rt of runtimes) {
        studio.registerToken(rt.task.id, rt.token);
        // SCOUT(studio-token-gate-origin-and-baseline) EDIT: mint the agent's vouch secret here and keep it in the
        // SessionRuntime for openActor, replacing the name-based vouch.
        studio.vouchActor(rt.task.id, rt.agentActor);
      }
    },
  });

  const reachable = args.public
    ? await describeReachable({ port: server.port })
    : { publicIp: null as string | null, lan: [] as string[], hosts: ['127.0.0.1'] };
  const displayHost = args.public
    ? reachable.publicIp || reachable.lan[0] || '127.0.0.1'
    : '127.0.0.1';

  const concurrency = args.tasks ? (args.concurrency && args.concurrency > 0 ? args.concurrency : 2) : 1;

  console.log('');
  console.log('=============================================================');
  console.log(` Superfield Studio — live (${args.public ? 'public' : 'loopback/private'})`);
  console.log('=============================================================');
  console.log(` project     : ${projectDir}`);
  console.log(` bound       : ${host}:${server.port}`);
  if (args.public) {
    console.log(` public IP   : ${reachable.publicIp ?? '(none)'}`);
    console.log(` LAN         : ${reachable.lan.length ? reachable.lan.join(', ') : '(none)'}`);
  }
  console.log(` sessions    : ${runtimes.length}` + (args.tasks ? ` (concurrency ${concurrency})` : ''));
  // One live/watch/preview URL block per session (each with its own token, §10).
  for (const rt of runtimes) {
    const u = urlsFor(displayHost, server.port, rt.task.id, rt.token);
    console.log('-------------------------------------------------------------');
    console.log(` session : ${rt.task.id}${rt.task.label !== rt.task.id ? `  (${rt.task.label})` : ''}`);
    // SCOUT(studio-token-gate-origin-and-baseline) EDIT: the token is printed here and inside the live URL (SUITE-15);
    // print the fragment form only, so the token never reaches a query string or proxy log.
    console.log(` token   : ${rt.token}`);
    console.log(` live    : ${u.live}`);
    console.log(` watch   : ${u.watch}`);
    console.log(` preview : ${u.preview}`);
  }
  if (!args.public) {
    console.log('-------------------------------------------------------------');
    console.log(' (loopback only — pass --public to bind 0.0.0.0 / share on the LAN)');
  } else if (reachable.hosts.length > 1) {
    console.log('-------------------------------------------------------------');
    console.log(' (reachable on: ' + reachable.hosts.join(', ') + ')');
  }
  console.log('=============================================================');
  console.log('');

  // 3. Open the long-lived headless browser (one instance; one actor per session).
  const harness = await Harness.launch({ baseUrl: server.url, headless: !args.headful });

  // 4. Load the framework schema + the active project's baseline/seed fixtures (shared
  //    by every session — one active project per studio run, §1).
  const schema = JSON.parse(await readFile(join(REPO_ROOT, 'chord-runtime-js', 'schema.json'), 'utf8'));
  const fixturesDir = join(projectDir, 'tests', 'fixtures');
  const baseSpec = JSON.parse(await readFile(join(fixturesDir, 'baseline.json'), 'utf8'));
  const seed = JSON.parse(await readFile(join(fixturesDir, 'seed.json'), 'utf8'));

  const ctx: StudioContext = {
    server,
    studio,
    harness,
    schema,
    baseSpec,
    seed,
    projectDir,
    provider: args.provider,
    model: args.model,
    iterations: args.iterations,
    screencasts: [],
    steerLoops: [],
    publishLoops: [],
  };

  // Runtime session-fork (issue #6, §10). When an authenticated operator forks a
  // checkpoint over /ws, the studio ext mints the new session + its token SYNCHRONOUSLY
  // and hands us the ForkResult here. The server never runs the harness — WE attach the
  // fork's own generation/steer/commit loops (runSession) when it is EDITABLE
  // (`attachLoop`). The fork's agent joins as the server-vouched `agentActor`, so it is
  // privileged token-free; the operator's secret token stays with the requesting client.
  studio.onFork((result) => {
    // SCOUT(studio-token-gate-origin-and-baseline) EDIT: the fork's agent loop is opened from result.agentActor and
    // reaches openActor by name; require and carry the fork's vouch secret from the ForkResult into forkRt below.
    if (!result.attachLoop || !result.agentActor) return;
    const forkTask: StudioTask = {
      id: result.sessionId,
      label: `fork of ${result.seed}`,
      prompt:
        `Continue refining the existing app (seeded from the '${result.seed}' version of ` +
        `record). Apply the operator's steering and keep everything else intact.`,
      publish: args.publish,
      publishName: result.seed, // default commit target = the version of record it forked from
    };
    const forkRt: SessionRuntime = {
      task: forkTask,
      token: result.token,
      agentActor: result.agentActor,
      fork: { seed: result.seed },
    };
    void runSession(ctx, forkRt).catch((err) => {
      console.error(
        `[studio] fork session '${result.sessionId}' failed: ${err?.message ?? err}`,
      );
    });
  });

  // Long-lived cleanup: abort every steer loop, stop every screencast, close the browser,
  // close the server. exitCode is bumped to 1 if ANY session's generation failed, so
  // Ctrl-C after a failed run still exits non-zero (exit-0 ≠ success, §8).
  let stopping = false;
  let exitCode = 0;
  const shutdown = async () => {
    if (stopping) return;
    stopping = true;
    console.log('\n[studio] shutting down…');
    for (const s of ctx.steerLoops) s.stop(); // abort any in-flight steered generation
    for (const p of ctx.publishLoops) p.stop(); // ignore any further commits
    for (const s of ctx.screencasts) await s.stop().catch(() => {});
    await harness.close().catch(() => {});
    await server.close().catch(() => {});
    process.exit(exitCode);
  };
  process.on('SIGINT', () => { void shutdown(); });

  // 5. Drive every session through the bounded pool (--concurrency initial generations at
  //    once; each session then stays live + steerable). A session that fails generation is
  //    captured as a rejected result — it never aborts the others (test-coverage policy:
  //    surface the failure LOUDLY rather than silently continue as green).
  const results = await mapWithConcurrency(runtimes, concurrency, (rt) => runSession(ctx, rt));
  const failures = results.filter((r) => r.status === 'rejected');
  if (failures.length) {
    exitCode = 1;
    for (const f of failures) {
      if (f.status === 'rejected') console.error(`[studio] session failed: ${(f.reason as any)?.message ?? f.reason}`);
    }
    console.error(
      `[studio] ${failures.length}/${runtimes.length} session(s) failed generation — server still ` +
        `watching; Ctrl-C to stop (exit 1).`,
    );
  }

  // 6. Keep the server + screencasts running so humans can watch / preview / steer.
  console.log(
    `[studio] watching ${runtimes.length} session(s) — Ctrl-C to stop (send a steer to refine an app).`,
  );
}

// Only boot when run as the entrypoint (`bun studio/bin/studio.ts`), NOT when imported
// as a library — importing the pure helpers above for offline unit tests must never
// spawn a server or browser. `import.meta.main` is true only for the entry module under
// bun; it is undefined under the vitest/Vite runner, so the test import stays inert.
if ((import.meta as any).main) {
  main().catch((err) => {
    console.error('[studio] fatal:', err?.stack || err?.message || err);
    process.exit(1);
  });
}
