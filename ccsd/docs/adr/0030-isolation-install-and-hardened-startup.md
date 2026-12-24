# ADR 0030: Isolation install plan, install check and hardened startup

**Status:** Proposed. The checks, the plan, the `ccsd-ctl install` commands and the hardened start gate are built and tested with injected facts and with the real process facts of one host. A hardened start that passes every control ran once by hand on 23 December 2026, in one disposable container whose root installed the controls (advisory, "The first start that passes every control" below).
**Date:** 2026-11-15, amended 2026-12-23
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

## Amendment, 23 December 2026: the `melt` program

Feature `ccsd-hardened-install-check-covers-the-melt-program`. The owner decided on 21 December 2026 that `melt cred` is a pass-through of CCSD and that the user manages one program, `melt` ([Melt decisions](../../../melt/docs/decisions.md), "`melt-cred` is a pass-through of CCSD, and Melt ships CCSD"). It changes items 1, 2, 3 and 6 above. The ten controls keep their names and their order.

1. **One file.** Under `melt cred core` the running program is the `melt` file. `no-writable-executables` inspects it with the same rule as `ccsd`. That file also holds Melt's other code, which the core role never runs. A `melt` that the deploying user owns is refused, so a hardened host needs `melt` installed by root.
2. **Every child program.** The hardened start inspects the program of every child role it configures: the Postgres broker (`--pg-workload`), the proxy (`--proxy-workload`), the monitor (`--monitor`) and the audit shipper (`--audit-shipper`). The program is the path of the role's `-bin` flag, or the role's sibling name next to the running program. A role that is not configured adds none. Each distinct path is inspected once. A path that cannot be inspected fails.
3. **Three newly checked paths.** The programs of `--pg-broker-bin`, `--proxy-bin` and `--monitor-bin`, and their sibling defaults, were run and never inspected before this date. This is stricter for the plain `ccsd` program too.
4. **No detection.** CCSD never detects that it is built into `melt`. It learns its program and leading words from flags. With all four `-bin` flags naming `melt`, the check inspects that one file and looks up no `ccsd-*` file name.
5. **`install check`** also takes `--pg-broker-bin`, `--proxy-bin` and `--monitor-bin`. It inspects each one given and names each that fails. With the earlier flags its output is unchanged.
6. **`install plan`** also takes `--ccsd-arg ARG` (repeats, the words after the program in the start line), `--audit-shipper-bin PATH`, `--ctl PATH` and `--ctl-arg ARG` (repeats, the control tool of the check lines). The ownership lines name each distinct file once. An empty word is refused with status 2. A shipper that is named is also named in the printed `install check` line. The plan for `melt` is:

   ```sh
   melt cred ctl install plan --core-user NAME --service-user NAME --store-dir DIR --socket PATH \
     --ccsd /usr/local/bin/melt --ccsd-arg cred --ccsd-arg core --audit-shipper-bin /usr/local/bin/melt \
     --ctl /usr/local/bin/melt --ctl-arg cred --ctl-arg ctl
   ```

7. **The seal host.** `install check-program [--program PATH]` prints the one line of `no-writable-executables` for one file and exits 1 when it fails. Without `--program` it inspects the running program. It needs no store, socket or service user. Every plan ends with a block that names this line for the seal host, where `melt cred seal-service` runs the same `melt` file. A separate `ccsd-seal-service` file is named with `--program`.

Open questions, each with the default taken:

| Question | Default |
| --- | --- |
| Should `melt cred core --profile hardened` refuse a child program that is not the `melt` file? | No extra rule. Every child program is inspected, whichever file it is. |
| Should the seal service refuse to start from a program that fails the check? | No. It has no hardened profile ([ADR 0022](0022-operator-seal-service.md)). The operator runs `install check-program`. |
| Should the hardened start compare the running file's digest with the signed manifest ([ADR 0028](0028-reproducible-artifacts-and-signed-manifest.md))? | No. Runtime verification does not defeat root ([DESIGN.md](../DESIGN.md)). It would need its own ADR. |
| Should a control limit what else the `melt` file holds? | No new control. The release artifacts (ADR 0028) cover what the file is. |

Tests: `install_tests.rs`, the start path's tests in `ccsd/crates/core/src/programs/ccsd/tests.rs`, `install_process.rs`, and `melt/crates/melt-cli/tests/cred_install.rs` on the real `melt` program. In those tests every file belongs to the test's own user. A `melt` that root owns ran in the hand run below. The limits under "Consequences and alternatives" still hold.

## The first start that passes every control, 23 December 2026

Feature `ccsd-hardened-start-passes-every-control`. Evidence tier: advisory, a hand run, never CI. One disposable container without network, on one kernel. Log: [cred-hardened-install-2026-12-23.log](../hand-runs/cred-hardened-install-2026-12-23.log). Test and driver: `melt/crates/melt-cli/tests/cred_hardened_install_hand_run.rs` and `.sh`.

The container's root ran the lines of `install plan`. They made the two users and both directories and gave `/usr/local/bin/melt` to root. `install check` as the core user then printed ten `met` lines. `melt cred core --profile hardened --create-store` started as that user with no capability. It took one `vault import`, published a checkpoint and got a receipt of the pinned key for the import's record. With a `melt` that core owns, and with a store on a mount without `noexec`, the check and the start each named only that control, and the start made nothing.

The seal service, the checkpoint store, the audit sink and the audit verifier ran as the one service user. The set-up needs these steps. In this first run the test made them itself. The plan prints them since the change below:

1. The services get a socket directory of their own. The service user owns it and core's group may enter it. Core's socket directory lets only core make a file.
2. The service user's processes have core's group as a supplementary group, for `--socket-gid` and for core's socket.
3. The operator gives the checkpoint store's socket core's group and mode 0660 after it binds. That program has no `--socket-gid`.
4. The operator sets core's socket to 0660 after core listens. The verifier reads the audit keys there. Core also needs `--allow-uid` with the service user's UID, and the shipper file needs it as `verifier_uid`.
5. Core gets `--audit-shipper-arg --sink-uid --audit-shipper-arg UID` with the service user's UID. Without it the shipper refuses the sink. Core then starts and serves, and denies only after the audit deadline.

This does not show that CCSD is hardened. The store was on a tmpfs, core and the services shared a kernel, and the seal was local.

## The set-up the services need, 23 December 2026

Feature `ccsd-install-plan-prints-every-service-step`. `install plan` also takes `--seal-socket PATH`, `--audit-sink-socket PATH`, `--audit-verifier-socket PATH`, `--checkpoint-socket PATH` and `--audit-shipper-arg ARG` (repeats, the words that start the shipper in its program). For the sockets it is given, it prints the five steps above:

- The commands that make the services' socket directory and put the service user in core's group.
- The commands that open the checkpoint store's socket and core's socket. These are comments, because they work only after each bind. The operator runs them as root each time.
- The words `--allow-uid`, `--audit-shipper-bin` and `--audit-shipper-arg` in core's start line, and the `verifier_uid` of the shipper file.

A service that is not named adds nothing. With none of these flags the plan is unchanged. Status 2 refuses a flag the plan does not know, a socket path that is not absolute or is in the directory of core's socket, and `--audit-shipper-arg` without `--audit-sink-socket`. The start line is still not complete: the operator adds the other flags of core, and the start line of each service.

The printed `usermod` is lasting. Every process of the service user is then in core's group, so no file of core's may be readable by that group.

The hand run above ran again with the printed lines and words in place of its own set-up. Evidence tier: advisory, one disposable container. Log: [cred-hardened-install-plan-2026-12-23.log](../hand-runs/cred-hardened-install-plan-2026-12-23.log).

## Consequences and alternatives

An operator can see what is missing and what to run. Alternatives: the daemon creating users or directories (needs root, refused by DESIGN.md), changing sysctls (refused), a seccomp profile (not built, "Syscall profiles are derived from tested behavior").

Not proven: a start that passes every control on a real host or with the store on a disk, seccomp, PID and mount namespaces, a real two-host network, a hardware seal, separate machines. Real users, a second UID, a noexec mount and `core-service-uids` on real facts are shown only by the hand run above.
