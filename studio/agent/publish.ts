// agent/publish.ts — publish a completed spec as a project's version of record (C15).
//
// The agent iterates on EPHEMERAL live-session state; nothing is written to a project's
// fixtures until the run explicitly completes. On completion, publishFixture writes the
// spec to <projectDir>/tests/fixtures/<name>.json — the git-tracked version of record
// (protocol §13, C15). Preview = open a fresh session (it loads the published fixture);
// earlier versions = `git checkout`.
//
// This is the ONE sanctioned write into a project's fixtures (architecture §1.1): the path is
// resolved and CONTAINED to that project's fixtures dir, so a crafted `name` can never
// escape the project and clobber framework files.

import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { basename, resolve } from 'node:path';

// The one path-containment guard shared with the server routes and the seed loader
// (server/path-contain.ts). agent/ is tooling and may depend on the framework core
// (C17). Using the SAME helper here — in strict WRITE mode — gives this, the only
// sanctioned write into a project's fixtures, the realpath symlink defense the inline
// copy previously LACKED, so a hostile `name` can neither `..`-escape NOR ride a symlink
// out of the fixtures dir.
import { containedPath } from '../server/path-contain';

// The domain spec is untrusted dynamic JSON — typed loosely (protocol §3).
type Spec = Record<string, any>;

// Key-order-independent JSON, so two equal authority blocks compare equal.
function canonical(v: unknown): string {
  if (Array.isArray(v)) return `[${v.map(canonical).join(',')}]`;
  if (v && typeof v === 'object') {
    const o = v as Record<string, unknown>;
    return `{${Object.keys(o)
      .sort()
      .map((k) => `${JSON.stringify(k)}:${canonical(o[k])}`)
      .join(',')}}`;
  }
  return JSON.stringify(v) ?? 'null';
}

/**
 * Write `spec` to <projectDir>/tests/fixtures/<name|'baseline'>.json, pretty-printed
 * (2-space) with a trailing newline. Creates the fixtures dir if missing. REFUSES to
 * write outside the project's fixtures dir (containment check). Returns the absolute path.
 *
 * @param opts.projectDir  the active project root (e.g. examples/markdown-editor)
 * @param opts.name        fixture base name without extension (default 'baseline')
 * @param opts.spec        the completed domain spec
 */
export async function publishFixture(opts: {
  projectDir: string;
  name?: string;
  spec: Spec;
}): Promise<string> {
  const projectDir = resolve(opts.projectDir);
  const fixturesDir = resolve(projectDir, 'tests', 'fixtures');
  const name = opts.name && opts.name.trim() ? opts.name.trim() : 'baseline';

  // Resolve the target and require it to live INSIDE the fixtures dir — a `name` like
  // "../../evil", an absolute path, or a symlink escape would otherwise leave the
  // project (C15 safety). `strict` so a hostile name is REFUSED, never silently
  // redirected onto a valid-looking in-root file.
  const target = containedPath(fixturesDir, `${name}.json`, { strict: true });
  if (!target) {
    throw new Error(
      `[agent/publish] refusing to write outside the project fixtures dir: ` +
        `name="${name}" resolves outside ${fixturesDir}`,
    );
  }

  // Every new session freezes its authority (`roles`, `actions`) from baseline.json (C6). A
  // publish must never change it: refuse to overwrite baseline.json with a spec whose roles or
  // actions differ from the file already there (SUITE-2). Other names are checkpoints and
  // carry no authority.
  if (basename(target) === 'baseline.json') {
    let pinned: Spec | null = null;
    try {
      pinned = JSON.parse(await readFile(target, 'utf8'));
    } catch {
      pinned = null; // no readable baseline yet: bootstrapping one is not a change
    }
    if (pinned) {
      const same =
        canonical(pinned.roles ?? {}) === canonical(opts.spec?.roles ?? {}) &&
        canonical(pinned.actions ?? []) === canonical(opts.spec?.actions ?? []);
      if (!same) {
        throw new Error(
          `[agent/publish] refusing to overwrite baseline.json: the spec's roles/actions differ ` +
            `from the pinned baseline, and new sessions freeze their authority from it. ` +
            `Publish under another name.`,
        );
      }
    }
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(target, JSON.stringify(opts.spec, null, 2) + '\n', 'utf8');
  return target;
}

export default { publishFixture };
