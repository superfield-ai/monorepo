//! Running `ci.prefetch` (`flowd-ci-prefetch-step`,
//! `docs/technical/ci-prefetch.md`): a networked prefetch run, a
//! network-less verify run, and only then the job, with the prefetched
//! caches mounted read-only.
//!
//! Every run is an ordinary flowd step run of step id `ci`, so all three
//! resolve the same cache partitions as the job.

use crate::exec::{self, RunLedgerContext};
use forge_core::cache::CacheMount;
use forge_core::ci_prefetch::{
    pinned_digest, FetchedCrates, FetchedImage, FetchedToolchain, PrefetchEntry, PrefetchKind,
    PrefetchRecord,
};
use forge_core::SandboxConfig;
use sha2::{Digest, Sha256};
use std::path::Path;

/// Where the phases run: the job's own directory, image, flowd and caches.
pub struct PrefetchRun<'a> {
    pub entries: &'a [PrefetchEntry],
    pub cache: &'a [CacheMount],
    pub dir: Option<&'a Path>,
    pub sandbox: &'a SandboxConfig,
    pub flowd_socket: &'a Path,
    pub cache_root: Option<&'a Path>,
    /// The job's ledger project and sha. flowd partitions caches by
    /// project, so a prefetch under another project would fill a cache the
    /// job never sees. Empty for a project-less caller.
    pub project: &'a str,
    pub sha: &'a str,
    /// The job's workflow hash. The prefetch's ledger lines are filed under
    /// `prefetch-<hash>`, so they are never read back as the gate's verdict.
    pub workflow_hash: &'a str,
}

/// Why the job did not start, with what the failing run printed.
#[derive(Debug, Clone)]
pub struct PrefetchFailure {
    pub message: String,
    pub stdout: String,
    pub stderr: String,
}

/// `cache` as the job mounts it: every cache a prefetch entry names is
/// read-only.
pub fn job_cache(entries: &[PrefetchEntry], cache: &[CacheMount]) -> Vec<CacheMount> {
    cache
        .iter()
        .cloned()
        .map(|mut mount| {
            if entries.iter().any(|e| e.cache.contains(&mount.name)) {
                mount.read_only = true;
            }
            mount
        })
        .collect()
}

/// What the verify run prints when the image has no `sha256sum`.
const NO_SHA256SUM: &str = "forgectl-prefetch-no-sha256sum";

fn quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', r"'\''"))
}

fn step(command: &str, capabilities: &[String], cache: &[CacheMount]) -> forge_flow::FlowStep {
    exec::ci_command_step(command, capabilities, cache)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl PrefetchRun<'_> {
    fn sandbox(&self) -> SandboxConfig {
        SandboxConfig {
            workspace_read_only: true,
            ..self.sandbox.clone()
        }
    }

    fn execute(&self, step: &forge_flow::FlowStep) -> exec::RunOutput {
        // The job's project and sha (same cache partition), under a hash of
        // its own: a prefetch line is never read back as the gate's verdict.
        let hash = format!("prefetch-{}", self.workflow_hash);
        let ledger = RunLedgerContext {
            project: self.project,
            sha: self.sha,
            workflow_hash: &hash,
            ..RunLedgerContext::default()
        };
        exec::RunExecutor.run_full_env_with_grants(
            step,
            self.dir,
            Some(&self.sandbox()),
            &[],
            self.flowd_socket,
            self.cache_root,
            &ledger,
        )
    }

    /// Run every entry with the network on, then verify. `Ok` carries the
    /// fetched set and what the runs printed. `Err` means the job must not
    /// start.
    pub fn run(&self) -> Result<(PrefetchRecord, String), PrefetchFailure> {
        let mut log = String::new();
        let network = vec!["network".to_string()];
        for entry in self.entries {
            let out = self.execute(&step(&entry.run, &network, self.cache));
            log.push_str(&out.stdout);
            if !out.success {
                return Err(PrefetchFailure {
                    message: format!(
                        "prefetch failed: '{}' exited {}; the job did not start",
                        entry.run,
                        out.exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "without a status".into())
                    ),
                    stdout: out.stdout,
                    stderr: out.stderr,
                });
            }
        }
        let record = self.verify()?;
        Ok((record, log))
    }

    /// [`PrefetchRun::run`], then `job` with the job's cache list (prefetched
    /// caches read-only). `job` is never called when the prefetch fails.
    pub fn run_then<T>(
        &self,
        job: impl FnOnce(&[CacheMount]) -> T,
    ) -> Result<(PrefetchRecord, String, T), PrefetchFailure> {
        let (record, log) = self.run()?;
        let ran = job(&job_cache(self.entries, self.cache));
        Ok((record, log, ran))
    }

    fn verify(&self) -> Result<PrefetchRecord, PrefetchFailure> {
        let fail = |message: String, stdout: &str, stderr: &str| PrefetchFailure {
            message: format!("{message}; the job did not start"),
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        };
        let mut record = PrefetchRecord::default();
        let mut hashed: Vec<&str> = Vec::new();
        for entry in self.entries {
            match entry.kind().map_err(|why| fail(why, "", ""))? {
                PrefetchKind::Crates => {
                    let base = self
                        .dir
                        .map(Path::to_path_buf)
                        .or_else(|| std::env::current_dir().ok())
                        .unwrap_or_default();
                    let bytes = std::fs::read(base.join(&entry.crates)).map_err(|why| {
                        fail(
                            format!("prefetch cannot verify crates: {}: {why}", entry.crates),
                            "",
                            "",
                        )
                    })?;
                    record.crates.push(FetchedCrates {
                        lockfile: entry.crates.clone(),
                        sha256: sha256_hex(&bytes),
                    });
                }
                PrefetchKind::Image => hashed.push(&entry.manifest),
                PrefetchKind::Toolchain => hashed.push(&entry.toolchain),
            }
        }
        if hashed.is_empty() {
            return Ok(record);
        }
        // A fresh container, network off, caches read-only: the prefetch
        // command cannot forge what this prints.
        let command = std::iter::once(format!(
            "command -v sha256sum >/dev/null 2>&1 || {{ echo {NO_SHA256SUM}; exit 97; }}"
        ))
        .chain(
            hashed
                .iter()
                .map(|p| format!("sha256sum {} || echo missing {}", quote(p), quote(p))),
        )
        .collect::<Vec<_>>()
        .join("; ");
        let out = self.execute(&step(&command, &[], &job_cache(self.entries, self.cache)));
        if out.stdout.contains(NO_SHA256SUM) {
            return Err(fail(
                format!(
                    "prefetch cannot verify: the CI image {} has no sha256sum, which the verify \
                     run needs (install coreutils or busybox in it)",
                    self.sandbox.image
                ),
                &out.stdout,
                &out.stderr,
            ));
        }
        if !out.success {
            return Err(fail(
                "prefetch cannot verify: the verify run failed".to_string(),
                &out.stdout,
                &out.stderr,
            ));
        }
        let hash_of = |path: &str| -> Option<String> {
            out.stdout.lines().find_map(|line| {
                let (hex, rest) = line.split_once(char::is_whitespace)?;
                (rest.trim_start().trim_start_matches('*') == path
                    && hex.len() == 64
                    && hex.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| hex.to_ascii_lowercase())
            })
        };
        for entry in self.entries {
            match entry.kind().map_err(|why| fail(why, "", ""))? {
                PrefetchKind::Crates => {}
                PrefetchKind::Image => {
                    let want = pinned_digest(&entry.image).unwrap_or_default();
                    let got = hash_of(&entry.manifest);
                    if got.as_deref() != Some(want.as_str()) || want.is_empty() {
                        return Err(fail(
                            format!(
                                "prefetch cannot verify image {}: manifest {} hashes to {}, not \
                                 the pinned digest",
                                entry.image,
                                entry.manifest,
                                got.map(|g| format!("sha256:{g}"))
                                    .unwrap_or_else(|| "nothing (missing)".into())
                            ),
                            &out.stdout,
                            &out.stderr,
                        ));
                    }
                    record.images.push(FetchedImage {
                        reference: entry.image.clone(),
                        digest: format!("sha256:{want}"),
                    });
                }
                PrefetchKind::Toolchain => {
                    let want = entry.sha256.to_ascii_lowercase();
                    let got = hash_of(&entry.toolchain);
                    if got.as_deref() != Some(want.as_str()) {
                        return Err(fail(
                            format!(
                                "prefetch cannot verify toolchain {}: hashes to {}, not the \
                                 declared sha256 {want}",
                                entry.toolchain,
                                got.unwrap_or_else(|| "nothing (missing)".into())
                            ),
                            &out.stdout,
                            &out.stderr,
                        ));
                    }
                    record.toolchains.push(FetchedToolchain {
                        path: entry.toolchain.clone(),
                        sha256: want,
                    });
                }
            }
        }
        Ok(record)
    }
}

#[cfg(test)]
#[path = "prefetch_tests.rs"]
mod tests;

/// Make `reference` present locally, pulling it by digest when it is not.
/// A tag is refused: an image is only ever pulled by digest. Used by the
/// prefetch tests, which must run (never skip) wherever docker is.
pub fn ensure_pinned_image(reference: &str) -> Result<(), String> {
    if !forge_core::ci_backend::is_digest_pinned(reference) {
        return Err(format!(
            "refusing to pull '{reference}': not pinned by digest"
        ));
    }
    let present = std::process::Command::new("docker")
        .args(["image", "inspect", reference])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if present {
        return Ok(());
    }
    let pulled = std::process::Command::new("docker")
        .args(["pull", "-q", reference])
        .output()
        .map_err(|e| format!("docker pull {reference}: {e}"))?;
    if pulled.status.success() {
        Ok(())
    } else {
        Err(format!(
            "docker pull {reference} failed: {}",
            String::from_utf8_lossy(&pulled.stderr).trim()
        ))
    }
}
