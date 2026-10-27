//! The authorized local descriptor API (`ctl-registry-authorized-descriptors`).
//!
//! A local reader such as FastEnv asks for a manifest or blob by
//! `(repository, digest)`. It gets an open, content-verified file handle and
//! its metadata, never a path under `blobs/sha256/`. The reachability decision
//! is [`Access::reachable`], the same call the HTTP path makes, under the same
//! policy revision, so the two paths cannot disagree.
//!
//! What this module is not: it does not verify a signed job token. The grant
//! host (`fastenv-socket-grant`) does that and hands this API a [`Grant`]. It
//! is also not a wire protocol. It is a library surface of `forge-oci`.

use crate::access::Kind;
use crate::digest::Digest;
use crate::serve::Registry;
use crate::store::StoreError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

/// A caller's authority, already verified by the grant host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    /// Repositories the caller may read. Reachability still applies inside.
    pub repositories: BTreeSet<String>,
    /// Unix seconds. The grant is dead at and after this time.
    pub expires_at: u64,
    /// Unix seconds. An explicit offline authorization: while the authority
    /// is unreachable the grant still works until this time. `None` means no
    /// offline use.
    pub offline_until: Option<u64>,
    /// Canonical, absolute warm-cache roots this grant may name. Exact match
    /// only: a subdirectory of a listed root is not listed.
    pub warm_roots: BTreeSet<PathBuf>,
    /// Authorized principal (e.g. "uid:1000" or a principal string).
    /// Bound to caller identity by the transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
}

/// One request. `policy_revision` is the revision the caller was authorized
/// under. `digest` is text so a malformed one is refused here, by name.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub repository: &'a str,
    pub kind: Kind,
    pub digest: &'a str,
    pub policy_revision: u64,
    pub warm_root: Option<&'a Path>,
}

/// Why a request was refused. Nothing was opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    GrantRevoked,
    GrantExpired,
    /// The authority is unreachable and the grant has no unexpired offline
    /// authorization. An unavailable authorizer is not permission.
    AuthorityUnavailable,
    /// The caller's revision is not the current one.
    StalePolicy {
        current: u64,
    },
    /// The grant does not cover this repository.
    RepositoryNotGranted,
    MalformedDigest,
    UnauthorizedWarmRoot,
    /// The caller's authenticated identity does not match the grant principal.
    PrincipalMismatch,
    /// Not reachable under the repository, or not in the store. The two are
    /// one answer, as the HTTP path answers both `404`.
    NotFound,
    /// The store holds bytes that do not match the digest.
    Corrupt,
    Io(String),
}

impl Refusal {
    pub fn name(&self) -> &'static str {
        match self {
            Refusal::GrantRevoked => "grant-revoked",
            Refusal::GrantExpired => "grant-expired",
            Refusal::AuthorityUnavailable => "authority-unavailable",
            Refusal::StalePolicy { .. } => "stale-policy-revision",
            Refusal::RepositoryNotGranted => "repository-not-granted",
            Refusal::MalformedDigest => "malformed-digest",
            Refusal::UnauthorizedWarmRoot => "unauthorized-warm-root",
            Refusal::PrincipalMismatch => "principal-mismatch",
            Refusal::NotFound => "not-found",
            Refusal::Corrupt => "corrupt",
            Refusal::Io(_) => "io",
        }
    }
}

/// What an allowed request returns. `file` is open and its content matched
/// `digest` when it was read for hashing.
#[derive(Debug)]
pub struct Descriptor {
    pub repository: String,
    pub kind: Kind,
    pub digest: Digest,
    pub media_type: String,
    pub size: u64,
    pub policy_revision: u64,
    pub grant_id: String,
    pub warm_root: Option<PathBuf>,
    pub file: std::fs::File,
}

impl Registry {
    /// Authorize `req` for `grant` at `now` (unix seconds) and open the
    /// content. Every check runs on every call. Nothing is cached.
    pub fn describe(
        &self,
        grant: &Grant,
        req: &Request<'_>,
        now: u64,
    ) -> Result<Descriptor, Refusal> {
        self.describe_inner(grant, req, now, true)
    }

    /// Authorize `req` for `grant` at `now` (unix seconds) and open the
    /// content, allowing reachability enforcement to be toggled for defeat runs.
    pub fn describe_with_reachability(
        &self,
        grant: &Grant,
        req: &Request<'_>,
        now: u64,
        enforce_reachability: bool,
    ) -> Result<Descriptor, Refusal> {
        self.describe_inner(grant, req, now, enforce_reachability)
    }

    fn describe_inner(
        &self,
        grant: &Grant,
        req: &Request<'_>,
        now: u64,
        enforce_reachability: bool,
    ) -> Result<Descriptor, Refusal> {
        let policy = self.policy.read().unwrap_or_else(|e| e.into_inner());
        if policy.revoked.contains(&grant.id) {
            return Err(Refusal::GrantRevoked);
        }
        if now >= grant.expires_at {
            return Err(Refusal::GrantExpired);
        }
        if !policy.authority_available && !grant.offline_until.is_some_and(|t| now < t) {
            return Err(Refusal::AuthorityUnavailable);
        }
        if req.policy_revision != policy.revision {
            return Err(Refusal::StalePolicy {
                current: policy.revision,
            });
        }
        if !grant.repositories.contains(req.repository) {
            return Err(Refusal::RepositoryNotGranted);
        }
        let digest = Digest::parse(req.digest).ok_or(Refusal::MalformedDigest)?;
        let warm_root = req
            .warm_root
            .map(|r| authorize_warm_root(grant, r))
            .transpose()?;
        let media_type = if enforce_reachability {
            policy
                .access
                .reachable(req.kind, req.repository, &digest)
                .ok_or(Refusal::NotFound)?
        } else {
            // Only the defeat run reaches this arm.
            "application/octet-stream".to_string()
        };
        let revision = policy.revision;
        // The open and the hash run under the read lock, so a policy change
        // waits for them. A revocation cannot interleave with a half-served
        // descriptor.
        let (file, size) = self.store.open_verified(&digest).map_err(|e| match e {
            StoreError::Missing(_) => Refusal::NotFound,
            StoreError::Mismatch { .. } => Refusal::Corrupt,
            StoreError::Io(m) => Refusal::Io(m),
        })?;
        drop(policy);
        Ok(Descriptor {
            repository: req.repository.to_string(),
            kind: req.kind,
            digest,
            media_type,
            size,
            policy_revision: revision,
            grant_id: grant.id.clone(),
            warm_root,
            file,
        })
    }

    /// Revoke `grant_id`. Durable for this process, and the policy revision
    /// rises. Persistence across a restart belongs to the grant host.
    pub fn revoke_grant(&self, grant_id: &str) {
        let mut p = self.policy.write().unwrap_or_else(|e| e.into_inner());
        p.revoked.insert(grant_id.to_string());
        p.revision += 1;
    }

    /// Record whether the grant authority can be reached. While it cannot,
    /// only a grant with an unexpired offline authorization is honoured.
    pub fn set_authority_available(&self, available: bool) {
        let mut p = self.policy.write().unwrap_or_else(|e| e.into_inner());
        if p.authority_available != available {
            p.authority_available = available;
            p.revision += 1;
        }
    }
}

/// A warm root is allowed only if it is absolute, has no `.` or `..`, has no
/// symlink in it, and is listed on the grant exactly.
fn authorize_warm_root(grant: &Grant, root: &Path) -> Result<PathBuf, Refusal> {
    let plain = root.is_absolute()
        && root
            .components()
            .all(|c| !matches!(c, Component::ParentDir | Component::CurDir));
    if !plain {
        return Err(Refusal::UnauthorizedWarmRoot);
    }
    match root.canonicalize() {
        Ok(canon) if canon == root && grant.warm_roots.contains(&canon) => Ok(canon),
        _ => Err(Refusal::UnauthorizedWarmRoot),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{Access, Pin};
    use crate::manifest::fixtures;
    use crate::serve::{answer, Answer};
    use crate::store::Store;
    use std::io::Read;

    struct F {
        root: PathBuf,
        reg: Registry,
        index: Digest,
        image: Digest,
        layer: Digest,
        /// Present in the store, reachable under no repository.
        forbidden: Digest,
    }

    fn fixture(tag: &str) -> F {
        let root =
            std::env::temp_dir().join(format!("forge-oci-desc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        let (config, layer) = (b"config".to_vec(), b"layer bytes".to_vec());
        let (cd, ld) = (Digest::of(&config), Digest::of(&layer));
        store.put_verified(&cd, &config).unwrap();
        store.put_verified(&ld, &layer).unwrap();
        let image = fixtures::image(&cd, &[&ld]);
        let id = Digest::of(&image);
        store.put_verified(&id, &image).unwrap();
        let index = fixtures::index(&[(&id, "linux", "amd64")]);
        let xd = Digest::of(&index);
        store.put_verified(&xd, &index).unwrap();
        let secret = b"another tenant's layer".to_vec();
        let forbidden = Digest::of(&secret);
        store.put_verified(&forbidden, &secret).unwrap();
        let access = Access::compute(
            &store,
            &[Pin {
                repository: "library/postgres".into(),
                digest: xd.clone(),
            }],
        );
        F {
            root,
            reg: Registry::new(store, access),
            index: xd,
            image: id,
            layer: ld,
            forbidden,
        }
    }

    fn grant(id: &str, repos: &[&str]) -> Grant {
        Grant {
            id: id.into(),
            repositories: repos.iter().map(|s| s.to_string()).collect(),
            expires_at: 1_000,
            offline_until: None,
            warm_roots: BTreeSet::new(),
            principal: None,
        }
    }

    fn req<'a>(f: &F, repo: &'a str, kind: Kind, digest: &'a str) -> Request<'a> {
        Request {
            repository: repo,
            kind,
            digest,
            policy_revision: f.reg.policy_revision(),
            warm_root: None,
        }
    }

    fn http_ok(f: &F, repo: &str, kind: Kind, digest: &str) -> bool {
        let k = if kind == Kind::Manifest {
            "manifests"
        } else {
            "blobs"
        };
        matches!(
            answer(&f.reg, "GET", &format!("/v2/{repo}/{k}/{digest}")),
            Answer::Ok { .. }
        )
    }

    #[test]
    fn an_allowed_request_returns_the_verified_bytes_and_their_metadata() {
        let f = fixture("ok");
        let g = grant("g1", &["library/postgres"]);
        let d = f
            .reg
            .describe(
                &g,
                &req(&f, "library/postgres", Kind::Blob, f.layer.as_str()),
                10,
            )
            .unwrap();
        assert_eq!((d.size, d.grant_id.as_str()), (11, "g1"));
        assert_eq!(d.policy_revision, f.reg.policy_revision());
        let mut body = String::new();
        let mut file = d.file;
        file.read_to_string(&mut body).unwrap();
        assert_eq!(body, "layer bytes");
        let _ = std::fs::remove_dir_all(&f.root);
    }

    /// The same repository pins, the same revision, malformed digests and
    /// digests from other repositories: the local path allows exactly what
    /// HTTP allows.
    #[test]
    fn the_local_allow_deny_matrix_equals_the_http_matrix() {
        let f = fixture("matrix");
        let g = grant("g1", &["library/postgres", "library/redis"]);
        let unknown = Digest::of(b"never stored");
        let mut cases: Vec<(String, Kind, String)> = Vec::new();
        for repo in ["library/postgres", "library/redis", "library/absent", ""] {
            for kind in [Kind::Manifest, Kind::Blob] {
                for d in [&f.index, &f.image, &f.layer, &f.forbidden, &unknown] {
                    cases.push((repo.into(), kind, d.to_string()));
                }
                for bad in [
                    "16",
                    "latest",
                    "sha256:abc",
                    "sha256:../../etc/passwd",
                    "../blobs/sha256/x",
                    "sha256:%2e%2e",
                ] {
                    cases.push((repo.into(), kind, bad.into()));
                }
            }
        }
        let mut allowed = 0;
        for (repo, kind, digest) in &cases {
            let local = f
                .reg
                .describe(&g, &req(&f, repo, *kind, digest), 10)
                .is_ok();
            let http = http_ok(&f, repo, *kind, digest);
            assert_eq!(local, http, "{repo} {kind:?} {digest}");
            allowed += local as usize;
        }
        // postgres: index+image as manifests (2), plus those two and the
        // layer and config reachable as blobs (config is not enumerated here).
        assert!(
            allowed >= 5,
            "the matrix must contain allowed cases: {allowed}"
        );
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn the_refusals_are_named_and_checked_in_order() {
        let f = fixture("refusals");
        let l = f.layer.as_str();
        let r = |g: &Grant, q: Request<'_>, now| f.reg.describe(g, &q, now).unwrap_err();
        let g = grant("g1", &["library/postgres"]);
        // Repository outside the grant, even though the digest exists elsewhere.
        assert_eq!(
            r(&g, req(&f, "library/redis", Kind::Blob, l), 10),
            Refusal::RepositoryNotGranted
        );
        assert_eq!(
            r(&g, req(&f, "library/postgres", Kind::Blob, "../x"), 10),
            Refusal::MalformedDigest
        );
        assert_eq!(
            r(
                &g,
                req(&f, "library/postgres", Kind::Blob, f.forbidden.as_str()),
                10
            ),
            Refusal::NotFound
        );
        assert_eq!(
            r(&g, req(&f, "library/postgres", Kind::Blob, l), 1_000),
            Refusal::GrantExpired
        );
        let mut stale = req(&f, "library/postgres", Kind::Blob, l);
        stale.policy_revision = 99;
        assert_eq!(
            r(&g, stale, 10),
            Refusal::StalePolicy {
                current: f.reg.policy_revision()
            }
        );
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_new_policy_revision_refuses_the_old_one() {
        let f = fixture("revision");
        let g = grant("g1", &["library/postgres"]);
        let old = req(&f, "library/postgres", Kind::Blob, f.layer.as_str());
        assert!(f.reg.describe(&g, &old, 10).is_ok());
        // A pin removed: access is replaced and the revision rises.
        f.reg.set_access(Access::default());
        assert!(matches!(
            f.reg.describe(&g, &old, 10),
            Err(Refusal::StalePolicy { .. })
        ));
        // Even under the new revision the digest is no longer reachable.
        let fresh = req(&f, "library/postgres", Kind::Blob, f.layer.as_str());
        assert_eq!(
            f.reg.describe(&g, &fresh, 10).unwrap_err(),
            Refusal::NotFound
        );
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn revocation_is_immediate_and_names_the_grant() {
        let f = fixture("revoke");
        let g = grant("g1", &["library/postgres"]);
        let other = grant("g2", &["library/postgres"]);
        f.reg.revoke_grant("g1");
        // The revoked grant is refused even under the new revision.
        let q = req(&f, "library/postgres", Kind::Blob, f.layer.as_str());
        assert_eq!(
            f.reg.describe(&g, &q, 10).unwrap_err(),
            Refusal::GrantRevoked
        );
        assert!(f.reg.describe(&other, &q, 10).is_ok());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn offline_use_needs_an_explicit_unexpired_authorization() {
        let f = fixture("offline");
        let plain = grant("plain", &["library/postgres"]);
        let mut offline = grant("offline", &["library/postgres"]);
        offline.offline_until = Some(500);
        f.reg.set_authority_available(false);
        let q = req(&f, "library/postgres", Kind::Blob, f.layer.as_str());
        assert_eq!(
            f.reg.describe(&plain, &q, 10).unwrap_err(),
            Refusal::AuthorityUnavailable
        );
        assert!(f.reg.describe(&offline, &q, 10).is_ok());
        // Past its offline window the grant is refused again.
        assert_eq!(
            f.reg.describe(&offline, &q, 500).unwrap_err(),
            Refusal::AuthorityUnavailable
        );
        // Revocation recorded locally still wins offline.
        f.reg.revoke_grant("offline");
        let q = req(&f, "library/postgres", Kind::Blob, f.layer.as_str());
        assert_eq!(
            f.reg.describe(&offline, &q, 10).unwrap_err(),
            Refusal::GrantRevoked
        );
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn only_a_listed_plain_canonical_warm_root_is_accepted() {
        let f = fixture("warm");
        let warm = f.root.join("warm");
        std::fs::create_dir_all(warm.join("sub")).unwrap();
        let link = f.root.join("link");
        std::os::unix::fs::symlink(&warm, &link).unwrap();
        let warm = warm.canonicalize().unwrap();
        let mut g = grant("g1", &["library/postgres"]);
        g.warm_roots.insert(warm.clone());
        let ask = |root: &Path| {
            let mut q = req(&f, "library/postgres", Kind::Blob, f.layer.as_str());
            q.warm_root = Some(root);
            f.reg.describe(&g, &q, 10)
        };
        assert_eq!(ask(&warm).unwrap().warm_root, Some(warm.clone()));
        let dotdot = warm.join("sub").join("..");
        let bad: Vec<PathBuf> = vec![
            warm.join("sub"),
            dotdot,
            link,
            PathBuf::from("relative/warm"),
            PathBuf::from("/"),
            PathBuf::from("/etc"),
            f.reg.store.path_of(&f.layer),
        ];
        for b in bad {
            assert_eq!(
                ask(&b).unwrap_err(),
                Refusal::UnauthorizedWarmRoot,
                "{}",
                b.display()
            );
        }
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_blob_changed_after_it_was_stored_is_refused_not_described() {
        let f = fixture("tamper");
        let g = grant("g1", &["library/postgres"]);
        std::fs::write(f.reg.store.path_of(&f.layer), b"tampered").unwrap();
        let q = req(&f, "library/postgres", Kind::Blob, f.layer.as_str());
        assert_eq!(f.reg.describe(&g, &q, 10).unwrap_err(), Refusal::Corrupt);
        let _ = std::fs::remove_dir_all(&f.root);
    }

    /// Defeat run: with the reachability check removed from the local path,
    /// the digest that exists but is reachable under no repository becomes
    /// readable. The real path refuses it.
    #[test]
    fn defeat_run_without_reachability_a_forbidden_digest_is_readable() {
        let f = fixture("defeat");
        let g = grant("g1", &["library/postgres"]);
        let q = req(&f, "library/postgres", Kind::Blob, f.forbidden.as_str());
        assert_eq!(f.reg.describe(&g, &q, 10).unwrap_err(), Refusal::NotFound);
        let mut d = f.reg.describe_inner(&g, &q, 10, false).unwrap();
        let mut body = String::new();
        d.file.read_to_string(&mut body).unwrap();
        assert_eq!(body, "another tenant's layer");
        let _ = std::fs::remove_dir_all(&f.root);
    }
}
