# Credential sources for vendor logins

Status: decision record, 2026-10-09 (`workctl-credential-config`,
`workctl-credential-manager`). Owner direction, 8 October 2026: vendor
credentials should come from a credential manager — CCSD, or a compatible one
such as HashiCorp Vault — with a workctl default file naming the source.
Implementation: `crates/agent/src/credentials.rs` and `crates/agent/src/vault.rs`;
the sandbox half is `AuthProfile` in `crates/sandbox/src/lib.rs`.

## Decision

A vendor's CLI login is named by a **credential source** in
`${XDG_CONFIG_HOME:-~/.config}/workctl/config.yaml`:

```yaml
credentials:
  claude:
    kind: vault            # file | vault | ccsd
    address: https://vault.example:8200
    mount: secret
    path: agents/claude
    field: credentials     # the KV v2 field holding the login file's bytes
    auth:
      method: approle      # token | approle
      role_id: 3f1c...
      secret_id_env: VAULT_SECRET_ID
    ca_file: ~/ca.pem      # optional extra PEM roots
```

Every source has a `kind`. An unknown kind is refused by name, so adding a
manager is a new variant, not a new file format. With no entry, `claude`
resolves to `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set,
else `~/.claude/.credentials.json`, matching the claude CLI.

The interface between workctl and a source has four moments:

| Moment | What happens | Where |
|---|---|---|
| **Name** | The config entry names the secret in the manager's own terms: Vault mount/path/field, CCSD socket/secret. workctl never invents a name. | `credentials::parse_config` |
| **Ask** | Right before a run, workctl resolves the vendor's entry and fetches once, with workctl's own authority (token or AppRole for Vault). A manager that is unreachable or refuses stops the run before any agent spawns, and the message names the source and the config file that chose it. | `credentials::prepare_login` |
| **Receive** | The bytes are written to one owner-only file (0600) in an owner-only directory (0700) under the repository's shared git directory, `forge-sandbox-login/<worktree>/`. That file is what the sandbox mounts read-only at the login HOME, and `CLAUDE_CONFIG_DIR` inside the container points at the mount directory. Nothing is written under the host HOME. | `credentials::write_fetched`, `forge_sandbox::apply_login_profile` |
| **Lose** | The caller holds a `FetchedLogin` lease for exactly the run (`run_work`, one `run_batch` round). Dropping it removes the file and its directory. A stale directory from a run that died is cleared before the next fetch. A run without a confining sandbox cannot receive a managed login and is refused. | `FetchedLogin::drop`, `sandbox_for_vendor` |

A `file` source has no ask and no lose: the file is the host's own, checked and
mounted as before.

## Kinds

- **file** — a path on this host. Default resolution produces this kind.
- **vault** — one field of one KV v2 secret, read with
  `GET /v1/<mount>/data/<path>` over `http://` (development servers) or
  `https://` (rustls with the webpki roots plus `ca_file`). The TLS config names
  ring as its crypto provider and installs no process-level one. Auth is `token`
  (literal, or `token_env`, default `$VAULT_TOKEN`) or `approle`
  (`POST /v1/auth/<mount>/login` with `role_id` and `secret_id` or
  `secret_id_env`, default `$VAULT_SECRET_ID`). One request per fetch,
  `Connection: close`; no token is cached or renewed.
- **ccsd** — a secret held by the CCSD daemon at `socket`. Configuration is
  complete and fails closed: CCSD at the time of this record mints, inspects
  and signs with P-256 keys and defines no secret-release message, and its
  wire format is a proposed framed CBOR protocol whose message types are not
  yet numbered. Speaking a release message on CCSD's behalf would be inventing
  its protocol, so workctl probes the socket (unreachable reads differently
  from unsupported) and refuses naming the source. When CCSD ships the
  message, the `ccsd` kind gains its client here, in ctl, speaking the socket
  protocol and linking no CCSD crate.

## Login profiles per vendor

A login is chosen per vendor, not per workctl process. Each `credentials:`
entry is a named profile, and a registered vendor picks one with `login:`:

```yaml
credentials:
  claude-sd:
    kind: file
    path: ~/.claude-sd/.credentials.json
  claude-lg:
    kind: file
    path: ~/.claude-lg/.credentials.json
```

```sh
workctl vendor register claude-sd --binary claude --harness claude --login claude-sd
workctl vendor register claude-lg --binary claude --harness claude --login claude-lg
```

- **harness** is the agent CLI a vendor runs (`claude`, `codex`). It keys the
  login profile: the profile names the credential file the CLI reads, the
  variables that would bypass the login, and the egress hosts. Both `claude-sd`
  and `claude-lg` are vendors of the `claude` harness with two logins.
- **login** names the `credentials:` entry. With no `login:`, the entry is the
  harness's own name, so `credentials.claude` serves plain `claude`. A vendor
  never borrows another vendor's entry.
- A `login:` that names no entry is refused by name before any container
  exists. The refusal names the entry to add or the `login:` to remove.
- Precedence for a vendor with no entry: `$CLAUDE_CONFIG_DIR` (claude) or
  `$CODEX_HOME` (codex) comes next, then `~/.claude` or `~/.codex`. A named
  entry always wins over those variables.

Every login mounts into the same private login HOME, read-only, and the CLI
is told the same fixed directory inside it:

| Harness | Host file | Mounted at | Set in the container |
|---|---|---|---|
| `claude` | the entry's file, e.g. `~/.claude-sd/.credentials.json` | `/home/forge-login/.claude/.credentials.json` | `CLAUDE_CONFIG_DIR=/home/forge-login/.claude` |
| `codex` | the entry's file, e.g. `~/.codex/auth.json` | `/home/forge-login/.codex/auth.json` | `CODEX_HOME=/home/forge-login/.codex` |

Two concurrent jobs on one node, one per profile, each mount only their own
host file. Both see the same fixed config directory, so neither can read the
other's login. `codex` refuses `OPENAI_API_KEY` alongside a login, and `claude`
refuses `ANTHROPIC_API_KEY` and `ANTHROPIC_AUTH_TOKEN`.

A dry run prints the host file each job would mount, and the entry that
chose it: `workctl work --dry-run --vendor claude-sd ...` prints a
`login:` line naming the file and `credentials.claude-sd`. A dry run lists
every vendor the job's policy names, so a failover hop shows its own file too.

Which vendors a job runs is decided by the flow's `vendor:` field when it names
one, and by `--vendor` otherwise. Every vendor in that policy gets its own
sandbox, built before the first call, so a failover hop never reuses the
first vendor's login.

A run with no sandbox (`--debug-no-sandbox`, or an unconfined vendor) still honours
a named login. The child gets `CLAUDE_CONFIG_DIR` (claude) or `CODEX_HOME`
(codex) set to the directory of that login's file, so it does not inherit the
operator's own. The file must be called `.credentials.json` for claude or
`auth.json` for codex, the name the CLI reads, or the run is refused by name.
A credential-manager login is refused in an unconfined run.

**Token refresh caveat.** The login file is mounted read-only on a tmpfs
HOME. When the CLI refreshes its OAuth token inside the container, the new
token stays in that tmpfs and is not written back to the host file. The host
login keeps its old token until the operator signs in on the host again, so
re-run `claude` or `codex login` on the host when a job reports an expired
login.

## Alternatives rejected

- **Environment variables carrying the login.** They reach every child the
  agent spawns and survive in process listings and crash dumps. The login
  profile already refuses API-key variables for the same reason.
- **Mounting the manager's own client or socket into the sandbox.** Gives the
  agent the manager's authority for the whole run, not one login.
- **Fetching once and caching in `~/.cache`.** Puts the login back where any
  process of the user can read it — the problem this record exists to end.
- **A workctl-side CCSD protocol guess.** See the ccsd kind above.

## Consequences

- Login detection and the agent read the same bytes from one resolution, so
  "login not found" names the file tried and what chose it.
- The agent sandbox is a prerequisite for managed logins; `--debug-no-sandbox` with
  a `vault` or `ccsd` entry is a refusal, not a fallback.
- `workctl work --dry-run` fetches into a private temporary directory, checks
  the login, and removes it, so an operator can prove the manager path works
  without starting a run.

## Validation

- `crates/agent`: config parsing for every kind and refusal; Vault token,
  AppRole, chunked replies, refused read, missing field and unreachable server
  against a loopback KV v2 double; an https fetch through a per-test `ca_file`
  and the refusal of an untrusted certificate, against the same double over TLS;
  the fetched file's mode, location, absence under HOME, and removal on drop; the
  unconfined refusal; the ccsd probe.
- `workctl`: the sandbox argv mounts the run's login directory, nothing under
  HOME; `work --dry-run` reports a vault source and refuses an unreachable one.
- A real ccsd daemon cannot be exercised until it stores secrets; that gate is
  recorded open above rather than claimed.
