//! The Stage 3 acceptance suite, run against Platform deployed by `melt deploy` on a HOST TARGET
//! (`docs/engineering-strategy.md`, Stage 3 exit and "Optional external items, decided 15 November 2026"; the
//! `stage-3-acceptance-on-hosted-platform` feature). The host target is the one `hosted_host_target.rs` proves
//! (feature `platform-hosted-at-app-superfield-co`): the edge binds every address, it answers on an address that is
//! not the runner's `127.0.0.1`, and a client reaches it from outside the Platform process over TLS with
//! verification on.
//!
//! The certificate is not made in this test process. The suite runs the operator's own commands, each its own
//! process: `superfield-platform cert init-authority`, then `cert issue --name <address>` (`docs/operator-runbook.md`,
//! "TLS certificate"). The edge mounts the files they write. `PLATFORM_STAGE3_CA_DIR` names an existing authority
//! directory to use instead of a new one. `PLATFORM_HOST_TARGET_ADDR` names the host target address, default
//! `127.77.0.2`.
//!
//! After every deploy the suite reads the chain the edge served, with `openssl s_client`, verifies it against the
//! authority, and prints a `STAGE3-RUN-RECORD` line that names the host target address, the chain, and the tier
//! (also appended to `PLATFORM_STAGE3_RECORD`). `common/acceptance/evidence.rs` refuses a record that names the
//! runner's loopback edge, an authority made inside the test process, or no chain.
//!
//! Tier: host-neutral target, not the real production host. Not proven here: a public DNS name and certificate (the
//! client addresses the host by IP address, and name resolution is proven by `hosted_host_target.rs`), a
//! non-loopback network path unless `PLATFORM_HOST_TARGET_ADDR` is set to one, and a real inference provider (the
//! Dave conversation uses the local fake provider, an optional adapter).
//!
//! Tier `local-acme-separate-host` (owner decision of 11 December 2026, feature
//! `platform-real-host-evidence-at-app-superfield-co-optional`): `PLATFORM_HOST_TARGET_ACME_DIR` names a directory
//! that an ACME client filled from a local Pebble authority (`cert.pem` the leaf and its chain, `key.pem`, `root.pem`
//! Pebble's root, `directory-url` the ACME directory). The suite then mounts that certificate instead of running the
//! `cert` commands, clients reach the edge by `PLATFORM_HOST_TARGET_NAME` through the host's DNS resolver, and every
//! record names that tier. `platform/tests/real_host/run.sh` builds the separate hosts and runs it.
//!
//! The scenarios are the same functions the local tests call (`common/acceptance/`). The database checks read what
//! the deployed Platform recorded in its own Postgres.
//!
//! 1. A new user goes from claim to a billing decision, a Dave conversation, and a first push, with every step on
//!    the ledger: `new_user_journey`. The claim also runs through the signed `sf` CLI on the deployed edge:
//!    `m1_onboarding`.
//! 2. Cross-tenant denial: `cross_tenant_denial`.
//! 3. Replayed billing charges once: `replayed_usage_is_billed_once`.
//! 4. Restore from backup: `restore_returns_refs_at_backup_point`. The restored data directory is copied into a
//!    second deployed edge's volume and served from there.
//! 5. The evidence check refuses a loopback edge with a run-made authority, and a criterion with no deployed run.
//! 6. The Stage 3 exit line in `docs/engineering-strategy.md` cites the run at its tier.
//!
//! The test runs as an ordinary user and never skips. A host that cannot give the unprivileged tier fails by name.
//! See `deploy.rs` for the tier, and `common/deployed.rs` for how a run is built and torn down.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[allow(dead_code)]
#[path = "common/host_target.rs"]
mod host_target;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::acceptance::evidence::{self, Authority, Record};
use common::acceptance::fake_provider::FakeProvider;
use common::acceptance::{copy_tree, journey, onboarding, redelivery, restore, tenants, Target};
use deployed::*;
use melt_runtime::Digest;
use support::*;

/// The `sf` binary this test run built. It is the same CLI the local tests use.
fn sf_binary() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
}

/// `superfield-platform cert <args>` as its own process, the way an operator runs it.
fn cert_cli(args: &[&str]) -> String {
    let out = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .arg("cert")
    .args(args)
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "cert {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The host target of a run: its address, and the authority its certificate came from.
struct Hosted {
    addr: String,
    /// The DNS name clients use, or the address when they use the address.
    name: String,
    ca_bundle: PathBuf,
    authority: Authority,
    tier: String,
}

/// A deploy host whose edge certificate is issued by the operator's `cert` commands for the host target address.
fn hosted() -> (Host, Hosted) {
    let mut h = Host::new_tls();
    let addr =
        std::env::var("PLATFORM_HOST_TARGET_ADDR").unwrap_or_else(|_| "127.77.0.2".to_string());
    assert_ne!(
        addr, "127.0.0.1",
        "the host target must not be the runner's default loopback address"
    );
    if let Some((tls, directory)) = host_target::acme_from_env(&h.scratch) {
        let name = std::env::var("PLATFORM_HOST_TARGET_NAME")
            .expect("an ACME certificate names a DNS name: set PLATFORM_HOST_TARGET_NAME");
        let hosted = Hosted {
            addr,
            name,
            ca_bundle: tls.ca.clone(),
            authority: Authority::Acme { directory },
            tier: evidence::separate_host_tier(),
        };
        h.tls = Some(tls);
        return (h, hosted);
    }
    let dir = match std::env::var("PLATFORM_STAGE3_CA_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => {
            let d = h.dir.join("stage3-authority");
            cert_cli(&["init-authority", "--dir", d.to_str().unwrap()]);
            d
        }
    };
    let tls = Tls {
        ca: h.scratch.join("stage3-ca-bundle.pem"),
        cert: h.scratch.join("stage3-edge.crt"),
        key: h.scratch.join("stage3-edge.key"),
    };
    let issued = cert_cli(&[
        "issue",
        "--name",
        &addr,
        "--authority",
        &format!("file:{}", dir.display()),
        "--cert",
        tls.cert.to_str().unwrap(),
        "--key",
        tls.key.to_str().unwrap(),
        "--ca-bundle",
        tls.ca.to_str().unwrap(),
    ]);
    assert!(issued.starts_with(&format!("issued {addr}")), "{issued}");
    let ca_bundle = tls.ca.clone();
    h.tls = Some(tls);
    let hosted = Hosted {
        tier: evidence::tier_of(&addr),
        name: addr.clone(),
        addr,
        ca_bundle,
        authority: Authority::OperatorCli {
            dir: dir.display().to_string(),
        },
    };
    (h, hosted)
}

impl Hosted {
    fn origin(&self, port: u16) -> String {
        format!("https://{}:{port}", self.name)
    }

    /// One edge on the host target: it binds every address, and its public origin is the target's address.
    #[allow(clippy::too_many_arguments)]
    fn edge(
        &self,
        h: &Host,
        name: &str,
        port: u16,
        digest: &Digest,
        token: &Path,
        extra_env: &str,
        secrets: &[(&str, &Path)],
        ports: &[u16],
    ) -> String {
        let env = format!(
            "      PLATFORM_PUBLIC_ORIGIN: {}\n{extra_env}",
            self.origin(port)
        );
        h.edge_with_ports(name, port, digest, token, &env, secrets, ports)
            .replace(
                &format!("PLATFORM_BIND: 127.0.0.1:{port}"),
                &format!("PLATFORM_BIND: 0.0.0.0:{port}"),
            )
    }

    /// The Platform at `port` as a client reaches it: the host target address over https, this run's authority.
    fn target(&self, h: &Host, service: &str, port: u16, digest: &Digest) -> Target {
        let mut t = h.target(service, port, digest);
        t.origin = self.origin(port);
        t.ca = Some(self.ca_bundle.clone());
        t
    }

    /// Read the chain the deployed edge serves on the target, record the run, and fail when it is not evidence.
    fn record(&self, h: &Host, scenario: &str, port: u16) {
        let (served_chain, verified) =
            evidence::observe(&self.addr, &self.name, port, &self.ca_bundle, &h.scratch)
                .unwrap_or_else(|e| {
                    panic!("cannot read the chain served at {}:{port}: {e}", self.addr)
                });
        let record = Record {
            scenario: scenario.to_string(),
            addr: self.addr.clone(),
            port,
            name: self.name.clone(),
            origin: self.origin(port),
            tier: self.tier.clone(),
            authority: self.authority.clone(),
            served_chain,
            verified,
        };
        evidence::publish(&record);
        evidence::check(&record).unwrap_or_else(|e| panic!("{e}"));
    }
}

/// The image of this run's Platform, which every service and job of a test runs.
fn image(h: &Host) -> Digest {
    write_image(&h.layout, &platform_image("1")).digest
}

/// The seed job. It runs before any edge starts, so the schema exists first.
fn seed(h: &Host, image: &Digest) -> String {
    h.seed_job(image)
}

/// The price file a test loads, as the `prices` job, before its edge starts.
fn prices_job(h: &Host, image: &Digest, prices_json: &str) -> String {
    let prices = h.secret("prices.json", prices_json);
    h.prices_job(image, &prices)
}

/// Deploy `spec`, and fail with melt's words when it does not come up healthy.
fn deploy_ok(h: &Host, spec: &str) {
    let run = h.deploy(spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("is running"), "{}", run.text);
}

#[test]
fn criterion_1_a_new_user_claims_gets_a_billing_decision_chats_with_dave_and_pushes_on_the_host_target(
) {
    let (h, t) = hosted();
    let Secrets { token } = init_host(&h);
    let image = image(&h);
    let fake = FakeProvider::start();
    let dave_key = h.secret("dave-key", "stage3-fake-provider-key");
    // The tier lets the edge reach only the ports its spec names, so the fake provider's port is named too.
    let fake_port: u16 = fake
        .base_url
        .trim_start_matches("http://127.0.0.1:")
        .trim_end_matches("/v1")
        .parse()
        .unwrap();
    let edge = t.edge(
        &h,
        "platform",
        h.edge_port,
        &image,
        &token,
        &journey::dave_env(&fake.base_url),
        &[("dave-key", &dave_key)],
        &[fake_port],
    );
    let spec = h.spec(
        "platform-journey",
        &format!(
            "{}{}",
            seed(&h, &image),
            prices_job(&h, &image, journey::PRICES_JSON)
        ),
        &[edge],
    );
    deploy_ok(&h, &spec);
    let (state, _, current) = h.service(&spec, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image.to_string().as_str())
    );
    t.record(&h, "criterion_1_journey", h.edge_port);
    let target = t.target(&h, "platform", h.edge_port, &image);
    journey::new_user_journey(&target, &fake);
    h.stop(&spec);
}

#[test]
fn criterion_1_the_signed_sf_cli_claims_and_recovers_an_address_on_the_host_target() {
    let (h, t) = hosted();
    let Secrets { token } = init_host(&h);
    let image = image(&h);

    // The release the pairing document names is a directory in the data volume, which the edge serves.
    let work = h.dir.join("release-work");
    fs::create_dir_all(&work).unwrap();
    let release = onboarding::build_release(&work);
    let volume = h.data_volume("platform");
    copy_tree(&release, &volume.join("cli-release"));

    let edge = t.edge(
        &h,
        "platform",
        h.edge_port,
        &image,
        &token,
        "      PLATFORM_CLI_RELEASE_DIR: /data/cli-release\n",
        &[],
        &[],
    );
    let spec = h.spec("platform-m1", &seed(&h, &image), &[edge]);
    deploy_ok(&h, &spec);
    let (state, _, current) = h.service(&spec, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image.to_string().as_str())
    );
    t.record(&h, "criterion_1_sf_claim", h.edge_port);
    let target = t.target(&h, "platform", h.edge_port, &image);
    onboarding::m1_onboarding(&target);
    h.stop(&spec);
}

#[test]
fn criterion_3_two_tenants_reach_only_their_own_repositories_on_the_host_target() {
    let (h, t) = hosted();
    let Secrets { token } = init_host(&h);
    let image = image(&h);
    let edge = t.edge(&h, "platform", h.edge_port, &image, &token, "", &[], &[]);
    let spec = h.spec("platform-tenants", &seed(&h, &image), &[edge]);
    deploy_ok(&h, &spec);
    t.record(&h, "criterion_3_cross_tenant_denial", h.edge_port);
    let target = t.target(&h, "platform", h.edge_port, &image);
    tenants::cross_tenant_denial(&target, &sf_binary(), &h.scratch);
    h.stop(&spec);
}

#[test]
fn criterion_3_replayed_usage_charges_once_on_the_host_target() {
    let (h, t) = hosted();
    let Secrets { token } = init_host(&h);
    let image = image(&h);

    // The schema and the prices must exist before any usage is queued. Melt deploys no job without a service,
    // so the first deploy runs the seed and the prices jobs with the edge, and the edge is stopped at once.
    let schema_edge = t.edge(&h, "platform", h.edge_port, &image, &token, "", &[], &[]);
    let schema = h.spec(
        "platform-schema",
        &format!(
            "{}{}",
            seed(&h, &image),
            prices_job(&h, &image, redelivery::PRICES_JSON)
        ),
        &[schema_edge],
    );
    deploy_ok(&h, &schema);
    h.stop(&schema);

    // The scenario queues its dead workers' usage on the deployed database, then calls this closure. The closure
    // deploys the edge with its queue sweep every second, and the scenario then waits on that edge.
    let db = h.db("superfield_app");
    redelivery::replayed_usage_is_billed_once(&db, || {
        let edge = t.edge(
            &h,
            "platform",
            h.edge_port,
            &image,
            &token,
            "      PLATFORM_QUEUE_SWEEP_SECS: '1'\n",
            &[],
            &[],
        );
        let spec = h.spec("platform-schema", "", &[edge]);
        deploy_ok(&h, &spec);
        t.record(&h, "criterion_3_replayed_billing", h.edge_port);
        t.target(&h, "platform", h.edge_port, &image)
    });
}

#[test]
fn criterion_3_a_restore_from_backup_serves_the_refs_on_the_host_target() {
    let (h, t) = hosted();
    let Secrets { token } = init_host(&h);
    let image = image(&h);
    let edge = t.edge(&h, "platform", h.edge_port, &image, &token, "", &[], &[]);
    let spec = h.spec(
        "platform-restore",
        &seed(&h, &image),
        std::slice::from_ref(&edge),
    );
    deploy_ok(&h, &spec);
    t.record(&h, "criterion_3_restore_source", h.edge_port);
    let source = t.target(&h, "platform", h.edge_port, &image);
    let data_dir = h.data_volume("platform");
    let scratch = h.scratch.join("restore");
    fs::create_dir_all(&scratch).unwrap();

    // The restored data directory goes into the second edge's own volume, which melt keeps across deploys. The
    // second edge is a new service on its own port. The first edge is unchanged, so melt leaves it running.
    let restored_lease = lease_port();
    let restored_port = restored_lease.port;
    restore::restore_returns_refs_at_backup_point(
        &source,
        &data_dir,
        &scratch,
        &mut |fresh: &std::path::Path| {
            copy_tree(fresh, &h.data_volume("platform-restored"));
            let second = t.edge(
                &h,
                "platform-restored",
                restored_port,
                &image,
                &token,
                "",
                &[],
                &[],
            );
            let both = h.spec("platform-restore", "", &[edge.clone(), second]);
            deploy_ok(&h, &both);
            t.record(&h, "criterion_3_restore_restored", restored_port);
            let target = t.target(&h, "platform-restored", restored_port, &image);
            (target, h.data_volume("platform-restored"))
        },
    );
    h.stop(&spec);
}

/// A record that counts, built by hand, so each refusal below changes exactly one thing.
fn good_record() -> Record {
    use evidence::Cert;
    let cert = |subject: &str, issuer: &str, sha: &str| Cert {
        subject: subject.into(),
        issuer: issuer.into(),
        sha256: sha.into(),
        serial: "01".into(),
        not_after: "2027".into(),
    };
    Record {
        scenario: "criterion_1_journey".into(),
        addr: "127.77.0.2".into(),
        port: 9443,
        name: "127.77.0.2".into(),
        origin: "https://127.77.0.2:9443".into(),
        tier: evidence::tier_of("127.77.0.2"),
        authority: Authority::OperatorCli { dir: "/ca".into() },
        served_chain: vec![
            cert("CN=127.77.0.2", "CN=platform-local-ca", "AA"),
            cert("CN=platform-local-ca", "CN=platform-local-ca", "BB"),
        ],
        verified: true,
    }
}

/// Defeat run, first half: the suite pointed at a loopback edge with an authority the run made inside the test
/// process. The certificate is the throwaway one `Host::new_tls` makes. The evidence check refuses it.
#[test]
fn defeat_a_loopback_edge_with_a_run_made_authority_is_refused_by_the_evidence_check() {
    evidence::check(&good_record())
        .expect("a record from the host target and the operator authority counts");

    let dir = std::env::temp_dir().join(format!(
        "stage3-defeat-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&dir).unwrap();
    let made = throwaway_tls(&dir);
    let leaf = evidence::describe_pem(&fs::read_to_string(&made.cert).unwrap()).unwrap();
    let defeated = Record {
        addr: "127.0.0.1".into(),
        origin: "https://127.0.0.1:9443".into(),
        authority: Authority::InProcess,
        served_chain: vec![leaf],
        verified: true,
        ..good_record()
    };
    let err =
        evidence::check(&defeated).expect_err("a loopback edge with a run-made authority counts");
    for reason in [
        "runner's own loopback edge",
        "made inside the test process",
        "no authority certificate above the leaf",
    ] {
        assert!(err.contains(reason), "`{reason}` is missing from: {err}");
    }
    fs::remove_dir_all(&dir).unwrap();

    // Each refusal alone is enough.
    let each: Vec<(Record, &str)> = vec![
        (
            Record {
                addr: "127.0.0.1".into(),
                origin: "https://127.0.0.1:9443".into(),
                ..good_record()
            },
            "runner's own loopback edge",
        ),
        (
            Record {
                authority: Authority::InProcess,
                ..good_record()
            },
            "made inside the test process",
        ),
        (
            Record {
                served_chain: vec![],
                ..good_record()
            },
            "names no certificate chain",
        ),
        (
            Record {
                verified: false,
                ..good_record()
            },
            "did not verify",
        ),
        (
            Record {
                tier: "production".into(),
                ..good_record()
            },
            "does not say",
        ),
    ];
    for (r, reason) in each {
        let err = evidence::check(&r).expect_err(reason);
        assert!(err.contains(reason), "`{reason}` is missing from: {err}");
    }
}

/// A `local-acme-separate-host` record that counts: a separate host's address, its DNS name, and a chain issued by
/// the local ACME authority through its intermediate.
fn separate_host_record() -> Record {
    use evidence::Cert;
    let cert = |subject: &str, issuer: &str, sha: &str| Cert {
        subject: subject.into(),
        issuer: issuer.into(),
        sha256: sha.into(),
        serial: "02".into(),
        not_after: "2027".into(),
    };
    Record {
        addr: "10.231.0.10".into(),
        name: "app.superfield.co".into(),
        origin: "https://app.superfield.co:9443".into(),
        tier: evidence::separate_host_tier(),
        authority: Authority::Acme {
            directory: "https://pebble:14000/dir".into(),
        },
        served_chain: vec![
            cert("CN=app.superfield.co", "CN=Pebble Intermediate CA 1", "AA"),
            cert("CN=Pebble Intermediate CA 1", "CN=Pebble Root CA 2", "CC"),
        ],
        ..good_record()
    }
}

/// Defeat run of the `local-acme-separate-host` tier: the evidence check pointed at a loopback edge on the developer
/// host is refused as separate-host evidence, whatever else the record says, and so is a certificate that did not
/// come over ACME.
#[test]
fn defeat_a_loopback_edge_on_the_developer_host_is_refused_as_separate_host_evidence() {
    evidence::check(&separate_host_record()).expect("a separate host with an ACME chain counts");
    assert!(evidence::separate_host_tier().starts_with("local-acme-separate-host"));
    for addr in ["127.0.0.1", "127.77.0.2", "::1", "localhost"] {
        let r = Record {
            addr: addr.into(),
            ..separate_host_record()
        };
        let err = evidence::check(&r).expect_err(addr);
        assert!(
            err.contains("is not separate-host evidence") && err.contains(addr),
            "{err}"
        );
    }
    let r = Record {
        authority: Authority::OperatorCli { dir: "/ca".into() },
        ..separate_host_record()
    };
    let err = evidence::check(&r).expect_err("an operator certificate counted as ACME");
    assert!(err.contains("not issued over ACME"), "{err}");
}

/// Defeat run, second half: remove the deployed test and criterion 1 has no evidence. With no record, or with only
/// a record the check refuses, the criterion's scenarios are missing by name.
#[test]
fn defeat_without_a_deployed_run_criterion_1_has_no_evidence() {
    let need = ["criterion_1_journey", "criterion_1_sf_claim"];
    let err = evidence::require_scenarios(&[], &need).expect_err("no run, yet evidence");
    for n in need {
        assert!(err.contains(&format!("no run record for `{n}`")), "{err}");
    }
    let only_one = [good_record()];
    let err = evidence::require_scenarios(&only_one, &need).expect_err("one scenario of two");
    assert!(
        err.contains("no run record for `criterion_1_sf_claim`"),
        "{err}"
    );
    let loopback = [Record {
        addr: "127.0.0.1".into(),
        origin: "https://127.0.0.1:9443".into(),
        ..good_record()
    }];
    let err =
        evidence::require_scenarios(&loopback, &["criterion_1_journey"]).expect_err("loopback");
    assert!(err.contains("is not hosted evidence"), "{err}");
    evidence::require_scenarios(&only_one, &["criterion_1_journey"]).unwrap();

    // The deployed tests exist in this file for every scenario the criteria name.
    let source = include_str!("stage3_acceptance.rs");
    for n in [
        "criterion_1_journey",
        "criterion_1_sf_claim",
        "criterion_3_cross_tenant_denial",
        "criterion_3_replayed_billing",
        "criterion_3_restore_source",
        "criterion_3_restore_restored",
    ] {
        assert!(
            source.contains(&format!("t.record(&h, \"{n}\"")),
            "no deployed test records `{n}`"
        );
    }
}

/// Criterion 4: the Stage 3 exit line says "Exit met <date>" at the host-neutral tier and cites this suite.
#[test]
fn the_stage_3_exit_line_cites_the_run_at_the_host_neutral_tier() {
    let doc = fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("../docs/engineering-strategy.md"),
    )
    .unwrap();
    let line = doc
        .lines()
        .find(|l| l.contains("stage-3-acceptance-on-hosted-platform") && l.starts_with("Exit "))
        .expect("the Stage 3 exit line names stage-3-acceptance-on-hosted-platform");
    assert!(line.starts_with("Exit met "), "{line}");
    for must in [
        "platform/tests/stage3_acceptance.rs",
        "host-neutral",
        "not the real production host",
        "platform-real-host-evidence-at-app-superfield-co-optional",
        "STAGE3-RUN-RECORD",
    ] {
        assert!(line.contains(must), "the exit line lacks `{must}`: {line}");
    }
}

/// The ports a deployed edge binds are leased. Concurrent tests, in this binary or another, never share one, and none
/// lies where the kernel hands out `bind(0)` ports and outgoing connections, so nothing else takes a leased port
/// between the choice and the edge's bind.
#[test]
fn leased_edge_ports_are_unique_and_outside_the_ephemeral_range() {
    let top = ephemeral_start();
    // Every lease stays alive until all threads are done, so the leases overlap.
    let leases: Vec<Vec<PortLease>> = std::thread::scope(|s| {
        (0..8)
            .map(|_| s.spawn(|| (0..10).map(|_| lease_port()).collect::<Vec<_>>()))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect()
    });
    let mut all: Vec<u16> = leases.iter().flatten().map(|l| l.port).collect();
    assert_eq!(all.len(), 80);
    assert!(
        all.iter().all(|p| *p < top),
        "a leased port is in the ephemeral range from {top}"
    );
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), 80, "two leases shared a port");
}
