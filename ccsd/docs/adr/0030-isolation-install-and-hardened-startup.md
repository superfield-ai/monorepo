# ADR 0030: Isolation install plan, install check and hardened startup

**Status:** Proposed. The checks, the plan, the `ccsd-ctl install` commands and the hardened start gate are built and tested with injected facts and with the real process facts of one host. No control was installed by root, and a hardened start that passes every control has not run.
**Date:** 2026-11-15
**Scope:** [DESIGN.md](../DESIGN.md) "Local process isolation", [architecture.md](../architecture.md) `--profile`, feature `ccsd-m5-isolation-install`.
**Reviewers / acceptance evidence:** `ccsd/crates/core/src/install.rs`, `install_cli.rs`, `install_tests.rs`, `ccsd/crates/core/tests/install_process.rs`, advisory, local two-process tier, one UID.
**Supersedes / superseded by:** None.

## Context

DESIGN.md requires an installer and requires hardened startup to abort when a control is missing. Only a profile refusal existed: on Linux `--profile hardened` was refused as not implemented.

## Decision

1. **Controls.** `install::check` reports each by name as met or failed with a reason, from a `HostFacts` trait (real on a host, injected in tests): `core-service-uids` (two non-root users in the user database), `store-dir-owner-mode` (owned by core, exactly 0700), `socket-dir-owner-mode` (owned by core, no group or other write), and for both every directory above, by name and resolved, owned by root or core and not group or other writable unless it is a sticky directory, `socket-file-mode` (a left-over socket is core's and closed to other users), `memory-locking` (RLIMIT_MEMLOCK at least 1 MiB), `core-dumps-disabled` (RLIMIT_CORE 0 and PR_GET_DUMPABLE 0), `no-capabilities` (not root, CapEff 0), `restricted-mounts` (store and socket directories on nosuid, nodev, noexec mounts, from `/proc/self/mountinfo`), `no-writable-executables` (no executable file in those directories, and every program the daemon runs, its own executable and the audit shipper, belongs to root with every directory above it, none group or other writable, and only a directory is exempt when sticky), `egress-launcher` (`fastenv-ns` is installed, found on PATH or in `/usr/local/libexec/fastenv`, and reused, not rebuilt).
2. **Plan.** `ccsd-ctl install plan --core-user N --service-user N --store-dir D --socket P [--ccsd P]` prints the root commands (users, directories, fstab line, ownership of the program, systemd unit lines). It runs nothing and never changes a sysctl.
3. **Check.** `ccsd-ctl install check --service-uid U --store-dir D --socket P [--audit-shipper-bin P]` prints one line per control and exits 1 if any failed. Process facts are those of the invoking user, so run it as the core user.
4. **Hardened startup.** On Linux `--profile hardened` needs `--store` and `--service-uid`. It makes the process non-dumpable, runs `install::enforce`, and exits with status 2 naming every failed control. It never runs as development. macOS still refuses by name.
5. **Test-only switch.** The cargo feature `test-defeat-skip-install-check` reads `CCSD_TEST_SKIP_INSTALL_CHECK=<control>` and skips that control. Without the feature the variable is not read.
6. **Paths and sockets (review of 11 December 2026, findings I2, I3, I5, I6 and I7, `ccsd-review-install-paths-and-socket-hardening`).** A core-owned program of mode 0555 fails, because its owner can make it writable again. The audit shipper `ccsd` will run (`--audit-shipper-bin`, or `ccsd-audit-shipper` next to `ccsd`) is checked like `ccsd` itself. Core binds its own socket with `ccsd_peercred::bind_private`, so it is 0600 before it reaches its path whatever the umask, and an absent socket at check time is created that way. An operator who opens it to another UID changes its mode after the bind. `bind_private` replaces only a dead socket at the target: a live listener, a symlink or any other file is an error and nothing is removed. The seal service sets its `--socket-gid` group inside the private bind directory. Tests: `install_tests.rs`, the `bind_tests` of `ccsd-peercred`, `operator_seal_peer_tests.rs`. Defeat runs (by hand, 12 December 2026): the old core-owner rule, the sticky exemption for files, no parent walk, no shipper path and a `bind_private` that removes the target each made their tests fail.
7. **Numbers.** No wire type, refusal code, journal type or audit action is added. A failure is a process exit, not a wire reply.

## Consequences and alternatives

An operator can see what is missing and what to run. Alternatives: the daemon creating users or directories (needs root, refused by DESIGN.md), changing sysctls (refused), a seccomp profile (not built, "Syscall profiles are derived from tested behavior").

Not proven: a start that passes every control (this host has no noexec mount for the test directories and creating one needs root), real users created by the plan (not run), a second UID (the host has passwordless sudo, which was not used), seccomp, PID and mount namespaces, a real two-host network, a hardware seal, separate machines. The `core-service-uids` control passed only with injected facts, because the real host has no ccsd service user.
