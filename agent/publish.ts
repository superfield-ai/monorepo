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
import { resolve, sep } from 'node:path';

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
  // "../../evil" or an absolute path would otherwise escape the project (C15 safety).
  const target = resolve(fixturesDir, `${name}.json`);
  const fixturesPrefix = fixturesDir.endsWith(sep) ? fixturesDir : fixturesDir + sep;
  if (target !== resolve(fixturesDir, `${name}.json`) || !target.startsWith(fixturesPrefix)) {
    throw new Error(
      `[agent/publish] refusing to write outside the project fixtures dir: ` +
        `name="${name}" resolved to ${target}, expected under ${fixturesDir}`,
    );
  }

  await mkdir(fixturesDir, { recursive: true });
  await writeFile(target, JSON.stringify(opts.spec, null, 2) + '\n', 'utf8');
  return target;
}

export default { publishFixture };
