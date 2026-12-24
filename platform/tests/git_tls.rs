//! Git ingress and the API edge over TLS on a network address (`docs/architecture.md`, "Edge listener and
//! TLS"). The real Platform binary binds every interface with a test certificate. The real `git` client clones
//! and pushes over https against throwaway repositories in a temporary directory. Git trusts the test
//! authority through `http.sslCAInfo`. Verification is never turned off.
//!
//! The defeat runs: a client that trusts another authority is refused, plain http to the TLS listener gets
//! no answer, and a network bind without a certificate refuses to start. Linux only, because the memory
//! bound reads /proc.
#![cfg(target_os = "linux")]

mod common;

use std::future::Future;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-git-tls-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An address of this host that is not loopback, when it has one. Connecting a UDP socket sends nothing. It
/// only asks the kernel which source address a route would use. Without a route the test uses loopback,
/// which still reaches the server's listener on every interface.
fn host_ip() -> IpAddr {
    let found = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| s.connect(("192.0.2.1", 9)).map(|()| s))
        .and_then(|s| s.local_addr())
        .map(|a| a.ip());
    match found {
        Ok(ip) if !ip.is_loopback() && !ip.is_unspecified() => ip,
        _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

/// A test authority and a server certificate it signs for `ip`, `127.0.0.1`, and `localhost`.
struct Pki {
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
}

fn authority(name: &str) -> (String, Issuer<'static, KeyPair>) {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    (cert.pem(), Issuer::new(params, key))
}

fn write_private(path: &Path, text: &str) {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .unwrap();
}

fn pki(dir: &Dir, ip: IpAddr) -> Pki {
    let (ca_pem, issuer) = authority("platform-test-edge-ca");
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    if !ip.is_loopback() {
        names.push(ip.to_string());
    }
    let mut params = CertificateParams::new(names).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "platform-test-edge");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    let out = Pki {
        ca: dir.path("ca.pem"),
        cert: dir.path("edge.crt"),
        key: dir.path("edge.key"),
    };
    std::fs::write(&out.ca, ca_pem).unwrap();
    std::fs::write(&out.cert, cert.pem()).unwrap();
    write_private(&out.key, &key.serialize_pem());
    out
}

/// A second authority that never signed the server's certificate.
fn wrong_ca(dir: &Dir) -> PathBuf {
    let path = dir.path("wrong-ca.pem");
    std::fs::write(&path, authority("platform-test-wrong-ca").0).unwrap();
    path
}

struct Api {
    child: Child,
    port: u16,
    ip: IpAddr,
    pki: Pki,
    dir: Dir,
}

impl Api {
    /// The server on every interface, reached at this host's network address.
    fn start() -> Api {
        let dir = Dir::new("api");
        let ip = host_ip();
        let pki = pki(&dir, ip);
        let (child, port) = common::spawn_ready_on(
            Command::new(
                &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                    .unwrap()
                    .leak(),
            )
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", dir.path("data"))
            .env("PLATFORM_TLS_CERT", &pki.cert)
            .env("PLATFORM_TLS_KEY", &pki.key)
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env_remove("MELT_DB_HOST")
            .stderr(Stdio::null()),
            "0.0.0.0:0",
        );
        Api {
            child,
            port,
            ip,
            pki,
            dir,
        }
    }

    fn host(&self) -> String {
        match self.ip {
            IpAddr::V4(v4) => format!("{v4}:{}", self.port),
            IpAddr::V6(v6) => format!("[{v6}]:{}", self.port),
        }
    }

    fn https(&self, path: &str) -> String {
        format!("https://{}{path}", self.host())
    }

    fn client(&self, ca: &Path) -> melt_http::Client {
        melt_http::Client::builder()
            .trust_pem(&std::fs::read(ca).unwrap())
            .unwrap()
            .timeout(Duration::from_secs(20))
            .build()
    }

    /// Mint a development token over TLS, then create a repository in the development space with it.
    fn token_and_repo(&self, name: &str) -> String {
        let client = self.client(&self.pki.ca);
        let body =
            serde_json::json!({"sub": "tls", "scopes": ["repo:create", "git:read", "git:write"]});
        let res = block(client.with_bearer(TOKEN).post(
            &self.https("/v1/tokens"),
            body.to_string(),
            None,
        ))
        .unwrap();
        assert_eq!(res.status(), 201);
        let doc: serde_json::Value =
            serde_json::from_slice(&block(res.bytes(4096)).unwrap()).unwrap();
        let token = doc["token"].as_str().unwrap().to_string();
        let body = serde_json::json!({"owner": "acme", "name": name});
        let res = block(client.with_bearer(token.clone()).post(
            &self.https("/v1/repos"),
            body.to_string(),
            None,
        ))
        .unwrap();
        assert_eq!(res.status(), 201);
        token
    }

    /// The API process's peak resident memory, in bytes.
    fn peak_rss(&self) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        let kb: u64 = status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .expect("VmHWM in /proc/<pid>/status");
        kb * 1024
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn block<F: Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

/// Run git in `cwd` with no system or user configuration, no proxy, and no TLS override from the
/// environment. It never runs against the repository checkout.
fn git(cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .current_dir(cwd)
        .env("HOME", cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_SSL_NO_VERIFY",
        "GIT_SSL_CAINFO",
        "GIT_SSL_CAPATH",
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "all_proxy",
    ] {
        cmd.env_remove(var);
    }
    cmd.output().unwrap()
}

fn git_ok(cwd: &Path, args: &[&str]) -> String {
    let out = git(cwd, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The `-c` settings for an authenticated https call that trusts `ca`.
fn remote_args(token: &str, ca: &Path) -> [String; 4] {
    [
        "-c".into(),
        format!("http.extraHeader=Authorization: Bearer {token}"),
        "-c".into(),
        format!("http.sslCAInfo={}", ca.display()),
    ]
}

fn with<'a>(pre: &'a [String], rest: &[&'a str]) -> Vec<&'a str> {
    pre.iter()
        .map(String::as_str)
        .chain(rest.iter().copied())
        .collect()
}

#[test]
fn git_clones_and_pushes_over_tls_on_a_network_address() {
    let api = Api::start();
    let token = api.token_and_repo("tls");
    let url = api.https("/git/acme/tls.git");
    let auth = remote_args(&token, &api.pki.ca);
    let work = &api.dir.0;

    // Greenfield: clone the empty remote, commit, push.
    git_ok(work, &with(&auth, &["clone", "-q", &url, "first"]));
    let first = api.dir.path("first");
    std::fs::write(first.join("README.md"), "over tls\n").unwrap();
    git_ok(&first, &["add", "README.md"]);
    git_ok(&first, &["commit", "-qm", "first"]);
    git_ok(&first, &with(&auth, &["push", "-q", "origin", "HEAD:main"]));

    // A second clone over TLS sees the pushed commit.
    git_ok(
        work,
        &with(&auth, &["clone", "-q", "-b", "main", &url, "second"]),
    );
    assert_eq!(
        std::fs::read_to_string(api.dir.path("second/README.md")).unwrap(),
        "over tls\n"
    );
    assert_eq!(
        git_ok(&first, &["rev-parse", "HEAD"]),
        git_ok(&api.dir.path("second"), &["rev-parse", "HEAD"])
    );

    // The API edge answers over TLS too.
    let health = block(api.client(&api.pki.ca).get(&api.https("/health"), None)).unwrap();
    assert_eq!(health.status(), 200);
}

#[test]
fn a_client_that_trusts_another_authority_is_refused() {
    let api = Api::start();
    let token = api.token_and_repo("trust");
    let url = api.https("/git/acme/trust.git");
    let wrong = wrong_ca(&api.dir);

    let err = block(api.client(&wrong).get(&api.https("/health"), None))
        .err()
        .expect("a client that trusts another authority is refused");
    assert!(matches!(err, melt_http::ClientError::Transport(_)), "{err}");

    // git refuses the handshake with the wrong authority, and with only the system authorities.
    let out = git(
        &api.dir.0,
        &with(
            &remote_args(&token, &wrong),
            &["clone", "-q", &url, "wrong"],
        ),
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(stderr.contains("certificate"), "{stderr}");
    let out = git(
        &api.dir.0,
        &[
            "-c",
            &format!("http.extraHeader=Authorization: Bearer {token}"),
            "clone",
            "-q",
            &url,
            "system",
        ],
    );
    assert!(!out.status.success());
    assert!(!api.dir.path("wrong/.git").exists() && !api.dir.path("system/.git").exists());

    // The right authority still works, so the refusals above are about trust alone.
    git_ok(
        &api.dir.0,
        &with(
            &remote_args(&token, &api.pki.ca),
            &["clone", "-q", &url, "right"],
        ),
    );
}

#[test]
fn plain_http_to_the_network_address_gets_no_answer() {
    let api = Api::start();
    let token = api.token_and_repo("plain");
    let plain = format!("http://{}/git/acme/plain.git", api.host());

    let out = git(
        &api.dir.0,
        &with(
            &remote_args(&token, &api.pki.ca),
            &["clone", "-q", &plain, "plain"],
        ),
    );
    assert!(!out.status.success(), "git over plain http must fail");
    assert!(!api.dir.path("plain/.git").exists());

    let err = block(
        api.client(&api.pki.ca)
            .get(&format!("http://{}/health", api.host()), None),
    )
    .err()
    .expect("plain http gets no HTTP answer");
    assert!(matches!(err, melt_http::ClientError::Transport(_)), "{err}");
}

#[test]
fn a_network_bind_without_tls_refuses_to_start() {
    let dir = Dir::new("plain-bind");
    for bind in ["0.0.0.0:0", "[::]:0"] {
        let mut child = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        )
        .env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", dir.path("data"))
        .env("PLATFORM_BIND", bind)
        .env_remove("PLATFORM_TLS_CERT")
        .env_remove("PLATFORM_TLS_KEY")
        .env_remove("MELT_DB_HOST")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("a plain server on {bind} started instead of refusing");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let out = child.wait_with_output().unwrap();
        assert!(!status.success(), "{bind}");
        assert!(
            out.stdout.is_empty(),
            "{bind}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Plain HTTP is served on loopback only"),
            "{bind}: {stderr}"
        );
    }
}

#[test]
fn a_large_push_streams_within_a_fixed_memory_bound() {
    const BLOB: usize = 72 * 1024 * 1024;
    const BOUND: u64 = 32 * 1024 * 1024;
    let api = Api::start();
    let token = api.token_and_repo("big");
    let url = api.https("/git/acme/big.git");
    let auth = remote_args(&token, &api.pki.ca);
    let work = api.dir.path("work");
    std::fs::create_dir_all(&work).unwrap();
    // No compression, so the pack is as large as the blob and git spends no time on zlib.
    let plain = ["-c", "core.compression=0"];

    // Warm every path (TLS, HTTP/2, the worker link) with a small push before the baseline.
    git_ok(&work, &["init", "-q", "-b", "main"]);
    git_ok(&work, &["remote", "add", "origin", &url]);
    std::fs::write(work.join("README.md"), "small\n").unwrap();
    git_ok(&work, &["add", "README.md"]);
    git_ok(&work, &["commit", "-qm", "small"]);
    git_ok(&work, &with(&auth, &["push", "-q", "origin", "HEAD:main"]));
    let baseline = api.peak_rss();

    // Random bytes do not compress or delta, so the pack carries the whole blob.
    let mut f = std::fs::File::create(work.join("big.bin")).unwrap();
    let mut chunk = vec![0u8; 1024 * 1024];
    for _ in 0..BLOB / chunk.len() {
        getrandom::fill(&mut chunk).unwrap();
        f.write_all(&chunk).unwrap();
    }
    drop(f);
    git_ok(&work, &[plain[0], plain[1], "add", "big.bin"]);
    git_ok(&work, &["commit", "-qm", "big"]);
    let mut push = vec![plain[0], plain[1]];
    push.extend(with(&auth, &["push", "-q", "origin", "HEAD:main"]));
    git_ok(&work, &push);
    let after_push = api.peak_rss();
    assert!(
        after_push.saturating_sub(baseline) < BOUND,
        "a {BLOB}-byte push grew the API's peak memory from {baseline} to {after_push} bytes"
    );

    // The pack streams back the same way.
    git_ok(
        &api.dir.0,
        &with(&auth, &["clone", "-q", "-b", "main", &url, "copy"]),
    );
    let after_clone = api.peak_rss();
    assert!(
        after_clone.saturating_sub(baseline) < BOUND,
        "a {BLOB}-byte clone grew the API's peak memory from {baseline} to {after_clone} bytes"
    );
    assert_eq!(
        git_ok(&work, &["rev-parse", "HEAD:big.bin"]),
        git_ok(&api.dir.path("copy"), &["rev-parse", "HEAD:big.bin"])
    );
}
