//! testpg on another pinned image: `PGVECTOR_IMAGE`, the shared cluster of an image with the roles its seed creates,
//! the image's server programs, and the refusal of a reference with no digest (docs/design/runtime.md, "Other pinned
//! Postgres images").
//!
//! This file is its own test binary, so the shared pgvector cluster in it is the only one.

use melt_runtime::testpg::{
    server_programs, shared_image, start_image, StartError, TestPg, PGVECTOR_IMAGE,
};

#[test]
fn the_pgvector_image_carries_the_vector_extension() {
    let pg = start_image(PGVECTOR_IMAGE);
    let out = pg
        .psql("create extension vector; select '[1,2,3]'::vector <-> '[1,2,4]'::vector")
        .expect("vector works");
    assert_eq!(out.trim(), "1");
}

#[test]
fn a_reference_without_a_digest_is_refused() {
    match TestPg::start_image("registry-1.docker.io/pgvector/pgvector:pg16") {
        Err(StartError::Unavailable(m)) => assert!(m.contains("has no digest"), "{m}"),
        Err(e) => panic!("expected the tag to be refused by name, got {e}"),
        Ok(_) => panic!("a tag-only reference started a cluster"),
    }
}

#[test]
fn the_shared_cluster_tolerates_the_listed_roles_and_refuses_any_other() {
    const ROLES: &[&str] = &["seeded_cluster_role"];
    let cluster = shared_image(PGVECTOR_IMAGE, ROLES);
    // A seed that creates its cluster role, as Superfield's master seed creates superfield_admin.
    let seeded = cluster.database_from("seed", |c| {
        c.batch_execute("create role seeded_cluster_role nologin; create extension vector")
            .expect("seed");
    });
    let copy = cluster.database();
    drop((seeded, copy));
    assert!(
        std::ptr::eq(cluster, shared_image(PGVECTOR_IMAGE, ROLES)),
        "one shared cluster per image and roles"
    );

    cluster.psql("create role unlisted_role nologin").unwrap();
    let refused = std::panic::catch_unwind(|| cluster.database());
    cluster.psql("drop role unlisted_role").unwrap();
    let message = refused.expect_err("a role the seed did not create is refused");
    let text = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(text.contains("unlisted_role"), "{text}");
    assert!(!text.contains("seeded_cluster_role"), "{text}");
}

#[test]
fn the_server_programs_run_as_plain_programs_of_this_user() {
    let programs = server_programs(PGVECTOR_IMAGE).expect("server programs");
    let out = std::process::Command::new(programs.bin_dir.join("initdb"))
        .envs(programs.env.iter().map(|(k, v)| (k, v)))
        .arg("--version")
        .output()
        .expect("run initdb");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("initdb (PostgreSQL) 16."),
        "{out:?}"
    );
    assert!(programs.bin_dir.join("pg_basebackup").is_file());
}
