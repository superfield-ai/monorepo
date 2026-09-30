// server/path-contain.ts
//
// ONE path-containment guard shared by every filesystem boundary in the reference
// implementation and the keyless generator: static serving, /fixtures serving, and
// caller static mounts (server/index.ts), seed-fixture loading (server/session.ts),
// and the single sanctioned fixtures WRITE (agent/publish.ts).
//
// Before this module the "resolve a request path, strip `..`, verify containment"
// logic was hand-written FIVE times and had already DIVERGED: the three server routes
// carried a realpath symlink defense, but the seed-load and publish copies did NOT — so
// a symlink planted inside a project's fixtures dir could escape the sandbox on exactly
// those two paths (read-arbitrary-file-as-authoritative-spec on seed; write-outside-the
// -repo on publish). Consolidating to one source of truth HARDENS the two weaker copies
// and means a future traversal-bypass fix is made ONCE and reaches every boundary
// (C5 traversal guard; C15 publish containment).
//
// LAYERING: leaf module — it imports only node builtins. `server/` (framework core)
// owns it; `agent/` (tooling) may depend on it because tooling → framework is the
// sanctioned direction (C17). It never imports server/session, hub, ws, or anything
// from agent/, so pulling it into agent/publish.ts adds no framework runtime to the
// generator. It is deliberately NOT in `fabric/` (the browser runtime cannot use
// node:fs) and never makes fabric/ depend on server/.

import { realpathSync } from 'node:fs';
import path from 'node:path';

/**
 * Neutralize a request sub-path / bare name into a RELATIVE path that can only ever be
 * joined *inside* a base dir: normalize `.`/`..` segments, then strip any LEADING `..`
 * and path-separator segments. Returns '' when nothing contained remains (the input was
 * entirely a traversal escape, empty, or only separators). Readers use this so a
 * malformed URL neutralizes to a within-root miss (a 404), matching the long-standing
 * static-route behaviour.
 */
export function sanitizeRelative(requested: string): string {
  if (typeof requested !== 'string' || !requested) return '';
  const rel = path
    .normalize(requested)
    .replace(/^(\.\.([/\\]|$))+/, '')
    .replace(/^[/\\]+/, '');
  // path.normalize('') / a pure-`.` request collapses to '.', which is the base dir
  // itself, not a contained sub-path — treat it as "nothing usable".
  return rel === '.' ? '' : rel;
}

export interface ContainOpts {
  /**
   * Strict WRITE mode (agent/publish.ts). A writer must REFUSE a hostile name, never
   * silently redirect it: with `strict`, a requested path that escapes `baseDir` (a
   * `..` traversal or an absolute path) resolves to null instead of being stripped to a
   * within-root remainder. Readers leave this false.
   */
  strict?: boolean;
}

/**
 * Resolve `requested` (a URL sub-path or a bare fixture name) against `baseDir` and
 * return the absolute path to use — GUARANTEED to stay inside `baseDir` — or null if it
 * escapes. TWO independent escapes are refused:
 *
 *   1. Logical `..` traversal after normalization (and, in strict mode, an absolute
 *      path);
 *   2. SYMLINK escape — `stat`/`readFile`/`writeFile` follow symlinks, so a symlink
 *      INSIDE `baseDir` that points OUT would otherwise leak. The real path of the
 *      target (or, when the target does not exist yet, its deepest existing ancestor —
 *      so a WRITE that traverses a symlinked directory is refused too) is resolved and
 *      re-checked against the real `baseDir`.
 *
 * Returns the target's real path when it exists (so a symlinked-but-contained file is
 * served by its resolved path), else the logical join (the caller then reads/writes it,
 * or 404s a missing read).
 */
export function containedPath(
  baseDir: string,
  requested: string,
  opts: ContainOpts = {},
): string | null {
  if (typeof baseDir !== 'string' || typeof requested !== 'string' || !requested) {
    return null;
  }
  // Readers strip a leading escape to a within-root miss; a strict writer keeps the
  // (normalized) request intact so an escape is REFUSED below rather than redirected.
  const rel = opts.strict ? path.normalize(requested) : sanitizeRelative(requested);
  if (!rel) return null;

  // resolve() (not join) so an ABSOLUTE `rel` stays absolute and then fails the
  // containment check below; for a relative `rel` it equals join(baseDir, rel).
  const abs = path.resolve(baseDir, rel);

  // (1) Logical containment: the joined path must stay within baseDir.
  const relCheck = path.relative(baseDir, abs);
  if (relCheck.startsWith('..') || path.isAbsolute(relCheck)) return null;

  // (2) Symlink defense.
  return realpathContained(abs, baseDir);
}

/**
 * Resolve the real path of `abs` (or its deepest existing ancestor that is still at or
 * below `baseDir`) and require it to stay within the real `baseDir`. `baseDir` itself is
 * the trusted root — we never walk above it (it may not even exist yet, e.g. publish
 * resolves containment BEFORE creating the fixtures dir). Returns the target's real path
 * if it exists, the logical `abs` if it does not (its in-sandbox ancestors validated),
 * or null on a symlink escape.
 */
function realpathContained(abs: string, baseDir: string): string | null {
  const realBase = tryRealpath(baseDir) ?? path.resolve(baseDir);

  // Deepest existing ancestor of `abs`, but never above baseDir. This captures every
  // symlink that is actually on disk INSIDE the sandbox; the non-existing tail is pure
  // logical names (no symlinks, since they do not exist).
  let ancestor: string | null = abs;
  while (ancestor && ancestor !== baseDir && ancestor !== realBase) {
    const withinRel = path.relative(baseDir, ancestor);
    if (withinRel.startsWith('..') || path.isAbsolute(withinRel)) break;
    const real = tryRealpath(ancestor);
    if (real !== null) {
      const relReal = path.relative(realBase, real);
      if (relReal.startsWith('..') || path.isAbsolute(relReal)) return null;
      break; // deepest existing in-sandbox ancestor is contained
    }
    const parent = path.dirname(ancestor);
    if (parent === ancestor) break;
    ancestor = parent;
  }

  const realTarget = tryRealpath(abs);
  return realTarget ?? abs;
}

function tryRealpath(p: string): string | null {
  try {
    return realpathSync(p);
  } catch {
    return null;
  }
}
