// bin/studio.ts — `bun run studio` entrypoint (CONTRACTS §10).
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

import { start } from '../server/index';
import { describeReachable } from '../server/netinfo';
import { Harness } from '../harness/harness';
import { startScreencast } from '../harness/screencast';
import { resolvePrompt, generateSpec } from '../agent/driver';
import { publishFixture } from '../agent/publish';
// fabric/ stays JS (no build step) — keep the .js extension on these imports.
import { validateSpec } from '../fabric/validator.js';
import * as registry from '../fabric/registry.js';

// Repo root: bin/ -> ../ is the framework root.
const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));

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
      default:
        console.warn(`[studio] ignoring unknown flag: ${flag}`);
    }
  }
  return a;
}

function urlsFor(host: string, port: number, session: string) {
  const origin = `http://${host}:${port}`;
  return {
    live: `${origin}/fabric/index.html?session=${session}&actor=you&role=editor`,
    watch: `${origin}/fabric/watch.html?session=${session}`,
    preview: `${origin}/fabric/index.html?session=${session}-preview&actor=you&role=viewer`,
  };
}

async function main(): Promise<void> {
  const args = parseArgs(process.argv.slice(2));
  const projectDir = isAbsolute(args.project) ? args.project : resolve(REPO_ROOT, args.project);
  const S = args.session;

  // 1. Resolve the prompt up front (fail fast if neither --prompt nor --prompt-file).
  const prompt = await resolvePrompt({ prompt: args.prompt, promptFile: args.promptFile });

  // 2. Boot the server PUBLICLY (0.0.0.0). `server.url` uses a loopback host so the
  //    local harness/Playwright can navigate even though we bind all interfaces.
  const server = await start({ port: args.port, host: '0.0.0.0', projectDir });
  const reachable = await describeReachable({ port: server.port });
  const displayHost = reachable.publicIp || reachable.lan[0] || '127.0.0.1';
  const u = urlsFor(displayHost, server.port, S);

  console.log('');
  console.log('=============================================================');
  console.log(' Superfield Studio — live');
  console.log('=============================================================');
  console.log(` project   : ${projectDir}`);
  console.log(` bound     : 0.0.0.0:${server.port}`);
  console.log(` public IP : ${reachable.publicIp ?? '(none)'}`);
  console.log(` LAN       : ${reachable.lan.length ? reachable.lan.join(', ') : '(none)'}`);
  console.log('-------------------------------------------------------------');
  console.log(` live    : ${u.live}`);
  console.log(` watch   : ${u.watch}`);
  console.log(` preview : ${u.preview}`);
  if (reachable.hosts.length > 1) {
    console.log('-------------------------------------------------------------');
    console.log(' (reachable on: ' + reachable.hosts.join(', ') + ')');
  }
  console.log('=============================================================');
  console.log('');

  // 3. Open the agent actor in a (headless by default) browser + start the screencast.
  const harness = await Harness.launch({ baseUrl: server.url, headless: !args.headful });
  const actor = await harness.openActor({ session: S, actor: 'agent', role: 'editor' });
  await actor.waitFor(() => !!document.body);
  const screencast = await startScreencast(actor, (dataUrl) => server.hub.broadcastFrame(S, dataUrl));

  // Long-lived cleanup: stop the screencast, close the browser, close the server.
  // `exitCode` starts at 0 (clean) and is bumped to 1 if generation fails, so Ctrl-C
  // after a failed run still exits non-zero (exit-0 ≠ success, §8).
  let stopping = false;
  let exitCode = 0;
  const shutdown = async () => {
    if (stopping) return;
    stopping = true;
    console.log('\n[studio] shutting down…');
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
      console.log(`[studio] iteration ${iter}/${args.iterations}: generating spec…`);
      const result = await generateSpec({
        prompt,
        schema,
        registry,
        validateSpec,
        baseSpec,
        seed,
        provider: args.provider,
        model: args.model,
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
      console.log(
        `[studio] iteration ${iter}: spec valid (${result.attempts} attempt(s)${via}); injecting…`,
      );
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

  // 6. Keep the server + screencast running so humans can watch / preview.
  console.log('[studio] watching — Ctrl-C to stop.');
}

main().catch((err) => {
  console.error('[studio] fatal:', err?.stack || err?.message || err);
  process.exit(1);
});
