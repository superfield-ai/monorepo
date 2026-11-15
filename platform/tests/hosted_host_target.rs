//! The host-neutral hosted deploy (feature `platform-hosted-at-app-superfield-co`, owner decision of 15 November
//! 2026: the production host is optional and swappable, `docs/engineering-strategy.md`, "Optional external items").
//!
//! Platform runs through `melt deploy` on a HOST TARGET that is not the runner's default `127.0.0.1`: the edge
//! binds all addresses the way a production edge does, the certificate is signed by a certificate authority the
//! deploy mounts as secrets, and a name resolves to the target's address. A health probe and a `git clone` reach
//! the edge from outside the Platform process, by that name, over TLS, verification on.
//!
//! The target is two named values, set by the environment so the same test and the same spec shape run on any host:
//!
//! - `PLATFORM_HOST_TARGET_ADDR`: the address of the host target. Default `127.77.0.2`, an address of the runner's
//!   loopback range other than `127.0.0.1`. The CI image has `--network none`, so nothing else exists there. Set it
//!   to a non-loopback address (a bridge or container address, or a real host's) to prove a stronger tier.
//! - `PLATFORM_HOST_TARGET_NAME`: the DNS name of the edge. Default `platform.host-target.test`. The clients resolve
//!   it to the address (`curl --resolve`, `git -c http.curloptResolve`), the way a hosts file or DNS record would.
//!
//! The test prints a `HOST-TARGET-RECORD` line that names the target and the tier, and appends it to the file
//! `PLATFORM_HOST_TARGET_RECORD` when that is set.
//!
//! - `hosted_target_serves_health_and_a_git_clone_over_tls_by_name`: the evidence.
//! - `hosted_target_defeat_runs_a_stopped_edge_fails_the_probe_by_name_and_a_broken_release_rolls_back`.
//! - `the_host_is_configuration_and_no_document_names_a_vendor_host`: no deploy, reads the spec shape and the docs.
//!
//! The test runs as an ordinary user, on the unprivileged tier, and never skips. See `deploy.rs` for the tier.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use deployed::*;
use melt_runtime::Digest;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use support::*;

/// Names no real operator would use as a host. A spec, a doc or a script that names one has hard-wired a vendor.
const VENDOR_HOSTS: &[&str] = &[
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
struct HostTarget {
    addr: String,
    name: String,
    port: u16,
    ca: PathBuf,
}

impl HostTarget {
    fn addr_from_env() -> String {
        std::env::var("PLATFORM_HOST_TARGET_ADDR").unwrap_or_else(|_| "127.77.0.2".into())
    }

    fn name_from_env() -> String {
        std::env::var("PLATFORM_HOST_TARGET_NAME")
            .unwrap_or_else(|_| "platform.host-target.test".into())
    }

    fn named(&self) -> String {
        format!("{} ({}:{})", self.name, self.addr, self.port)
    }

    fn tier(&self) -> &'static str {
        if self.addr.starts_with("127.") {
            "loopback-range address other than 127.0.0.1, name resolved by the client"
        } else {
            "non-loopback address, name resolved by the client"
        }
    }

    fn origin(&self) -> String {
        format!("https://{}:{}", self.name, self.port)
    }

    /// `curl` as an outside client: the name resolves to the target, only `ca` is trusted, verification stays on.
    fn curl(
        &self,
        ca: &Path,
        method: &str,
        path: &str,
        bearer: &str,
        body: &str,
    ) -> Result<(u16, String), String> {
        let mut cmd = Command::new("curl");
        common::acceptance::loopback_only(&mut cmd);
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
    fn git(&self, dir: &Path, token: &str, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new("git");
        common::acceptance::loopback_only(&mut cmd);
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
fn authority_for(dir: &Path, name: &str, addr: &str) -> Tls {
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
fn host_target() -> (Host, HostTarget) {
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
fn edge(h: &Host, t: &HostTarget, digest: &Digest, token: &Path, extra: &str) -> String {
    let env = format!("      PLATFORM_PUBLIC_ORIGIN: {}\n{extra}", t.origin());
    h.edge(digest, token, &env).replace(
        &format!("PLATFORM_BIND: 127.0.0.1:{}", t.port),
        &format!("PLATFORM_BIND: 0.0.0.0:{}", t.port),
    )
}

fn record(line: &str) {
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

#[test]
fn hosted_target_serves_health_and_a_git_clone_over_tls_by_name() {
    let (h, t) = host_target();
    assert_ne!(
        t.addr, "127.0.0.1",
        "the host target must not be the runner's default loopback address"
    );
    let work = h.dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let Secrets { token } = init_host(&h);

    let image: Digest = write_image(&h.layout, &platform_image("1")).digest;
    let spec = h.spec(
        "platform-1",
        &h.seed_job(&image),
        &[edge(&h, &t, &image, &token, "")],
    );
    // Nothing names a vendor host, and the target is only the public origin and the certificate secrets.
    let lower = spec.to_lowercase();
    for v in VENDOR_HOSTS {
        assert!(!lower.contains(v), "the spec names a vendor host `{v}`");
    }
    assert!(spec.contains("PLATFORM_BIND: 0.0.0.0:"), "{spec}");
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("release platform-1 is running"),
        "{}",
        run.text
    );

    // The health probe, from outside the Platform process, by name, over TLS.
    let (status, body) = t
        .curl(&t.ca, "GET", "/health", "", "")
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(status, 200, "{body}");

    // A client that trusts another authority is refused by the same edge.
    let other = authority_for(&h.dir.join("work"), "other.example.test", "127.9.9.9");
    let refused = t.curl(&other.ca, "GET", "/health", "", "");
    assert!(
        refused.is_err(),
        "a client that trusts another authority reached the target: {refused:?}"
    );

    // A git clone, by name, over TLS: mint an agent, create a repository, push, and clone it back.
    let (s, body) = t
        .curl(
            &t.ca,
            "POST",
            "/v1/tokens",
            TOKEN,
            r#"{"sub":"host-target","scopes":["repo:create","git:read","git:write"]}"#,
        )
        .unwrap();
    assert!((200..300).contains(&s), "mint: {s} {body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    let agent = doc["token"].as_str().unwrap().to_string();
    let (s, body) = t
        .curl(
            &t.ca,
            "POST",
            "/v1/repos",
            &agent,
            r#"{"owner":"acme","name":"hosted"}"#,
        )
        .unwrap();
    assert!((200..300).contains(&s), "create: {s} {body}");
    let url = format!("{}/git/acme/hosted.git", t.origin());
    let mine = work.join("hosted-work");
    t.git(
        &work,
        &agent,
        &["clone", "--quiet", &url, mine.to_str().unwrap()],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    fs::write(mine.join("README.md"), "hosted\n").unwrap();
    for args in [
        &["add", "README.md"][..],
        &["commit", "--quiet", "-m", "first"],
        &["push", "--quiet", "origin", "HEAD:main"],
    ] {
        t.git(&mine, &agent, args).unwrap_or_else(|e| panic!("{e}"));
    }
    let copy = work.join("hosted-copy");
    t.git(
        &work,
        &agent,
        &["clone", "--quiet", &url, copy.to_str().unwrap()],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        fs::read_to_string(copy.join("README.md")).unwrap(),
        "hosted\n"
    );

    record(&format!(
        "target={} tier=\"{}\" tls=verified-by-deploy-configured-authority health=200 git-clone=ok",
        t.named(),
        t.tier()
    ));
    h.stop(&spec);
}

#[test]
fn hosted_target_defeat_runs_a_stopped_edge_fails_the_probe_by_name_and_a_broken_release_rolls_back(
) {
    let (h, t) = host_target();
    let Secrets { token } = init_host(&h);
    let image1: Digest = write_image(&h.layout, &platform_image("1")).digest;
    let release = |name: &str, digest: &Digest, env: &str| {
        h.spec(
            name,
            &h.seed_job(digest),
            &[edge(&h, &t, digest, &token, env)],
        )
    };
    let r1 = release("platform-1", &image1, "");
    let run = h.deploy(&r1);
    assert_eq!(run.code, 0, "{}", run.text);
    let (s, _) = t.curl(&t.ca, "GET", "/health", "", "").unwrap();
    assert_eq!(s, 200);

    // A broken release never becomes healthy, so the health check puts the old release back on the same target.
    let image2: Digest = write_image(&h.layout, &platform_image("2")).digest;
    let broken = release(
        "platform-2-broken",
        &image2,
        "      PLATFORM_PAIRING_TTL_SECS: not-a-number\n",
    );
    let run = h.deploy(&broken);
    assert_eq!(run.code, 1, "{}", run.text);
    assert!(
        run.text.contains("platform: rolled back to"),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("release platform-1 is back in place"),
        "{}",
        run.text
    );
    let (s, body) = t.curl(&t.ca, "GET", "/health", "", "").unwrap();
    assert_eq!(
        s, 200,
        "the target does not answer after the rollback: {body}"
    );

    // The edge stops, so the external probe fails, and its error names the target.
    h.stop(&r1);
    let err = t
        .curl(&t.ca, "GET", "/health", "", "")
        .expect_err("a stopped edge answered the probe");
    assert!(err.contains(&t.name) && err.contains(&t.addr), "{err}");
    assert!(err.contains("curl exit"), "{err}");
    record(&format!(
        "target={} defeat: broken-release=rolled-back stopped-edge=probe-failed-by-name ({err})",
        t.named()
    ));
}

#[test]
fn the_host_is_configuration_and_no_document_names_a_vendor_host() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let arch = fs::read_to_string(root.join("docs/architecture.md")).unwrap();
    let section = arch
        .split("## Running Platform on a host")
        .nth(1)
        .expect("architecture.md has 'Running Platform on a host'")
        .split("\n## ")
        .next()
        .unwrap();
    for must in [
        "optional",
        "swappable",
        "host address, DNS name, certificate authority",
        "with its date when chosen",
    ] {
        assert!(
            section.contains(must),
            "'Running Platform on a host' does not state `{must}`"
        );
    }
    for file in ["docs/architecture.md", "docs/operator-runbook.md"] {
        let text = fs::read_to_string(root.join(file)).unwrap().to_lowercase();
        for v in VENDOR_HOSTS {
            assert!(!text.contains(v), "{file} names a vendor host `{v}`");
        }
    }
    let runbook = fs::read_to_string(root.join("docs/operator-runbook.md")).unwrap();
    for must in [
        "## Values that change when the production host is chosen",
        "## Probe the edge from outside",
    ] {
        assert!(runbook.contains(must), "the runbook lacks `{must}`");
    }
}
