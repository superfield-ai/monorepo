// chord-server-ts/bin/chord-server.ts
//
// Standalone launcher for the reference Chord server: `bun chord-server-ts/bin/chord-server.ts`.
// Mirrors the env contract of server/index.ts's `import.meta.main` runner:
//   PORT        — TCP port to bind (default 4173).
//   SF_HOST     — bind host (default 127.0.0.1). '0.0.0.0'/'::' bind all interfaces;
//                 the advertised url is loopback-normalized by the core.
//   SF_PROJECT  — active project dir (default: the flagship Markdown editor).
//
// It only reads env and calls startChordServer(); all transport lives in the pure core.

import path from 'node:path';
import { startChordServer } from '../src/index';

const port = Number(process.env.PORT) || 4173;
const host = process.env.SF_HOST || '127.0.0.1';
const projectDir = process.env.SF_PROJECT ? path.resolve(process.env.SF_PROJECT) : undefined;

startChordServer({ port, host, projectDir })
  .then(({ url, registryVersion }) => {
    // eslint-disable-next-line no-console
    console.log(
      `[chord-server-ts] listening at ${url} (ws: ${url}/ws) — advertising ` +
        `chord/capabilities.json registryVersion=${registryVersion ?? '?'} at ${url}/chord/capabilities.json`,
    );
  })
  .catch((err) => {
    // eslint-disable-next-line no-console
    console.error('[chord-server-ts] failed to start:', err);
    process.exit(1);
  });
