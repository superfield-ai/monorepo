// launcher_barrier.rs — the prepare barrier and the identity mapping of the launcher moved from Melt
// (feature fastenv-launcher-from-melt).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "Launcher moved from Melt, as implemented"
//   - docs/technical/runtime-architecture/04-fastenv-service.md and 07-credentials-ccsd.md
//
// These run on any host, with no grant. The barrier cases run through the fixture launcher `PlainHold`: a
// forked child that holds at the same barrier code fastenv-ns runs (`ns::hold_at_barrier`), with a real
// journal. They prove the barrier protocol and the journal authorization, not isolation. The same conformance
// through fastenv-ns under the host grant is `grant_host_the_prepare_barrier_holds_in_a_job` in grant_host.rs.
//
// Defeat runs, each here:
//   - `a_barrier_released_before_authorization_fails_the_conformance`: the fixture execs at once after
//     "prepared". The conformance fails `code-is-held-until-activation` by name.
//   - `a_root_fallback_fails_the_mapping_conformance`: a resolver that maps a root image to uid 0 instead of
//     refusing it. The conformance fails `root-image-is-refused` by name.

use fastenv::launcher::barrier::conformance::{self, Defeat, PlainHold};
use fastenv::launcher::mapping::{self, Ids};

fn scratch(tag: &str) -> tempfile::TempDir {
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("fastenv-barrier-{tag}-"))
        .tempdir_in(base)
        .unwrap()
}

fn invoking() -> Ids {
    // SAFETY: getuid and getgid cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    Ids { uid, gid }
}

#[test]
fn the_barrier_holds_until_a_journal_authorized_activation() {
    let d = scratch("ok");
    let launcher = PlainHold {
        dir: d.path().to_path_buf(),
        defeat: None,
    };
    let results = conformance::run(&launcher, &d.path().join("journal"));
    for (id, r) in &results {
        eprintln!("  {id:<48} {r:?}");
    }
    assert!(conformance::failures(&results).is_empty(), "{results:?}");
    let ids: Vec<&str> = results.iter().map(|(id, _)| *id).collect();
    assert_eq!(
        ids,
        [
            "code-is-held-until-activation",
            "release-needs-a-journal-authorized-activation",
            "authorized-release-execs-with-a-stable-pid",
            "closing-the-barrier-runs-no-code",
        ]
    );
    let asserted: u32 = results.iter().map(|(_, r)| *r.as_ref().unwrap()).sum();
    assert!(asserted >= 13, "{asserted} assertions");
}

#[test]
fn a_barrier_released_before_authorization_fails_the_conformance() {
    let d = scratch("defeat");
    let launcher = PlainHold {
        dir: d.path().to_path_buf(),
        defeat: Some(Defeat::ReleaseBeforeAuthorization),
    };
    let results = conformance::run(&launcher, &d.path().join("journal"));
    let failed = conformance::failures(&results);
    assert!(
        failed.contains(&"code-is-held-until-activation"),
        "{results:?}"
    );
    assert!(
        failed.contains(&"closing-the-barrier-runs-no-code"),
        "{results:?}"
    );
}

#[test]
fn the_mapping_resolver_passes_its_conformance() {
    let results = mapping::conformance::run(mapping::resolve, invoking());
    assert!(
        mapping::conformance::failures(&results).is_empty(),
        "{results:?}"
    );
}

#[test]
fn a_root_fallback_fails_the_mapping_conformance() {
    let defeated = mapping::conformance::defeated(mapping::conformance::Defeat::RootFallback);
    let results = mapping::conformance::run(defeated, invoking());
    let failed = mapping::conformance::failures(&results);
    assert!(failed.contains(&"root-image-is-refused"), "{results:?}");
    assert!(failed.contains(&"root-group-is-refused"), "{results:?}");
    // The cases that do not involve root still pass, so the failure is the fallback's alone.
    assert!(!failed.contains(&"multi-user-image-is-refused"));
    assert!(!failed.contains(&"non-zero-image-maps-to-the-invoking-host"));
}
