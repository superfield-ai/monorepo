# The host image of the hand run `ccsd/crates/core/tests/remote_seal_ssh_process.rs`
# (feature `ccsd-operator-seal-remote-over-ssh`): the same base as
# `two_host_process.rs`, pinned by digest, with real OpenSSH. Host A runs sshd
# from it as the invoking UID; host B runs the ssh client. Nothing else is
# installed: the ccsd binaries are bind-mounted read-only from the build dir.
#
#   docker build -t ccsd-ssh-seal:1 ccsd/crates/core/tests/fixtures/ssh-seal
#
# The test builds it when the tag is missing and prints the image ID it ran on.
FROM debian:stable-slim@sha256:a64d9dbf633e2a2503afac76be521dc25d9b5765150b30d31a3914d4ae969cab
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-server openssh-client \
 && rm -rf /var/lib/apt/lists/*
