#!/bin/sh
# The stand-in vendor CLI of the sandboxed end-to-end release gate
# (`workctl/tests/e2e_sandbox_run.rs`). It runs *inside* the agent container,
# as the agent, on the production sandbox path: workctl's egress proxy, the
# private HOME, the mounted worktree and the shadow git directory.
#
#   claude-gate-stub <mode> [<probe-host>]
#
# It reads the prompt on stdin and discards it (a real `claude -p` reads stdin
# too, and a vendor that never read would give the harness an EPIPE), then
# behaves as the mode says. Every mode that commits writes what it observed
# into `gate-probe.txt` and commits that file, so the host side reads the
# evidence out of the imported commit rather than out of a directory the
# merge is about to remove. Findings go in a file, not on stdout: stdout is
# the vendor's reply and workctl prints only a preview of it.
#
# Modes:
#   work        probe, commit, and answer with claude's success envelope.
#   fail-once   the first call in a worktree answers with the 22 October 2026
#               incident envelope (402 inside the session id, duration_api_ms
#               0) and exits non-zero; every later call behaves as `work`.
#   always-fail answer with that envelope and exit non-zero, every time.
#
# <probe-host> is a third host to probe, beside the fixed allowed and denied
# ones. The gate uses it to ask whether a dispatch ran under the sandbox
# stored now or the one the loop started with.
set -u

MODE="${1:-work}"
PROBE_HOST="${2:-}"
MARKER="gate-attempt.txt"
PROBE="gate-probe.txt"

# A real `claude -p` is given its prompt on stdin. Drain it so the harness's
# write completes rather than failing on a closed pipe.
cat > /dev/null 2>/dev/null || true

# claude's `-p --output-format json` envelope for a run that failed before
# anything left the machine: `duration_api_ms` 0, and `402f` inside the
# session id. `crates/agent/tests/fixtures/claude-session-id-402.json` is the
# captured original; this is the same reply on one line. Printing it is the
# whole of the failure legs: a run that reads this as `cost-exhausted` rather
# than `transport` is the defect that parked twelve features.
incident_reply() {
    printf '%s' '{"type":"result","subtype":"error_during_execution","is_error":true,"duration_ms":1943,"duration_api_ms":0,"num_turns":1,"result":"API Error: Connection error.","session_id":"2883555c-4a9f-402f-9b1f-5029e4c3b503","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0},"permission_denials":[]}'
}

# The same envelope for a run that worked. `result` carries the flow step's
# verdict object as a string, which is what `expect: json` reads.
success_reply() {
    printf '%s' '{"type":"result","subtype":"success","is_error":false,"duration_ms":1337,"duration_api_ms":1100,"num_turns":1,"result":"{\"done\": true, \"unmet\": [], \"files\": [\"gate-probe.txt\"]}","session_id":"5f0b1c7e-2d44-4a19-9c3e-8b6071d24af1","total_cost_usd":0.0}'
}

if [ "$MODE" = "always-fail" ]; then
    incident_reply
    exit 1
fi

if [ "$MODE" = "fail-once" ] && [ ! -f "$MARKER" ]; then
    # In the mounted worktree, so the *next* runner — a different process,
    # started after this one gave up — sees it.
    echo "first attempt failed at $(date -u +%FT%TZ)" > "$MARKER"
    incident_reply
    exit 1
fi

# --- The probe: what this container can and cannot reach ---

# One line per finding, `key=value`. Written incrementally so a step that
# hangs still leaves everything before it on disk.
: > "$PROBE"
say() { printf '%s\n' "$*" >> "$PROBE"; }

# Proof this ran in a container at all, rather than on the host with the
# sandbox quietly bypassed.
if [ -f /.dockerenv ]; then say "dockerenv=yes"; else say "dockerenv=no"; fi
say "proxy=${HTTPS_PROXY:-unset}"
say "cargo_home=${CARGO_HOME:-unset}"

# An allowed host: the sandbox names index.crates.io, so the proxy tunnels to
# it and the request is answered.
code=$(curl -sS -m 20 -o /dev/null -w '%{http_code}' https://index.crates.io/config.json 2>/dev/null)
say "allowed=${code:-none}"

# A denied host: nothing names example.com, so the proxy answers the CONNECT
# 403 and curl exits 56 saying so. The message is kept, not just the code: the
# gate asserts the refusal came from the proxy by name.
denied_msg=$(curl -sS -m 20 -o /dev/null https://example.com/ 2>&1)
denied_rc=$?
say "denied_rc=$denied_rc"
say "denied_msg=$(printf '%s' "$denied_msg" | tr '\n' ' ')"

# A third host, when the caller named one. Used to tell two stored sandboxes
# apart from inside the container.
if [ -n "$PROBE_HOST" ]; then
    probe_msg=$(curl -sS -m 20 -o /dev/null -w '%{http_code}' "https://$PROBE_HOST/" 2>&1)
    probe_rc=$?
    say "probe_host=$PROBE_HOST"
    say "probe_rc=$probe_rc"
    say "probe_msg=$(printf '%s' "$probe_msg" | tr '\n' ' ')"
fi

# cargo through the proxy. A scratch CARGO_HOME under the private HOME, not
# the one `sandbox set --cargo-registry` points at: that mount is the host's
# registry read-only on purpose, so it can satisfy a build offline but cannot
# receive a download. What is under test here is the proxy, not the mount.
#
# `CARGO_NET_RETRY=0` and the outer `timeout` are the "fails fast" half: a
# refusal must come back as a named error, and a run that instead sits on a
# futex — the 22 October 2026 symptom — must show up as `cargo=timeout`
# rather than as a gate that waits for its own deadline.
fetch_dir="$HOME/gate-fetch"
rm -rf "$fetch_dir"
mkdir -p "$fetch_dir/src" "$HOME/gate-cargo"
cat > "$fetch_dir/Cargo.toml" <<'EOF'
[package]
name = "gate-fetch"
version = "0.0.0"
edition = "2021"

[dependencies]
# Tiny, dependency-free, and not in this image: resolving it needs the sparse
# index and one download, both through the proxy.
itoa = "1"
EOF
echo 'fn main() {}' > "$fetch_dir/src/main.rs"
started=$(date +%s)
cargo_out=$(cd "$fetch_dir" && CARGO_HOME="$HOME/gate-cargo" CARGO_NET_RETRY=0 \
    timeout 120 cargo fetch --quiet 2>&1)
cargo_rc=$?
say "cargo_secs=$(( $(date +%s) - started ))"
case "$cargo_rc" in
    0) say "cargo=ok" ;;
    124) say "cargo=timeout" ;;
    *) say "cargo=error" ;;
esac
say "cargo_rc=$cargo_rc"
say "cargo_err=$(printf '%s' "$cargo_out" | tr '\n' ' ' | cut -c1-600)"

# --- Commit, as the agent whose work the forge imports ---

git add -A >&2 || { say "git_add=failed"; }
if git -c user.email=gate@example.test -c user.name='sandbox gate' \
       commit -qm 'gate: the sandboxed probe' >&2; then
    :
else
    # Nothing to commit is itself a finding the host side must see, and the
    # only way it can is through stdout: there is no commit to read it from.
    printf '%s' '{"type":"result","subtype":"error_during_execution","is_error":true,"duration_ms":1,"duration_api_ms":1,"result":"gate stub could not commit","session_id":"0","total_cost_usd":0}'
    exit 1
fi

success_reply
