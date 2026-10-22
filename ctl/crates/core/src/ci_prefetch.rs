//! `ci.prefetch`: the networked phase before a network-less CI job
//! (`flowd-ci-prefetch-step`, `docs/technical/ci-prefetch.md`).
//!
//! This module owns the config shape, its load-time rules and the record a
//! run writes. Running the phases is `forge_ci::prefetch`.

use serde::{Deserialize, Serialize};

/// One `ci.prefetch` entry: a command, the caches it writes, and exactly one
/// verified kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchEntry {
    pub run: String,
    /// `ci.cache` names this command writes. Read-only in the job.
    #[serde(default)]
    pub cache: Vec<String>,
    /// crates: the lockfile, relative to the workspace.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub crates: String,
    /// image: `name@sha256:<hex>`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
    /// image: the container path of the manifest the command leaves.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub manifest: String,
    /// toolchain: the container path of the fetched file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub toolchain: String,
    /// toolchain: its expected sha256, 64 hex.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
}

/// What an entry verifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefetchKind {
    Crates,
    Image,
    Toolchain,
}

impl PrefetchEntry {
    /// The one kind this entry declares, or why it declares none or several.
    pub fn kind(&self) -> Result<PrefetchKind, String> {
        let declared: Vec<PrefetchKind> = [
            (!self.crates.is_empty()).then_some(PrefetchKind::Crates),
            (!self.image.is_empty()).then_some(PrefetchKind::Image),
            (!self.toolchain.is_empty()).then_some(PrefetchKind::Toolchain),
        ]
        .into_iter()
        .flatten()
        .collect();
        match declared.as_slice() {
            [one] => Ok(*one),
            _ => Err(format!(
                "ci.prefetch entry '{}' must declare exactly one of crates, image or toolchain",
                self.run
            )),
        }
    }
}

/// The fetched set, as recorded on the run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchRecord {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub crates: Vec<FetchedCrates>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<FetchedImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toolchains: Vec<FetchedToolchain>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedCrates {
    pub lockfile: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedImage {
    pub reference: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedToolchain {
    pub path: String,
    pub sha256: String,
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// The hex digest an image reference pins, lower-cased.
pub fn pinned_digest(reference: &str) -> Option<String> {
    crate::ci_backend::is_digest_pinned(reference)
        .then(|| {
            reference
                .rsplit_once("@sha256:")
                .map(|(_, hex)| hex.to_ascii_lowercase())
        })
        .flatten()
}

fn under_cache(path: &str, cache: &[&crate::cache::CacheMount]) -> bool {
    cache.iter().flat_map(|m| m.paths.iter()).any(|root| {
        let root = root.trim_end_matches('/');
        path.strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    })
}

/// Load-time rules for `ci.prefetch` (`docs/technical/ci-prefetch.md`).
pub fn validate(ci: &crate::config::CiSection) -> Result<(), String> {
    if ci.prefetch.is_empty() {
        return Ok(());
    }
    if !crate::ci_backend::is_declared(&ci.sandbox, &ci.require) {
        return Err(
            "ci.prefetch needs a declared CI backend: add ci.sandbox: [docker] \
             (docs/technical/ci-prefetch.md)."
                .to_string(),
        );
    }
    if ci.capabilities.iter().any(|c| c == "network") {
        return Err(
            "ci.capabilities may not grant network while ci.prefetch is set: the prefetch \
             phase is the only networked phase, and the job runs with --network=none."
                .to_string(),
        );
    }
    for entry in &ci.prefetch {
        if entry.run.trim().is_empty() {
            return Err("a ci.prefetch entry has no run command".to_string());
        }
        if entry.cache.is_empty() {
            return Err(format!(
                "ci.prefetch entry '{}' names no cache: list the ci.cache names it writes",
                entry.run
            ));
        }
        let mut named = Vec::new();
        for name in &entry.cache {
            let mount = ci.cache.iter().find(|m| &m.name == name).ok_or_else(|| {
                format!(
                    "ci.prefetch entry '{}' names cache '{name}', which ci.cache does not declare",
                    entry.run
                )
            })?;
            if mount.ephemeral {
                return Err(format!(
                    "ci.prefetch entry '{}' names cache '{name}', which is ephemeral: the job \
                     would never see what the prefetch wrote",
                    entry.run
                ));
            }
            named.push(mount);
        }
        match entry.kind()? {
            PrefetchKind::Crates => {
                if !entry.run.split_whitespace().any(|w| w == "--locked") {
                    return Err(format!(
                        "ci.prefetch crates entry '{}' must pass --locked, so cargo fetches \
                         only what {} pins",
                        entry.run, entry.crates
                    ));
                }
            }
            PrefetchKind::Image => {
                if pinned_digest(&entry.image).is_none() {
                    return Err(format!(
                        "ci.prefetch image '{}' is not pinned by digest (name@sha256:<64 hex>): \
                         an image is only ever pulled by digest",
                        entry.image
                    ));
                }
                if !under_cache(&entry.manifest, &named) {
                    return Err(format!(
                        "ci.prefetch image '{}' needs a manifest path under one of its caches, \
                         got '{}'",
                        entry.image, entry.manifest
                    ));
                }
            }
            PrefetchKind::Toolchain => {
                if !is_sha256_hex(&entry.sha256) {
                    return Err(format!(
                        "ci.prefetch toolchain '{}' needs sha256: <64 hex>",
                        entry.toolchain
                    ));
                }
                if !under_cache(&entry.toolchain, &named) {
                    return Err(format!(
                        "ci.prefetch toolchain '{}' is not under one of its caches",
                        entry.toolchain
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "ci_prefetch_tests.rs"]
mod tests;
