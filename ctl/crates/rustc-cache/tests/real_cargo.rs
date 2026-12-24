//! The wrapper against a real cargo and a real rustc, on a scratch workspace
//! with no external dependencies (so it builds offline): which crates are
//! restored, which are recompiled, and that a restored build is the same
//! build.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn wrapper() -> &'static str {
    &*std::env::var("CARGO_BIN_EXE_forge-rustc-cache")
        .unwrap()
        .leak()
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("forge-rc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// core <- util <- app, leaf <- app. `leaf` is independent of core and util
/// and carries a warning.
fn workspace(root: &Path) {
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core\", \"util\", \"leaf\", \"app\"]\nresolver = \"2\"\n",
    );
    write(
        &root.join("core/Cargo.toml"),
        "[package]\nname = \"fcore\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    // Enough generated functions that the library clears the compression
    // threshold (small outputs are stored raw).
    let mut core = String::from("pub fn n() -> u32 { 41 }\n");
    for i in 0..400 {
        core.push_str(&format!(
            "pub fn filler_{i}(x: u32) -> u32 {{ x.wrapping_mul({i}).wrapping_add({}) }}\n",
            i * 7 + 1
        ));
    }
    write(&root.join("core/src/lib.rs"), &core);
    write(&root.join("util/Cargo.toml"), "[package]\nname = \"futil\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfcore = { path = \"../core\" }\n");
    write(
        &root.join("util/src/lib.rs"),
        "pub fn n() -> u32 { fcore::n() + 1 }\n",
    );
    write(
        &root.join("leaf/Cargo.toml"),
        "[package]\nname = \"fleaf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root.join("leaf/src/lib.rs"),
        "pub fn l() -> u32 {\n    let unused_marker = 1;\n    7\n}\n",
    );
    write(&root.join("app/Cargo.toml"), "[package]\nname = \"fapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfutil = { path = \"../util\" }\nfleaf = { path = \"../leaf\" }\n");
    write(
        &root.join("app/src/main.rs"),
        "fn main() { println!(\"{}\", futil::n() + fleaf::l()); }\n",
    );
}

struct Run {
    out: Output,
    hits: Vec<String>,
    misses: Vec<String>,
    /// Passthrough reasons, one per uncached invocation.
    passes: Vec<String>,
    /// Files restored per method across the hits.
    restored: forge_rustc_cache::store::RestoreCounts,
}

fn build(ws: &Path, target: &Path, store: Option<&Path>, envs: &[(&str, &str)]) -> Run {
    build_args(ws, target, store, envs, &[])
}

fn build_args(
    ws: &Path,
    target: &Path,
    store: Option<&Path>,
    envs: &[(&str, &str)],
    args: &[&str],
) -> Run {
    if let Some(s) = store {
        let _ = std::fs::remove_file(s.join("events.log"));
    }
    let mut c = Command::new("cargo");
    c.arg("build")
        .arg("--manifest-path")
        .arg(ws.join("Cargo.toml"))
        .args(args)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", wrapper())
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("FORGE_RUSTC_CACHE_DIR")
        // The hand-run CI command names the host store read-only; a hit
        // from it would hide what this test's own store does.
        .env_remove("FORGE_RUSTC_CACHE_READ_ONLY_DIR")
        // The CI command exports a per-run event file and a wrapper for its own
        // cargo calls; a test measures its own builds, never the outer run's.
        .env_remove("FORGE_RUSTC_CACHE_EVENTS")
        .env_remove("FORGE_RUSTC_CACHE_REMAP")
        // An outer build may turn linking off; a test says so itself.
        .env_remove("FORGE_RUSTC_CACHE_RESTORE")
        .env_remove("RUSTC_WORKSPACE_WRAPPER");
    if let Some(s) = store {
        c.env("FORGE_RUSTC_CACHE_DIR", s);
    }
    for (k, v) in envs {
        c.env(k, v);
    }
    let out = c.output().expect("cargo runs");
    assert!(
        out.status.success(),
        "cargo build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut hits = Vec::new();
    let mut misses = Vec::new();
    let mut passes = Vec::new();
    let mut restored = Default::default();
    if let Some(s) = store {
        let log = std::fs::read_to_string(s.join("events.log")).unwrap_or_default();
        restored = forge_rustc_cache::stats::counts(&log).restored;
        for line in log.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            match f.first().copied() {
                Some("hit") => hits.push(f[1].to_string()),
                Some("miss") => misses.push(f[1].to_string()),
                Some("pass") => passes.push(f[1].to_string()),
                _ => {}
            }
        }
        hits.sort();
        misses.sort();
    }
    Run {
        out,
        hits,
        misses,
        passes,
        restored,
    }
}

fn run_app(target: &Path) -> String {
    let out = Command::new(target.join("debug/fapp")).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn find_rlib(target: &Path, krate: &str) -> PathBuf {
    std::fs::read_dir(target.join("debug/deps"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("lib{krate}-")) && n.ends_with(".rlib"))
        })
        .unwrap_or_else(|| panic!("no rlib for {krate}"))
}

#[test]
fn a_fresh_target_restores_every_library_and_the_result_is_the_same_build() {
    let dir = scratch("restore");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    let t1 = dir.join("t1");
    let cold = build(&ws, &t1, Some(&store), &[]);
    assert_eq!(
        cold.misses,
        vec!["fcore", "fleaf", "futil"],
        "{:?}",
        cold.hits
    );
    assert!(cold.hits.is_empty());
    assert_eq!(run_app(&t1), "49");
    let before = std::fs::read(find_rlib(&t1, "fcore")).unwrap();
    std::fs::remove_dir_all(&t1).unwrap();

    let t2 = dir.join("t2");
    let warm = build(&ws, &t2, Some(&store), &[]);
    assert_eq!(
        warm.hits,
        vec!["fcore", "fleaf", "futil"],
        "misses: {:?}",
        warm.misses
    );
    assert!(warm.misses.is_empty());
    assert_eq!(run_app(&t2), "49");
    assert_eq!(
        std::fs::read(find_rlib(&t2, "fcore")).unwrap(),
        before,
        "restored library differs"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_changed_source_recompiles_that_crate_and_its_dependents_and_nothing_else() {
    let dir = scratch("invalidate");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    build(&ws, &dir.join("t1"), Some(&store), &[]);

    // The leaf changes: only it recompiles.
    write(
        &ws.join("leaf/src/lib.rs"),
        "pub fn l() -> u32 {\n    let unused_marker = 1;\n    8\n}\n",
    );
    let r = build(&ws, &dir.join("t2"), Some(&store), &[]);
    assert_eq!(r.misses, vec!["fleaf"], "hits {:?}", r.hits);
    assert_eq!(r.hits, vec!["fcore", "futil"]);
    assert_eq!(run_app(&dir.join("t2")), "50");

    // The root of the chain changes: it and its dependent recompile, the
    // independent leaf is restored.
    write(&ws.join("core/src/lib.rs"), "pub fn n() -> u32 { 100 }\n");
    let r = build(&ws, &dir.join("t3"), Some(&store), &[]);
    assert_eq!(r.misses, vec!["fcore", "futil"], "hits {:?}", r.hits);
    assert_eq!(r.hits, vec!["fleaf"]);
    assert_eq!(run_app(&dir.join("t3")), "109");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_flag_or_a_package_version_change_misses_and_an_irrelevant_variable_does_not() {
    let dir = scratch("keys");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    build(&ws, &dir.join("t1"), Some(&store), &[]);

    let r = build(
        &ws,
        &dir.join("t2"),
        Some(&store),
        &[("RUSTFLAGS", "-C opt-level=1")],
    );
    assert_eq!(
        r.misses,
        vec!["fcore", "fleaf", "futil"],
        "a flag must change every key"
    );

    // Variables cargo sets for the build but rustc never reads leave keys alone.
    let r = build(
        &ws,
        &dir.join("t3"),
        Some(&store),
        &[("CARGO_BUILD_JOBS", "1"), ("UNRELATED_VAR", "x")],
    );
    assert_eq!(
        r.hits,
        vec!["fcore", "fleaf", "futil"],
        "misses {:?}",
        r.misses
    );

    write(
        &ws.join("core/Cargo.toml"),
        "[package]\nname = \"fcore\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
    );
    let r = build(&ws, &dir.join("t4"), Some(&store), &[]);
    assert!(r.misses.contains(&"fcore".to_string()), "{:?}", r.misses);
    assert!(
        r.misses.contains(&"futil".to_string()),
        "a dependent of a changed crate must miss: {:?}",
        r.misses
    );
    assert_eq!(r.hits, vec!["fleaf"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A warning names a file the reader has, compiled or restored: what the
/// store holds is normalised (`ci-host-store-keys-match-paths`), so both the
/// stream of a real compile and the replay of a hit are turned back into
/// this side's paths before anything sees them.
#[test]
fn a_restored_build_still_shows_the_compilers_warnings() {
    let dir = scratch("warnings");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    let cold = build(&ws, &dir.join("t1"), Some(&store), &[]);
    let said = |r: &Run| String::from_utf8_lossy(&r.out.stderr).into_owned();
    let text = said(&cold);
    assert!(text.contains("unused_marker"), "{text}");
    // Cargo gives a workspace member a relative input path, which no
    // mapping matches, so the warning reads exactly as it always did.
    assert!(
        text.contains("leaf/src/lib.rs"),
        "the warning does not name the file: {text}"
    );
    assert!(
        !text.contains("/forge/"),
        "a token reached the reader: {text}"
    );
    let warm = build(&ws, &dir.join("t2"), Some(&store), &[]);
    assert_eq!(warm.hits, vec!["fcore", "fleaf", "futil"]);
    let text = said(&warm);
    assert!(
        text.contains("unused_marker"),
        "a restored crate must replay its warnings: {text}"
    );
    assert!(
        text.contains("leaf/src/lib.rs"),
        "a replayed warning does not name the file: {text}"
    );
    assert!(
        !text.contains("/forge/"),
        "a token reached the reader: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A build script's generated source sits in the build directory, so its
/// path reaches rustc absolute and rustc embeds it. The entry stores that
/// path as the build-directory root (`ci-host-store-keys-match-paths`),
/// while every warning about it — compiled or replayed from the store —
/// names the file on this disk.
#[test]
fn a_warning_about_a_generated_source_names_this_side_and_stores_the_root() {
    let dir = scratch("generated");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    write(
        &ws.join("Cargo.toml"),
        "[package]\nname = \"fgen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("build.rs"),
        "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n             std::fs::write(format!(\"{out}/gen.rs\"), \"pub fn g() -> u32 {\\n             let generated_marker = 1;\\n    3\\n}\\n\").unwrap();\n}\n",
    );
    write(
        &ws.join("src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n",
    );
    let target = dir.join("t1");
    let cold = build(&ws, &target, Some(&store), &[]);
    assert_eq!(cold.misses, vec!["fgen"], "hits {:?}", cold.hits);
    let text = String::from_utf8_lossy(&cold.out.stderr).into_owned();
    let generated = std::fs::read_dir(target.join("debug/build"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("out/gen.rs"))
        .find(|p| p.is_file())
        .expect("a generated source");
    assert!(
        text.contains("generated_marker") && text.contains(&generated.display().to_string()),
        "the warning does not name the generated file: {text}"
    );
    assert!(
        !text.contains("/forge/"),
        "a token reached the reader: {text}"
    );

    // What the store holds names the root, not this machine.
    let meta = std::fs::read_dir(store.join("entries"))
        .unwrap()
        .flatten()
        .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
        .map(|e| e.path().join("meta.json"))
        .find(|p| p.is_file())
        .expect("one entry");
    let meta = std::fs::read_to_string(meta).unwrap();
    assert!(
        meta.contains("/forge/target/debug/build/")
            && !meta.contains(&target.display().to_string()),
        "the entry names this machine: {meta}"
    );

    // Restored into the same build directory: a hit, and the replayed
    // warning names the file again.
    std::fs::remove_dir_all(target.join("debug/deps")).unwrap();
    let warm = build(&ws, &target, Some(&store), &[]);
    assert_eq!(warm.hits, vec!["fgen"], "misses {:?}", warm.misses);
    let text = String::from_utf8_lossy(&warm.out.stderr).into_owned();
    assert!(
        text.contains("generated_marker") && text.contains(&generated.display().to_string()),
        "the replayed warning does not name the generated file: {text}"
    );
    assert!(
        !text.contains("/forge/"),
        "a token reached the reader: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rebuilding_after_a_restore_never_writes_through_into_the_store() {
    let dir = scratch("integrity");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    // Uncompressed entries are the ones a restore hardlinks, so the one case
    // where a write could reach the store.
    let raw = [("FORGE_RUSTC_CACHE_COMPRESS", "0")];
    build(&ws, &dir.join("t1"), Some(&store), &raw);
    let stored = std::fs::read_dir(store.join("entries"))
        .unwrap()
        .flatten()
        .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
        .flat_map(|e| std::fs::read_dir(e.path()).unwrap().flatten())
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|x| x == "rlib"))
        .map(|p| (p.clone(), std::fs::read(&p).unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(stored.len(), 3);
    // Restore into a fresh target (hardlinked on this filesystem), then change
    // a source so rustc rewrites that crate's outputs in place.
    build(&ws, &dir.join("t2"), Some(&store), &raw);
    write(&ws.join("core/src/lib.rs"), "pub fn n() -> u32 { 5 }\n");
    build(&ws, &dir.join("t2"), Some(&store), &raw);
    assert_eq!(run_app(&dir.join("t2")), "13");
    for (path, bytes) in stored {
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "{} was modified",
            path.display()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_incomplete_entry_is_ignored_and_then_repaired() {
    let dir = scratch("incomplete");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    build(&ws, &dir.join("t1"), Some(&store), &[]);
    // Remove one output from the util entry: it is no longer complete.
    let util_rlib = std::fs::read_dir(store.join("entries"))
        .unwrap()
        .flatten()
        .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
        .flat_map(|e| std::fs::read_dir(e.path()).unwrap().flatten())
        .map(|f| f.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("libfutil-") && n.contains(".rlib"))
        })
        .expect("util entry");
    std::fs::remove_file(&util_rlib).unwrap();
    let r = build(&ws, &dir.join("t2"), Some(&store), &[]);
    assert_eq!(r.misses, vec!["futil"], "hits {:?}", r.hits);
    assert!(util_rlib.is_file(), "the entry was not repaired");
    let r = build(&ws, &dir.join("t3"), Some(&store), &[]);
    assert_eq!(
        r.hits,
        vec!["fcore", "fleaf", "futil"],
        "misses {:?}",
        r.misses
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_simultaneous_builds_into_one_store_both_succeed_and_leave_no_partial_state() {
    let dir = scratch("concurrent");
    let store = dir.join("store");
    let (a, b) = (dir.join("a"), dir.join("b"));
    workspace(&a);
    workspace(&b);
    let (ta, tb) = (dir.join("ta"), dir.join("tb"));
    let (s1, s2) = (store.clone(), store.clone());
    let (a2, b2) = (a.clone(), b.clone());
    let h1 = std::thread::spawn(move || build(&a2, &ta, Some(&s1), &[]).out.status.success());
    let h2 = std::thread::spawn(move || build(&b2, &tb, Some(&s2), &[]).out.status.success());
    assert!(h1.join().unwrap() && h2.join().unwrap());
    let leftovers = std::fs::read_dir(store.join("tmp"))
        .map(|rd| rd.flatten().count())
        .unwrap_or(0);
    assert_eq!(leftovers, 0, "temporary directories were left behind");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_a_store_the_wrapper_is_a_transparent_passthrough() {
    let dir = scratch("passthrough");
    let ws = dir.join("ws");
    workspace(&ws);
    let r = build(&ws, &dir.join("t1"), None, &[]);
    assert!(r.out.status.success());
    assert_eq!(run_app(&dir.join("t1")), "49");
    assert!(!dir.join("store").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

fn stored_bytes(store: &Path) -> u64 {
    fn walk(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| {
                        let p = e.path();
                        if p.is_dir() {
                            walk(&p)
                        } else {
                            e.metadata().map(|m| m.len()).unwrap_or(0)
                        }
                    })
                    .sum()
            })
            .unwrap_or(0)
    }
    walk(&store.join("entries"))
}

#[test]
fn compressed_entries_are_smaller_and_restore_byte_identical_builds() {
    let dir = scratch("compress");
    let (ws, store_z, store_raw) = (dir.join("ws"), dir.join("store-z"), dir.join("store-raw"));
    workspace(&ws);
    // The same cold build into a compressing and a raw store.
    let z_env = [("FORGE_RUSTC_CACHE_COMPRESS", "1")];
    build(&ws, &dir.join("t1"), Some(&store_z), &z_env);
    build(
        &ws,
        &dir.join("t2"),
        Some(&store_raw),
        &[("FORGE_RUSTC_CACHE_COMPRESS", "0")],
    );
    let (z, raw) = (stored_bytes(&store_z), stored_bytes(&store_raw));
    assert!(
        z * 10 < raw * 8,
        "compression saved too little: {z} vs {raw}"
    );
    let before = std::fs::read(find_rlib(&dir.join("t1"), "fcore")).unwrap();
    std::fs::remove_dir_all(dir.join("t1")).unwrap();
    let warm = build(&ws, &dir.join("t3"), Some(&store_z), &z_env);
    assert_eq!(
        warm.hits,
        vec!["fcore", "fleaf", "futil"],
        "misses {:?}",
        warm.misses
    );
    assert_eq!(
        std::fs::read(find_rlib(&dir.join("t3"), "fcore")).unwrap(),
        before
    );
    assert_eq!(run_app(&dir.join("t3")), "49");
    // Entries written raw by an earlier version are still read.
    std::fs::remove_dir_all(dir.join("t3")).unwrap();
    let raw_hit = build(
        &ws,
        &dir.join("t4"),
        Some(&store_raw),
        &[("FORGE_RUSTC_CACHE_COMPRESS", "0")],
    );
    assert_eq!(
        raw_hit.hits,
        vec!["fcore", "fleaf", "futil"],
        "misses {:?}",
        raw_hit.misses
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ci-build-footprint-budget`, the regression guard: a CI-profile build
/// (incremental off) writes no incremental state, and a second checkout of
/// identical content adds nothing to the persistent store — the footprint
/// does not grow with the number of worktrees. Test executables and the
/// target directory are not persistent here, so they are not counted.
#[test]
fn identical_checkouts_share_one_store_and_a_ci_build_writes_no_incremental_state() {
    let dir = scratch("footprint-guard");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    let first = build(&ws, &dir.join("t1"), Some(&store), &[]);
    assert!(
        !first.passes.iter().any(|r| r == "incremental"),
        "an incremental compile reached the wrapper: {:?}",
        first.passes
    );
    assert!(
        !has_files(&dir.join("t1/debug/incremental")),
        "incremental state was written"
    );
    let after_first = stored_bytes(&store);
    assert!(after_first > 0);
    std::fs::remove_dir_all(dir.join("t1")).unwrap();
    // Many identical "checkouts": the same content at the same path.
    for n in 2..6 {
        let target = dir.join(format!("t{n}"));
        let run = build(&ws, &target, Some(&store), &[]);
        assert_eq!(
            run.hits,
            vec!["fcore", "fleaf", "futil"],
            "misses {:?}",
            run.misses
        );
        assert!(!has_files(&target.join("debug/incremental")));
        std::fs::remove_dir_all(&target).unwrap();
    }
    assert_eq!(
        stored_bytes(&store),
        after_first,
        "four more identical checkouts grew the persistent store"
    );
    // The control: incremental on is visible to the wrapper and refused by it.
    let inc = build(
        &ws,
        &dir.join("tinc"),
        Some(&store),
        &[("CARGO_INCREMENTAL", "1")],
    );
    assert!(
        inc.passes.iter().any(|r| r == "incremental"),
        "{:?}",
        inc.passes
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ci-host-store-keys-match-paths`: two checkouts of identical content at
/// different paths share every library, and what they share names the
/// workspace root rather than either path. `FORGE_RUSTC_CACHE_REMAP=0` is
/// the way back: raw paths in the key, nothing added to rustc, so the second
/// checkout compiles everything again.
#[test]
fn two_checkout_paths_share_libraries_unless_the_normalisation_is_turned_off() {
    let dir = scratch("checkout-paths");
    let (a, b) = (dir.join("a/ws"), dir.join("b-longer/ws"));
    workspace(&a);
    workspace(&b);

    let store = dir.join("store");
    let first = build(&a, &dir.join("ta"), Some(&store), &[]);
    assert_eq!(first.misses, vec!["fcore", "fleaf", "futil"]);
    let tb = dir.join("tb");
    let second = build(&b, &tb, Some(&store), &[]);
    assert_eq!(
        second.hits,
        vec!["fcore", "fleaf", "futil"],
        "misses {:?}",
        second.misses
    );
    assert_eq!(run_app(&tb), "49");
    let bytes = std::fs::read(find_rlib(&tb, "fcore")).unwrap();
    let names = |needle: &str| {
        let n = needle.as_bytes();
        bytes.windows(n.len()).any(|w| w == n)
    };
    assert!(names("/forge/workspace"), "the output names no root");
    assert!(
        !names(&a.display().to_string()) && !names(&b.display().to_string()),
        "the output names the checkout it was compiled in"
    );

    // The opt-out: the path is back in the key, so nothing is shared, and
    // rustc is given no mapping at all.
    let raw_store = dir.join("store-raw");
    let off = [("FORGE_RUSTC_CACHE_REMAP", "0")];
    let first = build(&a, &dir.join("ra"), Some(&raw_store), &off);
    assert_eq!(first.misses, vec!["fcore", "fleaf", "futil"]);
    let rb = dir.join("rb");
    let second = build(&b, &rb, Some(&raw_store), &off);
    assert_eq!(
        second.misses,
        vec!["fcore", "fleaf", "futil"],
        "hits {:?}",
        second.hits
    );
    let bytes = std::fs::read(find_rlib(&rb, "fcore")).unwrap();
    let n = b"/forge/";
    assert!(
        !bytes.windows(n.len()).any(|w| w == n),
        "the opt-out still remapped the output"
    );
    assert_eq!(run_app(&rb), "49");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Cargo creates an empty `incremental` directory even when incremental
/// compilation is off; what matters is that nothing is written into it.
fn has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                let p = e.path();
                p.is_file() || has_files(&p)
            })
        })
        .unwrap_or(false)
}

// ---- rustc-cache-restore-by-link ----

/// Sum of the sizes of files under `dir` whose inode is not in `known`;
/// every counted inode joins `known`, so a file linked twice counts once.
fn new_bytes(dir: &Path, known: &mut std::collections::HashSet<(u64, u64)>) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let m = std::fs::symlink_metadata(&p).unwrap();
        if m.is_dir() {
            total += new_bytes(&p, known);
        } else if m.is_file() && known.insert((m.dev(), m.ino())) {
            total += m.len();
        }
    }
    total
}

/// Disk the second target dir adds beyond the first target dir and the
/// store, and the first dir's size: the scout's controlled comparison, with
/// the scratch workspace standing in for sf-notify (offline, no registry).
fn second_worktree_added(name: &str, envs: &[(&str, &str)]) -> (u64, u64, Run) {
    let dir = scratch(name);
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    // The libraries only: a linked executable is written by the linker, not
    // restored, and in the scout's sf-notify tree the libraries dominate.
    let libs = ["-p", "fcore", "-p", "futil", "-p", "fleaf"];
    build_args(&ws, &dir.join("t1"), Some(&store), envs, &libs);
    let mut known = std::collections::HashSet::new();
    let first = new_bytes(&dir.join("t1"), &mut known);
    new_bytes(&store, &mut known);
    let second = build_args(&ws, &dir.join("t2"), Some(&store), envs, &libs);
    let added = new_bytes(&dir.join("t2"), &mut known);
    let _ = std::fs::remove_dir_all(&dir);
    (added, first, second)
}

/// Each library is linked. Its `.rmeta` is a private copy, because cargo
/// needs one output with a new time and a linked file's time is shared
/// (`rustc-cache-restore-changes-files-a-linker-reads`).
#[test]
fn a_second_worktree_links_every_library_and_adds_under_a_third_of_the_first() {
    let (added, first, second) = second_worktree_added("added-link", &[]);
    assert_eq!(second.misses.len(), 0, "misses {:?}", second.misses);
    eprintln!("second worktree added {added} of {first} bytes");
    assert!(
        added * 3 < first,
        "the second worktree added {added} bytes of {first}"
    );
    assert!(
        second.restored.reflink + second.restored.hardlink >= 3 && second.restored.copy <= 3,
        "restore methods: {:?}",
        second.restored
    );
}

/// The defeat run: with linking off every restored artifact is a copy and
/// the disk added returns to a large share of the first target dir.
#[test]
fn defeat_copy_mode_brings_the_added_disk_back_to_the_copy_cost() {
    let (added, first, second) = second_worktree_added(
        "added-copy",
        &[
            ("FORGE_RUSTC_CACHE_RESTORE", "copy"),
            ("FORGE_RUSTC_CACHE_COMPRESS", "0"),
        ],
    );
    eprintln!("copy mode: second worktree added {added} of {first} bytes");
    assert!(
        added * 10 >= first * 5,
        "copy mode added only {added} bytes of {first}: the linking test cannot fail"
    );
    assert!(second.restored.copy > 0 && second.restored.hardlink + second.restored.reflink == 0);
}

#[test]
fn a_linked_artifact_cannot_be_overwritten_and_a_tampered_entry_is_rejected() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("tamper");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    build(&ws, &dir.join("t1"), Some(&store), &[]);
    let stored = |krate: &str| -> PathBuf {
        std::fs::read_dir(store.join("entries"))
            .unwrap()
            .flatten()
            .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
            .flat_map(|e| std::fs::read_dir(e.path()).unwrap().flatten())
            .map(|f| f.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&format!("lib{krate}-")) && n.ends_with(".rlib"))
            })
            .expect("stored rlib")
    };
    let entry_file = stored("fcore");
    let good = std::fs::read(&entry_file).unwrap();
    let hit = build(&ws, &dir.join("t2"), Some(&store), &[]);
    assert!(hit.misses.is_empty());
    // Overwriting through the target dir is refused (skipped as root, which
    // ignores modes) and the store entry is unchanged.
    let linked = find_rlib(&dir.join("t2"), "fcore");
    let is_link = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&linked).unwrap().ino() == std::fs::metadata(&entry_file).unwrap().ino()
    };
    if is_link {
        let r = std::fs::OpenOptions::new().write(true).open(&linked);
        let root = unsafe { libc::geteuid() } == 0;
        assert!(root || r.is_err(), "a linked artifact opened for writing");
        assert_eq!(std::fs::read(&entry_file).unwrap(), good);
        // Defeat: make it writable and corrupt it through the target dir.
        let mut perm = std::fs::metadata(&linked).unwrap().permissions();
        perm.set_mode(0o644);
        std::fs::set_permissions(&linked, perm).unwrap();
        std::fs::write(&linked, b"corrupt").unwrap();
        assert_eq!(std::fs::read(&entry_file).unwrap(), b"corrupt");
        // The next hit sees a writable store file, rejects the entry and
        // recompiles it: the store holds the good bytes again.
        let again = build(&ws, &dir.join("t3"), Some(&store), &[]);
        assert!(
            again.misses.contains(&"fcore".to_string()),
            "{:?}",
            again.misses
        );
        assert_eq!(std::fs::read(stored("fcore")).unwrap(), good);
        assert_eq!(run_app(&dir.join("t3")), "49");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `rustc-cache-writable-store-files-never-heal`: a chmod in a target dir
/// reaches a store file through a hardlink. A reader of that store through
/// `FORGE_RUSTC_CACHE_READ_ONLY_DIR` records `restore-failed` with the
/// `writable` kind and leaves the entry alone; the host's eviction pass
/// removes it, and the next host build stores it read-only again, so the
/// reader hits. Defeat run: without the writable sweep in `evict` the entry
/// stays and the last read-only build still fails its restore.
#[test]
fn a_writable_entry_fails_a_read_only_restore_by_kind_and_the_host_pass_heals_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("writable-ro");
    let (ws, host) = (dir.join("ws"), dir.join("host"));
    workspace(&ws);
    let raw = [("FORGE_RUSTC_CACHE_COMPRESS", "0")];
    build(&ws, &dir.join("t1"), Some(&host), &raw);
    let stored = || -> Option<PathBuf> {
        std::fs::read_dir(host.join("entries"))
            .unwrap()
            .flatten()
            .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
            .flat_map(|e| std::fs::read_dir(e.path()).unwrap().flatten())
            .map(|f| f.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libfcore-") && n.ends_with(".rlib"))
            })
    };
    let file = stored().expect("stored fcore rlib");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    let host_str = host.to_str().unwrap();
    let ro = [
        ("FORGE_RUSTC_CACHE_COMPRESS", "0"),
        ("FORGE_RUSTC_CACHE_READ_ONLY_DIR", host_str),
    ];
    let own = dir.join("own1");
    let r = build(&ws, &dir.join("t2"), Some(&own), &ro);
    assert!(r.misses.contains(&"fcore".to_string()), "{:?}", r.hits);
    let log = std::fs::read_to_string(own.join("events.log")).unwrap();
    let failed: Vec<Vec<&str>> = log
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .filter(|f| f[0] == "pass" && f[1] == "restore-failed")
        .collect();
    assert_eq!(failed.len(), 1, "{log}");
    assert_eq!(failed[0][2], "fcore");
    assert_eq!(failed[0].get(4).copied(), Some("read-only"), "{log}");
    assert_eq!(failed[0].get(5).copied(), Some("writable"), "{log}");
    let counts = forge_rustc_cache::stats::counts(&log);
    assert_eq!(counts.restore_failed["writable"], 1);
    assert!(
        stored().is_some(),
        "a reader of a read-only store removed its entry"
    );

    let pass = forge_rustc_cache::evict::evict(&host, u64::MAX);
    // After the host pass a read-only reader no longer meets the entry.
    let r = build(&ws, &dir.join("t2b"), Some(&dir.join("own1b")), &ro);
    assert!(
        !r.passes.contains(&"restore-failed".to_string()),
        "a read-only restore still fails after the host pass: {pass:?}"
    );
    assert_eq!(pass.removed_writable, 1, "{pass:?}");
    assert!(stored().is_none(), "the host pass kept the writable entry");

    let again = build(&ws, &dir.join("t3"), Some(&host), &raw);
    assert!(
        again.misses.contains(&"fcore".to_string()),
        "hits {:?}",
        again.hits
    );
    let mode = std::fs::metadata(stored().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o444, "stored again as {mode:o}");

    let own = dir.join("own2");
    let r = build(&ws, &dir.join("t4"), Some(&own), &ro);
    assert!(
        r.hits.contains(&"fcore".to_string()),
        "misses {:?}",
        r.misses
    );
    assert!(!r.passes.contains(&"restore-failed".to_string()));
    assert_eq!(run_app(&dir.join("t4")), "49");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `loop-compile-store-read-only-for-hand-runs`: whoever can write the store
/// chooses an entry's output names. An entry naming `../x` or an absolute
/// path is refused, so nothing outside the out-dir is written or deleted,
/// the crate compiles, and the store holds a good entry again.
#[test]
fn an_entry_naming_a_parent_or_absolute_output_is_refused_and_removed() {
    let dir = scratch("plain-names");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    build(&ws, &dir.join("t1"), Some(&store), &[]);
    let meta_of = |krate: &str| -> PathBuf {
        std::fs::read_dir(store.join("entries"))
            .unwrap()
            .flatten()
            .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
            .filter(|e| e.path().is_dir())
            .map(|e| e.path().join("meta.json"))
            .find(|m| {
                std::fs::read_to_string(m).is_ok_and(|t| {
                    serde_json::from_str::<serde_json::Value>(&t)
                        .is_ok_and(|v| v["crate_name"] == krate)
                })
            })
            .unwrap_or_else(|| panic!("no entry for {krate}"))
    };
    let add_output = |meta: &Path, name: &str| {
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(meta).unwrap()).unwrap();
        v["outputs"].as_array_mut().unwrap().push(name.into());
        std::fs::write(meta, serde_json::to_vec(&v).unwrap()).unwrap();
    };
    // fleaf names a parent: an unchecked join reads `entries/<aa>/escape`
    // and writes `<target>/debug/escape`, outside `deps/`.
    let leaf_meta = meta_of("fleaf");
    std::fs::write(leaf_meta.parent().unwrap().join("../escape"), b"planted").unwrap();
    add_output(&leaf_meta, "../escape");
    // fcore names an absolute file: an unchecked restore deletes it.
    let victim = dir.join("victim");
    std::fs::write(&victim, b"keep").unwrap();
    let core_meta = meta_of("fcore");
    add_output(&core_meta, victim.to_str().unwrap());

    let t2 = dir.join("t2");
    let r = build(&ws, &t2, Some(&store), &[]);
    assert!(
        !t2.join("debug/escape").exists(),
        "a restore wrote outside the out-dir"
    );
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        b"keep",
        "a restore deleted a file"
    );
    for krate in ["fcore", "fleaf"] {
        assert!(
            r.misses.contains(&krate.to_string()),
            "{krate} hit: {:?}",
            r.hits
        );
    }
    assert_eq!(run_app(&t2), "49");
    // Removed: each entry was replaced by one naming only plain files.
    for krate in ["fcore", "fleaf"] {
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(meta_of(krate)).unwrap()).unwrap();
        for o in v["outputs"].as_array().unwrap() {
            let o = o.as_str().unwrap();
            assert!(
                forge_rustc_cache::store::plain_output_name(o),
                "{krate} kept {o}"
            );
        }
    }
    let r = build(&ws, &dir.join("t3"), Some(&store), &[]);
    assert_eq!(
        r.hits,
        vec!["fcore", "fleaf", "futil"],
        "misses {:?}",
        r.misses
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ctl-rustc-cache-out-dir-content-key`: a crate that includes its build
/// script's output is keyed by that output's content, not by where the
/// build directory sits.
fn out_dir_workspace(ws: &Path, generated: &str) {
    write(
        &ws.join("Cargo.toml"),
        "[package]\nname = \"fout\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("build.rs"),
        &format!(
            "fn main() {{\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    std::fs::write(format!(\"{{out}}/gen.rs\"), {generated:?}).unwrap();\n}}\n"
        ),
    );
    write(
        &ws.join("src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n",
    );
}

#[test]
fn a_second_build_dir_with_the_same_build_script_output_hits() {
    let dir = scratch("outdir-hit");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    out_dir_workspace(&ws, "pub fn g() -> u32 { 3 }\n");
    let cold = build(&ws, &dir.join("t1"), Some(&store), &[]);
    assert_eq!(cold.misses, vec!["fout"], "hits {:?}", cold.hits);
    let warm = build(&ws, &dir.join("t2"), Some(&store), &[]);
    assert_eq!(warm.hits, vec!["fout"], "misses {:?}", warm.misses);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Defeat: a changed build script output misses, and keying on the path
/// again (`FORGE_RUSTC_CACHE_OUT_DIR=path`) makes the cross-directory build
/// miss, which is what the hit test above guards.
#[test]
fn a_changed_build_script_output_misses_and_path_keying_does_not_cross_dirs() {
    let dir = scratch("outdir-defeat");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    out_dir_workspace(&ws, "pub fn g() -> u32 { 3 }\n");
    let cold = build(&ws, &dir.join("t1"), Some(&store), &[]);
    assert_eq!(cold.misses, vec!["fout"]);

    out_dir_workspace(&ws, "pub fn g() -> u32 { 4 }\n");
    let changed = build(&ws, &dir.join("t2"), Some(&store), &[]);
    assert_eq!(changed.misses, vec!["fout"], "hits {:?}", changed.hits);

    let path_keyed = &[("FORGE_RUSTC_CACHE_OUT_DIR", "path")];
    let a = build(&ws, &dir.join("t3"), Some(&store), path_keyed);
    assert_eq!(a.misses, vec!["fout"], "hits {:?}", a.hits);
    let b = build(&ws, &dir.join("t4"), Some(&store), path_keyed);
    assert_eq!(
        b.misses,
        vec!["fout"],
        "path keying crossed dirs: {:?}",
        b.hits
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- rustc-cache-restore-changes-files-a-linker-reads ----

/// `workspace`, with a build script in `core` that runs in every build dir.
/// Cargo then holds a file newer than anything the store has, so a restored
/// library is fresh only if the restore gave it a time of its own.
fn workspace_with_build_script(ws: &Path) {
    workspace(ws);
    write(&ws.join("core/build.rs"), "fn main() {}\n");
}

/// Every file cargo's `deps` directory holds, with its modification time.
fn times(target: &Path) -> std::collections::BTreeMap<PathBuf, std::time::SystemTime> {
    std::fs::read_dir(target.join("debug/deps"))
        .unwrap()
        .flatten()
        .map(|e| (e.path(), e.metadata().unwrap().modified().unwrap()))
        .collect()
}

/// Build again and require that cargo ran no compiler at all.
fn assert_fresh(ws: &Path, target: &Path, store: &Path) {
    let r = build_args(ws, target, Some(store), &[], &["-v"]);
    let said = String::from_utf8_lossy(&r.out.stderr);
    assert!(
        said.contains("Fresh fcore") && !said.contains("Running `"),
        "cargo did not find {} fresh:\n{said}",
        target.display()
    );
    assert!(r.hits.is_empty() && r.misses.is_empty() && r.passes.is_empty());
}

/// A second build dir restored from the store changes no time in the first,
/// and both stay fresh.
#[test]
fn a_restore_changes_no_time_in_another_build_dir_and_both_stay_fresh() {
    use std::os::unix::fs::MetadataExt;
    let dir = scratch("two-dirs");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace_with_build_script(&ws);
    build(&ws, &dir.join("t0"), Some(&store), &[]);
    let (t1, t2) = (dir.join("t1"), dir.join("t2"));
    let one = build(&ws, &t1, Some(&store), &[]);
    assert_eq!(one.hits, vec!["fcore", "fleaf", "futil"]);
    let before = times(&t1);
    // Every entry was last used long ago, as far as eviction knows.
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(9000);
    for e in forge_rustc_cache::evict::entries(&store) {
        let meta = std::fs::File::open(e.dir.join("meta.json")).unwrap();
        meta.set_modified(long_ago).unwrap();
    }
    let two = build(&ws, &t2, Some(&store), &[]);
    assert_eq!(two.hits, vec!["fcore", "fleaf", "futil"]);
    if two.restored.hardlink > 0 {
        let ino = |t: &Path| std::fs::metadata(find_rlib(t, "fcore")).unwrap().ino();
        assert_eq!(ino(&t1), ino(&t2), "the library is one inode in both dirs");
    }
    assert_eq!(before, times(&t1), "the second restore changed a time");
    let entries = forge_rustc_cache::evict::entries(&store);
    assert_eq!(entries.len(), 3);
    for e in entries {
        assert!(e.last_use > long_ago, "a restore is a use: {e:?}");
    }
    assert_fresh(&ws, &t2, &store);
    assert_fresh(&ws, &t1, &store);
    assert_eq!(run_app(&t1), "49");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A dependency compiled again next to restored dependents: the dependents'
/// stored files are older than it, and the build is still fresh afterwards.
#[test]
fn dependents_restored_after_a_recompiled_dependency_are_fresh() {
    let dir = scratch("evicted-dep");
    let (ws, store) = (dir.join("ws"), dir.join("store"));
    workspace(&ws);
    build(&ws, &dir.join("t0"), Some(&store), &[]);
    for shard in std::fs::read_dir(store.join("entries")).unwrap().flatten() {
        for e in std::fs::read_dir(shard.path()).unwrap().flatten() {
            let meta = std::fs::read_to_string(e.path().join("meta.json")).unwrap();
            if meta.contains("\"crate_name\":\"fcore\"") {
                std::fs::remove_dir_all(e.path()).unwrap();
            }
        }
    }
    let t1 = dir.join("t1");
    let r = build(&ws, &t1, Some(&store), &[]);
    assert_eq!(r.misses, vec!["fcore"]);
    assert_eq!(r.hits, vec!["fleaf", "futil"]);
    assert_fresh(&ws, &t1, &store);
    let _ = std::fs::remove_dir_all(&dir);
}
