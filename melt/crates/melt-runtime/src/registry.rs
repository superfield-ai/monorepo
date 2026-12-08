//! Pull by digest from an OCI distribution registry (`/v2/<repository>/manifests/<digest>` and
//! `/v2/<repository>/blobs/<digest>`), through the bought `ureq` client. The anonymous bearer-token challenge that
//! public registries send is answered. Every body goes through the store's verifying writer.

use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;

use crate::error::{Error, Result};
use crate::reference::{Digest, ImageRef};
use crate::store::{
    parse_top, select_platform, BlobSource, ImageStore, ImportCaps, Top, MANIFEST_LIMIT,
};

const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
application/vnd.oci.image.manifest.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, \
application/vnd.docker.distribution.manifest.v2+json";

/// How the registry connection is trusted.
pub enum Trust {
    /// TLS, trusting exactly the certificates in this PEM. There are no system roots.
    Authority(Vec<u8>),
    /// Plain HTTP, chosen by name, for a registry on a trusted network. Every byte is still checked against its
    /// digest, so this cannot change what runs. It does show image names and contents to the network.
    PlainHttp,
}

/// The most redirects one request follows. A longer chain is refused by name.
const MAX_REDIRECTS: u32 = 5;

/// Defeat-run hooks, built only for tests: each puts one refusal back so a test can show the rule is what stops it.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Defeat {
    None,
    /// The upstream agent follows a redirect to `http://`.
    NoHttpsOnly,
}

pub struct Registry {
    base: String,
    agent: ureq::Agent,
    token: Mutex<Option<String>>,
}

impl Registry {
    /// A registry at `host` (`name[:port]`), reached as `trust` says.
    pub fn new(host: &str, trust: Trust) -> Result<Registry> {
        #[cfg(test)]
        return Registry::build(host, trust, Defeat::None);
        #[cfg(not(test))]
        Registry::build(host, trust)
    }

    #[cfg(test)]
    pub(crate) fn new_defeated(host: &str, trust: Trust, defeat: Defeat) -> Result<Registry> {
        Registry::build(host, trust, defeat)
    }

    fn build(host: &str, trust: Trust, #[cfg(test)] defeat: Defeat) -> Result<Registry> {
        if host.is_empty() || host.contains('/') {
            return Err(Error::Registry(format!(
                "registry host {host:?} must be name[:port]"
            )));
        }
        let builder = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(60))
            // ureq refuses the redirect that reaches this count, so one more lets MAX_REDIRECTS through.
            .redirects(MAX_REDIRECTS + 1);
        let (scheme, agent) = match trust {
            Trust::PlainHttp => ("http", builder.build()),
            Trust::Authority(pem) => {
                let mut roots = rustls::RootCertStore::empty();
                for cert in CertificateDer::pem_slice_iter(&pem) {
                    let cert = cert.map_err(|e| {
                        Error::Registry(format!("trust authority is not valid PEM: {e}"))
                    })?;
                    roots
                        .add(cert)
                        .map_err(|e| Error::Registry(format!("trust authority refused: {e}")))?;
                }
                if roots.is_empty() {
                    return Err(Error::Registry(
                        "trust authority PEM holds no certificate".into(),
                    ));
                }
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let config = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|e| Error::Registry(format!("tls: {e}")))?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                // A redirect to plain `http://` would show image names and contents to the network, so the agent
                // follows `https://` redirects only. The token is never sent after a redirect (ureq's default,
                // pinned by a test), and redirects to other HTTPS hosts are followed, as a registry's CDN needs.
                #[cfg(test)]
                let https_only = defeat != Defeat::NoHttpsOnly;
                #[cfg(not(test))]
                let https_only = true;
                (
                    "https",
                    builder
                        .https_only(https_only)
                        .tls_config(Arc::new(config))
                        .build(),
                )
            }
        };
        Ok(Registry {
            base: format!("{scheme}://{host}"),
            agent,
            token: Mutex::new(None),
        })
    }

    fn get(&self, url: &str, accept: Option<&str>) -> Result<ureq::Response> {
        let mut answered_challenge = false;
        loop {
            let mut req = self.agent.get(url);
            if let Some(a) = accept {
                req = req.set("Accept", a);
            }
            if let Some(t) = self.token.lock().unwrap().as_deref() {
                req = req.set("Authorization", &format!("Bearer {t}"));
            }
            match req.call() {
                Ok(resp) if (300..400).contains(&resp.status()) => {
                    return Err(Error::Registry(format!(
                        "GET {url}: answered {} after the limit of {MAX_REDIRECTS} redirects",
                        resp.status()
                    )))
                }
                Ok(resp) => return Ok(resp),
                Err(ureq::Error::Transport(t)) if t.kind() == ureq::ErrorKind::TooManyRedirects => {
                    return Err(Error::Registry(format!(
                        "GET {url}: refused after the limit of {MAX_REDIRECTS} redirects"
                    )))
                }
                Err(ureq::Error::Transport(t))
                    if t.kind() == ureq::ErrorKind::InsecureRequestHttpsOnly =>
                {
                    return Err(Error::Registry(format!(
                        "GET {url}: refused by the https-only rule, a redirect led to plain http ({t})"
                    )))
                }
                Err(ureq::Error::Status(401, resp)) if !answered_challenge => {
                    let challenge = resp.header("WWW-Authenticate").unwrap_or("").to_string();
                    let token = self.fetch_token(&challenge)?;
                    *self.token.lock().unwrap() = Some(token);
                    answered_challenge = true;
                }
                Err(ureq::Error::Status(404, _)) => {
                    return Err(Error::NotFound(format!("registry has no {url}")))
                }
                Err(ureq::Error::Status(code, _)) => {
                    return Err(Error::Registry(format!("GET {url}: status {code}")))
                }
                Err(e) => return Err(Error::Registry(format!("GET {url}: {e}"))),
            }
        }
    }

    /// Answer a `Bearer realm=...,service=...,scope=...` challenge with an anonymous token request.
    fn fetch_token(&self, challenge: &str) -> Result<String> {
        let Some(params) = challenge.strip_prefix("Bearer ") else {
            return Err(Error::Registry(format!(
                "registry asked for credentials this runtime does not hold ({challenge:?})"
            )));
        };
        let params = parse_challenge(params);
        let realm = params
            .iter()
            .find(|(k, _)| k == "realm")
            .map(|(_, v)| v.clone())
            .ok_or_else(|| Error::Registry("bearer challenge has no realm".into()))?;
        if !realm.starts_with(&format!("{}:", self.scheme())) {
            return Err(Error::Registry(format!(
                "token realm {realm:?} does not use {}",
                self.scheme()
            )));
        }
        let mut req = self.agent.get(&realm);
        for (k, v) in &params {
            if k == "service" || k == "scope" {
                req = req.query(k, v);
            }
        }
        let resp = req
            .call()
            .map_err(|e| Error::Registry(format!("token request to {realm}: {e}")))?;
        let mut body = String::new();
        resp.into_reader()
            .take(1 << 20)
            .read_to_string(&mut body)
            .map_err(|e| Error::Registry(format!("token response: {e}")))?;
        let v: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| Error::Registry(format!("token response is not JSON: {e}")))?;
        v.get("token")
            .or_else(|| v.get("access_token"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .ok_or_else(|| Error::Registry("token response holds no token".into()))
    }

    fn scheme(&self) -> &str {
        self.base.split(':').next().unwrap_or("https")
    }
}

/// `realm="x",service="y",scope="a,b"` into pairs. Values may be quoted and may hold commas inside quotes.
fn parse_challenge(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq]
            .trim()
            .trim_start_matches(',')
            .trim()
            .to_ascii_lowercase();
        rest = &rest[eq + 1..];
        let value;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            value = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].trim().to_string();
            rest = &rest[end..];
        }
        rest = rest.trim_start().trim_start_matches(',').trim_start();
        out.push((key, value));
    }
    out
}

pub(crate) struct RegistrySource<'a> {
    registry: &'a Registry,
    repository: &'a str,
}

impl<'a> RegistrySource<'a> {
    pub(crate) fn new(registry: &'a Registry, repository: &'a str) -> RegistrySource<'a> {
        RegistrySource {
            registry,
            repository,
        }
    }
}

impl BlobSource for RegistrySource<'_> {
    fn manifest(&self, digest: &Digest) -> Result<Box<dyn Read + '_>> {
        let url = format!(
            "{}/v2/{}/manifests/{digest}",
            self.registry.base, self.repository
        );
        Ok(Box::new(
            self.registry
                .get(&url, Some(MANIFEST_ACCEPT))?
                .into_reader(),
        ))
    }

    fn blob(&self, digest: &Digest) -> Result<Box<dyn Read + '_>> {
        let url = format!(
            "{}/v2/{}/blobs/{digest}",
            self.registry.base, self.repository
        );
        Ok(Box::new(self.registry.get(&url, None)?.into_reader()))
    }
}

impl ImageStore {
    /// Pull the image named by `reference` from `registry`, by digest. The tag, if any, is never sent.
    pub fn pull(&self, registry: &Registry, reference: &ImageRef) -> Result<Digest> {
        self.pull_capped(registry, reference, ImportCaps::default())
    }

    /// [`ImageStore::pull`] within `caps`: the default is 4 GiB a blob and 16 GiB an import.
    pub fn pull_capped(
        &self,
        registry: &Registry,
        reference: &ImageRef,
        caps: ImportCaps,
    ) -> Result<Digest> {
        let repository = reference.repository().ok_or_else(|| {
            Error::Registry(format!(
                "{reference} names no repository, so it cannot be pulled"
            ))
        })?;
        let src = RegistrySource {
            registry,
            repository,
        };
        self.fetch(&src, reference.digest(), None, caps)?;
        Ok(reference.digest().clone())
    }
}

/// The default media type of a pushed manifest that does not name its own.
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
/// The same for an index.
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";

impl Registry {
    /// Push one image of a local OCI image layout to this registry under `repository`, by digest: every blob the
    /// image names, then its manifest (and, for an index, each child manifest first, then the index). Every blob
    /// is read from `<dir>/blobs/sha256/<hex>` and checked against its digest before it is sent, so a tampered
    /// layout pushes nothing under a wrong name. A blob the registry already holds is not sent again. No tag is
    /// ever written: the image is reached by `repository@digest` only. Used by a native `melt deploy` to import a
    /// `layout` into the node registry (`docs/design/deploy.md`, "Native replacements").
    pub fn push_layout(
        &self,
        dir: &std::path::Path,
        repository: &str,
        digest: &Digest,
    ) -> Result<()> {
        self.push(dir, repository, digest, false)
    }

    /// [`Registry::push_layout`] for an image of which `dir` holds only this host's platform, as a pull leaves it
    /// in a store: of an index, only the child manifest for this host's linux platform and that child's blobs are
    /// pushed, then the index itself, under its own digest. Used by a native `melt deploy` to import an upstream
    /// image into the node registry.
    pub fn push_host_image(
        &self,
        dir: &std::path::Path,
        repository: &str,
        digest: &Digest,
    ) -> Result<()> {
        self.push(dir, repository, digest, true)
    }

    /// Whether this registry holds the manifest or index `digest` under `repository`: `HEAD` answers 200 or 404,
    /// and anything else is an error.
    pub fn has_manifest(&self, repository: &str, digest: &Digest) -> Result<bool> {
        let url = format!("{}/v2/{repository}/manifests/{digest}", self.base);
        match self.agent.head(&url).set("Accept", MANIFEST_ACCEPT).call() {
            Ok(r) if r.status() == 200 => Ok(true),
            Ok(r) => Err(Error::Registry(format!(
                "HEAD {url}: status {}",
                r.status()
            ))),
            Err(ureq::Error::Status(404, _)) => Ok(false),
            Err(e) => Err(Error::Registry(format!("HEAD {url}: {e}"))),
        }
    }

    /// Whether this registry holds the blob `digest` under `repository`: `HEAD` answers 200 or 404, and anything
    /// else is an error.
    pub fn has_blob(&self, repository: &str, digest: &Digest) -> Result<bool> {
        let url = format!("{}/v2/{repository}/blobs/{digest}", self.base);
        match self.agent.head(&url).call() {
            Ok(r) if r.status() == 200 => Ok(true),
            Ok(r) => Err(Error::Registry(format!(
                "HEAD {url}: status {}",
                r.status()
            ))),
            Err(ureq::Error::Status(404, _)) => Ok(false),
            Err(e) => Err(Error::Registry(format!("HEAD {url}: {e}"))),
        }
    }

    /// Whether this registry holds all of the image `digest` under `repository` that a deploy on this host needs:
    /// the manifest or index `digest`, for an index this host's linux child manifest, and that child's config and
    /// every layer. A registry that lost any one of them answers `false`, so the caller pushes the image again.
    pub fn holds_host_image(&self, repository: &str, digest: &Digest) -> Result<bool> {
        let mut current = digest.clone();
        for _ in 0..4 {
            if !self.has_manifest(repository, &current)? {
                return Ok(false);
            }
            let url = format!("{}/v2/{repository}/manifests/{current}", self.base);
            let mut bytes = Vec::new();
            self.get(&url, Some(MANIFEST_ACCEPT))?
                .into_reader()
                .take(MANIFEST_LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| Error::Registry(format!("GET {url}: {e}")))?;
            if bytes.len() as u64 > MANIFEST_LIMIT || Digest::of(&bytes) != current {
                // What the registry holds under this name is not the manifest it names, so it needs repair.
                return Ok(false);
            }
            match parse_top(&bytes, &current)? {
                Top::Index(index) => {
                    let child = select_platform(&index, &current)?;
                    current = Digest::parse(child.digest().as_ref())?;
                }
                Top::Manifest(manifest) => {
                    let config = Digest::parse(manifest.config().digest().as_ref())?;
                    if !self.has_blob(repository, &config)? {
                        return Ok(false);
                    }
                    for layer in manifest.layers() {
                        if !self.has_blob(repository, &Digest::parse(layer.digest().as_ref())?)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
            }
        }
        Err(Error::Invalid(format!(
            "image {digest} nests indexes too deeply"
        )))
    }

    fn push(
        &self,
        dir: &std::path::Path,
        repository: &str,
        digest: &Digest,
        host_only: bool,
    ) -> Result<()> {
        if !dir.join("oci-layout").is_file() {
            return Err(Error::Invalid(format!(
                "{} is not an OCI image layout (no oci-layout file)",
                dir.display()
            )));
        }
        self.push_manifest(dir, repository, digest, host_only, 0)
    }

    fn layout_blob(dir: &std::path::Path, digest: &Digest) -> Result<Vec<u8>> {
        let p = dir.join("blobs/sha256").join(digest.hex());
        let bytes = std::fs::read(&p).map_err(|e| {
            Error::NotFound(format!(
                "blob {digest} is not in the layout at {}: {e}",
                dir.display()
            ))
        })?;
        if &Digest::of(&bytes) != digest {
            return Err(Error::Invalid(format!(
                "blob {digest} in the layout at {} does not match its digest",
                dir.display()
            )));
        }
        Ok(bytes)
    }

    fn push_manifest(
        &self,
        dir: &std::path::Path,
        repository: &str,
        digest: &Digest,
        host_only: bool,
        depth: u8,
    ) -> Result<()> {
        if depth > 2 {
            return Err(Error::Invalid(format!("{digest}: an index nests too deep")));
        }
        let bytes = Self::layout_blob(dir, digest)?;
        let v: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Invalid(format!("manifest {digest} is not JSON: {e}")))?;
        let digest_of = |d: &serde_json::Value| -> Result<Digest> {
            let text = d.get("digest").and_then(|x| x.as_str()).ok_or_else(|| {
                Error::Invalid(format!("manifest {digest}: a descriptor names no digest"))
            })?;
            Digest::parse(text).map_err(|e| Error::Invalid(format!("manifest {digest}: {e}")))
        };
        let index = v.get("manifests").and_then(|m| m.as_array());
        if let Some(children) = index {
            let wanted = if host_only {
                let Top::Index(i) = parse_top(&bytes, digest)? else {
                    return Err(Error::Invalid(format!("{digest} is not an image index")));
                };
                let child = select_platform(&i, digest)?;
                vec![Digest::parse(child.digest().as_ref())?]
            } else {
                children.iter().map(digest_of).collect::<Result<Vec<_>>>()?
            };
            for c in &wanted {
                self.push_manifest(dir, repository, c, host_only, depth + 1)?;
            }
        } else {
            let config = v
                .get("config")
                .ok_or_else(|| Error::Invalid(format!("manifest {digest} has no config")))?;
            let mut blobs = vec![digest_of(config)?];
            for l in v
                .get("layers")
                .and_then(|l| l.as_array())
                .into_iter()
                .flatten()
            {
                blobs.push(digest_of(l)?);
            }
            for b in &blobs {
                self.push_blob(dir, repository, b)?;
            }
        }
        let media = v
            .get("mediaType")
            .and_then(|m| m.as_str())
            .unwrap_or(if index.is_some() {
                OCI_INDEX
            } else {
                OCI_MANIFEST
            })
            .to_string();
        let url = format!("{}/v2/{repository}/manifests/{digest}", self.base);
        self.agent
            .put(&url)
            .set("Content-Type", &media)
            .send_bytes(&bytes)
            .map_err(|e| Error::Registry(format!("PUT {url}: {e}")))?;
        Ok(())
    }

    fn push_blob(&self, dir: &std::path::Path, repository: &str, digest: &Digest) -> Result<()> {
        let head = format!("{}/v2/{repository}/blobs/{digest}", self.base);
        if self.agent.head(&head).call().is_ok() {
            return Ok(());
        }
        let bytes = Self::layout_blob(dir, digest)?;
        let start = format!("{}/v2/{repository}/blobs/uploads/", self.base);
        let resp = self
            .agent
            .post(&start)
            .call()
            .map_err(|e| Error::Registry(format!("POST {start}: {e}")))?;
        let location = resp
            .header("Location")
            .ok_or_else(|| Error::Registry(format!("POST {start}: no Location in the answer")))?
            .to_string();
        // An absolute Location must be on this registry's own scheme, host and port. A relative one must be a path
        // from the root: any other text would change the host or the port when joined to the base.
        let off_registry = || {
            Error::Registry(format!(
                "POST {start}: the upload Location {location:?} is not on this registry ({}); the blob was not sent",
                self.base
            ))
        };
        let mut url = if location.contains("://") {
            if !same_origin(&self.base, &location) {
                return Err(off_registry());
            }
            location.clone()
        } else if location.starts_with('/') && !location.starts_with("//") {
            format!("{}{location}", self.base)
        } else {
            return Err(off_registry());
        };
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(&format!("digest={digest}"));
        self.agent
            .put(&url)
            .set("Content-Type", "application/octet-stream")
            .send_bytes(&bytes)
            .map_err(|e| Error::Registry(format!("PUT {url}: {e}")))?;
        Ok(())
    }
}

/// The scheme, host and port of `scheme://host[:port][/...]`, with the default port filled in. `None` for a
/// URL with a user or an empty host.
fn origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.contains('@') {
        return None;
    }
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.contains(']') => (h, p.parse::<u16>().ok()?),
        _ => (authority, default),
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme, host.to_ascii_lowercase(), port))
}

/// Whether `url` has the same scheme, host and port as `base`.
fn same_origin(base: &str, url: &str) -> bool {
    match (origin(base), origin(url)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests;
