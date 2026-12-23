#!/usr/bin/env python3
"""Keep the CI container's page cache from filling its memory limit (`ci-lane-memory-peak-near-limit`).

Measured on 24 October 2026 (docs/engineering-strategy.md, "What CI evidence covers"): a full run's container sat at
the 8g limit while its processes held about 1 to 2 GB. The rest was page cache of the build directory (about 7.7 GB of
cargo artifacts read by every test link), which `forgectl run-ci` counts as used memory (docker stats: usage minus
inactive file). The cache is reclaimable, so the kernel never killed anything, but the run shows memory=HIGH and a
real leak would hide behind it.

This guard samples the container's cgroup. When usage minus inactive file passes the trigger it writes out the
files under the given directories (sync_file_range) and asks the kernel to drop their cache (POSIX_FADV_DONTNEED, clean
pages only, no privilege). It never calls sync(): that waits for the writes of the whole host, and on 23 December 2026
it held a gate for 21 minutes behind other sessions. fdatasync per file also waits for the file system's journal: on
that host 200 new files of 100 KB took 39 seconds with it and 4 this way, and the same files once clean took 22
seconds with it and under 0.01 this way. No test is skipped or reordered. It also reports the kernel's own verdict:
any OOM kill in memory.events is printed as an infrastructure failure naming memory.

  memory-guard.py watch DIR...      loop until stdin closes or SIGTERM; prints one summary line on exit
  memory-guard.py --once DIR...     one sample and, over the trigger, one eviction (used by the selftest)

Environment: MEMORY_GUARD_CGROUP (default /sys/fs/cgroup), MEMORY_GUARD_TRIGGER_BYTES (default 4500000000, 56 percent of
the lane's 8 GB), MEMORY_GUARD_INTERVAL (seconds, default 0.5).
"""
import ctypes
import os
import signal
import sys
import time

CGROUP = os.environ.get("MEMORY_GUARD_CGROUP", "/sys/fs/cgroup")
TRIGGER = int(os.environ.get("MEMORY_GUARD_TRIGGER_BYTES", "4500000000"))
INTERVAL = float(os.environ.get("MEMORY_GUARD_INTERVAL", "0.5"))


def read_int(name):
    try:
        with open(os.path.join(CGROUP, name)) as fh:
            return int(fh.read().split()[0])
    except (OSError, ValueError, IndexError):
        return None


def read_key(name, key):
    try:
        with open(os.path.join(CGROUP, name)) as fh:
            for line in fh:
                parts = line.split()
                if len(parts) == 2 and parts[0] == key:
                    return int(parts[1])
    except (OSError, ValueError):
        pass
    return 0


def used():
    """What docker stats shows: memory.current minus inactive file."""
    cur = read_int("memory.current")
    if cur is None:
        return None
    return cur - read_key("memory.stat", "inactive_file")


# The flags of sync_file_range(2). It writes the pages of one file and leaves the rest of the host alone.
WAIT_BEFORE, WRITE, WAIT_AFTER = 1, 2, 4
LIBC = ctypes.CDLL(None)
LIBC.sync_file_range.argtypes = [ctypes.c_int, ctypes.c_int64, ctypes.c_int64, ctypes.c_uint]


def each_file(paths, act):
    """Call act with a descriptor of every file that opens. Returns the number of calls that worked."""
    n = 0
    for path in paths:
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        except OSError:
            continue
        try:
            act(fd)
            n += 1
        except OSError:
            pass
        finally:
            os.close(fd)
    return n


def drop(fd):
    """Wait for the file's own writes, then drop its cache. A page that stays dirty stays cached."""
    LIBC.sync_file_range(fd, 0, 0, WAIT_BEFORE | WRITE | WAIT_AFTER)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)


def evict(dirs):
    """Drop the page cache of every file under dirs. Returns the number of files asked."""
    paths = [
        os.path.join(root, name)
        for top in dirs
        for root, _, files in os.walk(top, followlinks=False)
        for name in files
    ]
    # Every write starts before the first wait, so the disk gets them together.
    each_file(paths, lambda fd: LIBC.sync_file_range(fd, 0, 0, WRITE))
    return each_file(paths, drop)


class Stats:
    peak = 0
    evictions = 0
    files = 0


def sample(dirs):
    u = used()
    if u is None:
        return
    Stats.peak = max(Stats.peak, u)
    if u > TRIGGER:
        Stats.files += evict(dirs)
        Stats.evictions += 1


def report():
    oom = read_key("memory.events", "oom_kill")
    print(
        f"memory guard: peak usage {Stats.peak} bytes, trigger {TRIGGER}, {Stats.evictions} evictions, "
        f"{Stats.files} files, oom_kill {oom}",
        file=sys.stderr,
        flush=True,
    )
    if oom:
        print(
            f"infrastructure failure: memory: the kernel OOM-killed {oom} process(es) in this container "
            f"(memory.events oom_kill), so a failure above is not a test result",
            file=sys.stderr,
            flush=True,
        )
    return oom


def main(argv):
    if len(argv) < 2 or argv[1] not in ("watch", "--once"):
        print(__doc__, file=sys.stderr)
        return 2
    dirs = [d for d in argv[2:] if os.path.isdir(d)]
    if argv[1] == "--once":
        sample(dirs)
        report()
        return 0
    stop = []
    signal.signal(signal.SIGTERM, lambda *_: stop.append(1))
    signal.signal(signal.SIGINT, lambda *_: stop.append(1))
    while not stop:
        sample(dirs)
        time.sleep(INTERVAL)
    report()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
