//! The Stage 3 acceptance suite, run against Platform deployed by `melt deploy` (`docs/engineering-strategy.md`,
//! Stage 3 exit; the `platform-hosted-ingress-acceptance` feature). Each test deploys Platform with its Postgres
//! beside it, through the unprivileged tier, with the API edge over TLS and a certificate this run makes. Then it
//! runs one criterion's scenario against the deployed HTTPS address, through HTTP, `sf`, and `git` only.
//!
//! The scenarios are the same functions the local tests call (`common/acceptance/`). A local test starts its own
//! Platform process and proves the code. This suite proves the same steps on the deployed edge. The database
//! checks read what the deployed Platform recorded in its own Postgres.
//!
//! 1. A new user goes from claim to a billing decision, a Dave conversation, and a first push, with every step on
//!    the ledger: `new_user_journey`. The claim also runs through the signed `sf` CLI on the deployed edge:
//!    `m1_onboarding`.
//! 2. Cross-tenant denial: `cross_tenant_denial`.
//! 3. Replayed billing charges once: `replayed_usage_is_billed_once`.
//! 4. Restore from backup: `restore_returns_refs_at_backup_point`. The restored data directory is copied into a
//!    second deployed edge's volume and served from there.
//!
//! The test runs as an ordinary user and never skips. A host that cannot give the unprivileged tier fails by name.
//! See `deploy.rs` for the tier, and `common/deployed.rs` for how a run is built and torn down.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::path::PathBuf;

use common::acceptance::fake_provider::FakeProvider;
use common::acceptance::{copy_tree, journey, onboarding, redelivery, restore, tenants};
use deployed::*;
use melt_runtime::Digest;
use support::*;

/// The `sf` binary this test run built. It is the same CLI the local tests use.
fn sf_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_sf"))
}

/// The image of this run's Platform, which every service and job of a test runs.
fn image(h: &Host) -> Digest {
    write_image(&h.layout, &platform_image("1")).digest
}

/// The seed job. It runs before any edge starts, so the schema exists first.
fn seed(h: &Host, image: &Digest, admin: &std::path::Path) -> String {
    h.seed_job(image, admin)
}

/// The price file a test loads, as the `prices` job, before its edge starts.
fn prices_job(h: &Host, image: &Digest, admin: &std::path::Path, prices_json: &str) -> String {
    let prices = h.secret("prices.json", prices_json);
    h.prices_job(image, admin, &prices)
}

/// Deploy `spec`, and fail with melt's words when it does not come up healthy.
fn deploy_ok(h: &Host, spec: &str) {
    let run = h.deploy(spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("is running"), "{}", run.text);
}

#[test]
fn criterion_1_a_new_user_claims_gets_a_billing_decision_chats_with_dave_and_pushes_on_the_deployed_edge(
) {
    let h = Host::new_tls();
    let Secrets {
        admin,
        token,
        app_password,
    } = init_host(&h);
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
    let edge = h.edge_with_ports(
        "platform",
        h.edge_port,
        &image,
        &app_password,
        &token,
        &journey::dave_env(&fake.base_url),
        &[("dave-key", &dave_key)],
        &[fake_port],
    );
    let spec = h.spec(
        "platform-journey",
        &format!(
            "{}{}",
            seed(&h, &image, &admin),
            prices_job(&h, &image, &admin, journey::PRICES_JSON)
        ),
        &[edge],
    );
    deploy_ok(&h, &spec);
    let (state, _, current) = h.service(&spec, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image.to_string().as_str())
    );
    let target = h.target("platform", h.edge_port, &image);
    journey::new_user_journey(&target, &fake);
    h.stop(&spec);
}

#[test]
fn criterion_1_the_signed_sf_cli_claims_and_recovers_an_address_on_the_deployed_edge() {
    let h = Host::new_tls();
    let Secrets {
        admin,
        token,
        app_password,
    } = init_host(&h);
    let image = image(&h);

    // The release the pairing document names is a directory in the data volume, which the edge serves.
    let work = h.dir.join("release-work");
    fs::create_dir_all(&work).unwrap();
    let release = onboarding::build_release(&work);
    let volume = h.data_volume("platform");
    copy_tree(&release, &volume.join("cli-release"));

    let edge = h.edge_named(
        "platform",
        h.edge_port,
        &image,
        &app_password,
        &token,
        "      PLATFORM_CLI_RELEASE_DIR: /data/cli-release\n",
        &[],
    );
    let spec = h.spec("platform-m1", &seed(&h, &image, &admin), &[edge]);
    deploy_ok(&h, &spec);
    let (state, _, current) = h.service(&spec, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image.to_string().as_str())
    );
    let target = h.target("platform", h.edge_port, &image);
    onboarding::m1_onboarding(&target);
    h.stop(&spec);
}

#[test]
fn criterion_2_two_tenants_reach_only_their_own_repositories_on_the_deployed_edge() {
    let h = Host::new_tls();
    let Secrets {
        admin,
        token,
        app_password,
    } = init_host(&h);
    let image = image(&h);
    let edge = h.edge(&image, &app_password, &token, "");
    let spec = h.spec("platform-tenants", &seed(&h, &image, &admin), &[edge]);
    deploy_ok(&h, &spec);
    let target = h.target("platform", h.edge_port, &image);
    tenants::cross_tenant_denial(&target, &sf_binary(), &h.scratch);
    h.stop(&spec);
}

#[test]
fn criterion_3_replayed_usage_charges_once_on_the_deployed_edge() {
    let h = Host::new_tls();
    let Secrets {
        admin,
        token,
        app_password,
    } = init_host(&h);
    let image = image(&h);

    // The schema and the prices must exist before any usage is queued. Melt deploys no job without a service,
    // so the first deploy runs the seed and the prices jobs with the edge, and the edge is stopped at once.
    let schema_edge = h.edge(&image, &app_password, &token, "");
    let schema = h.spec(
        "platform-schema",
        &format!(
            "{}{}",
            seed(&h, &image, &admin),
            prices_job(&h, &image, &admin, redelivery::PRICES_JSON)
        ),
        &[schema_edge],
    );
    deploy_ok(&h, &schema);
    h.stop(&schema);

    // The scenario queues its dead workers' usage on the deployed database, then calls this closure. The closure
    // deploys the edge with its queue sweep every second, and the scenario then waits on that edge.
    let db = h.db("superfield_app");
    redelivery::replayed_usage_is_billed_once(&db, || {
        let edge = h.edge_named(
            "platform",
            h.edge_port,
            &image,
            &app_password,
            &token,
            "      PLATFORM_QUEUE_SWEEP_SECS: '1'\n",
            &[],
        );
        let spec = h.spec("platform-schema", "", &[edge]);
        deploy_ok(&h, &spec);
        h.target("platform", h.edge_port, &image)
    });
}

#[test]
fn criterion_4_a_restore_from_backup_serves_the_refs_on_the_deployed_edge() {
    let h = Host::new_tls();
    let Secrets {
        admin,
        token,
        app_password,
    } = init_host(&h);
    let image = image(&h);
    let edge = h.edge(&image, &app_password, &token, "");
    let spec = h.spec(
        "platform-restore",
        &seed(&h, &image, &admin),
        std::slice::from_ref(&edge),
    );
    deploy_ok(&h, &spec);
    let source = h.target("platform", h.edge_port, &image);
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
            let second = h.edge_named(
                "platform-restored",
                restored_port,
                &image,
                &app_password,
                &token,
                "",
                &[],
            );
            let both = h.spec("platform-restore", "", &[edge.clone(), second]);
            deploy_ok(&h, &both);
            let target = h.target("platform-restored", restored_port, &image);
            (target, h.data_volume("platform-restored"))
        },
    );
    h.stop(&spec);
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
