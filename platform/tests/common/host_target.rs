//! The host target shared by the hosted-deploy tests (`hosted_host_target.rs`, `hosted_blueprint_audit.rs`): an
//! address and a DNS name that are not `127.0.0.1`, a certificate authority the deploy mounts as secrets, and
//! outside clients (`curl`, `git`) that resolve the name to the address and verify TLS. See `hosted_host_target.rs`
//! for the two environment values that name the target.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::deployed::*;
use melt_runtime::Digest;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

/// Names no real operator would use as a host. A spec, a doc or a script that names one has hard-wired a vendor.
pub const VENDOR_HOSTS: &[&str] = &[
    "hetzner",
    "amazonaws",
    "digitalocean",
    "linode",
    "vultr",
    "fly.io",
    "azure",
    "googleusercontent",
    "cloudflare",
    "ovh",
    "scaleway",
];

/// The host target: where the edge is, what it is called, and the authority its certificate comes from.
pub struct HostTarget {
    pub addr: String,
    pub name: String,
    pub port: u16,
    pub ca: PathBuf,
}

impl HostTarget {
    pub fn addr_from_env() -> String {
        std::env::var("PLATFORM_HOST_TARGET_ADDR").unwrap_or_else(|_| "127.77.0.2".into())
    }

    pub fn name_from_env() -> String {
        std::env::var("PLATFORM_HOST_TARGET_NAME")
            .unwrap_or_else(|_| "platform.host-target.test".into())
    }

    pub fn named(&self) -> String {
        format!("{} ({}:{})", self.name, self.addr, self.port)
    }

    pub fn tier(&self) -> &'static str {
        if self.addr.starts_with("127.") {
            "loopback-range address other than 127.0.0.1, name resolved by the client"
        } else {
            "non-loopback address, name resolved by the client"
        }
    }

    pub fn origin(&self) -> String {
        format!("https://{}:{}", self.name, self.port)
    }

    /// `curl` as an outside client: the name resolves to the target, only `ca` is trusted, verification stays on.
    pub fn curl(
        &self,
        ca: &Path,
        method: &str,
        path: &str,
        bearer: &str,
        body: &str,
    ) -> Result<(u16, String), String> {
        self.curl_with(ca, method, path, bearer, &[], body)
    }

    /// As [`HostTarget::curl`], with extra request headers such as `Idempotency-Key: k`.
    pub fn curl_with(
        &self,
        ca: &Path,
        method: &str,
        path: &str,
        bearer: &str,
        headers: &[&str],
        body: &str,
    ) -> Result<(u16, String), String> {
        let mut cmd = Command::new("curl");
        crate::common::acceptance::loopback_only(&mut cmd);
        cmd.env("NO_PROXY", format!("{},{}", self.name, self.addr))
            .env("no_proxy", format!("{},{}", self.name, self.addr));
        cmd.args(["--silent", "--show-error", "--max-time", "20"])
            .arg("--resolve")
            .arg(format!("{}:{}:{}", self.name, self.port, self.addr))
            .arg("--cacert")
            .arg(ca)
            .args(["-X", method, "-H", "Content-Type: application/json"]);
        if !bearer.is_empty() {
            cmd.args(["-H", &format!("Authorization: Bearer {bearer}")]);
        }
        for h in headers {
            cmd.args(["-H", h]);
        }
        let out = cmd
            .args(["--data-binary", body, "-w", "\n%{http_code}"])
            .arg(format!("{}{path}", self.origin()))
            .output()
            .unwrap();
        if !out.status.success() {
            return Err(format!(
                "host target {} refused the probe (curl exit {:?}): {}",
                self.named(),
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (reply, code) = text.rsplit_once('\n').unwrap();
        Ok((code.parse().unwrap(), reply.to_string()))
    }

    /// `git` as an outside client against the target, by name.
    pub fn git(&self, dir: &Path, token: &str, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new("git");
        crate::common::acceptance::loopback_only(&mut cmd);
        cmd.env("NO_PROXY", format!("{},{}", self.name, self.addr))
            .env("no_proxy", format!("{},{}", self.name, self.addr));
        let out = cmd
            .arg("-c")
            .arg(format!("http.sslCAInfo={}", self.ca.display()))
            .arg("-c")
            .arg(format!(
                "http.curloptResolve={}:{}:{}",
                self.name, self.port, self.addr
            ))
            .arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {token}"))
            .args(["-c", "user.email=host@example.com", "-c", "user.name=Host"])
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!(
                "git {args:?} against host target {} failed: {}",
                self.named(),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

/// The certificate authority the deploy is configured with, and an edge certificate it signs for the target's
/// DNS name and address. This stands in for a public authority: the deploy only mounts `cert` and `key`.
pub fn authority_for(dir: &Path, name: &str, addr: &str) -> Tls {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.distinguished_name
        .push(DnType::CommonName, "platform-host-target-ca");
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().unwrap();
    let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca, ca_key);
    let mut params = CertificateParams::new(vec![name.to_string(), addr.to_string()]).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, name.to_string());
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    let tls = Tls {
        ca: dir.join("host-target-ca.pem"),
        cert: dir.join("host-target-edge.crt"),
        key: dir.join("host-target-edge.key"),
    };
    fs::write(&tls.ca, ca_pem).unwrap();
    fs::write(&tls.cert, cert.pem()).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tls.key)
        .and_then(|mut f| f.write_all(key.serialize_pem().as_bytes()))
        .unwrap();
    tls
}

/// A host on the target: the run's Postgres, its TLS secrets from `authority_for`, and the target the edge answers on.
pub fn host_target() -> (Host, HostTarget) {
    let mut h = Host::new_tls();
    let (addr, name) = (HostTarget::addr_from_env(), HostTarget::name_from_env());
    let tls = authority_for(&h.scratch, &name, &addr);
    let target = HostTarget {
        addr,
        name,
        port: h.edge_port,
        ca: tls.ca.clone(),
    };
    h.tls = Some(tls);
    (h, target)
}

/// The edge of the release, on the host target: it binds every address (the way a production edge does) and its
/// public origin is the DNS name. The only values that name the target are `PLATFORM_PUBLIC_ORIGIN` and the
/// secret paths of the certificate.
pub fn edge(h: &Host, t: &HostTarget, digest: &Digest, token: &Path, extra: &str) -> String {
    let env = format!("      PLATFORM_PUBLIC_ORIGIN: {}\n{extra}", t.origin());
    h.edge(digest, token, &env).replace(
        &format!("PLATFORM_BIND: 127.0.0.1:{}", t.port),
        &format!("PLATFORM_BIND: 0.0.0.0:{}", t.port),
    )
}


/// Print the evidence line, and append it to the file `PLATFORM_HOST_TARGET_RECORD` names when that is set.
pub fn record(line: &str) {
    println!("HOST-TARGET-RECORD {line}");
    if let Ok(path) = std::env::var("PLATFORM_HOST_TARGET_RECORD") {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }
}
