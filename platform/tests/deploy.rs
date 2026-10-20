//! Platform on a host, deployed by `melt deploy` onto melt-runtime's unprivileged tier: the API edge and its Git
//! worker (one image, the edge starts the worker), a digest-pinned OCI image, with no Kubernetes, no Docker daemon,
//! and no root. The proof is the whole loop an operator runs:
//!
//! 1. Postgres runs from melt-runtime's `testpg`: the digest-pinned image, as a plain process of this user.
//! 2. `melt init-host` creates the application roles and derives their passwords as files.
//! 3. `melt deploy` seeds the schema in a job, then starts Platform with its token and the application role's
//!    password mounted read-only. No secret is in any environment. The tier has no mount namespace, so Platform
//!    finds its mounts through `MELT_MOUNT_<TARGET>` (`melt_core::mount`) and the spec names in-container paths.
//! 4. A real `git` client creates, pushes, and clones through the deployed edge, and the registry row is in the
//!    deployed database.
//! 5. The same release again changes nothing.
//! 6. A broken release fails its health check, and the previous release is back, with its repositories.
//! 7. A good upgrade keeps the repositories on the volume.
//!
//! The test runs as an ordinary user. `melt` is capped to the unprivileged tier (`MELT_RUNTIME_TIER`), so it runs
//! the same way as root on a host that opts into root. A host that cannot give the tier (Landlock ABI 4 and a seccomp filter)
//! fails the test by name. It never skips. Each test process keeps its runtime root, layer cache, and scratch files
//! in its own directory under `target/melt-deploy-test/<pid>-<n>`, removed at the end; a crashed run's directory is
//! swept by the next run. The `melt` binary is built by this test unless `MELT_BIN` names one.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use melt_runtime::Digest;
use std::fs;

use deployed::*;
use melt_pg::Connection;
use support::*;

#[test]
fn platform_deploys_serves_git_rolls_back_a_bad_release_and_upgrades_on_melt_runtime() {
    let h = Host::new();
    let work = h.dir.join("work");

    // 1. Postgres, from melt-runtime's testpg: a plain process of this user from the digest-pinned image.

    // 2. init-host makes the roles and the password files.
    let Secrets {
        admin,
        token,
        app_password,
    } = init_host(&h);
    // 3. The release: a seed job, then the edge, on the unprivileged tier, which says so.
    let image1 = write_image(&h.layout, &platform_image("1")).digest;
    let release = |name: &str, digest: &Digest, env: &str| {
        h.spec(
            name,
            &h.seed_job(digest, &admin),
            &[h.edge(digest, &app_password, &token, env)],
        )
    };
    let r1 = release("platform-1", &image1, "");
    let run = h.deploy(&r1);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("launcher tier: unprivileged"),
        "{}",
        run.text
    );
    assert!(run.text.contains("isolation is weak"), "{}", run.text);
    assert!(run.text.contains("job seed: done"), "{}", run.text);
    assert!(
        run.text.contains("release platform-1 is running"),
        "{}",
        run.text
    );
    let (state, edge_pid, current) = h.service(&r1, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image1.to_string().as_str())
    );

    // No secret is in the edge's environment, and it runs as the invoking user: the tier has no user remap.
    let environ = fs::read(format!("/proc/{edge_pid}/environ")).unwrap();
    let environ = String::from_utf8_lossy(&environ).into_owned();
    assert!(!environ.contains(TOKEN), "the token is in the environment");
    assert!(
        environ.contains("PLATFORM_TOKEN_FILE=/run/secrets/token"),
        "{environ}"
    );
    let app_text = fs::read_to_string(&app_password).unwrap();
    assert!(
        !environ.contains(app_text.trim()),
        "the database password is in the environment"
    );
    let status = fs::read_to_string(format!("/proc/{edge_pid}/status")).unwrap();
    // SAFETY: geteuid takes no arguments.
    let me = unsafe { libc::geteuid() }.to_string();
    assert!(
        status
            .lines()
            .any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(1) == Some(me.as_str())),
        "{status}"
    );

    // 4. Git through the deployed edge, and the registry row in the deployed database.
    let agent = push_and_clone(&h.base(), None, &work, "blank", "first\n");
    let mut conn = Connection::connect(&h.db_options("superfield_app")).unwrap();
    let rows = conn
        .query(
            "select owner, name from repos where name = $1",
            &[Some("blank")],
        )
        .unwrap();
    assert_eq!(
        rows.rows,
        vec![vec![Some("acme".to_string()), Some("blank".to_string())]]
    );

    // 5. The same release again changes nothing.
    let again = h.deploy(&r1);
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(again.text.contains("nothing to change"), "{}", again.text);
    assert!(
        !again.text.contains("job seed"),
        "the seed job ran again: {}",
        again.text
    );
    assert_eq!(h.service(&r1, "platform").1, edge_pid);

    // 6. A release whose server cannot start never becomes healthy, so the old one is put back.
    let image2 = write_image(&h.layout, &platform_image("2")).digest;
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
    let (state, _, current) = h.service(&r1, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image1.to_string().as_str())
    );
    // The repositories were on the volume, so the old release still has them.
    clone_and_read(
        &h.base(),
        None,
        &work,
        &agent,
        "blank",
        "blank-after-rollback",
        "first\n",
    );
    let log = fs::read_to_string(h.root.join("deploy/deployments.jsonl")).unwrap();
    assert!(log.lines().last().unwrap().contains("rolled-back"), "{log}");

    // 7. The same upgrade without the fault goes through, and the data stays.
    let good = release("platform-2", &image2, "");
    let run = h.deploy(&good);
    assert_eq!(run.code, 0, "{}", run.text);
    let (state, _, current) = h.service(&good, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image2.to_string().as_str())
    );
    clone_and_read(
        &h.base(),
        None,
        &work,
        &agent,
        "blank",
        "blank-after-upgrade",
        "first\n",
    );
    push_and_clone(&h.base(), None, &work, "second", "second\n");

    h.stop(&good);
}
