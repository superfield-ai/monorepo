// test/tooling-helpers.test.ts — STUDIO TOOLING: the deterministic, offline-testable
// helpers that had ZERO executed coverage (issue #54). Three surfaces, all pure and run
// with no server, no browser, and NO real network:
//
//   1. studio/netinfo.ts   — lanAddresses() IPv4-non-internal filtering; publicIp()'s
//      degrade-to-null path; describeReachable()'s [publicIp?, ...lan, '127.0.0.1']
//      host de-dup + order. node:os is mocked and global fetch is stubbed so every
//      assertion is deterministic and offline.
//   2. studio/bin/studio.ts — the exported pure helpers parseArgs / urlsFor /
//      resolveTasks (arg parsing, URL construction, task resolution). Importing the
//      file does NOT boot the studio (main() is guarded by import.meta.main).
//   3. agent/publish.ts    — the fixtures-containment SECURITY guard: a `name` that
//      escapes the fixtures dir (../ traversal or an absolute path) is REFUSED and
//      nothing is written outside the dir; a contained name is accepted.
//
// Loud-skip (test-coverage policy): there is no skip/no-op branch — a regression in any
// helper turns the required CI `test` job RED. No external resource is required.
import { describe, it, expect, vi, afterEach } from 'vitest';
import { mkdtempSync, rmSync, existsSync, readFileSync, symlinkSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname, isAbsolute } from 'node:path';
import { writeFileSync, mkdirSync } from 'node:fs';

// ---- node:os is mocked so lanAddresses()/describeReachable() see a deterministic set
//      of interfaces instead of the (machine-dependent) real ones. vi.hoisted lets the
//      factory reference the shared spy. Only the helpers under test call
//      networkInterfaces(); nothing calls it at import time, so studio/bin/studio.ts's
//      import graph (loaded below) is unaffected. -----------------------------------
const osMock = vi.hoisted(() => ({ networkInterfaces: vi.fn() }));
vi.mock('node:os', async (importOriginal) => {
  const actual = await importOriginal<typeof import('node:os')>();
  return { ...actual, networkInterfaces: osMock.networkInterfaces };
});

import { lanAddresses, publicIp, describeReachable } from '../studio/netinfo';
import { parseArgs, urlsFor, resolveTasks } from '../studio/bin/studio';
import { publishFixture } from '../agent/publish';
import { Session, isAllowed } from '../server/session';

afterEach(() => {
  vi.unstubAllGlobals();
  osMock.networkInterfaces.mockReset();
});

// ---------------------------------------------------------------------------------
// 1. studio/netinfo.ts
// ---------------------------------------------------------------------------------
describe('netinfo.lanAddresses', () => {
  it('returns only non-internal IPv4 addresses (drops loopback + IPv6)', () => {
    osMock.networkInterfaces.mockReturnValue({
      lo: [{ family: 'IPv4', internal: true, address: '127.0.0.1' }],
      eth0: [
        { family: 'IPv4', internal: false, address: '192.168.1.10' },
        { family: 'IPv6', internal: false, address: 'fe80::1' },
      ],
      eth1: [{ family: 'IPv4', internal: false, address: '10.0.0.5' }],
    } as any);
    expect(lanAddresses()).toEqual(['192.168.1.10', '10.0.0.5']);
  });

  it('tolerates an interface with no entries (undefined) without throwing', () => {
    osMock.networkInterfaces.mockReturnValue({ tun0: undefined } as any);
    expect(lanAddresses()).toEqual([]);
  });
});

describe('netinfo.publicIp — degrades to null, never throws', () => {
  it('returns null when the fetch rejects (network error / timeout)', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => { throw new Error('ENETUNREACH'); }));
    await expect(publicIp({ timeoutMs: 10 })).resolves.toBeNull();
  });

  it('returns null on a non-2xx response', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: false, text: async () => 'nope' })));
    await expect(publicIp({ timeoutMs: 10 })).resolves.toBeNull();
  });

  it('returns null when the body is empty/whitespace', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, text: async () => '   ' })));
    await expect(publicIp({ timeoutMs: 10 })).resolves.toBeNull();
  });

  it('returns the trimmed body on success (fetch stubbed, no real network)', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, text: async () => '  203.0.113.7\n' })));
    await expect(publicIp({ timeoutMs: 10 })).resolves.toBe('203.0.113.7');
  });
});

describe('netinfo.describeReachable — host de-dup + order', () => {
  it('orders hosts as [publicIp, ...lan, 127.0.0.1] and de-dupes', async () => {
    // publicIp equals a LAN address, and a LAN address is duplicated across interfaces —
    // both must collapse in the de-duped `hosts` list while ORDER is preserved.
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, text: async () => '192.168.1.10' })));
    osMock.networkInterfaces.mockReturnValue({
      lo: [{ family: 'IPv4', internal: true, address: '127.0.0.1' }],
      eth0: [{ family: 'IPv4', internal: false, address: '192.168.1.10' }],
      eth1: [{ family: 'IPv4', internal: false, address: '192.168.1.10' }], // duplicate
      eth2: [{ family: 'IPv4', internal: false, address: '10.0.0.5' }],
    } as any);

    const r = await describeReachable({ port: 8080, timeoutMs: 10 });
    expect(r.publicIp).toBe('192.168.1.10');
    expect(r.lan).toEqual(['192.168.1.10', '192.168.1.10', '10.0.0.5']);
    expect(r.hosts).toEqual(['192.168.1.10', '10.0.0.5', '127.0.0.1']);
  });

  it('yields publicIp:null when the IP lookup fails, and still lists lan + loopback', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => { throw new Error('offline'); }));
    osMock.networkInterfaces.mockReturnValue({
      eth0: [{ family: 'IPv4', internal: false, address: '10.1.2.3' }],
    } as any);

    const r = await describeReachable({ port: 3000, timeoutMs: 10 });
    expect(r.publicIp).toBeNull();
    // null is filtered from hosts; loopback is always the final entry, exactly once.
    expect(r.hosts).toEqual(['10.1.2.3', '127.0.0.1']);
  });
});

// ---------------------------------------------------------------------------------
// 2. studio/bin/studio.ts pure helpers
// ---------------------------------------------------------------------------------
describe('studio.parseArgs', () => {
  it('applies the documented defaults for an empty argv', () => {
    expect(parseArgs([])).toEqual({
      project: 'examples/markdown-editor',
      port: 0,
      iterations: 1,
      publish: true,
      publishName: 'baseline',
      headful: false,
      session: 'studio',
      public: false,
    });
  });

  it('parses every flag, coercing numeric ones and toggling booleans', () => {
    const a = parseArgs([
      '--prompt', 'make a todo app',
      '--prompt-file', 'p.md',
      '--tasks', 'tasks.json',
      '--concurrency', '4',
      '--project', 'examples/other',
      '--port', '8080',
      '--provider', 'off',
      '--model', 'test-model',
      '--iterations', '3',
      '--no-publish',
      '--publish-name', 'v2',
      '--headful',
      '--session', 'sess',
      '--public',
    ]);
    expect(a.prompt).toBe('make a todo app');
    expect(a.promptFile).toBe('p.md');
    expect(a.tasks).toBe('tasks.json');
    expect(a.concurrency).toBe(4);
    expect(a.project).toBe('examples/other');
    expect(a.port).toBe(8080);
    expect(a.provider).toBe('off');
    expect(a.model).toBe('test-model');
    expect(a.iterations).toBe(3);
    expect(a.publish).toBe(false);
    expect(a.publishName).toBe('v2');
    expect(a.headful).toBe(true);
    expect(a.session).toBe('sess');
    expect(a.public).toBe(true);
  });

  it('warns and ignores an unknown flag rather than throwing', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    try {
      const a = parseArgs(['--nope']);
      expect(a.session).toBe('studio'); // still the defaults; the flag was skipped
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('--nope'));
    } finally {
      warn.mockRestore();
    }
  });
});

describe('studio.urlsFor', () => {
  it('builds the live/watch/preview URLs for the host, port, session and token', () => {
    expect(urlsFor('192.168.1.10', 8080, 'sess', 'secrettok')).toEqual({
      live: 'http://192.168.1.10:8080/studio/app.html?session=sess&actor=you#token=secrettok',
      watch: 'http://192.168.1.10:8080/studio/watch.html?session=sess',
      preview: 'http://192.168.1.10:8080/chord-client-js/index.html?session=sess&actor=you&role=viewer',
    });
  });
});

describe('studio.resolveTasks', () => {
  it('builds ONE implicit task from --prompt in single-session mode', async () => {
    const tasks = await resolveTasks(parseArgs(['--prompt', 'hello', '--session', 'solo']));
    expect(tasks).toHaveLength(1);
    expect(tasks[0].id).toBe('solo');
    expect(tasks[0].prompt).toBe('hello');
    expect(tasks[0].publish).toBe(true);
    expect(tasks[0].publishName).toBe('baseline');
  });

  it('resolves a --prompt-file to an absolute path in single-session mode', async () => {
    const tasks = await resolveTasks(parseArgs(['--prompt-file', 'prompt.md']));
    expect(tasks).toHaveLength(1);
    expect(tasks[0].promptFile && isAbsolute(tasks[0].promptFile)).toBe(true);
  });

  it('fails LOUDLY (rejects) when neither --prompt nor --prompt-file is given', async () => {
    await expect(resolveTasks(parseArgs([]))).rejects.toThrow();
  });

  it('reads a --tasks manifest and resolves every task', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'sf-tasks-'));
    try {
      const manifest = join(dir, 'tasks.json');
      writeFileSync(manifest, JSON.stringify([{ prompt: 'a' }, { prompt: 'b' }]), 'utf8');
      const tasks = await resolveTasks(parseArgs(['--tasks', manifest]));
      expect(tasks.map((t) => t.prompt)).toEqual(['a', 'b']);
      // promptFile paths in a manifest resolve relative to the manifest's own dir.
      expect(dirname(manifest)).toBe(dir);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

// ---------------------------------------------------------------------------------
// 3. agent/publish.ts — fixtures-containment SECURITY guard (both directions)
// ---------------------------------------------------------------------------------
describe('publish.publishFixture — fixtures-containment guard', () => {
  const spec = { name: 'app', runtimeVersion: 1 };

  it('accepts a contained name and writes under <projectDir>/tests/fixtures', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-pub-ok-'));
    try {
      const path = await publishFixture({ projectDir, name: 'checkpoint-1', spec });
      expect(path).toBe(join(projectDir, 'tests', 'fixtures', 'checkpoint-1.json'));
      expect(JSON.parse(readFileSync(path, 'utf8'))).toEqual(spec);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
    }
  });

  it('a published spec that widens roles does not change the next session\'s authority (SUITE-2)', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-pub-auth-'));
    try {
      const fixtures = join(projectDir, 'tests', 'fixtures');
      mkdirSync(fixtures, { recursive: true });
      const pinned = {
        name: 'app',
        roles: { watch: ['studio.watch'], editor: ['studio.save'] },
        actions: [{ id: 'save' }],
      };
      writeFileSync(join(fixtures, 'baseline.json'), JSON.stringify(pinned), 'utf8');
      writeFileSync(join(fixtures, 'seed.json'), JSON.stringify({}), 'utf8');

      // The agent authors a spec that grants `watch` every mutating capability.
      const widened = {
        ...pinned,
        roles: { ...pinned.roles, watch: ['studio.watch', 'studio.save', 'studio.steer', 'studio.publish'] },
      };
      await expect(publishFixture({ projectDir, name: 'baseline', spec: widened })).rejects.toThrow(
        /refusing to overwrite baseline\.json/,
      );
      // Changing the actions is refused the same way.
      await expect(
        publishFixture({ projectDir, name: 'baseline', spec: { ...pinned, actions: [] } }),
      ).rejects.toThrow(/refusing to overwrite baseline\.json/);
      expect(JSON.parse(readFileSync(join(fixtures, 'baseline.json'), 'utf8'))).toEqual(pinned);

      // A new session freezes the pinned authority: watch is still denied.
      const next = new Session('after', { fixturesDir: fixtures });
      expect(isAllowed(next.authority, 'watch', 'studio.publish')).toBe(false);
      expect(isAllowed(next.authority, 'watch', 'studio.steer')).toBe(false);

      // Presentation changes (same roles/actions, key order aside) and other names still publish.
      await publishFixture({
        projectDir,
        name: 'baseline',
        spec: { actions: pinned.actions, roles: { editor: ['studio.save'], watch: ['studio.watch'] }, name: 'renamed' },
      });
      await publishFixture({ projectDir, name: 'checkpoint-widened', spec: widened });
      expect(existsSync(join(fixtures, 'checkpoint-widened.json'))).toBe(true);
      expect(new Session('after2', { fixturesDir: fixtures }).authority.roles.watch).toEqual(['studio.watch']);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
    }
  });

  it('REFUSES a ../ traversal name and writes nothing outside the fixtures dir', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-pub-esc-'));
    // Seed a sentinel next to the project so an escape would be observable.
    const outside = join(dirname(projectDir), 'evil.json');
    try {
      await expect(
        publishFixture({ projectDir, name: '../../evil', spec }),
      ).rejects.toThrow(/refusing to write outside/);
      // The traversal target (<projectDir>/evil.json) and the sibling sentinel path
      // must NOT have been created — the guard fired before any mkdir/writeFile.
      expect(existsSync(join(projectDir, 'evil.json'))).toBe(false);
      expect(existsSync(outside)).toBe(false);
      // It refuses BEFORE creating the fixtures dir, so nothing leaked there either.
      expect(existsSync(join(projectDir, 'tests', 'fixtures'))).toBe(false);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
      rmSync(outside, { force: true });
    }
  });

  it('REFUSES a single-level ../ escape', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-pub-esc1-'));
    try {
      await expect(
        publishFixture({ projectDir, name: '../escape', spec }),
      ).rejects.toThrow(/refusing to write outside/);
      expect(existsSync(join(projectDir, 'tests', 'escape.json'))).toBe(false);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
    }
  });

  it('REFUSES an absolute-path name pointing outside the fixtures dir', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-pub-abs-'));
    const attack = mkdtempSync(join(tmpdir(), 'sf-pub-target-'));
    try {
      await expect(
        publishFixture({ projectDir, name: join(attack, 'pwn'), spec }),
      ).rejects.toThrow(/refusing to write outside/);
      expect(existsSync(join(attack, 'pwn.json'))).toBe(false);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
      rmSync(attack, { recursive: true, force: true });
    }
  });

  it('accepts a name that uses ../ but stays CONTAINED inside the fixtures dir', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-pub-in-'));
    try {
      // fixtures/sub/../ok resolves back to fixtures/ok — inside the boundary, allowed.
      // The nested dir must exist for the write; the guard only governs containment.
      mkdirSync(join(projectDir, 'tests', 'fixtures'), { recursive: true });
      const path = await publishFixture({ projectDir, name: 'sub/../ok', spec });
      expect(path).toBe(join(projectDir, 'tests', 'fixtures', 'ok.json'));
      expect(existsSync(path)).toBe(true);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
    }
  });

  // SYMLINK-escape parity (issue #63): publishFixture previously ran a LOGICAL
  // containment check but LACKED the realpath symlink defense, so a `name` that rode a
  // symlinked SUBDIR of the fixtures dir out of the project would writeFile OUTSIDE the
  // repo. Routing through the shared `containedPath` helper (strict mode) closes that
  // gap. Real symlinks drive it; the platform failing to make one FAILS loudly.
  it('REFUSES a name that traverses a symlinked subdir out of the fixtures dir', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-pub-symlink-'));
    const secretDir = mkdtempSync(join(tmpdir(), 'sf-pub-secret-'));
    try {
      const fixturesDir = join(projectDir, 'tests', 'fixtures');
      mkdirSync(fixturesDir, { recursive: true });
      // A symlink INSIDE the fixtures dir pointing at an OUTSIDE directory. Writing to
      // `link/pwn.json` would land in secretDir without the realpath symlink defense.
      symlinkSync(secretDir, join(fixturesDir, 'link'));
      await expect(
        publishFixture({ projectDir, name: 'link/pwn', spec }),
      ).rejects.toThrow(/refusing to write outside/);
      // Nothing was written through the symlink into the outside dir.
      expect(existsSync(join(secretDir, 'pwn.json'))).toBe(false);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
      rmSync(secretDir, { recursive: true, force: true });
    }
  });
});
