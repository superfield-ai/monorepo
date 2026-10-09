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
use crate::store::{BlobSource, ImageStore};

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

pub struct Registry {
    base: String,
    agent: ureq::Agent,
    token: Mutex<Option<String>>,
}

impl Registry {
    /// A registry at `host` (`name[:port]`), reached as `trust` says.
    pub fn new(host: &str, trust: Trust) -> Result<Registry> {
        if host.is_empty() || host.contains('/') {
            return Err(Error::Registry(format!(
                "registry host {host:?} must be name[:port]"
            )));
        }
        let builder = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(60))
            .redirects(5);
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
                ("https", builder.tls_config(Arc::new(config)).build())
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
                Ok(resp) => return Ok(resp),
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

struct RegistrySource<'a> {
    registry: &'a Registry,
    repository: &'a str,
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
        let repository = reference.repository().ok_or_else(|| {
            Error::Registry(format!(
                "{reference} names no repository, so it cannot be pulled"
            ))
        })?;
        let src = RegistrySource {
            registry,
            repository,
        };
        self.fetch(&src, reference.digest(), None)?;
        Ok(reference.digest().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_challenge;

    #[test]
    fn challenge_with_a_comma_inside_quotes() {
        let p = parse_challenge(
            r#"realm="https://auth.example/token",service="reg.example",scope="repository:a/b:pull,push""#,
        );
        assert_eq!(
            p,
            vec![
                ("realm".into(), "https://auth.example/token".into()),
                ("service".into(), "reg.example".into()),
                ("scope".into(), "repository:a/b:pull,push".into()),
            ]
        );
    }
}
