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
  become connectable up to a short bounded window, and only then either
  proceeds with the connection or falls through to the existing fixed
  refusal — unchanged in wording, since "flowd could not be reached, even
  after trying to start it" is still exactly the operator-actionable
  refusal §4 specifies.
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

The client resolves which `flowd` binary to spawn the same three-tier way
`forgectl`'s own plugin resolves `forgectl` itself
(`plugins/common/commands/demo-loop.md`, "Binary resolution"), so the
precedent is consistent across both binaries in this repo:

1. `$FLOWD_BIN` — explicit override, always wins.
2. `<repo-root>/target/release/flowd` — found via the same
   `git rev-parse --show-toplevel`-from-cwd resolution `forgectl` uses.
   This is what makes dogfooding actually fast: `cargo build --release`
   followed by the next confined run picks up the new binary the moment
   the previous instance's idle timer lapses (or immediately, if none was
   running) — no install step, no restart, no root.
3. `flowd` on `PATH` — the installed-via-`scripts/install-flowd.sh` case,
   for a host that has deliberately installed flowd system-wide but does
   not run it under systemd.

`target/debug/flowd` is excluded at every position, for the same reason
`forgectl`'s own resolution excludes `target/debug/forgectl`: a debug
build sitting in a tree someone is actively editing is not a build anyone
decided was good enough to confine a real run with.

If none of the three resolves to an existing, executable file, auto-spawn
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
The client that triggered both spawns does not care which one won — it
polls the socket path itself, not a PID, and connects to whichever process
is actually answering.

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

**Status: the gap this section describes is real and unresolved as of
`flowd-lazy-spawn` landing** — found by actually trying to dogfood on this
repo's own host after removing the `flowd` system account this document's
earlier drafting had assumed would stay installed. Recorded here precisely
so the next person who tries this does not have to rediscover it.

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

**What has to change, precisely.** `real_paths`/`self_check` need a second
mode, chosen by what they are actually checking rather than by a flag a
caller has to remember to pass: when the uid the process is running as does
not match a resolved `flowd` system account (including "no such account
exists at all," this repo's own dogfood posture), ownership is checked
against *the process's own uid* instead of `uid_of("flowd")` — a `config.yaml`
whose paths are all owned by the process's own uid, at the modes `daemon.md`
§3 already specifies, passes; anything looser still refuses, naming the
path, exactly as it does today. When the process *is* running as a resolved
`flowd` account, nothing changes — the existing production check, byte for
byte. This is a mode the self-check derives from its own environment, not a
relaxation an operator can request for a real install by passing a flag;
there is no way to make a system-installed, `flowd`-owned host accept looser
ownership through this path.

**Not done here.** This feature (`flowd-lazy-spawn`) ships the client-side
auto-spawn/idle-exit/race-safety mechanism, all independently proven — see
§§2-4 and this feature's own test suite. It does not ship the self-check
change above; that is real, separate scope (own acceptance criteria, own
tests: a personal-uid config passing, a looser-than-required mode under a
personal uid still refusing by name, a real `flowd`-account install
completely unaffected) and belongs in its own follow-up feature. Until it
lands, dogfooding this repo's own `crates/flowd` changes still requires
*some* working flowd — either the scratch `--prefix` install mode existing
tests already use, or (not recommended, and not this document's intended
posture) a real account temporarily present on the dev host.
