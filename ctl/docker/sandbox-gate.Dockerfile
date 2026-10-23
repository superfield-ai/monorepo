# The image the sandboxed end-to-end release gate runs its agent in
# (`workctl/tests/e2e_sandbox_run.rs`, `scripts/sandbox-gate.sh`).
#
# THIS IS A TEST IMAGE, NOT A PRODUCT IMAGE. `docker/agent.Dockerfile` is the
# reference an operator copies; this one carries a scripted stand-in for the
# vendor CLI instead of a real one, so the gate exercises the production
# sandbox path — the egress proxy, the git shadow, the import — without a live
# model, an API key or a bill.
#
# A Rust base, because the gate proves that `cargo` inside the sandbox reaches
# crates.io through the egress proxy, and that it fails fast and by name when
# the sandbox does not name that host. Pinned to the same release
# `ci/Dockerfile` uses, so a host that has built the CI image already has this
# layer. Override for a host whose Rust differs:
#
#     docker build --build-arg BASE=rust:1.98 -f docker/sandbox-gate.Dockerfile -t forge-sandbox-gate .
ARG BASE=rust:1.97
FROM ${BASE}

# Asserted at build time rather than left to fail inside a container three
# layers into a test run: the stub needs exactly these three, and a base that
# stops shipping one of them should say so here.
RUN git --version && curl --version && cargo --version && timeout --version

# git refuses to operate on a repository owned by a different user, which is
# what a bind-mounted worktree looks like from inside the container. The same
# line, for the same reason, as `docker/agent.Dockerfile`.
RUN git config --system --add safe.directory '*'

# The stand-in vendor CLI. Named for what it imitates: claude Code's
# `-p --output-format json` envelope, which is the shape workctl's vendor
# error classification reads.
COPY docker/sandbox-gate-stub.sh /usr/local/bin/claude-gate-stub
RUN chmod 0755 /usr/local/bin/claude-gate-stub

CMD ["bash"]
