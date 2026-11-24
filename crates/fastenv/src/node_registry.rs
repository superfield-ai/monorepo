// node_registry.rs — the node registry as a source of the layer cache.
//
// Canonical docs: crates/fastenv/docs/service-seam.md ("The node registry
// pull, as implemented") and ctl/docs/technical/ci-node-oci-registry.md.
//
// What this module is. `layer_cache::DescriptorSource` over the OCI
// distribution protocol of a registry on this host's loopback, plain HTTP: the
// registry a native `melt deploy` pushes each `layout` to. It pulls by digest
// only. A manifest is hashed here before it is read, and every layer is hashed
// by the cache while it is expanded, so nothing the registry says is trusted.
//
// Authority is the same verified grant the descriptor transport uses: the
// operator's repository enrollment and the token's image digests, checked on
// every call, a warm cache hit included. The registry itself asks for no
// credential. A repository on any other host is refused, so nothing is ever
// pulled from upstream.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use oci_spec::image::{ImageIndex, ImageManifest};
use sha2::{Digest as _, Sha256};

use crate::layer_cache::{Described, DescriptorSource, ImageLayer, SourceRefusal, SourceRequest};
use crate::registry_source::RegistryGrant;

/// Registries cap manifests at 4 MiB. Anything larger is refused unparsed.
const MANIFEST_LIMIT: u64 = 4 << 20;

const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
application/vnd.oci.image.manifest.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, \
application/vnd.docker.distribution.manifest.v2+json";

/// A node registry at `http://<loopback>[:port]`.
#[derive(Debug, Clone)]
pub struct NodeRegistry {
    /// `host[:port]`, exactly as an image repository names it.
    host: String,
}

/// The longest wait for a loopback connect.
const CONNECT_LIMIT: Duration = Duration::from_secs(5);
/// The longest wait for one read of a question that belongs to no preparation.
const READ_LIMIT: Duration = Duration::from_secs(30);

fn is_loopback(host: &str) -> bool {
    if let Ok(a) = host.parse::<SocketAddr>() {
        return a.ip().is_loopback();
    }
    let name = match host.rsplit_once(':') {
        Some((n, port)) if port.parse::<u16>().is_ok() => n,
        _ => host,
    };
    name == "localhost"
        || name
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A distribution repository path: `/`-separated segments of lowercase
/// letters, digits, `.`, `_` and `-`, none empty and none starting with a
/// separator. Nothing here can climb or add a query to the request URL.
fn is_repository_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 255
        && path.split('/').all(|s| {
            s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && s.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
                })
        })
}

fn hex_of(digest: &str) -> Option<&str> {
    digest.strip_prefix("sha256:").filter(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The GOARCH name of this host, as image platforms spell it.
fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// A refusal the cache reports as `source-error`, with the detail in the log.
fn unusable(what: String) -> SourceRefusal {
    tracing::warn!(reason = %what, "the node registry image cannot be used");
    SourceRefusal::Other(what)
}

enum Top {
    Index(Box<ImageIndex>),
    Manifest(Box<ImageManifest>),
}

fn parse(bytes: &[u8], digest: &str) -> Result<Top, SourceRefusal> {
    let v: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| unusable(format!("{digest} is not JSON: {e}")))?;
    if v.get("manifests").is_some() {
        ImageIndex::from_reader(bytes)
            .map(|i| Top::Index(Box::new(i)))
            .map_err(|e| unusable(format!("index {digest}: {e}")))
    } else {
        ImageManifest::from_reader(bytes)
            .map(|m| Top::Manifest(Box::new(m)))
            .map_err(|e| unusable(format!("manifest {digest}: {e}")))
    }
}

impl NodeRegistry {
    /// The registry at `url`. Anything but plain HTTP on loopback is refused.
    pub fn at(url: &str) -> Result<NodeRegistry, String> {
        let host = url
            .strip_prefix("http://")
            .map(|h| h.strip_suffix('/').unwrap_or(h))
            .filter(|h| !h.is_empty() && !h.contains(['/', '@', '?', '#']) && is_loopback(h))
            .ok_or_else(|| {
                format!("{url:?} must be http://<loopback address or localhost>[:port]")
            })?;
        Ok(NodeRegistry {
            host: host.to_owned(),
        })
    }

    /// `host[:port]`: what every repository pulled here starts with.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The registry's own path for `repository`, when it names this registry.
    fn path_of<'r>(&self, repository: &'r str) -> Result<&'r str, SourceRefusal> {
        repository
            .strip_prefix(self.host.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .filter(|p| is_repository_path(p))
            .ok_or(SourceRefusal::NotFound)
    }

    /// The checks made on every call, before the registry is asked.
    fn authorize<'r>(
        &self,
        grant: &RegistryGrant,
        req: &SourceRequest<'r>,
        now: u64,
    ) -> Result<&'r str, SourceRefusal> {
        if now >= grant.expires_at {
            return Err(SourceRefusal::GrantExpired);
        }
        if hex_of(req.digest).is_none() {
            return Err(SourceRefusal::MalformedDigest);
        }
        if !grant.repositories.contains(req.repository) {
            return Err(SourceRefusal::RepositoryNotGranted);
        }
        if !grant.digests.contains(req.digest) {
            return Err(SourceRefusal::NotFound);
        }
        self.path_of(req.repository)
    }

    /// One GET. With a deadline, the whole request, the body included, ends by
    /// then.
    fn get(
        &self,
        path: &str,
        accept: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<ureq::Response, SourceRefusal> {
        let url = format!("http://{}/v2/{path}", self.host);
        let left = match deadline {
            Some(d) => match d.checked_duration_since(Instant::now()) {
                Some(left) if !left.is_zero() => Some(left),
                // The cache reports the time bound.
                _ => return Err(SourceRefusal::AuthorityUnavailable),
            },
            None => None,
        };
        // An agent per request: `ureq` puts the connect timeout ahead of the
        // request's own, so it must be no longer than what is left.
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(left.map_or(CONNECT_LIMIT, |l| l.min(CONNECT_LIMIT)))
            .timeout_read(READ_LIMIT)
            // A redirect could leave loopback.
            .redirects(0)
            .build();
        let mut req = agent.get(&url);
        if let Some(left) = left {
            req = req.timeout(left);
        }
        if let Some(a) = accept {
            req = req.set("Accept", a);
        }
        match req.call() {
            Ok(r) if r.status() == 200 => Ok(r),
            Ok(r) => Err(unusable(format!("GET {url}: status {}", r.status()))),
            Err(ureq::Error::Status(404, _)) => Err(SourceRefusal::NotFound),
            Err(ureq::Error::Status(code, _)) => Err(unusable(format!("GET {url}: status {code}"))),
            Err(e) => {
                tracing::warn!(%url, error = %e, "the node registry is unreachable");
                Err(SourceRefusal::AuthorityUnavailable)
            }
        }
    }

    /// The manifest or index `digest` names, verified against it.
    fn manifest(
        &self,
        path: &str,
        digest: &str,
        deadline: Option<Instant>,
    ) -> Result<Vec<u8>, SourceRefusal> {
        let resp = self.get(
            &format!("{path}/manifests/{digest}"),
            Some(MANIFEST_ACCEPT),
            deadline,
        )?;
        let mut bytes = Vec::new();
        resp.into_reader()
            .take(MANIFEST_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| SourceRefusal::AuthorityUnavailable)?;
        if bytes.len() as u64 > MANIFEST_LIMIT
            || Some(hex::encode(Sha256::digest(&bytes)).as_str()) != hex_of(digest)
        {
            return Err(SourceRefusal::Corrupt);
        }
        Ok(bytes)
    }
}

/// An unnamed in-memory file holding `bytes`: no path and no scratch directory.
fn memory_file(bytes: &[u8]) -> io::Result<File> {
    let fd = rustix::fs::memfd_create("fastenv-manifest", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut f = File::from(fd);
    f.write_all(bytes)?;
    f.seek(SeekFrom::Start(0))?;
    Ok(f)
}

impl DescriptorSource for NodeRegistry {
    type Grant = RegistryGrant;

    /// Authorize, then ask the registry for the image's manifest. A warm cache
    /// asks too, so a manifest the registry no longer holds is not launched.
    fn describe(
        &self,
        grant: &RegistryGrant,
        req: &SourceRequest<'_>,
        now: u64,
    ) -> Result<Described, SourceRefusal> {
        let path = self.authorize(grant, req, now)?;
        let bytes = self.manifest(path, req.digest, req.deadline)?;
        Ok(Described {
            digest: req.digest.to_owned(),
            size: bytes.len() as u64,
            file: memory_file(&bytes).map_err(|e| unusable(format!("memfd: {e}")))?,
        })
    }

    /// The layers of the image, through an index to this host's platform.
    fn layers(
        &self,
        grant: &RegistryGrant,
        req: &SourceRequest<'_>,
        now: u64,
    ) -> Result<Option<Vec<ImageLayer>>, SourceRefusal> {
        let path = self.authorize(grant, req, now)?;
        let mut digest = req.digest.to_owned();
        // An index names a manifest, or one more index.
        for _ in 0..3 {
            match parse(&self.manifest(path, &digest, req.deadline)?, &digest)? {
                Top::Index(index) => {
                    // An index of one manifest with no platform means that
                    // manifest, as some layout writers emit.
                    let only = match index.manifests().as_slice() {
                        [only] if only.platform().is_none() => Some(only),
                        _ => None,
                    };
                    let chosen = index
                        .manifests()
                        .iter()
                        .find(|d| {
                            d.platform().as_ref().is_some_and(|p| {
                                p.os().to_string() == "linux"
                                    && p.architecture().to_string() == host_arch()
                            })
                        })
                        .or(only)
                        .ok_or_else(|| {
                            unusable(format!(
                                "index {digest} has no linux/{} manifest",
                                host_arch()
                            ))
                        })?;
                    digest = chosen.digest().to_string();
                    if hex_of(&digest).is_none() {
                        return Err(SourceRefusal::MalformedDigest);
                    }
                }
                Top::Manifest(m) => {
                    let layers = m
                        .layers()
                        .iter()
                        .map(|d| match d.media_type().to_string().as_str() {
                            "application/vnd.oci.image.layer.v1.tar"
                            | "application/vnd.oci.image.layer.v1.tar+gzip"
                            | "application/vnd.docker.image.rootfs.diff.tar.gzip" => {
                                Ok(ImageLayer {
                                    digest: d.digest().to_string(),
                                    size: d.size(),
                                })
                            }
                            other => Err(unusable(format!(
                                "layer {} has media type {other:?}: only tar and tar+gzip are \
                                 expanded",
                                d.digest()
                            ))),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    return Ok(Some(layers));
                }
            }
        }
        Err(unusable(format!(
            "image {} nests indexes too deeply",
            req.digest
        )))
    }

    /// A layer is authorized through the verified manifest that names it: the
    /// token grants the image's digest, not each layer's.
    fn open_layer(
        &self,
        grant: &RegistryGrant,
        req: &SourceRequest<'_>,
        layer: &ImageLayer,
        now: u64,
    ) -> Result<Box<dyn Read + '_>, SourceRefusal> {
        let path = self.authorize(grant, req, now)?;
        if hex_of(&layer.digest).is_none() {
            return Err(SourceRefusal::MalformedDigest);
        }
        let resp = self.get(
            &format!("{path}/blobs/{}", layer.digest),
            None,
            req.deadline,
        )?;
        Ok(Box::new(resp.into_reader()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_http_on_loopback_is_a_node_registry() {
        for good in [
            "http://127.0.0.1:5005",
            "http://127.0.0.1:5005/",
            "http://localhost:5005",
            "http://[::1]:5005",
            "http://127.0.0.2",
        ] {
            assert!(NodeRegistry::at(good).is_ok(), "{good}");
        }
        for bad in [
            "127.0.0.1:5005",
            "https://127.0.0.1:5005",
            "http://",
            "http://registry.example",
            "http://10.0.0.1:5005",
            "http://127.0.0.1:5005/v2",
            "http://user@127.0.0.1:5005",
            "http://localhost.example:5005",
        ] {
            assert!(NodeRegistry::at(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_a_repository_on_this_registry_has_a_path() {
        let r = NodeRegistry::at("http://127.0.0.1:5005").unwrap();
        assert_eq!(r.path_of("127.0.0.1:5005/acme/app"), Ok("acme/app"));
        for bad in [
            "acme/app",
            "docker.io/library/postgres",
            "127.0.0.1:50055/app",
            "127.0.0.1:5005/",
            "127.0.0.1:5005/../x",
            "127.0.0.1:5005/a//b",
            "127.0.0.1:5005/a?x=1",
            "127.0.0.1:5005/a/%2e%2e",
        ] {
            assert_eq!(r.path_of(bad), Err(SourceRefusal::NotFound), "{bad}");
        }
    }
}
