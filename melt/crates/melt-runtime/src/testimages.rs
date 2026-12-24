//! Every image the tests pin, in one list. A run with no egress takes them from a store filled beforehand:
//! `scripts/ci-image-hand-run.sh seed` fetches each one by digest into the user's melt image store.
//!
//! A new test image is one more entry in [`PINNED`], and its node registry name in `.forgectl.yaml`
//! (`ci.oci_registry.images`). A test below fails when the two name different images.

use std::path::PathBuf;

use crate::{plain, testpg};

/// Each reference names its image by digest. The tag is for people.
pub const PINNED: &[&str] = &[
    testpg::IMAGE,
    testpg::PGVECTOR_IMAGE,
    // What ctl's container tests run (`ctl-import-ci-lane`).
    "registry-1.docker.io/library/alpine:3@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6",
    "registry-1.docker.io/library/docker:27-cli@sha256:851f91d241214e7c6db86513b270d58776379aacc5eb9c4a87e5b47115e3065c",
    "registry-1.docker.io/curlimages/curl:8.17.0@sha256:935d9100e9ba842cdb060de42472c7ca90cfe9a7c96e4dacb55e79e560b3ff40",
];

/// Make sure `reference` is in the user's melt image store, and return that store. The pull is the one every test uses
/// (`testpg::ensure_image` says where it pulls from), so an image the store already holds is not pulled again. It
/// fails by name when the image cannot be had.
pub fn ensure(reference: &str) -> Result<PathBuf, String> {
    plain::pulled_store(reference)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ImageRef;

    static CONFIG: std::sync::LazyLock<&str> = std::sync::LazyLock::new(|| {
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/../../../.forgectl.yaml"
        )
        .leak()
    });

    /// The node registry's name for a reference: the registry host, Docker Hub's `library/` and the digest dropped.
    fn registry_name(reference: &str) -> &str {
        let (name, _digest) = reference.split_once('@').expect("a digest reference");
        let (_host, repository) = name.split_once('/').expect("a registry host");
        repository.strip_prefix("library/").unwrap_or(repository)
    }

    /// The entries of `oci_registry.images`, however the file is indented and quoted, since forgectl may rewrite it.
    /// A layout this cannot read gives no name, so the comparison fails.
    fn listed_names(yaml: &str) -> Vec<&str> {
        let mut lines = yaml
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        if !lines.any(|l| l == "oci_registry:") || lines.next() != Some("images:") {
            return Vec::new();
        }
        lines
            .map_while(|l| l.strip_prefix("- "))
            .map(|name| name.trim_matches(['\'', '"']))
            .collect()
    }

    #[test]
    fn the_pinned_list_and_forgectl_yaml_name_the_same_images() {
        let config =
            std::fs::read_to_string(*CONFIG).unwrap_or_else(|e| panic!("{}: {e}", *CONFIG));
        let mut listed = listed_names(&config);
        let mut pinned: Vec<&str> = PINNED.iter().map(|r| registry_name(r)).collect();
        listed.sort_unstable();
        pinned.sort_unstable();
        assert_eq!(
            pinned, listed,
            "testimages::PINNED (left) and .forgectl.yaml ci.oci_registry.images (right) must name the same images"
        );
    }

    #[test]
    fn the_pinned_list_holds_every_helper_pin() {
        for pin in [testpg::IMAGE, testpg::PGVECTOR_IMAGE] {
            assert!(
                PINNED.contains(&pin),
                "testimages::PINNED lacks the helper pin {pin}"
            );
        }
    }

    #[test]
    fn every_pinned_reference_names_a_registry_and_a_digest() {
        for reference in PINNED {
            let parsed = ImageRef::parse(reference).unwrap_or_else(|e| panic!("{e}"));
            assert!(parsed.registry().is_some(), "{reference} names no registry");
        }
    }

    #[test]
    fn the_names_are_read_from_a_rewritten_config() {
        let rewritten =
            "ci:\n  oci_registry:\n    images:\n    - postgres:16\n    - \"alpine:3\"\n  cache:\n  - name: x\n";
        assert_eq!(listed_names(rewritten), ["postgres:16", "alpine:3"]);
    }
}
