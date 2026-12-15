# Unprivileged service launch

Status: design approved by the owner on 13 October 2026 with the decisions below. Built by `melt-runtime-unprivileged` (13 October 2026): `Runtime::open` probes the tiers, and the unprivileged launcher is `crates/melt-runtime/src/unpriv.rs` with `landlock.rs`, `retarget.rs`, and `translate.rs`. See "What was built".

## Why

A stock host (Ubuntu 24.04, uid 1003, no sudo) gives an ordinary binary no user namespace. `unshare --user --map-root-user` fails because AppArmor restricts unprivileged user namespaces. Melt must still run services there with zero admin setup.

## Tiers

`Runtime::open` probes in this order and uses the first that works. It never requires one.

1. Root. Today's launcher: namespaces, cgroup, overlayfs, seccomp.
2. Unprivileged. This design: a plain process of the invoking user.

There is no rootless tier between them. The owner decision of 25 November 2026 removed it (`docs/decisions.md`). An ordinary user who needs namespaces uses the native provider (`provider: fastenv` with `tier: grant`, `deploy.md`).

`Runtime::open` records the tier it chose. A service that asks for isolation the tier cannot give is refused by name, never run weaker without the caller saying so.

## The unprivileged tier

For each service the launcher:

1. Unpacks the digest-verified image layers into the user's cache (`$XDG_CACHE_HOME/melt`, default `~/.cache/melt`). The unpack code is shared with the other tiers.
2. Merges the layers into one directory tree by copy or hard link. No overlayfs, because mounting needs a namespace.
3. Points every program of the tree at the image's own dynamic loader and libraries, and starts the entry binary from the tree, so the host libc is never mixed in. A program the service starts gets the same ("Starting other programs of the image").
4. Before `exec`: sets `no_new_privs`, installs the existing seccomp filter, and applies a Landlock ruleset. Landlock ABI v4 on kernel 6.8 restricts files and TCP.
5. Moves the child into a cgroup under the user's delegated subtree (`user@UID.service`) and writes `memory.max`, `pids.max`, `cpu.max`.

## Landlock rules

- Files: read and execute on the unpacked tree and the loader. Read and write on the service's data directory and declared volumes. Nothing else.
- TCP: bind only the declared ports (port 0 for a random port on 127.0.0.1 is declared, then reported). Connect only to declared ports. A service with no network declaration may not bind or connect.
- The ruleset is built from the same service spec the other tiers read, so a spec means the same thing in every tier.

## What isolation is lost against namespaces

- No PID namespace. The service can see other processes of the same user in `/proc`. It cannot signal them if seccomp denies `kill` on foreign pids, but it can read their `/proc` entries.
- No mount namespace. The service does not get its own `/`. A path supervisor moves the absolute image paths its programs use into the tree ("Absolute image paths"). The host paths that Landlock allows stay reachable at their real paths.
- No network namespace. Landlock limits TCP bind and connect by port, not by address. UDP, Unix sockets and ICMP are not covered by ABI v4 network rules. Seccomp denies what it can.
- No UTS or IPC namespace. Host names and SysV/POSIX IPC are shared.
- No user remap. The service runs as the invoking user, whatever user the image names, so it can read that user's files wherever Landlock allows. A program that insists on switching uid or dropping privileges fails at that step, because the invoking user cannot. The one exception is a service of its own account (`ServiceSpec::own_account`, the `accounts: separate` opt-in of `melt deploy`): an invoking account that holds `CAP_SETUID`, `CAP_SETGID`, `CAP_CHOWN` and `CAP_KILL` starts it as its numeric user with no supplementary group and no capability (`docs/design/deploy.md`, "Separate accounts").
- Cgroup limits depend on the user's delegation. Where cpu, memory and pids are not delegated, limits are absent and `Runtime::open` says so.
- Resource and escape bounds rest on seccomp and Landlock, which are kernel features with their own bugs. This tier is a confinement aid, not a security boundary against a hostile image.

## What it keeps

`no_new_privs`, the vendored seccomp filter, filesystem confinement, port-level TCP confinement, memory, process and CPU limits, digest-verified images, and no network exposure beyond 127.0.0.1.

## Order of work

1. `melt-testpg-unprivileged` proves the unpack, loader and direct-start path for Postgres.
2. This feature generalises it into the service launcher: tree merge, Landlock builder, tier probe, refusal messages.

## Owner decisions (13 October 2026)

- Untrusted images are allowed on this tier with a warning. `melt` prints that isolation is weak (no namespaces, a confinement aid and not a boundary). The tier is recorded in the run record and the service state.
- `melt deploy` works on this tier. Untrusted images get the same warning.
- Merged layers must never let a service corrupt the cache. Landlock makes the merged root read-only except the service's own data and volume directories. A test has the service try to write a root file and shows it refused. The defeat run removes that rule and shows the write lands. Files that a service may write are copied, not hard-linked, as a second line of defence.

## Owner decisions (18 October 2026)

- A program in a container can start another program of that same container. On this tier, every program the service starts runs with the image's own loader and libraries, never the host's. The mechanism is a design choice for `melt-runtime-unprivileged-exec`, such as small static shims in the tree that start each program through the image loader. Allowing the host loader is ruled out.
- The tier never assumes it starts with root. Root inside the container would change nothing on this tier.
- A root container user is a bad pattern. An image that names a non-root user is the normal case, and the tier must run it rather than refuse it.

## Starting other programs of the image

Design and build of `melt-runtime-unprivileged-exec` (18 October 2026), under the owner decisions above.

### The problem

There is no mount namespace, so a path inside the image is not a path the kernel sees. A dynamic program names its loader by an absolute path in its `PT_INTERP` header, such as `/lib64/ld-linux-x86-64.so.2`. When a service starts a program of its image, the kernel opens that path on the host. Landlock refuses the host's loader, so `execve` fails with `EACCES`. Platform's first `git --exec-path` failed this way. Starting the entry binary as `ld.so --library-path <tree libs> <entry>` fixed only the entry, and it made the entry's own path wrong: `/proc/self/exe` and `current_exe()` name the loader, not the program. Platform starts its worker with `Command::new(current_exe())`, so that path would also fail.

### Choices weighed

1. **Static shims.** Each dynamic program in the tree is replaced by a small static binary that runs `<loader> --library-path <libs> --argv0 <argv0> <program>.real`. It keeps `argv[0]`. It cannot keep `/proc/self/exe`: the process that runs the program was started from the loader, so `current_exe()` names the loader, and Platform's worker start runs `ld.so` with the worker's arguments. Melt would also have to build and ship a static binary for each CPU. Refused.
2. **The host loader.** Ruled out by the owner.
3. **Rewrite each program's loader path and library path, in a copy in the tree.** Chosen. The kernel then starts the program itself and loads the image's loader from the tree. `/proc/self/exe` is the program in the tree, `argv[0]` is what the caller passed, and a program that runs `current_exe()` or `$ORIGIN` paths starts again the same way.
4. **`LD_LIBRARY_PATH` with a rewritten loader path.** Every child inherits it, including a host program that an image program starts. `initdb` runs `postgres` through `popen`, which runs the host's `/bin/sh`. That shell would load the image's libc under the host's loader. Refused as the library path. Option 3 puts the library path inside each program instead.

### The mechanism

After the layers are merged (`unpriv::merge`), `retarget::tree` walks the tree once. It reads the head of each regular file. It changes no file in place: a file it changes is written as a new file next to it and renamed over the tree's entry. The tree's entry is a hard link into the layer cache, so the rename replaces only the link, and the cache's inode is never written. Files that were one inode in a layer, such as the many names of `git` under `git-core`, stay one new inode, so a rewritten copy is made once.

The copies are flushed together (decided 7 November 2026, `tests-hang-under-load-nov-7`). The walk writes every copy under a temporary name first, with no flush. Then each copy gets its own `fsync`, sixteen at a time, and only after every one has returned is each copy renamed over its entry. A rename never names a copy whose bytes are not on disk, which is what a `fsync` before each rename gave, so durability is unchanged. A crash before the renames leaves only temporary copies and the original entries. An error during the walk or the flushes renames nothing and removes the copies. The old way flushed each copy before writing the next, so every copy waited for a journal commit of its own. The Postgres image has 367 copies, and on a host whose disk was saturated by other writers each commit waited from a tenth of a second to several seconds. A deploy or a test cluster start then spent minutes in disk wait (`jbd2_log_wait_commit`), which read as a hang. Flushes that run at once share commits. One `syncfs` of the tree's file system was tried first and refused: it waits for every dirty page on that file system, other programs' writes included, and a loaded test spent most of a 24 minute run in it (`wb_wait_for_completion`), with 15 s of CPU and no child process.

- **A dynamic program.** An ELF64 little-endian file with a `PT_INTERP` header and no `DT_SONAME`. Its copy gets one new read-write `PT_LOAD` segment at the end of the file. The segment holds a new program header table, a new loader path, a new dynamic section, and a new library path. `PT_PHDR`, `PT_INTERP`, and `PT_DYNAMIC` point into it. `e_phoff` is moved to it, and its file offset is chosen so that the old rule for `AT_PHDR` and the kernel's current rule give the same address. The loader path is the program's own `PT_INTERP` resolved inside the tree. When the tree has no file there, it is the loader `plain::find_loader` finds in the tree. When the tree has no loader, it is a tree path that does not exist, so the start fails with `ENOENT` and never reaches the host's loader. The dynamic section gets one `DT_RPATH`: the program's own entries first (`$ORIGIN` entries unchanged, absolute entries moved into the tree), then the image's library directories. Those are the directories of the image's `/etc/ld.so.conf` and `/etc/ld.so.conf.d/*.conf`, then `/lib/<triple>`, `/usr/lib/<triple>`, `/lib`, and `/usr/lib`, each resolved in the tree. A `DT_RUNPATH` becomes this `DT_RPATH`. A `DT_RPATH` of the program applies to every library loaded for it, and a `DT_RUNPATH` applies only to the program's own direct needs.
- **A shared library with `DT_RPATH` or `DT_RUNPATH`.** It gets the same new segment, with no loader path. Its own entries are kept and moved into the tree, and they become one `DT_RPATH`. The loader then also searches the program's `DT_RPATH` for that library's needs. A library with neither is not changed. It stays a hard link.
- **A script.** A file with an execute bit whose first line is `#!/<path>`, where the path resolves to a file in the tree. Its copy names the tree's interpreter instead, which is itself a rewritten program. A line longer than the kernel's 255 bytes is left alone.
- **Anything else** stays a hard link: static programs, data, and 32-bit or big-endian ELF files. Landlock refuses the host loader that one of the last two would ask for.

The image's loader never reads a host library. It searches the program's `DT_RPATH` before `LD_LIBRARY_PATH` and before `/etc/ld.so.cache`. On this tier Landlock refuses the host's cache and the host's library directories, so a library that is missing from the image fails by name ("cannot open shared object file"). It never falls back to the host. No variable is needed, so a program that clears its children's environment still starts them correctly.

The entry binary uses the same path. The launcher runs the rewritten entry directly, not through `ld.so`.

### What a program sees

- `argv[0]` is what the starter passed. For the entry, an image `argv[0]` with a slash becomes the entry's path in the tree, so a program that finds itself through `argv[0]` finds the tree's copy. A bare name stays as written, and the in-tree `PATH` resolves it.
- `/proc/self/exe` and `current_exe()` are the program's path in the tree, such as `<container>/root/usr/local/bin/platform`. Running it again starts the same rewritten program with the image's loader. Platform's worker start and its Git hook path (`HOOK_EXE_ENV`) work.
- `$ORIGIN` is the program's directory in the tree.
- The rewritten program is a different file from the image's. Its size and its checksum differ. A program that hashes itself sees the copy.

### The image user

The service runs as the invoking user. An image's `User` and a spec's `user` do not change that, and neither is refused, so neither needs `weak_isolation_ok`. This follows the owner decision: the tier never assumes root, and a non-root image user is the normal case. A private network still needs `weak_isolation_ok`. A writable root is still refused.

On the native provider (`provider: fastenv`) `user` is also a user of the image, mapped inside the job, and the job's host UID is its fastenv server's. A user of the image is never a host account. Under `accounts: separate` the native provider takes the host account from `account:` and runs one fastenv server per account ("Separate accounts on the fastenv provider" in `docs/design/deploy.md`). A spec that would let the image user stand in for an account is refused at parse time.

Isolation between workloads comes mainly from fastenv, not from Unix accounts (owner decision of 15 December 2026, `docs/decisions.md`). On the native provider each job gets its own user, mount, PID, network, IPC and UTS namespaces and its own cgroup bounds (fastenv OD-5 in `crates/fastenv/docs/architecture.md`, RL-5 in `crates/fastenv/docs/prd.md`). This tier gives none of those ("What isolation is lost against namespaces"). Unix account separation, `accounts: separate`, is an opt-in for a specific case that justifies it, such as two workloads CCSD must tell apart by UID. It is not a default for every named service ("Isolation between workloads" in `docs/design/deploy.md`).

### testpg

`plain::image` uses the same `retarget::tree` on the flattened image, once per digest. `initdb` and `postgres` are started directly. `initdb` starts `postgres` through the host's `sh`, and `postgres` then gets the image's loader and libraries from its own headers. The hand-written `postgres` script and `postgres.real` are gone. The rewritten image is unpacked to `rootfs/<digest>.exec`, so a `rootfs/<digest>` that an older build made and still uses is left alone. For a uid with no passwd entry, the image's `libnss_wrapper.so` is preloaded by name (`LD_PRELOAD=libnss_wrapper.so`). An image program finds it in the image through its `DT_RPATH`. The host's `sh` that `initdb` starts looks the name up among host libraries, so it loads the host's own copy or none, never the image's.

### Not covered by this mechanism

This mechanism changes files, not paths a program computes while it runs. Those are covered by "Absolute image paths" below (`melt-runtime-unprivileged-absolute-paths`): a program started by an absolute image path such as `/usr/bin/git`, the `/bin/sh` that `system()` and `popen()` run, a library that `dlopen` loads by an absolute path, and a file read by an absolute path.

## Absolute image paths

Design and build of `melt-runtime-unprivileged-absolute-paths` (18 October 2026), under the owner decisions of 13 and 18 October.

### The problem

There is no mount namespace, so a path that a program computes while it runs is a host path. `retarget` fixes the paths written in files: loader paths, library paths, and `#!` lines. It cannot fix a path a program builds at run time. Platform's worker starts `git-http-backend` from `git --exec-path`, which is `/usr/lib/git-core` (`platform/src/worker.rs`, `run_backend`). That is the host's directory, and Landlock refuses it with `EACCES`. Git starts its own helpers the same way. `system()` and `popen()` run `/bin/sh`. Git reads `/etc/gitconfig`. A symbolic link with an absolute target names a host file. In each case the kernel opens the host's file. Landlock refuses it, so the program fails. A host file is never used in place of the image's file, but the program does not work.

The rule is general: a program in a container can start any program of that container (owner decision, 18 October 2026). So the fix is general too. Setting `GIT_EXEC_PATH` in Platform fixes only Git's helpers, and only for Platform. It is not used, not even as a stopgap, because the general mechanism below covers it.

### Choices weighed

Each choice is measured by its cost per system call, what goes around it, its time-of-check-to-time-of-use (TOCTOU) risk, and whether it works with Landlock and the seccomp filter.

1. **PRoot, bought.** A program that runs the service under `ptrace` and rewrites every path argument. Cost: two context switches and a few `ptrace` calls for each system call it stops, about the same as choice 3. Nothing goes around it, because it works at the system call boundary. TOCTOU: it writes the new path into the tracee's memory, and another thread of the tracee can change it before the kernel reads it. It works under Landlock and seccomp. Refused. It is a second program with its own model of the file system (bindings, its own `/proc` emulation, its own loader handling), which overlaps `retarget`. It is GPL-2.0 C, so melt would ship a host binary per CPU, which the 18 October entry already refused for shims. Step 3 of the buy-versus-build procedure decides: the tier's isolation is a hard part, so it is built.
2. **seccomp user notification (`SECCOMP_RET_USER_NOTIF`) with a supervisor.** The supervisor cannot change a system call's arguments. It can only answer for the call, or let the kernel run it unchanged. For `open` it can open the file itself and hand the descriptor over (`SECCOMP_IOCTL_NOTIF_ADDFD`), which has no TOCTOU risk. For `execve` it can do nothing: the process must start the new program itself, from the path in its own memory. `stat`, `readlink`, and `access` would have to be emulated in full, with their results written back into the tracee. Writing to a descendant's memory needs `ptrace` rights anyway, which Yama gives only to an ancestor. Refused: it cannot start a program, which is the case that blocks Platform.
3. **A `ptrace` supervisor, built, stopped only by a seccomp filter.** Chosen. See "The mechanism". Cost: 7 to 16 µs for each path system call (see "Cost"). Every other system call costs nothing extra. Static programs and raw system calls do not go around it, because the stop is at the system call boundary. `io_uring` would go around it, but the seccomp filter already refuses `io_uring_setup`. TOCTOU: as in choice 1. It works with Landlock and seccomp. The supervisor runs inside the service's own Landlock domain.
4. **An `LD_PRELOAD` shim** that wraps the `open` and `exec` families in the C library. Cost: almost nothing per call. Static programs (Go, for example) and raw system calls go around it. So do glibc's own internal calls: `system()` and `popen()` start `/bin/sh` through internal symbols that a shim cannot wrap. A program that clears its children's environment drops it, unless `retarget` writes it into each program as a `DT_NEEDED`. Melt would build and ship a shared library for each CPU and each C library. No TOCTOU risk, and it works with Landlock and seccomp. Refused for the holes and the shipping.
5. **Rewrite known paths.** For example `GIT_EXEC_PATH` for Git, or `/bin/sh` inside the C library. A string in a binary cannot grow, and the tree's path is longer than `/bin/sh`. Each new program would need a new rule. Refused as the mechanism.

Buy versus build (`docs/engineering-strategy.md` section 3): step 1, the supervisor holds no state and no schema. Step 2 does not apply. Step 3 decides: this is the isolation of the tier, one of the hard parts, so it is built in melt. No new crate is imported: the system calls go through `libc`, and the filter is compiled by `seccompiler`, both already bought. Step 7 places it in `melt-runtime`. Step 8: `docs/decisions.md`, 18 October 2026.

### The mechanism

Two parts. A static pass fixes the links in the tree. A supervisor fixes the paths that programs compute.

**Links.** When the layers are merged (`unpriv::merge`), a symbolic link with an absolute target gets a relative target that reaches the same image path from the link's own directory. `/etc/alternatives/editor -> /usr/bin/vim` becomes `../../usr/bin/vim`. A relative target that climbs above the image root is clamped at the root, as the kernel clamps `..` at `/`. The tree's links are new files, never links into the layer cache, so the cache is not changed. Each link alone then stays inside the tree, for any program, static or dynamic. A chain of links can still leave it at run time. A rewritten link to `/` becomes `.` or a run of `..` that ends at the tree's root, and a `..` the kernel reads after it climbs out of the tree, because the kernel clamps `..` at the host's `/`, not the tree's. Landlock then decides the host path, as it does for any path outside the tree.

**Paths.** Each service gets one supervisor process. Between `fork` and `exec` the service starts it, after Landlock and before seccomp:

1. The service forks twice, so the supervisor is not its child. A program that waits for any child never waits for it.
2. The service names the supervisor with `PR_SET_PTRACER`, so Yama (`kernel.yama.ptrace_scope` 1, Ubuntu's default) lets it attach. The supervisor attaches with `PTRACE_SEIZE`. Every child, thread, and `vfork` of the service is then traced by inheritance, with no further check.
3. The service installs one more seccomp program. It returns `SECCOMP_RET_TRACE` for each system call that takes a path, such as `openat`, `execve`, `newfstatat`, `readlink`, `statx`, and `unlinkat`, and allows every other call. The existing filters still decide first: a call they refuse stays refused.
4. At each stop the supervisor reads the path arguments from the tracee. A relative path is left alone. An absolute path is translated and written below the tracee's stack pointer, past the red zone, and the argument register is pointed at it. The kernel then runs the call on the new path, under the service's Landlock rules.
5. At an `execve` or `execveat`, the supervisor also reads the head of the file the kernel will open. The kernel reads a script's `#!` line by itself, with no system call the supervisor could change. So when that line names an absolute image path, the supervisor changes the call to start the tree's interpreter, with the arguments the kernel would give it: the interpreter as written, its one optional argument, the path the caller passed, and the caller's `argv[1..]`. It does so only for a regular file the caller may execute. This covers a script the service writes at run time, such as Platform's Git `pre-receive` hook (`#!/bin/sh`). The image's own scripts are already rewritten by `retarget`.

The translation of an absolute path, first match wins:

- **Host paths stay host paths.** The tree, the service's data and tmp directories, each mount's source, `/proc`, and `/dev`. The service gets these as host paths in its environment (`HOME`, `TMPDIR`, `MELT_ROOT`, `MELT_MOUNT_*`, `PATH`), and `/proc/self/exe` names the tree. So a path the service got from the tier, or from the kernel, works again unchanged. The ancestors of those paths, other than `/`, stay host paths too. `realpath()`, which Rust's `canonicalize` calls, runs `readlink` on each ancestor of a path, such as `/home` and `/home/<user>` for the data directory. Platform canonicalizes its data directory at start. Only the ancestors themselves stay: their other children are image paths.
- **Binds.** A mount's target goes to its source, as in a mount namespace. `/tmp` goes to the service's tmp directory, as the root tier mounts a tmpfs there.
- **Everything else is an image path**, and goes into the tree: `/usr/lib/git-core/git-http-backend` becomes `<tree>/usr/lib/git-core/git-http-backend`. A path whose `..` would climb above `/` is clamped at `/` first.

The supervisor is a fork of the launcher. It never runs `exec`, so it needs no binary of its own on any CPU. It runs after `fork` in a process that had other threads, so it allocates nothing: it uses fixed buffers on its stack, and the translation table built before the `fork`. It is inside the service's Landlock domain and cgroup, and in its process group, so `cgroup.kill` or the group `SIGKILL` of a stop ends it too. It ignores `SIGTERM`, `SIGINT`, and `SIGHUP`, so a graceful stop reaches only the service. It exits when the last traced process is gone. It attaches with `PTRACE_O_EXITKILL`, so if it dies, every traced process is killed. A traced process whose supervisor is gone could not run a path call anyway: the filter's `SECCOMP_RET_TRACE` with no tracer fails the call with `ENOSYS`. It fails closed, never onto a host file.

The service and its image are untrusted, and the supervisor runs outside the service's seccomp filter. A service that could attach to it, or write its memory, could make it run any call that filter refuses. The default allow list keeps `ptrace` and `process_vm_writev`, and Landlock allows tracing within one domain. So the supervisor never widens the service's bounds:

- It is not dumpable (`PR_SET_DUMPABLE` 0, set before its `fork`). A process without `CAP_SYS_PTRACE` can then neither attach to it nor read or write its memory, whatever Yama's `ptrace_scope` is, 0 or absent included.
- Once attached, and before the service runs on, it installs its own seccomp program: only the calls it makes from then on (`wait4`, `read`, `write`, `close`, `openat`, `faccessat`, `fstat`, `exit`, and kin), and `ptrace` only with the requests it uses (`PEEKDATA`, `POKEDATA`, `GETREGS`, `SETREGS`, `CONT`, `LISTEN`). Any other call kills it, and the service with it. `no_new_privs` is already set.
- The tier holds no capability. When melt runs as root with the tier capped by `MELT_RUNTIME_TIER`, the service would keep every capability, `CAP_SYS_PTRACE` among them. So between `fork` and `exec`, before the supervisor forks, the service empties its bounding set, sets and locks `SECBIT_NOROOT` and `SECBIT_NO_CAP_AMBIENT_RAISE`, clears its ambient set, and sets its effective, permitted, and inheritable sets to empty. It reads them back and refuses to start if any is left. The supervisor inherits all of this. An ordinary user holds no capability, and `no_new_privs` keeps it from gaining one at `exec`.

`tests/unprivileged.rs` has the service try `PTRACE_ATTACH`, `PTRACE_SEIZE`, and `process_vm_writev` on its supervisor, and each must fail. It also checks that the supervisor has its own filter and is not dumpable, and that no capability is left in either process.

The supervisor opens the file of an exec to read its `#!` line with `O_NONBLOCK`, so an executable FIFO the service makes cannot make it wait forever. It leaves an `openat2` with `RESOLVE_IN_ROOT` or `RESOLVE_BENEATH` as written: such a call reads an absolute path from its directory descriptor, or refuses it.

It runs on x86_64. On another CPU, and where Yama forbids a process without capabilities to trace its own service (`ptrace_scope` 2 or 3, for root too, since the tier drops root's capabilities), `Runtime::open` adds a note (`absolute image paths are not translated: ...`) and services start without the supervisor. Absolute image paths then fail with `EACCES`, as before this feature. They never reach a host file.

### Cost

Measured on the development host (Linux 6.8, x86_64, 16 cpus at a load average of 10 to 14, release build) with the fixture service's `/stat-time` route, which calls `stat` 20,000 times. Without the supervisor a call takes about 0.5 µs. With it, a call that stops and changes nothing, such as one on `/proc/self`, takes about 7 µs. A call whose path is translated, such as `/etc/os-release`, takes about 16 µs. Most of that is `PTRACE_POKEDATA`, one call for each 8 bytes of the tree's path. `process_vm_writev` would be one call, but Yama refuses it to a supervisor that is not an ancestor of the tracee. A program start that loads ten libraries makes about fifty path calls, mostly on tree paths that stop and change nothing, so it costs well under a millisecond more. The supervisor adds one process per service. System calls that take no path, such as `read`, `write`, `poll`, and `futex`, pass through the BPF filter and never stop.

### What a program sees

- An absolute image path works for every path system call, in every program of the image, static or dynamic, and in every child, thread, and shell it starts.
- `system()` and `popen()` run the image's `/bin/sh`, which runs with the image's loader and libraries.
- A path the kernel returns, such as `getcwd()`, `/proc/self/exe`, or `readlink`, is a host path in the tree, as before. Passing it back in works, because the tree is a host path that stays a host path.
- An image path that happens to start with a host path of the tier, such as the tree's own path, names the host's file. The tree lives under the user's cache directory, so this needs an image that holds that directory. An image path equal to an ancestor of a host path of the tier, such as `/home`, names the host's directory, which Landlock lets the service look up but not list.

### What still escapes

- A path in a structure, not an argument: a Unix socket address in `bind` or `connect`, and the target text of `symlink`. A symbolic link the service makes at run time, with an absolute target, names a host file. Landlock refuses that file.
- A path the kernel opens by itself, past the first `#!` line: an interpreter that is itself a script names its own interpreter at a host path, and Landlock refuses it. So does an exec through a descriptor (`execveat` with `AT_EMPTY_PATH`, or `fexecve`) of a script with an absolute `#!` line.
- A program that starts a child with `CLONE_UNTRACED`. The child is not traced, so its path calls fail with `ENOSYS`.
- `..` after a host path is not translated: `<data>/../../x` is a host path, and Landlock decides it. `..` after a directory link that climbs higher than the link's own place may leave the tree, and Landlock then refuses the file.
- The stack write fails when the tracee's stack has no room below its pointer. The supervisor then leaves the path as it was, and Landlock refuses the host file. A thread's stack is mapped in full, and the main stack has at least 128 KiB below its starting point, so this needs a nearly full stack.
- TOCTOU. Another thread of the tracee can change the rewritten path between the supervisor's write and the kernel's read. That reaches only what Landlock allows the service anyway. The supervisor is a translation aid, not a boundary. Landlock and seccomp stay the confinement.
- `io_uring` would carry paths past the supervisor. The seccomp filter refuses `io_uring_setup`.
- A signal during a restarted call. The new path sits 256 bytes below the stack pointer. When a signal arrives during a call with `SA_RESTART`, the kernel builds the signal frame on that same stack and overwrites the path. The restarted call stops again, and the supervisor reads what the frame left there. The call then names a wrong file, or fails. Landlock decides that file. The window is a slow call (such as `open` of a FIFO) and a handler on the same stack.
- Calls not stopped. `fanotify_mark` and the four `*xattrat` calls of Linux 6.13 (`setxattrat`, `getxattrat`, `listxattrat`, `removexattrat`, 463 to 466) are allowed by the default filter but not in the supervisor's list. Their absolute paths name host files, and Landlock refuses them.
- Root with the tier capped. melt as root with `MELT_RUNTIME_TIER=unprivileged` runs the service as uid 0 with no capability ("The mechanism"). uid 0 still owns the host's root-owned files, so Landlock is what keeps them out of reach.

## What was built

- `Runtime::open` calls the tier probe. Root (euid 0) wins. Otherwise the unprivileged tier is tried. `Runtime::tier`, `Runtime::notes` (why a better tier was not used, and limits the host cannot give) and `Runtime::warning` report the choice. `MELT_RUNTIME_TIER` (`root` or `unprivileged`) caps the tier. It only lowers the choice. The removed name `rootless` is refused, and the error names `unprivileged` and the native provider. The tests use it to run this tier as root in the privileged CI image.
- The unprivileged probe needs Landlock ABI 4 (Linux 6.7, for TCP rules) and a seccomp filter for the CPU. An older kernel makes the tier unavailable, and `Runtime::open` names that.
- Layers are unpacked once per digest into `<cache>/layers/<hex>` (`$XDG_CACHE_HOME/melt`, as `testpg` does), with whiteouts kept as marker files. The merged tree is `containers/<id>/root`. A file is a hard link into the cache, and a file under an image volume (`Volumes` in the image configuration) is copied. When the file system refuses a link the file is copied.
- Landlock handles every file right and both TCP rights. The tree gets read and execute only. Write rights go to `containers/<id>/data` (also `HOME`), `containers/<id>/tmp` (`TMPDIR`), the image's volume paths, and read-write mounts. A read-only mount gets read. `/proc` is readable and four `/dev` files are usable. Ports are the health probe's port and `ServiceSpec::tcp_ports` (0 allows a random port), for bind and connect alike.
- Mounts are not mounted at their target path, because there is no mount namespace. The path supervisor moves a path under a mount's target to the mount's source for every path system call ("Absolute image paths"). The service can also read the host source path from `MELT_MOUNT_<TARGET>` (`/run/secrets` is `MELT_MOUNT_RUN_SECRETS`), which works where the supervisor is not available.
- Each service gets a path supervisor (`translate.rs`, `melt-runtime-unprivileged-absolute-paths`), and each link of the image with an absolute target is made relative when the layers are merged. `Runtime::notes` says so when the host does not allow the supervisor (a CPU other than x86_64, or Yama `ptrace_scope` 2 or 3). The supervisor is not dumpable and runs under its own seccomp filter, and the service and the supervisor hold no capability, even as root with the tier capped.
- A spec the tier cannot honour is refused by name: a private network. `ServiceSpec::weak_isolation_ok` accepts it. A `user` override and an image user other than root are not refused (owner decisions, 18 October 2026; `melt-runtime-unprivileged-exec`): the service runs as the invoking user. `melt deploy` sets it, and prints the warning. A writable root (`read_only_root: false`) is always refused, because the tree shares inodes with the cache.
- The tier is in `services/<name>.json` and in the container record (a runtime of another tier does not adopt it), in `ServiceStatus::tier`, and in each `deployments.jsonl` line of `melt deploy` (`tier`). `melt deploy` and `melt deploy status` print `launcher tier:` and the weak-isolation warning. The deploy spec takes `ports: [..]` for `tcp_ports`.
- The cgroup is a child of the user's delegated cgroup, joined before Landlock and seccomp are applied. Every runtime of the user shares that cgroup, so the sweep of a service's leftovers touches only cgroups whose container directory is under the runtime's own root (`melt-runtime-unprivileged-exec`). Before that, a deploy killed another runtime's service of the same name. When it cannot be made, services run without limits, and `Runtime::notes` and the warning say `no cgroup limits`.
- `put_file` and `read_file` are refused on this tier, because they go through `/proc/<pid>/root`, which is the host's root here.
- `ServiceSpec::entrypoint` replaces the image's entrypoint on every tier (`launch::command_line`), and the image's `Cmd` is dropped unless `args` is set. On this tier the program starts from the tree like any entry (`melt-deploy-postgres-workload`).
- The service runs as the invoking uid, and the path supervisor gives it the image's `/etc/passwd`, which seldom names that uid. When it does not, and the image has `libnss_wrapper.so`, the launcher writes a passwd and a group file that name the uid into the service's data directory and preloads the wrapper by name (`NSS_WRAPPER_PASSWD`, `NSS_WRAPPER_GROUP`, `LD_PRELOAD`). This is `plain::Image::service_identity`, beside the identity `testpg` uses, with the same files and variables. An image without the wrapper gets nothing, and a program that looks its user up fails with its own message. No host file is read. Postgres needs it: `initdb` and `postgres` stop with "could not look up effective user ID" without an entry. `deploy.md`, "Postgres as a workload", runs the pinned Postgres image this way.

Not covered: the cases listed under "What still escapes" above. UDP, Unix sockets, and ICMP are not limited by Landlock ABI 4. The tier was run on Ubuntu 24.04 (Linux 6.8, Landlock ABI 4, cgroup v2 with cpu, memory and pids delegated) as uid 1003 and as root with the tier capped.
