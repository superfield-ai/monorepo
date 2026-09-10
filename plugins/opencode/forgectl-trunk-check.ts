// opencode plugin: refuse to let a session end with work the forgectl loop
// will not pick up — the same contract as the Claude Stop hook, driven by the
// same script (plugins/forgectl/scripts/trunk-clean-check.sh).
//
// The script answers in two channels, both handled here:
//
//   - exit 2: feature commits under no live claim; the reason is on stderr.
//   - exit 0 with a {"decision":"block",...} payload on stdout: trunk dirty.
//     Claude Code reads that JSON; opencode has no JSON channel, so the plugin
//     turns it into a thrown error instead. Either way the session is refused
//     with the script's own words.
//
// Every other exit (0 without the payload) passes: a clean trunk, or a
// session where the question does not apply, is a no-op — never a wedge.

import { resolve } from "node:path"

// install.sh rewrites this to the absolute repo root when it copies the file
// to ~/.config/opencode/plugins/. Loaded from the repo itself the placeholder
// stays and the repo root is derived from this file's own location instead:
// <repo>/plugins/opencode/forgectl-trunk-check.ts, two levels up.
const REPO_ROOT = "__REPO_ROOT__"

export const ForgectlTrunkCheck = async ({ $ }) => {
  const repoRoot = REPO_ROOT.startsWith("/")
    ? REPO_ROOT
    : resolve(import.meta.dir, "../..")
  const script = `${repoRoot}/plugins/forgectl/scripts/trunk-clean-check.sh`

  return {
    "session.idle": async () => {
      let result
      try {
        result = await $`bash ${script}`.quiet()
      } catch (err) {
        throw new Error(
          `Refusing to end the session — the Stop hook refused it:\n${err.stderr}`,
        )
      }
      if (result.stdout.includes('"decision":"block"')) {
        throw new Error(
          `Refusing to end the session — the Stop hook refused it:\n${result.stdout}`,
        )
      }
    },
  }
}
