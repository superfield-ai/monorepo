//! Which repository may serve which digest. A digest is reachable only from
//! a pin: the pinned manifest, an index's child manifests the store holds,
//! and the blobs those manifests name. Asked for under any other repository
//! it does not exist, so a pin for `library/postgres` cannot be used to
//! fetch bytes under a name the node owner never pinned.

use crate::digest::Digest;
use crate::manifest::Manifest;
use crate::store::Store;
use std::collections::{BTreeMap, BTreeSet};

/// `<repository>@sha256:<hex>`, the repository being the upstream path
/// (`library/postgres`, `greenmail/standalone`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pin {
    pub repository: String,
    pub digest: Digest,
}

impl Pin {
    /// Parse `repo@sha256:<hex>`. A reference without a digest (a tag) is
    /// refused by name: this registry serves nothing by tag.
    pub fn parse(s: &str) -> Result<Pin, String> {
        let (repo, digest) = s.rsplit_once('@').ok_or_else(|| {
            format!("{s} is not pinned by digest (expected <repository>@sha256:<hex>)")
        })?;
        let digest =
            Digest::parse(digest).ok_or_else(|| format!("{s}: {digest} is not a sha256 digest"))?;
        if repo.is_empty() || repo.contains(':') {
            return Err(format!(
                "{s}: the repository part must be a path with no tag or host port"
            ));
        }
        Ok(Pin {
            repository: repo.to_string(),
            digest,
        })
    }
}

use serde::{Deserialize, Serialize};

/// What a client asks for: a manifest or a blob. The HTTP path and the local
/// descriptor path both name it, so both run [`Access::reachable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Manifest,
    Blob,
}

#[derive(Debug, Default, Clone)]
pub struct Reachable {
    /// Manifest digest -> its media type.
    pub manifests: BTreeMap<Digest, String>,
    pub blobs: BTreeSet<Digest>,
}

/// Every repository's reachable digests, computed once from the store.
#[derive(Debug, Default, Clone)]
pub struct Access {
    repos: BTreeMap<String, Reachable>,
}

impl Access {
    /// Walk each pin through the store. A manifest the store does not hold,
    /// or that does not verify, contributes nothing: it is simply not
    /// reachable, and a client asking for it gets `404`.
    pub fn compute(store: &Store, pins: &[Pin]) -> Access {
        let mut repos: BTreeMap<String, Reachable> = BTreeMap::new();
        for pin in pins {
            let reach = repos.entry(pin.repository.clone()).or_default();
            let mut queue = vec![pin.digest.clone()];
            while let Some(d) = queue.pop() {
                if reach.manifests.contains_key(&d) {
                    continue;
                }
                let Ok(bytes) = store.read_verified(&d) else {
                    continue;
                };
                let Ok(m) = Manifest::parse(&bytes) else {
                    continue;
                };
                reach.manifests.insert(d, m.media_type().to_string());
                match m {
                    Manifest::Index { children, .. } => {
                        queue.extend(children.into_iter().map(|c| c.digest))
                    }
                    Manifest::Image { blobs, .. } => reach.blobs.extend(blobs),
                }
            }
        }
        Access { repos }
    }

    /// The one reachability decision. `Some(media type)` when `digest` is
    /// reachable as `kind` under `repository`, else `None`. The HTTP server
    /// and the local descriptor API both call this, so they cannot disagree.
    pub fn reachable(&self, kind: Kind, repository: &str, digest: &Digest) -> Option<String> {
        match kind {
            Kind::Manifest => self.manifest(repository, digest).map(str::to_string),
            Kind::Blob => self
                .blob(repository, digest)
                .then(|| "application/octet-stream".to_string()),
        }
    }

    /// The media type of manifest `digest` under `repository`, if reachable.
    pub fn manifest(&self, repository: &str, digest: &Digest) -> Option<&str> {
        self.repos
            .get(repository)?
            .manifests
            .get(digest)
            .map(String::as_str)
    }

    /// Whether blob `digest` is reachable under `repository`. A manifest is a
    /// blob too, as the distribution spec allows fetching one either way.
    pub fn blob(&self, repository: &str, digest: &Digest) -> bool {
        self.repos
            .get(repository)
            .is_some_and(|r| r.blobs.contains(digest) || r.manifests.contains_key(digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::fixtures;

    #[test]
    fn a_tag_is_not_a_pin() {
        assert!(Pin::parse("library/postgres:16").is_err());
        assert!(Pin::parse(&format!("library/postgres:16@sha256:{}", "a".repeat(64))).is_err());
        let p = Pin::parse(&format!("library/postgres@sha256:{}", "a".repeat(64))).unwrap();
        assert_eq!(p.repository, "library/postgres");
    }

    #[test]
    fn a_digest_is_reachable_only_under_the_repository_that_pinned_it() {
        let root = std::env::temp_dir().join(format!("forge-oci-access-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        let (config, layer) = (b"config".to_vec(), b"layer".to_vec());
        let (cd, ld) = (Digest::of(&config), Digest::of(&layer));
        store.put_verified(&cd, &config).unwrap();
        store.put_verified(&ld, &layer).unwrap();
        let image = fixtures::image(&cd, &[&ld]);
        let id = Digest::of(&image);
        store.put_verified(&id, &image).unwrap();
        let absent = Digest::of(b"arm64 child the node never fetched");
        let index = fixtures::index(&[(&id, "linux", "amd64"), (&absent, "linux", "arm64")]);
        let xd = Digest::of(&index);
        store.put_verified(&xd, &index).unwrap();

        let access = Access::compute(
            &store,
            &[Pin {
                repository: "library/postgres".into(),
                digest: xd.clone(),
            }],
        );
        assert!(access.manifest("library/postgres", &xd).is_some());
        assert!(access.manifest("library/postgres", &id).is_some());
        assert!(access.blob("library/postgres", &ld));
        assert!(access.manifest("library/postgres", &absent).is_none());
        assert!(access.manifest("library/other", &xd).is_none());
        assert!(!access.blob("library/other", &ld));
        let _ = std::fs::remove_dir_all(&root);
    }
}
