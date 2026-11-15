# ADR 0028: Reproducible artifacts, signed manifest and SBOM

**Status:** Proposed. The manifest, SBOM and verifier are built and tested. The reproducible build script is built and was run by hand. No CI job runs it, no real release trust root exists.
**Date:** 2026-11-15
**Scope:** [DESIGN.md](../DESIGN.md) supply-chain row, [CI.md](../CI.md) hardened release gate, feature `ccsd-m5-reproducible-artifacts`.
**Reviewers / acceptance evidence:** `ccsd/crates/core/src/artifacts.rs`, `ccsd/crates/core/tests/release_artifacts.rs`, `ccsd/scripts/repro-build.sh`, advisory, local two-process, one UID.
**Supersedes / superseded by:** None.

## Context

A hardened deployment needs an operator to know that the binaries they run are the ones that were built, and that two builds of the same source agree. None existed.

## Decision

1. **Reproducible build.** `ccsd/scripts/repro-build.sh OUT [KEY]` copies the tracked tree into two different directories and runs `cargo build --release --locked -p ccsd-core --bins` in each. It sets `--remap-path-prefix` for the source directory and for `CARGO_HOME`, `SOURCE_DATE_EPOCH` from the last commit time, `-C debuginfo=0 -C strip=symbols`, no incremental build and no compiler wrapper. It compares sha256 of every `[[bin]]` of `ccsd-core` and fails if any differs. Its defeat switch `CCSD_REPRO_TEST_EMBED=path|time` leaves the build path or a timestamp in the binaries.
2. **Manifest.** `MANIFEST` is `sha256 HEX NAME` per file, sorted, with the signer's public key. `MANIFEST.sig` is an Ed25519 signature (`ring`, as in ADR 0021) over the exact manifest bytes. The key is PKCS#8 hex in a 0600 file made by `ccsd-ctl release-key create`.
3. **SBOM.** CycloneDX 1.5 JSON from `Cargo.lock`, limited to the dependency closure of `ccsd-core` (`cargo tree`), written by `ccsd-ctl artifacts sbom`. Buy versus build: no SBOM tool is in the CI image (`ci/Dockerfile`), the host has only `cargo-deny` and `cargo-audit`, and the format needs name, version, purl and checksum. About 50 lines were built, and no dependency was added. A tool such as `cargo-cyclonedx` can replace it later behind the same file name.
4. **Verifier.** `ccsd-ctl verify-artifacts --dir DIR --public-key HEX` refuses, in this order and by name: a wrong signer, a changed manifest or signature, a missing file, a modified file, an unlisted file, a manifest that lacks the SBOM or any ccsd binary. The public key is supplied by the caller.
5. **Numbers.** No wire type, refusal code or journal record type is added.

## Consequences and alternatives

An operator can check a release directory offline. A build host that is compromised signs what it likes: reproducibility is the check against that, and it needs a second builder. Alternatives: a TUF repository, `cosign` or `sigstore` (new heavy dependencies, and a trust root that is out of scope, `plan.md`), `rsa` signatures (RUSTSEC-2023-0071).

Not proven: a rebuild across two machines or in the CI image under a container engine, a rebuild with a different toolchain or libc, trust in the public key, update distribution, any signing by hardware.
