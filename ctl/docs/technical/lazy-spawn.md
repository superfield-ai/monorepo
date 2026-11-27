# flowd: lazy spawn

**Status: definitive specification, 2026-09-05.** This is what to build,
implemented by `flowd-lazy-spawn`. It amends [`daemon.md`](daemon.md) §9
("Installation and operation") — everything else in that document (the
protocol, the confinement model, the gate authority) is unchanged. Where
this document and `daemon.md` §9 disagree about how the daemon starts and
stops, this one wins; `daemon.md`'s systemd unit stays valid as the
alternative §9 keeps describing, not as the only path.

## 1. The problem this solves

`daemon.md` §9 designed flowd as a systemd-managed, always-on service:
install once, `systemctl enable --now`, and a code change means `systemctl
restart` by hand. That is the right shape for an operator who has decided
flowd is part of a host's standing infrastructure and wants it supervised,
restarted on crash, and observable via `journalctl` like any other system
service.

It is the wrong shape for dogfooding flowd on this repo itself. Every
rebuild of `crates/flowd` needs a manual restart to take effect — the
daemon serving a request has no idea a newer binary exists two directories
away in `target/release/`. Worse, the *default* posture for trying flowd
out becomes "install a system user, a system group, and an enabled unit
that outlives the session," on a host that may be shared with other
people who never asked for a new privileged-adjacent daemon to exist. That
combination — manual-restart friction plus a persistent-by-default
footprint — makes flowd slower to iterate on than the tool it is meant to
replace (`container_capability`'s in-process resolution), which needed no
install step at all.

The fix is not to make flowd less persistent in the way that matters (its
confinement guarantees, its audit ledger, its gate authority) — it is to
stop coupling "flowd exists and answers requests" to "an operator
explicitly started a long-running service." A client that needs flowd and
finds nothing listening should be able to start it itself, from whatever
binary is actually on disk right now, and the daemon that comes up should
go away on its own once nothing has asked it anything for a while. The
next call starts a fresh one from whatever was last built. Nobody has to
remember `systemctl restart`.

## 2. The model: sccache, not systemd, as the default

[`sccache`](https://github.com/mozilla/sccache) solves the identical
problem for a compiler cache daemon: the `sccache` client checks whether a
server is listening on its local socket, and if not, spawns
`sccache --start-server` as a detached background process, waits for it to
come up, then proceeds as if it had always been there. The server tracks
its own idle time and exits after a configurable window (30 minutes by
default) with nothing outstanding. A build that hasn't touched the cache
in an hour finds no server running and pays the cost of starting one
again, once — never a stale binary, never a manual restart, never a
process an operator has to remember exists.

flowd adopts the same shape:

- **The client auto-spawns.** `forge_core::bound::resolve_bound` (and
  `refuse_if_unreachable`), on finding `socket_path` unreachable, does not
  immediately refuse (`daemon.md` §4's fixed refusal). It resolves a
  `flowd` binary (§3 below), spawns it detached with `--config` pointed at
  the same config the caller would have used, polls for the socket to
  become connectable up to a bounded window (30s by default,
  [`daemon.md`](daemon.md) §9.2.1, which also lists the commands that start
  flowd), and only then either
  proceeds with the connection or falls through to the existing fixed
  refusal — unchanged in wording, since "flowd could not be reached, even
  after trying to start it" is still exactly the operator-actionable
  refusal §4 specifies.
- **A spawned daemon never dies silently** (`flowd-lazy-spawn-dies-silently`).
  Its stdout and stderr are appended to `<socket>.spawn.log`, beside the
  socket and its `.lock`, under one header line per spawn. The poll also
  watches the child: a daemon that exits before its socket answers is
  reported at once with its exit status and the tail of that log. The
  client appends that note to the fixed refusal, and names the log after
  a protocol error from a daemon it started. A lost exchange is an
  interrupted run in `sync-all`, never a recorded CI failure.
- **The daemon self-exits when idle.** `crates/flowd`'s serve loop tracks
  the timestamp of the last request it handled (or its own startup time,
  if none yet). A configurable idle window (`daemon.md` §5's
  `config.yaml`, new key `idle_timeout_secs`, default matching
  `sccache`'s 1800) with no new connection ends the process: close the
  listener, remove the socket file, exit 0. A request that arrives while
  a shutdown is already in flight is refused the same way a mid-restart
  systemd window refuses one today (exit 6) — the next client's own
  auto-spawn handles it.
- **systemd remains supported, not replaced.** Nothing above requires
  removing `daemon.md` §9's unit file or its `enable --now` install path.
  An operator who wants flowd supervised, restarted on crash, and running
  whether or not anything has asked it anything recently still gets that
  by installing and enabling the unit — a systemd-managed flowd simply
  never observes an idle timeout worth exiting for, because `Restart=no`
  plus a live `Active: running` state is orthogonal to whether the
  *client* would have needed to spawn one. The two modes compose: the unit
  file's `ExecStart` and the client's auto-spawn resolve to the same
  binary and the same socket path, so a host running flowd under systemd
  never triggers a client-side spawn (the socket already answers), and a
  host that has never installed the unit gets exactly the lazy behavior
  above.

## 3. Binary resolution for auto-spawn

The client resolves which `flowd` binary to spawn in two tiers
(`crates/core/src/bound_binary.rs`, `resolve_flowd_binary`):

1. `$FLOWD_BIN` — explicit override, always wins.
2. `flowd` on `PATH` — the installed release (`scripts/install-release.sh`
   puts it in `~/.local/bin`).

A cargo build under `target/debug` or `target/release` is excluded at
every position, including an explicit `$FLOWD_BIN` pointed at one. Both
are work in progress. Only an installed release drives work (`AGENTS.md`,
"Which binary drives the work").

There used to be a third tier between these two: `<repo-root>/target/release/flowd`,
found from the cwd with `git rev-parse --show-toplevel`. It made trying a
fresh build fast, with no install step. On 2026-10-18 it auto-spawned a
daemon from a build nobody had installed, and `path-binaries-only-code`
removed it.

If neither tier resolves to an existing, executable file, auto-spawn
is skipped entirely and the client falls straight through to the existing
fixed refusal (`daemon.md` §4) — naming the socket path and the
`systemctl status flowd` check exactly as it does today, since a host with
no `flowd` binary anywhere is exactly the case that refusal already
covers correctly.

## 4. Avoiding a duplicate spawn

Two clients racing to auto-spawn at the same moment must not produce two
daemons arguing over one socket path. The mechanism is the socket bind
itself, not a separate lock file: `bind()` on a Unix domain socket path is
atomic at the kernel level, so of two `flowd` processes started
concurrently against the same `socket_path`, exactly one succeeds in
binding and proceeds to serve; the other's `bind()` fails with
`EADDRINUSE`-equivalent (`AlreadyExists` on a stale socket file requires
the usual `connect`-then-`unlink`-then-`bind` retry flowd's startup
already needs to handle a crash-left-behind socket file — this is not new
surface, just a second reason the same retry exists). The losing process
exits without treating this as an error: its job was "make sure something
is listening," and by the time it lost the race, something already was.

The `connect`-then-`unlink` recovery has one hazard: the kernel creates the
socket file at `bind()` but accepts connections only after `listen()`, so a
second process that arrived between the two calls would take the winner for a
stale leftover, unlink its live path and bind its own, and both would win.
Claimants therefore hold an advisory lock on `<socket_path>.lock` (released
by the kernel when the holder dies) from before the first `bind()` until the
listener is up, so a path that exists and refuses connections while the lock
is free really is a leftover.

Idle exit has the matching hazard on the other side. A client can connect
after the idle check has decided to exit and before the socket is closed. The
daemon therefore exits in two phases: it moves its socket path aside, drains
the listener once more, and stays up to serve anything that had already
connected (putting the path back) instead of dropping it.
The client that triggered both spawns does not care which one won — it
polls the socket path itself, not a PID, and connects to whichever process
is actually answering.

## 4a. No inherited descriptors, and tenant isolation (`flowd-tenant-isolation-and-merge-lock-leak`)

One flowd serves several consumer repositories. One consumer must never hold or block another consumer's work.

The leak this closes: a consumer ran `flock -w 900 <repo>/.git/superfield-merge.lock forgectl merge-feature`. `forgectl` lazily spawned flowd, and flowd inherited the lock as fd 3. `forgectl` exited, but an advisory lock lives as long as any descriptor on its open file description, so flowd kept the lock and every later merge in that repo timed out until flowd exited.

The rules:

- **The spawn passes only stdio.** `spawn_flowd_detached` runs a `pre_exec` hook that calls `setsid` (the daemon gets its own session and process group) and marks every descriptor above 2 close-on-exec (`close_range` with `CLOSE_RANGE_CLOEXEC`, a per-descriptor `fcntl` loop on older kernels). It marks rather than closes, so std's exec-error pipe still reports a failed exec. `crates/ci/tests/lazy_spawn.rs` holds the proof: `spawned_flowd_holds_no_inherited_fd` lists `/proc/<pid>/fd` and takes the lock with `LOCK_NB` once its holder exits. `defeat_run_without_the_fd_close_the_daemon_keeps_the_lock` switches the hook's close off (`SpawnInputs::inherit_fds_defeat_run`) and shows the same arrangement leaking.
- **flowd closes what it was handed.** `main` calls `forge_core::inherited_fds::close_inherited_fds` before it opens anything, so a flowd started by something other than the lazy spawn holds no descriptor it did not open (`crates/flowd/tests/lazy_spawn.rs`, `startup_closes_inherited_fds`).
- **A project's build share is bounded.** `MAX_BUILDS_PER_PROJECT` of the `MAX_CONCURRENT_BUILDS` slots is all one project may hold, so `begin_execution` for another project is not refused as `resource_exhausted` because of the first (`crates/flowd/tests/tenant_isolation.rs`, `one_project_cannot_take_every_build_slot`). A project past its share is refused by name.
- **A node-wide lock wait ends.** The cpu-cap lock (`.cpu-cap.lock`, `forge_ci::cpu_cap`) and the image prune gate (`.prune.lock`, `forge_sandbox::images`) are taken with `forge_sandbox::bounded_lock::lock_bounded`: a lock still held past its bound refuses the waiter by naming the lock and the wait, never blocks forever.
- **The two-repo proof.** `second_repo_merges_while_first_holds_its_lock` runs two scratch repos against one real flowd, with repo A holding its merge lock and a leaked copy open during the spawn. Repo B's gate and `run_step` finish within 5 s.

Not covered: a per-project share of the CI slot directory (`slots.rs`) is not enforced yet, and the consumer-side `flock` call without `-o` is outside this repository.

## 5. What does not change

- The wire protocol (`daemon.md` §4), the run-step sequence (§6), the gate
  action (§7), the failure modes (§8), and the audit ledgers are all
  identical whether flowd came up via systemd or via client auto-spawn.
  Lifecycle is orthogonal to everything this daemon actually does.
- The startup self-check (`daemon.md` §3) still runs, and still refuses to
  start on any ownership/mode failure, regardless of what spawned the
  process — an auto-spawned flowd that fails its own self-check exits
  non-zero exactly as a systemd-started one does, and the client's bounded
  poll for "did the socket come up" simply times out and falls through to
  the fixed refusal, naming the same actionable checks. What the self-check
  currently has no path to *pass* under is the dogfood posture itself — see
  §8.
- Nothing here changes who may grant a capability, or how — `capability_grants`,
  `network_grants`, `secret_grants` (`daemon.md` §5) are read from
  `config.yaml` exactly as before, whichever way the process serving them
  was started.

## 6. Non-goals

- No clustering, load-balancing, or multiple flowd instances answering one
  socket path — one daemon per socket, exactly as `daemon.md` §1 already
  specifies ("per-node").
- No change to `daemon.md`'s installed-file ownership model (§3) for a real,
  system-account install. A client-auto-spawned flowd running as an
  unprivileged uid is the intended dogfood posture (§8), not a statement
  about the production posture §3 describes for a real install — but see §8
  for what actually has to change in the self-check for that posture to be
  reachable at all; as implemented by this feature alone, it is not (§8
  records this precisely, rather than leaving the gap for whoever tries it
  next to rediscover).
- No attempt to make the idle timeout adaptive or workload-aware; a fixed,
  configurable window (§2) is `sccache`'s own choice for the same problem
  and is enough here too.

## 7. Open question carried forward

`daemon.md` §9's install step also removes the operator's uid from the
`docker` group as part of adopting flowd for real. That step is orthogonal
to this document and remains exactly as open as it already was — lazy
spawn changes *when* a flowd process exists, not what it is trusted to do
once it does.

## 8. Dogfooding this repo's own flowd, without systemd or a system account

**Status: done, as of `flowd-selfcheck-dogfood-mode`.** The gap this section
originally described was found by actually trying to dogfood on this repo's
own host after removing the `flowd` system account this document's earlier
drafting had assumed would stay installed, and is now closed:
`crates/flowd/src/selfcheck.rs`'s `real_paths`/`self_check` derive a
personal-uid mode from the running process's own environment (see "What
changed, precisely" below); the plan this section states is now actually
reachable, with no manual account, and with tests proving both modes and the
boundary between them (`crates/flowd/src/selfcheck.rs`'s `resolve_identity`
tests, `crates/flowd/tests/dogfood_selfcheck.rs`'s real-binary tests).
Recorded here in full, rather than trimmed to a changelog line, so the next
person who touches this area has the actual reasoning, not just the outcome.

**The plan, stated once, so there is one place to point at:** this repo's
own flowd is dogfooded exclusively through §2's lazy-spawn path — no
`scripts/install-flowd.sh`, no `flowd`/`flowd-clients` system account, no
`flowd.service`, ever, on a host used to develop `crates/flowd` itself. A
contributor runs `cargo build --release` and the next confined command
picks it up automatically (§2, §3); the systemd path (`daemon.md` §9) is
for a *real deployment* of this repo's flowd to *someone else's* host, and
is exercised in this repo only by whatever tests spin up their own scratch
install (`scripts/install-flowd.sh --prefix`) — never as a standing
service on a machine anyone is also using for other work. If a contributor
ever finds themselves running `systemctl enable --now flowd` on their own
dev box to get work done, that is this plan failing, not a shortcut worth
keeping.

**Why that plan does not work yet.** `crates/flowd/src/selfcheck.rs`'s
`real_paths` unconditionally resolves `uid_of("flowd")`/`gid_of("flowd")`
(`daemon.md` §3's ownership table) to know what "correctly owned" means for
every path it checks — regardless of what `config.yaml` actually names for
`cache_root`/`run_root`/`log_root`, and regardless of who is running the
process. A personal `config.yaml` pointing at paths under the invoking
user's own home directory, checked by a process running as that same user,
still refuses to start with `no such user 'flowd' — has
scripts/install-flowd.sh run?` the moment no such account exists on the
host. Confirmed directly: deleting the `flowd`/`flowd-clients` accounts and
pointing a fresh `config.yaml` at `$HOME`-owned paths reproduces this
exactly. `ensure_flowd_reachable` (§2) then has nothing to connect to,
polls out its timeout, and the caller sees the ordinary fixed refusal —
correct behavior for "the spawned process failed its own self-check," but
the self-check itself has no path that can pass in this posture, by
design, today.

**What changed, precisely.** `real_paths`/`self_check` now derive a second
mode from what they are actually checking rather than from a flag a caller
has to remember to pass: when the uid the process is running as does not
match a resolved `flowd` system account (including "no such account exists
at all," this repo's own dogfood posture), ownership is checked against
*the process's own uid* instead of `uid_of("flowd")` — a `config.yaml`
whose paths are all owned by the process's own uid, at the modes `daemon.md`
§3 already specifies, passes; anything looser still refuses, naming the
path, exactly as it did before this feature. When the process *is* running
as a resolved `flowd` account, nothing changes — the existing production
check, byte for byte (`crates/flowd/src/selfcheck.rs`'s `resolve_identity`,
and its `resolve_identity_production_matches_the_pre_feature_hardcoded_groups`/
`resolve_identity_production_propagates_a_broken_group_lookup` tests, prove
this against the exact pre-feature values rather than merely asserting it).
This is a mode the self-check derives from its own environment, not a
relaxation an operator can request for a real install by passing a flag;
there is no way to make a system-installed, `flowd`-owned host accept looser
ownership through this path.

The `flowd-clients` group has no dogfood-mode analog spelled out above —
this feature's judgment call, documented on `crate::selfcheck`'s own module
doc comment: the process's own primary group (`getegid()`) stands in for it,
since a single dogfooding user's own primary group already contains exactly
the people it needs to (themselves).

One row needed more than a different expected owner: the binary check
(`root:root 0755`) is *dropped entirely* in dogfood mode, not re-pointed at
the process's own ids. That check exists to prove an unprivileged
`flowd-clients` member has not tampered with a *privileged* `flowd`
account's binary — a boundary that does not exist when the same uid builds,
owns, and runs the binary — and, concretely, a `cargo build --release`
binary's mode follows the host's umask (commonly `0775`, not `0755`), which
a fixed ceiling would refuse forever on a large share of dogfood hosts, with
no action short of a manual `chmod` before every run. Checking it against
the process's own ids without also dropping the mode ceiling would not have
fixed that; see `crate::selfcheck`'s module doc comment for the full
reasoning.

**Proof.** `crates/flowd/src/selfcheck.rs`'s unit tests cover the
production/dogfood boundary itself (`is_flowd_account`, `resolve_identity`)
with fabricated ids — proving it without creating or deleting any real
`flowd` account — plus `dogfood_mode_end_to_end_pass`/
`dogfood_mode_refuses_a_loosened_path_by_name`, which call the real
`real_paths()` against this host's genuine absence of a `flowd` account.
`crates/flowd/tests/dogfood_selfcheck.rs` goes one step further: it spawns
the real, unmodified `flowd` binary — full `main.rs` startup, self-check
included — against a scratch `config.yaml` under the invoking user's own
uid, with no `flowd`/`flowd-clients` account anywhere on the host, and
confirms it both serves a real request and refuses a loosened path by name.
Before this feature that test could not exist at all:
`crates/flowd/src/bin/flowd_serve_harness.rs` (used by
`crates/flowd/tests/lazy_spawn.rs`) was written specifically to bypass the
self-check because it "needs a real `flowd` system user and root-owned
paths this sandbox may or may not have" (its own module doc comment).
A defeat run (mode-selection temporarily disabled, not committed) confirmed
every dogfood-specific test fails with exactly the original
`no such user 'flowd'` refusal — proof the tests actually distinguish the
two modes rather than passing regardless.

Criterion 4 ("running as a resolved `flowd` account is unaffected") is
proven at the pure-function level (above) rather than against a real,
temporarily-created `flowd` system account: this feature's own safety
constraints prefer a code structure that makes the boundary unit-testable
with fabricated ids over creating and tearing down a real account on a
shared host, and `resolve_identity`'s production-branch tests assert the
exact tuple the pre-feature hardcoded code would have produced, byte for
byte, which is what "unaffected" means here.

This repo's own contributors can now dogfood `crates/flowd` end to end —
build, auto-spawn via §2, real confined run — with zero system account and
zero systemd, matching the plan stated above. `scripts/install-flowd.sh`'s
scratch `--prefix` mode and a real installed account remain fully supported
or a genuine deployment; nothing about that path changed.

## What counts as activity (`flowd-idle-exit-during-running-step`)

The idle window used to measure time since the last *accepted connection*.
A daemon serving one long step and nothing else therefore exited at the
window's end with the step still running; the client read a closed socket
("failed to fill whole buffer") and a lost outcome was recorded as a
failure. On 2026-10-10 that cut off every monorepo CI run longer than 30
minutes. Activity is now any of: a connection still being served (a running
step holds its connection for its whole life), or a container carrying this
instance's `flowd.run` label. When the window lapses with either present the
timer restarts; the exit line says what was checked: "idle for Ns with no
requests, no open connections and no running containers of this instance,
exiting". `idle_timeout_secs: 0` still disables the timer outright.
