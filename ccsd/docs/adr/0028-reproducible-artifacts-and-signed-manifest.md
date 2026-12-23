# ADR 0028: Reproducible artifacts, signed manifest and SBOM

**Status:** Proposed. The manifest, SBOM and verifier are built and tested. The reproducible build script is built and was run by hand. The set covers the `melt` program since 23 December 2026 (the amendment below). No CI job runs it, no real release trust root exists.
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

## Amendment, 23 December 2026: the set covers the `melt` program

Feature `ccsd-release-artifacts-cover-the-melt-program`. `melt cred ROLE` runs CCSD's programs inside `melt`, so a user may hold only that one file (owner decision of 21 December 2026, `melt/docs/decisions.md`, "`melt-cred` is a pass-through of CCSD, and Melt ships CCSD"). This changes items 1, 3 and 4.

1. **`melt` is a file of the set.** `repro-build.sh` builds `ccsd-core` and `melt-cli` in one `cargo build --release --locked -p ccsd-core -p melt-cli --bins` call per directory, compares `melt` with the nine CCSD binaries, and copies it to the set. Cargo unifies the features of shared packages over that call, so the nine digests may differ from a build of `ccsd-core` alone. They are equal between the two builds.
2. **Two SBOM files.** `ccsd.cdx.json` keeps its meaning, the closure of `ccsd-core`, for a user of CCSD without Melt. `melt.cdx.json` holds the whole closure of `melt-cli`, CCSD's crates included. `ccsd-ctl artifacts sbom --name NAME --version VERSION` names the program an SBOM is for. A listed package that `Cargo.lock` does not hold is refused by name.
3. **The verifier requires both.** `sign` and `verify` refuse a set without `melt` or `melt.cdx.json`, by name, also for a release meant for CCSD alone. `melt cred ctl verify-artifacts` is the same code, so a user who holds only `melt` can check a set. A set signed before this date does not verify with this build.
4. **The release tag rule.** `melt` compiles in `MELT_RELEASE_TAG` and `MELT_RELEASE_COMMIT`. Both builds get the caller's values, or neither variable when the caller sets none. `repro.txt` records them, or `untagged` and `unknown commit`. A rebuild that should match needs the same two values.
5. **The feature refusal.** Every cargo feature of `ccsd-core` and `ccsd-audit` is a test switch. The script reads the features cargo resolves for the release build and refuses by name, before any build, when either crate has one. `repro-build.sh --selftest` proves it on fixture text, in the fast gate.
6. **`repro.txt` is no file of the signed set.** `ci/ccsd-repro-check.sh` moves it out before it signs, so the set is 12 files. `repro-build.sh OUT KEY` signs the directory as it stands, with `repro.txt` in it, so that set is 13 files.
7. **Left out.** The four `ccsd-audit` programs are not files of the set. Their code ships inside `melt`, whose SBOM holds `ccsd-audit`.

Risks:

- A build script or macro of a third-party package that only `melt` brings in may write a path or a time into the file. Only the two-build run shows it. The build scripts were not read line by line.
- Each release build grows from 153 to 345 packages, so the check costs more time and disk.

**Result of the first run by hand, 23 December 2026, on the developer host:** `bash ci/ccsd-repro-check.sh` passed in 1090 s from an empty build directory with four cargo jobs. `melt` and the nine CCSD binaries matched between the two builds, `melt.cdx.json` held 345 packages, and both verifiers printed `verified 12 files`. So no build script or macro in the closure wrote a path or a time on this host. The defeat switches `path`, `time` and `tag` each gave a `DIFFER` line for `melt` and exit 1, and with `tag` the nine CCSD lines still matched.
