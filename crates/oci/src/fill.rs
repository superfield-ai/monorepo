//! Stocking the store from upstream registries, on the host, which has
//! egress. Each pin is fetched by its digest; an index brings the child
//! manifest for this node's platform, and each manifest brings every blob it
//! names. Every byte is checked against its digest before it enters the
//! store, so an upstream that serves the wrong content stocks nothing.
//!
//! HTTP goes through `curl`, which every node that runs flowd has and which
//! handles TLS, redirects to a CDN and proxies. Anonymous bearer tokens are
//! fetched the way the distribution spec says: a `401` names a token realm,
//! the token is requested for `repository:<repo>:pull`, and the request is
//! repeated with it.

use crate::digest::Digest;
use crate::manifest::{Manifest, ACCEPT_ALL};
use crate::store::Store;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where a pinned image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    /// `https://registry-1.docker.io`, or `http://127.0.0.1:5000` in tests.
    pub base: String,
    /// The upstream repository path, which is also the path it is served at.
    pub repository: String,
    pub digest: Digest,
}

impl Upstream {
    /// `docker.io/library/postgres@sha256:...` (Docker Hub), or
    /// `<host>[:port]/<repo>@sha256:...` (that host over https), or the same
    /// with an explicit `http://`/`https://` scheme.
    pub fn parse(s: &str) -> Result<Upstream, String> {
        let (scheme, rest) = match s.split_once("://") {
            Some((scheme @ ("http" | "https"), rest)) => (scheme, rest),
            Some((other, _)) => return Err(format!("{s}: unsupported scheme {other}")),
            None => ("https", s),
        };
        let (name, digest) = rest
            .rsplit_once('@')
            .ok_or_else(|| format!("{s} is not pinned by digest"))?;
        let digest =
            Digest::parse(digest).ok_or_else(|| format!("{s}: {digest} is not a sha256 digest"))?;
        let (host, repository) = name
            .split_once('/')
            .ok_or_else(|| format!("{s}: expected <host>/<repository>@sha256:<hex>"))?;
        if repository.contains(':') {
            return Err(format!("{s}: a pinned reference carries no tag"));
        }
        let host = if host == "docker.io" {
            "registry-1.docker.io"
        } else {
            host
        };
        Ok(Upstream {
            base: format!("{scheme}://{host}"),
            repository: repository.to_string(),
            digest,
        })
    }
}

/// What one fill did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Filled {
    pub fetched: usize,
    pub already: usize,
}

/// Fetch `pin` and everything it reaches for `platform` (`linux/amd64`)
/// into `store`. Nothing partial is left: a blob is staged, verified and
/// renamed in, or removed.
pub fn fill(store: &Store, pin: &Upstream, platform: &str) -> Result<Filled, String> {
    let staging = store_staging(store)?;
    let mut client = Client {
        base: pin.base.clone(),
        repository: pin.repository.clone(),
        token: None,
    };
    let mut done = Filled::default();
    let mut manifests = vec![pin.digest.clone()];
    while let Some(d) = manifests.pop() {
        let bytes = if store.has(&d) {
            done.already += 1;
            store.read_verified(&d).map_err(|e| e.to_string())?
        } else {
            let staged = staging.join(format!("{}.manifest", d.hex()));
            client.get(&format!("manifests/{d}"), ACCEPT_ALL, &staged)?;
            store
                .adopt_verified(&d, &staged)
                .map_err(|e| format!("{}: {e}", pin.repository))?;
            done.fetched += 1;
            store.read_verified(&d).map_err(|e| e.to_string())?
        };
        match Manifest::parse(&bytes)? {
            Manifest::Index { children, .. } => {
                let mine: Vec<Digest> = children
                    .iter()
                    .filter(|c| c.platform.as_deref() == Some(platform))
                    .map(|c| c.digest.clone())
                    .collect();
                if mine.is_empty() {
                    return Err(format!(
                        "{}@{d}: the index names no {platform} manifest",
                        pin.repository
                    ));
                }
                // docker's containerd image store pulls a platform
                // manifest's attestation with it, and fails the pull on a
                // 404: stock the attestations of the chosen manifests only.
                let attestations = children
                    .iter()
                    .filter(|c| c.attests.as_ref().is_some_and(|a| mine.contains(a)))
                    .map(|c| c.digest.clone())
                    .collect::<Vec<_>>();
                manifests.extend(mine);
                manifests.extend(attestations);
            }
            Manifest::Image { blobs, .. } => {
                for b in blobs {
                    if store.has(&b) {
                        done.already += 1;
                        continue;
                    }
                    let staged = staging.join(format!("{}.blob", b.hex()));
                    client.get(&format!("blobs/{b}"), "*/*", &staged)?;
                    store
                        .adopt_verified(&b, &staged)
                        .map_err(|e| format!("{}: {e}", pin.repository))?;
                    done.fetched += 1;
                }
            }
        }
    }
    Ok(done)
}

/// Whether `store` holds everything [`fill`] would fetch for `digest` on
/// `platform`: each manifest verified, and every blob they name present. A
/// fill still running, or one that failed part way, leaves this `false`, so
/// a caller can refuse a partial image rather than serve one.
pub fn stocked(store: &Store, digest: &Digest, platform: &str) -> bool {
    let mut manifests = vec![digest.clone()];
    while let Some(d) = manifests.pop() {
        let Ok(bytes) = store.read_verified(&d) else {
            return false;
        };
        match Manifest::parse(&bytes) {
            Ok(Manifest::Index { children, .. }) => {
                let mine: Vec<Digest> = children
                    .iter()
                    .filter(|c| c.platform.as_deref() == Some(platform))
                    .map(|c| c.digest.clone())
                    .collect();
                if mine.is_empty() {
                    return false;
                }
                let attestations = children
                    .iter()
                    .filter(|c| c.attests.as_ref().is_some_and(|a| mine.contains(a)))
                    .map(|c| c.digest.clone())
                    .collect::<Vec<_>>();
                manifests.extend(mine);
                manifests.extend(attestations);
            }
            Ok(Manifest::Image { blobs, .. }) => {
                if !blobs.iter().all(|b| store.has(b)) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

fn store_staging(store: &Store) -> Result<PathBuf, String> {
    let dir = store
        .path_of(&Digest::of(b""))
        .parent()
        .unwrap()
        .join(".staging");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

struct Client {
    base: String,
    repository: String,
    token: Option<String>,
}

impl Client {
    /// `GET <base>/v2/<repo>/<path>` into `out`, fetching an anonymous token
    /// once if the registry asks for one.
    fn get(&mut self, path: &str, accept: &str, out: &Path) -> Result<(), String> {
        let url = format!("{}/v2/{}/{path}", self.base, self.repository);
        for _ in 0..2 {
            let headers = out.with_extension("headers");
            let mut cmd = Command::new("curl");
            cmd.args(["-sS", "-L", "--proto", "=https,http", "--max-time", "600"])
                .args(["-H", &format!("Accept: {accept}")])
                .args(["-D"])
                .arg(&headers)
                .args(["-o"])
                .arg(out)
                .args(["-w", "%{http_code}"]);
            if let Some(t) = &self.token {
                cmd.args(["-H", &format!("Authorization: Bearer {t}")]);
            }
            let run = cmd
                .arg(&url)
                .output()
                .map_err(|e| format!("cannot run curl: {e}"))?;
            let code = String::from_utf8_lossy(&run.stdout).trim().to_string();
            let head = std::fs::read_to_string(&headers).unwrap_or_default();
            let _ = std::fs::remove_file(&headers);
            match code.as_str() {
                "200" => return Ok(()),
                "401" if self.token.is_none() => {
                    let _ = std::fs::remove_file(out);
                    self.token = Some(self.token_for(&head)?);
                }
                _ => {
                    let _ = std::fs::remove_file(out);
                    return Err(format!(
                        "GET {url} answered {code}: {}",
                        String::from_utf8_lossy(&run.stderr).trim()
                    ));
                }
            }
        }
        Err(format!("GET {url} still unauthorized with a token"))
    }

    /// Follow `WWW-Authenticate: Bearer realm="...",service="..."`.
    fn token_for(&self, headers: &str) -> Result<String, String> {
        let challenge = headers
            .lines()
            .rev()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("www-authenticate")
                    .then(|| v.trim().to_string())
            })
            .ok_or("the registry answered 401 with no WWW-Authenticate")?;
        let params = challenge
            .strip_prefix("Bearer ")
            .ok_or_else(|| format!("unsupported auth challenge: {challenge}"))?;
        let field = |name: &str| {
            params.split(',').find_map(|kv| {
                let (k, v) = kv.trim().split_once('=')?;
                (k == name).then(|| v.trim_matches('"').to_string())
            })
        };
        let realm = field("realm").ok_or("the auth challenge names no realm")?;
        let mut url = format!("{realm}?scope=repository:{}:pull", self.repository);
        if let Some(service) = field("service") {
            url = format!("{url}&service={service}");
        }
        let run = Command::new("curl")
            .args(["-sS", "-f", "--proto", "=https,http", "--max-time", "60"])
            .arg(&url)
            .output()
            .map_err(|e| format!("cannot run curl: {e}"))?;
        if !run.status.success() {
            return Err(format!(
                "token request to {realm} failed: {}",
                String::from_utf8_lossy(&run.stderr).trim()
            ));
        }
        let v: serde_json::Value = serde_json::from_slice(&run.stdout)
            .map_err(|e| format!("token answer from {realm} is not JSON: {e}"))?;
        v.get("token")
            .or_else(|| v.get("access_token"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("token answer from {realm} has no token"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{Access, Pin};
    use crate::manifest::fixtures;
    use crate::serve::{serve, Registry};
    use std::sync::Arc;

    #[test]
    fn docker_hub_and_explicit_hosts_parse_and_tags_do_not() {
        let d = format!("sha256:{}", "a".repeat(64));
        let hub = Upstream::parse(&format!("docker.io/library/postgres@{d}")).unwrap();
        assert_eq!(hub.base, "https://registry-1.docker.io");
        assert_eq!(hub.repository, "library/postgres");
        let local =
            Upstream::parse(&format!("http://127.0.0.1:5000/greenmail/standalone@{d}")).unwrap();
        assert_eq!(local.base, "http://127.0.0.1:5000");
        assert!(Upstream::parse("docker.io/library/postgres:16").is_err());
        assert!(Upstream::parse(&format!("docker.io/library/postgres:16@{d}")).is_err());
    }

    struct Upstreamed {
        upstream_root: PathBuf,
        base: String,
        index: Digest,
        layer: Digest,
    }

    /// A real registry (this crate's own server) holding a two-platform
    /// index, standing in for Docker Hub without the network.
    fn upstream(tag: &str, layer_bytes: &[u8]) -> Upstreamed {
        let root = std::env::temp_dir().join(format!("forge-oci-up-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root);
        let (config, layer) = (b"config".to_vec(), layer_bytes.to_vec());
        let (cd, ld) = (Digest::of(&config), Digest::of(&layer));
        store.put_verified(&cd, &config).unwrap();
        store.put_verified(&ld, &layer).unwrap();
        let amd = fixtures::image(&cd, &[&ld]);
        let amd_d = Digest::of(&amd);
        store.put_verified(&amd_d, &amd).unwrap();
        let arm = fixtures::image(&cd, &[&Digest::of(b"arm layer, never fetched")]);
        let arm_d = Digest::of(&arm);
        store.put_verified(&arm_d, &arm).unwrap();
        let index = fixtures::index(&[(&amd_d, "linux", "amd64"), (&arm_d, "linux", "arm64")]);
        let xd = Digest::of(&index);
        store.put_verified(&xd, &index).unwrap();
        let access = Access::compute(
            &store,
            &[Pin {
                repository: "library/postgres".into(),
                digest: xd.clone(),
            }],
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || serve(listener, Arc::new(Registry::new(store, access))));
        Upstreamed {
            upstream_root: root,
            base,
            index: xd,
            layer: ld,
        }
    }

    #[test]
    fn a_pinned_index_brings_its_own_platform_and_its_blobs_and_nothing_else() {
        let up = upstream("fill", b"layer bytes");
        let local = std::env::temp_dir().join(format!("forge-oci-fill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        let store = Store::new(&local);
        let pin = Upstream::parse(&format!("{}/library/postgres@{}", up.base, up.index)).unwrap();
        assert!(!stocked(&store, &up.index, "linux/amd64"));
        let first = fill(&store, &pin, "linux/amd64").unwrap();
        assert_eq!(first.fetched, 4, "index, amd64 manifest, config, layer");
        assert!(store.has(&up.layer));
        assert!(!store.has(&Digest::of(b"arm layer, never fetched")));
        assert!(stocked(&store, &up.index, "linux/amd64"));
        assert!(
            !stocked(&store, &up.index, "linux/arm64"),
            "the arm64 layer was never fetched"
        );
        let again = fill(&store, &pin, "linux/amd64").unwrap();
        assert_eq!(again.fetched, 0, "{again:?}");
        // A fill that stopped after the manifests, before the layer.
        std::fs::remove_file(store.path_of(&up.layer)).unwrap();
        assert!(store.has(&up.index));
        assert!(!stocked(&store, &up.index, "linux/amd64"));
        let _ = std::fs::remove_dir_all(&local);
        let _ = std::fs::remove_dir_all(&up.upstream_root);
    }

    /// `oci-fill-attestation-manifests`: docker's containerd store pulls the
    /// attestation of the platform manifest it picks, so the fill stocks that
    /// attestation and its blobs, and no other platform's.
    #[test]
    fn a_platform_manifest_brings_its_own_attestation_and_no_other() {
        let root = std::env::temp_dir().join(format!("forge-oci-up-att-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let up = Store::new(&root);
        let put = |bytes: &[u8]| {
            let d = Digest::of(bytes);
            up.put_verified(&d, bytes).unwrap();
            d
        };
        let config = put(b"config");
        let amd = put(&fixtures::image(&config, &[&put(b"amd layer")]));
        let arm = put(&fixtures::image(&config, &[&put(b"arm layer")]));
        let amd_statement = put(b"amd in-toto statement");
        let amd_att = put(&fixtures::image(&config, &[&amd_statement]));
        let arm_statement = put(b"arm in-toto statement");
        let arm_att = put(&fixtures::image(&config, &[&arm_statement]));
        let index = put(&fixtures::index_with_attestations(&[
            (&amd, "linux", "amd64", &amd_att),
            (&arm, "linux", "arm64", &arm_att),
        ]));
        let access = Access::compute(
            &up,
            &[Pin {
                repository: "library/postgres".into(),
                digest: index.clone(),
            }],
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || serve(listener, Arc::new(Registry::new(up, access))));

        let local = std::env::temp_dir().join(format!("forge-oci-fill-att-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        let store = Store::new(&local);
        let pin = Upstream::parse(&format!("{base}/library/postgres@{index}")).unwrap();
        fill(&store, &pin, "linux/amd64").unwrap();
        assert!(store.has(&amd_att), "the amd64 attestation is stocked");
        assert!(store.has(&amd_statement), "with its blobs");
        assert!(
            !store.has(&arm_att),
            "another platform's attestation is not"
        );
        assert!(!store.has(&arm_statement));
        let _ = std::fs::remove_dir_all(&local);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Defeat run: an upstream serving the wrong bytes for a digest stocks
    /// nothing under that digest.
    #[test]
    fn an_upstream_serving_the_wrong_bytes_stocks_nothing() {
        let up = upstream("liar", b"layer bytes");
        // The upstream's layer file now holds other bytes; its server refuses
        // them with a 500, and a lying server that sent them anyway would
        // still be caught by adopt_verified.
        std::fs::write(
            Store::new(&up.upstream_root).path_of(&up.layer),
            b"other bytes",
        )
        .unwrap();
        let local = std::env::temp_dir().join(format!("forge-oci-liar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        let store = Store::new(&local);
        let pin = Upstream::parse(&format!("{}/library/postgres@{}", up.base, up.index)).unwrap();
        let err = fill(&store, &pin, "linux/amd64").unwrap_err();
        assert!(err.contains(&up.layer.to_string()), "{err}");
        assert!(!store.has(&up.layer));
        let staged = std::fs::read_dir(store_staging(&store).unwrap())
            .unwrap()
            .count();
        assert_eq!(staged, 0, "nothing half-fetched is left behind");
        let _ = std::fs::remove_dir_all(&local);
        let _ = std::fs::remove_dir_all(&up.upstream_root);
    }

    #[test]
    fn a_staged_file_with_the_wrong_content_is_refused_and_removed() {
        let local = std::env::temp_dir().join(format!("forge-oci-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        let store = Store::new(&local);
        let staged = store_staging(&store).unwrap().join("x");
        std::fs::write(&staged, b"not it").unwrap();
        let want = Digest::of(b"it");
        assert!(store.adopt_verified(&want, &staged).is_err());
        assert!(!staged.exists() && !store.has(&want));
        let _ = std::fs::remove_dir_all(&local);
    }

    /// The real thing, against Docker Hub: its anonymous token flow and its
    /// redirect of blobs to a CDN. Needs egress, so it runs only when asked:
    /// `cargo test -p forge-oci -- --ignored docker_hub`.
    #[test]
    #[ignore = "needs egress to Docker Hub"]
    fn docker_hub_fills_a_pinned_alpine_index() {
        let local = std::env::temp_dir().join(format!("forge-oci-hub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        let store = Store::new(&local);
        let pin = Upstream::parse(
            "docker.io/library/alpine@sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d",
        )
        .unwrap();
        let filled = fill(&store, &pin, "linux/amd64").unwrap();
        assert!(filled.fetched >= 4, "{filled:?}");
        let _ = std::fs::remove_dir_all(&local);
    }
}
