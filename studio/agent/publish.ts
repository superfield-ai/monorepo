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

import { mkdir, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';

// The one path-containment guard shared with the server routes and the seed loader
// (server/path-contain.ts). agent/ is tooling and may depend on the framework core
// (C17). Using the SAME helper here — in strict WRITE mode — gives this, the only
// sanctioned write into a project's fixtures, the realpath symlink defense the inline
// copy previously LACKED, so a hostile `name` can neither `..`-escape NOR ride a symlink
// out of the fixtures dir.
import { containedPath } from '../server/path-contain';

// The domain spec is untrusted dynamic JSON — typed loosely (protocol §3).
type Spec = Record<string, any>;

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

  // SCOUT(studio-token-gate-origin-and-baseline) EDIT: this checks only the path; refuse (throw) when the spec's `roles`
  // or `actions` differ from the pinned baseline's, or when the target is the file new sessions freeze authority from (SUITE-2).
  // SCOUT(studio-token-gate-origin-and-baseline) TEST: `a published spec that widens roles does not change the next
  // session's authority` (publish a spec granting `watch` save/steer/publish, open a new session, watch is still denied).
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(target, JSON.stringify(opts.spec, null, 2) + '\n', 'utf8');
  return target;
}

export default { publishFixture };
