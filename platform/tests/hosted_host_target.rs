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
use std::path::Path;

use deployed::*;
use melt_runtime::Digest;
use support::*;

#[path = "common/host_target.rs"]
mod host_target;
use host_target::*;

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

    let outside = from_another_host(&t, &url, &agent);
    record(&format!(
        "target={} tier=\"{}\" {} health=200 git-clone=ok{outside}",
        t.named(),
        t.tier(),
        t.chain_note(&h.scratch)
    ));
    h.stop(&spec);
}

/// The probe and the clone from ANOTHER host (`platform/tests/real_host/run.sh`, tier `local-acme-separate-host`).
/// When `PLATFORM_HOST_TARGET_HANDOFF_DIR` names a directory shared with the client host, the deployed edge stays
/// up while the client host runs its own `curl` health probe and `git clone` by name over TLS, validating against
/// the ACME root, and writes `client-result`. The edge waits for that file and fails unless it reports both. With no
/// handoff directory the run is the single-host tier and this adds nothing to the record.
fn from_another_host(t: &HostTarget, url: &str, token: &str) -> String {
    let Ok(dir) = std::env::var("PLATFORM_HOST_TARGET_HANDOFF_DIR") else {
        return String::new();
    };
    let dir = Path::new(&dir);
    let result = dir.join("client-result");
    let _ = fs::remove_file(&result);
    let ready = format!(
        "origin={}\nurl={url}\ntoken={token}\nport={}\n",
        t.origin(),
        t.port
    );
    fs::write(dir.join("ready.tmp"), ready).unwrap();
    fs::rename(dir.join("ready.tmp"), dir.join("ready")).unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(600);
    while !result.exists() {
        assert!(
            std::time::Instant::now() < end,
            "the client host wrote no {} in 10 minutes",
            result.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    fs::remove_file(dir.join("ready")).ok();
    let text = fs::read_to_string(&result).unwrap();
    for must in ["client-health=200", "client-git-clone=ok", "client-host="] {
        assert!(
            text.contains(must),
            "the client host did not report `{must}`: {text}"
        );
    }
    format!(" {}", text.split_whitespace().collect::<Vec<_>>().join(" "))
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
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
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
