// release_confirms_cleanup.rs — no capacity or volume goes back without a confirmed cleanup.
//
// Canonical doc: crates/fastenv/docs/service-seam.md ("Every release confirms cleanup, as implemented").
//
// `Ledger::release` and the daemon's `detach_volumes` take a `recovery::CleanupProof`, which only a
// confirmed cleanup builds, so an incarnation's release without one does not compile. Two doors stay
// open by design, and this test names every caller of each, so a new one fails here until it is
// reviewed:
//   - `Ledger::release_uncgrouped`, for holders that own no cgroup (replicas, relay budgets, stream
//     slots, log spools, volumes). An incarnation never takes it.
//   - a volume store's `detach(owner, id, incarnation, liveness)`. The daemon's one caller sits in
//     `detach_volumes`, which takes the proof. The docker backend owns no cgroup and is exempt.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Files that may call `Ledger::release_uncgrouped`, and how many times. None holds an incarnation.
const UNCGROUPED: &[(&str, usize)] = &[
    ("log_pipeline.rs", 5), // work and cleanup headroom holders of the log spool
    ("quota/volume.rs", 2), // volume holders
    ("relay.rs", 3),        // relay budget holders
    ("reservations.rs", 3), // replica holders
    ("wire_streams.rs", 1), // stream slot holders
];

/// Files that may call a volume store's `detach(..)`, and how many times.
const DETACH: &[(&str, usize)] = &[
    ("docker/mod.rs", 1), // exempt: the docker backend owns no cgroup; journal liveness proves it
    ("wire_server.rs", 1), // inside `detach_volumes`, which takes the `CleanupProof`
];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read the source tree") {
        let p = e.expect("a source entry").path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Count, per file, the code lines that match `hit`. Comment lines are skipped.
fn count(files: &[(String, String)], hit: impl Fn(&str) -> bool) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for (rel, text) in files {
        let n = text
            .lines()
            .map(str::trim_start)
            .filter(|l| !l.starts_with("//"))
            .filter(|l| hit(l))
            .count();
        if n > 0 {
            found.insert(rel.clone(), n);
        }
    }
    found
}

fn uncgrouped_call(line: &str) -> bool {
    line.contains("release_uncgrouped(") && !line.contains("fn release_uncgrouped(")
}

/// A volume store's detach takes arguments. The eBPF loaders' `detach()` takes none.
fn volume_detach_call(line: &str) -> bool {
    line.match_indices(".detach(")
        .any(|(i, m)| !line[i + m.len()..].starts_with(')'))
}

fn crate_sources() -> Vec<(String, String)> {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src");
    let mut paths = Vec::new();
    sources(&root, &mut paths);
    assert!(paths.len() > 50, "the source tree was not found: {root:?}");
    paths
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (
                rel,
                std::fs::read_to_string(&p).expect("read a source file"),
            )
        })
        .collect()
}

fn want(list: &[(&str, usize)]) -> BTreeMap<String, usize> {
    list.iter().map(|(f, n)| ((*f).to_owned(), *n)).collect()
}

#[test]
fn only_holders_with_no_cgroup_release_without_a_cleanup_proof() {
    let files = crate_sources();
    assert_eq!(
        count(&files, uncgrouped_call),
        want(UNCGROUPED),
        "a new caller of Ledger::release_uncgrouped: an incarnation releases only with a CleanupProof"
    );
}

#[test]
fn every_volume_detach_is_the_proven_one_or_the_exempt_docker_backend() {
    let files = crate_sources();
    assert_eq!(
        count(&files, volume_detach_call),
        want(DETACH),
        "a new volume detach: route it through detach_volumes, which takes a CleanupProof"
    );
}

/// The scan itself catches a new caller, skips comments, and tells a volume detach from a loader's.
#[test]
fn the_scan_sees_a_new_caller_and_ignores_comments() {
    let files = vec![
        (
            "wire_server.rs".to_owned(),
            "    let _ = self.ledger.release_uncgrouped(inc.as_str());\n    // ledger.release_uncgrouped(x)\n"
                .to_owned(),
        ),
        (
            "guest_ebpf.rs".to_owned(),
            "        loader.detach();\n        let _ = vols.detach(&o, &id, inc, life);\n".to_owned(),
        ),
    ];
    assert_eq!(
        count(&files, uncgrouped_call),
        want(&[("wire_server.rs", 1)])
    );
    assert_eq!(
        count(&files, volume_detach_call),
        want(&[("guest_ebpf.rs", 1)])
    );
}
