#!/usr/bin/env bash
# blocking-stdio.sh — put the shared stdout and stderr back in blocking mode.
#
# WHY
#   The CI gate's stdout and stderr are pipes whose open file description every process in the gate shares. The CI
#   image runs prettier (scripts/check-doc-prettier.sh) under bun, which sets O_NONBLOCK on that shared description
#   and never clears it. After that, a plain `write` from any later process
#   (awk in ci/not-run-in-ci.sh, python in ci/write-test-report.py) fails with EAGAIN as soon as the pipe is full,
#   which happens whenever the reader of the container's output is slow. The run then ends before its report is
#   written (`ci-gate-stdout-eagain-kills-full-runs`).
#
# USE
#   source scripts/blocking-stdio.sh
#   restore_blocking_stdio    # after any program that may be a bun or Node program
#
# It is quiet and never fails: a closed descriptor, or no python3, leaves things as they were.
restore_blocking_stdio() {
  python3 -c 'import os
for fd in (1, 2):
    try:
        os.set_blocking(fd, True)
    except OSError:
        pass' 2>/dev/null || true
}
