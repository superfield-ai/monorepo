// test/path-contain.test.ts — the ONE shared path-containment guard (issue #63).
//
// server/path-contain.ts is the single source of truth the five filesystem boundaries
// route through: static serving, /fixtures serving, static mounts (server/index.ts),
// seed loading (server/session.ts), and the fixtures WRITE (agent/publish.ts). Before
// consolidation the "resolve + strip `..` + contain" logic was hand-written five times
// and had DIVERGED — the seed-load and publish copies lacked the realpath symlink
// defense the three server routes carried. This suite proves the unified helper's TWO
// directions (contained accepted; traversal AND symlink escape refused) directly, and a
// CONSOLIDATION guard greps the source so the inline copies cannot silently reappear.
//
// Loud-skip: there is no skip branch. Real symlinks drive the escape cases; if the
// platform cannot make symlinks the setup FAILS loudly (no vacuous green).
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import {
  mkdtempSync,
  mkdirSync,
  writeFileSync,
  symlinkSync,
  rmSync,
  realpathSync,
} from 'node:fs';
import { readFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { containedPath, sanitizeRelative } from '../server/path-contain';

describe('containedPath — logical containment (both directions)', () => {
  let base: string;

  beforeAll(() => {
    base = realpathSync(mkdtempSync(join(tmpdir(), 'sf-contain-')));
    mkdirSync(join(base, 'sub'), { recursive: true });
    writeFileSync(join(base, 'ok.txt'), 'inside');
    writeFileSync(join(base, 'sub', 'nested.txt'), 'nested');
  });

  afterAll(() => rmSync(base, { recursive: true, force: true }));

  it('ACCEPTS a contained relative path and returns the in-root absolute path', () => {
    expect(containedPath(base, 'ok.txt')).toBe(join(base, 'ok.txt'));
    expect(containedPath(base, 'sub/nested.txt')).toBe(join(base, 'sub', 'nested.txt'));
  });

  it('ACCEPTS a not-yet-existing contained target (for writes/404s)', () => {
    expect(containedPath(base, 'missing.txt')).toBe(join(base, 'missing.txt'));
  });

  it('REFUSES a ../ traversal (lenient readers neutralize to a within-root miss)', () => {
    // Lenient mode strips the leading escape -> a within-root name, never an escape.
    const r = containedPath(base, '../../etc/passwd');
    expect(r).toBe(join(base, 'etc', 'passwd'));
    // The important guarantee: whatever it returns stays INSIDE base.
    expect(r!.startsWith(base)).toBe(true);
  });

  it('strict mode REFUSES (null) a ../ traversal instead of neutralizing it', () => {
    expect(containedPath(base, '../../evil', { strict: true })).toBeNull();
    expect(containedPath(base, '../evil', { strict: true })).toBeNull();
  });

  it('strict mode REFUSES an absolute path', () => {
    expect(containedPath(base, '/etc/passwd', { strict: true })).toBeNull();
    expect(containedPath(base, join(tmpdir(), 'x'), { strict: true })).toBeNull();
  });

  it('strict mode ACCEPTS a contained name (incl. interior ../ that stays inside)', () => {
    expect(containedPath(base, 'ok.txt', { strict: true })).toBe(join(base, 'ok.txt'));
    expect(containedPath(base, 'sub/../ok.txt', { strict: true })).toBe(join(base, 'ok.txt'));
  });

  it('returns null for empty / non-string input', () => {
    expect(containedPath(base, '')).toBeNull();
    // @ts-expect-error runtime robustness
    expect(containedPath(base, undefined)).toBeNull();
  });
});

describe('containedPath — realpath SYMLINK defense (the divergence #63 fixes)', () => {
  let base: string;
  let secret: string;

  beforeAll(() => {
    base = realpathSync(mkdtempSync(join(tmpdir(), 'sf-symlink-')));
    writeFileSync(join(base, 'ok.txt'), 'inside');
    secret = realpathSync(mkdtempSync(join(tmpdir(), 'sf-symlink-secret-')));
    writeFileSync(join(secret, 'secret.txt'), 'OUTSIDE');
    // A symlink INSIDE base pointing at a FILE outside base (read escape).
    symlinkSync(join(secret, 'secret.txt'), join(base, 'escape.txt'));
    // A symlink INSIDE base pointing at a DIR outside base (write/read escape).
    symlinkSync(secret, join(base, 'linkdir'));
  });

  afterAll(() => {
    rmSync(base, { recursive: true, force: true });
    rmSync(secret, { recursive: true, force: true });
  });

  it('serves a real contained file by its resolved real path', () => {
    expect(containedPath(base, 'ok.txt')).toBe(join(base, 'ok.txt'));
  });

  it('REFUSES a symlinked FILE that resolves outside base', () => {
    // The file EXISTS, so only the realpath defense can catch it — the exact gap the
    // seed-load and publish copies previously had.
    expect(containedPath(base, 'escape.txt')).toBeNull();
    expect(containedPath(base, 'escape.txt', { strict: true })).toBeNull();
  });

  it('REFUSES a path that traverses a symlinked DIR out of base (write escape)', () => {
    // linkdir -> secret; a WRITE to linkdir/pwn.txt would land outside base without the
    // ancestor-realpath check, even though the leaf does not exist yet.
    expect(containedPath(base, 'linkdir/pwn.txt', { strict: true })).toBeNull();
    expect(containedPath(base, 'linkdir/pwn.txt')).toBeNull();
  });
});

describe('sanitizeRelative', () => {
  it('strips leading ../ and slashes, normalizes interior segments', () => {
    expect(sanitizeRelative('../../a/b')).toBe(join('a', 'b'));
    expect(sanitizeRelative('/a/b')).toBe(join('a', 'b'));
    expect(sanitizeRelative('a/../b')).toBe('b');
  });
  it('returns empty for a pure escape / empty input', () => {
    expect(sanitizeRelative('../..')).toBe('');
    expect(sanitizeRelative('')).toBe('');
  });
});

// ----------------------------------------------------------------------------
// CONSOLIDATION guard (issue #63 AC): the five inline copies collapsed to ONE shared
// import. This greps the source so a future edit re-inlining a bespoke `..`-strip +
// realpath block (silently reopening the divergence) turns this required `test` job RED.
// ----------------------------------------------------------------------------
describe('single-source-of-truth: all call sites import the shared helper', () => {
  const read = (rel: string) =>
    readFile(new URL(`../${rel}`, import.meta.url), 'utf8');

  it('server/index.ts, server/session.ts, agent/publish.ts import containedPath', async () => {
    const [index, session, publish] = await Promise.all([
      read('server/index.ts'),
      read('server/session.ts'),
      read('agent/publish.ts'),
    ]);
    for (const src of [index, session, publish]) {
      expect(src).toMatch(/from ['"](\.\.\/server\/|\.\/)path-contain['"]/);
      expect(src).toContain('containedPath');
    }
  });

  it('the inline realpath+strip duplicate blocks are gone (only path-contain.ts owns them)', async () => {
    const [index, session, publish, helper] = await Promise.all([
      read('server/index.ts'),
      read('server/session.ts'),
      read('agent/publish.ts'),
      read('server/path-contain.ts'),
    ]);
    // The realpath symlink defense (realpathSync) lives ONLY in the shared helper now.
    expect(helper).toContain('realpathSync');
    expect(index).not.toContain('realpathSync');
    expect(session).not.toContain('realpathSync');
    expect(publish).not.toContain('realpathSync');
    // The bespoke leading-`..` strip regex is centralized in the helper (sanitizeRelative)
    // and must not be re-inlined at any call site.
    const stripRegex = 'replace(/^(\\.\\.';
    expect(helper).toContain(stripRegex);
    expect(index).not.toContain(stripRegex);
    expect(session).not.toContain(stripRegex);
    expect(publish).not.toContain(stripRegex);
    // The old inline helper name is retired.
    expect(index).not.toContain('function realpathContained');
  });
});
