//! `superfield-shared-compile-cache`: host builds of several worktrees
//! through the one store, routed only by the config `forgectl cache enable`
//! writes (no RUSTC_WRAPPER or FORGE_RUSTC_CACHE_DIR in the environment).
//!
//! The dependency `vdep` comes from a vendored directory source, so cargo
//! treats it like a registry crate: compiled with its own directory as cwd,
//! the case every worktree of a repo shares. Everything builds offline.

use forge_rustc_cache::host;
use std::path::{Path, PathBuf};
use std::process::Command;

fn wrapper() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_forge-rustc-cache"))
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("forge-rc-host-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// The vendored "registry": `vdep 0.1.0`, whose `v()` returns `value`.
fn vendor(dir: &Path, value: u32) {
    write(
        &dir.join("vdep/Cargo.toml"),
        "[package]\nname = \"vdep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &dir.join("vdep/src/lib.rs"),
        &format!("pub fn v() -> u32 {{ {value} }}\n"),
    );
    write(
        &dir.join("vdep/.cargo-checksum.json"),
        "{\"files\":{},\"package\":null}",
    );
}

/// Where a cargo home keeps unpacked dependency sources. The path says
/// which root it is, which is how the wrapper finds CARGO_HOME without
/// asking the environment.
const REGISTRY_SRC: &str = "registry/src/index.crates.io-1";

/// A cargo home of its own, with the vendored "registry" inside it, exactly
/// as the host's `~/.cargo` and a CI image's `/usr/local/cargo` hold theirs.
fn cargo_home(dir: &Path, name: &str, value: u32) -> PathBuf {
    let home = dir.join(name);
    vendor(&home.join(REGISTRY_SRC), value);
    home
}

/// A worktree: `app` (bin) <- `runtime` (workspace lib) and `vdep`.
fn worktree(wt: &Path, vendor_dir: &Path, runtime: u32) {
    write(
        &wt.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"runtime\"]\nresolver = \"2\"\n",
    );
    // The repo's own config (source replacement) sits nearer than the
    // managed root config; both apply.
    write(
        &wt.join(".cargo/config.toml"),
        &format!(
            "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"{}\"\n",
            vendor_dir.display()
        ),
    );
    write(
        &wt.join("runtime/Cargo.toml"),
        "[package]\nname = \"runtime\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    set_runtime(wt, runtime);
    write(&wt.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nruntime = { path = \"../runtime\" }\nvdep = \"0.1\"\n");
    write(
        &wt.join("app/src/main.rs"),
        "fn main() { println!(\"{} {}\", runtime::r(), vdep::v()); }\n",
    );
}

fn set_runtime(wt: &Path, value: u32) {
    write(
        &wt.join("runtime/src/lib.rs"),
        &format!("pub fn r() -> u32 {{ {value} }}\n"),
    );
}

struct Fixture {
    dir: PathBuf,
    home: PathBuf,
    root: PathBuf,
    store: PathBuf,
    vendor: PathBuf,
}

/// A fixture `HOME` with `XDG_CACHE_HOME` inside it and one superfield root
/// carrying the managed config.
fn fixture(name: &str) -> Fixture {
    let dir = scratch(name);
    let home = dir.join("home");
    let store = host::default_store(&home, Some(home.join("xdg-cache").as_os_str()));
    let root = home.join("tmp/superfield-worktrees");
    let vendor_dir = home.join("vendor");
    vendor(&vendor_dir, 7);
    // Forced: the fixture worktrees are plain folders, not git worktrees; the
    // ownership check has its own test in `host`.
    host::enable(
        &home,
        &wrapper(),
        &store,
        std::slice::from_ref(&root),
        None,
        true,
    )
    .expect("enable");
    Fixture {
        dir,
        home,
        root,
        store,
        vendor: vendor_dir,
    }
}

struct Run {
    output: String,
    hits: Vec<String>,
    /// The hits served from `FORGE_RUSTC_CACHE_READ_ONLY_DIR`.
    read_only_hits: Vec<String>,
    misses: Vec<String>,
}

/// `cargo build` standing in `wt`, its own target dir (`target`), nothing
/// about the wrapper in the environment.
fn build(wt: &Path, target: &Path, events: &Path) -> Run {
    build_with(wt, target, events, &[])
}

/// [`build`], with `env` set on top (a CI job's own store, the host's
/// read-only one).
fn build_with(wt: &Path, target: &Path, events: &Path, env: &[(&str, &Path)]) -> Run {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(wt)
        .args(["build", "--offline", "-q"])
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_INCREMENTAL", "0")
        .env("FORGE_RUSTC_CACHE_EVENTS", events)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("FORGE_RUSTC_CACHE_DIR")
        .env_remove("FORGE_RUSTC_CACHE_BUDGET")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("FORGE_RUSTC_CACHE_REMAP")
        .env_remove("FORGE_RUSTC_CACHE_READ_ONLY_DIR");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("cargo runs");
    assert!(
        out.status.success(),
        "cargo build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = Command::new(target.join("debug/app")).output().unwrap();
    let log = std::fs::read_to_string(events).unwrap_or_default();
    let pick = |kind: &str| {
        let mut v: Vec<String> = log
            .lines()
            .filter(|l| l.split('\t').next() == Some(kind))
            .map(|l| l.split('\t').nth(1).unwrap_or("").to_string())
            .collect();
        v.sort();
        v
    };
    let mut read_only_hits: Vec<String> = log
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .filter(|f| f[0] == "hit" && f.get(4) == Some(&"read-only"))
        .map(|f| f[1].to_string())
        .collect();
    read_only_hits.sort();
    Run {
        output: String::from_utf8_lossy(&run.stdout).trim().to_string(),
        hits: pick("hit"),
        read_only_hits,
        misses: pick("miss"),
    }
}

/// `needle` anywhere in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// The one `lib<krate>-<hash>.rlib` a build left in `target`.
fn rlib(target: &Path, krate: &str) -> PathBuf {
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

/// Every file under `dir` with its length and modification time.
fn snapshot(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let m = e.metadata().unwrap();
            if m.is_dir() {
                stack.push(e.path());
            } else {
                out.push((e.path(), m.len(), m.modified().unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// `ci-uses-host-compile-store`: build on the host, then run the same
/// fixture the way CI does: its own writable store, the host's store
/// read-only. The CI build restores what the host compiled — since
/// `ci-host-store-keys-match-paths` the workspace library as well as the
/// dependency, though the checkout is at another path — writes what it
/// compiled only to its own store, and leaves the host's store
/// byte-for-byte unchanged. A later host build never reuses a CI entry.
#[test]
fn a_ci_build_hits_the_host_store_read_only_and_writes_only_its_own() {
    let f = fixture("ci-read-only");
    let host_wt = f.root.join("repo/wt-a");
    worktree(&host_wt, &f.vendor, 1);
    let host = build(&host_wt, &f.dir.join("t-host"), &f.dir.join("e-host"));
    assert_eq!(host.misses, vec!["runtime", "vdep"], "hits {:?}", host.hits);
    let before = snapshot(&f.store);
    assert!(!before.is_empty());

    // The CI checkout is another worktree of the same commit.
    let ci_wt = f.root.join("repo/ci-checkout");
    worktree(&ci_wt, &f.vendor, 1);
    let ci_store = f.dir.join("ci-volume");
    let ci = build_with(
        &ci_wt,
        &f.dir.join("t-ci"),
        &f.dir.join("e-ci"),
        &[
            ("FORGE_RUSTC_CACHE_DIR", &ci_store),
            ("FORGE_RUSTC_CACHE_READ_ONLY_DIR", &f.store),
        ],
    );
    assert_eq!(ci.output, "1 7");
    assert_eq!(
        ci.read_only_hits,
        vec!["runtime", "vdep"],
        "misses {:?}",
        ci.misses
    );
    assert!(ci.misses.is_empty(), "{:?}", ci.misses);
    assert_eq!(snapshot(&f.store), before, "CI wrote into the host store");
    // A read-only hit is restored into the target dir and never copied into
    // the CI store, so a run that compiles nothing writes nothing.
    assert_eq!(forge_rustc_cache::evict::entries(&ci_store).len(), 0);
    let report =
        forge_rustc_cache::stats::counts(&std::fs::read_to_string(f.dir.join("e-ci")).unwrap());
    assert_eq!(report.read_only_hits, 2);

    // What CI compiles for itself goes to its own store, which a host build
    // never reads: the same content is a miss for the host.
    set_runtime(&ci_wt, 3);
    let ci2 = build_with(
        &ci_wt,
        &f.dir.join("t-ci2"),
        &f.dir.join("e-ci2"),
        &[
            ("FORGE_RUSTC_CACHE_DIR", &ci_store),
            ("FORGE_RUSTC_CACHE_READ_ONLY_DIR", &f.store),
        ],
    );
    assert_eq!(ci2.output, "3 7");
    assert!(
        ci2.misses.contains(&"runtime".to_string()),
        "{:?}",
        ci2.hits
    );
    assert_eq!(forge_rustc_cache::evict::entries(&ci_store).len(), 1);
    let again = build(&ci_wt, &f.dir.join("t-host2"), &f.dir.join("e-host2"));
    assert!(
        again.misses.contains(&"runtime".to_string()),
        "a host build read the CI store: {:?}",
        again.hits
    );
    assert!(again.read_only_hits.is_empty());
    let _ = std::fs::remove_dir_all(&f.dir);
}

#[test]
fn the_managed_config_routes_cargo_into_the_xdg_store() {
    let f = fixture("route");
    let wt = f.root.join("repo/wt-a");
    worktree(&wt, &f.vendor, 1);
    let r = build(&wt, &f.dir.join("t"), &f.dir.join("ev"));
    assert_eq!(r.output, "1 7");
    assert_eq!(r.misses, vec!["runtime", "vdep"], "hits {:?}", r.hits);
    assert!(
        f.store.starts_with(f.home.join("xdg-cache")),
        "{}",
        f.store.display()
    );
    assert_eq!(forge_rustc_cache::evict::entries(&f.store).len(), 2);
    // A tree outside the root is not routed.
    let other = f.home.join("elsewhere/wt");
    worktree(&other, &f.vendor, 1);
    let r = build(&other, &f.dir.join("t2"), &f.dir.join("ev2"));
    assert!(r.misses.is_empty() && r.hits.is_empty(), "{:?}", r.misses);
    let _ = std::fs::remove_dir_all(&f.dir);
}

/// `ci-host-store-keys-match-paths`, the gap measured on 2026-10-20: the
/// host keeps its dependency sources under its own cargo home and its
/// checkout in a worktree, while a CI image keeps them under *its* cargo
/// home and mounts the checkout somewhere else. Neither root is in the key
/// now, so the run reading the host store restores the registry-shaped
/// dependency and the workspace library; what it restores names the roots
/// rather than the machine that compiled it; a second run recompiles nothing
/// (the restored dep-info names this side's files); and a dependency whose
/// source differs still misses.
#[test]
fn a_ci_build_under_another_cargo_home_and_checkout_hits_the_host_store() {
    let f = fixture("other-roots");
    let host_home = cargo_home(&f.dir, "host-cargo", 7);
    let ci_home = cargo_home(&f.dir, "image-cargo", 7);
    assert_ne!(host_home, ci_home);

    let host_wt = f.root.join("repo/wt-a");
    worktree(&host_wt, &host_home.join(REGISTRY_SRC), 1);
    let host = build_with(
        &host_wt,
        &f.dir.join("t-host"),
        &f.dir.join("e-host"),
        &[("CARGO_HOME", &host_home)],
    );
    assert_eq!(host.misses, vec!["runtime", "vdep"], "hits {:?}", host.hits);
    let before = snapshot(&f.store);

    // The CI run: another checkout path, another cargo home, its own store,
    // the host's read-only.
    let ci_wt = f.root.join("repo/ci-checkout");
    worktree(&ci_wt, &ci_home.join(REGISTRY_SRC), 1);
    let ci_store = f.dir.join("ci-volume");
    let ci_target = f.dir.join("t-ci");
    let ci_env: [(&str, &Path); 3] = [
        ("CARGO_HOME", &ci_home),
        ("FORGE_RUSTC_CACHE_DIR", &ci_store),
        ("FORGE_RUSTC_CACHE_READ_ONLY_DIR", &f.store),
    ];
    let ci = build_with(&ci_wt, &ci_target, &f.dir.join("e-ci"), &ci_env);
    assert_eq!(
        ci.read_only_hits,
        vec!["runtime", "vdep"],
        "misses {:?}",
        ci.misses
    );
    assert!(ci.misses.is_empty(), "{:?}", ci.misses);
    assert_eq!(ci.output, "1 7");
    assert_eq!(snapshot(&f.store), before, "CI wrote into the host store");

    // What a restore hands back is correct for the side that restored it: it
    // names the roots, never the host's checkout or cargo home.
    for (krate, root) in [("runtime", "/forge/workspace"), ("vdep", "/forge/cargo")] {
        let bytes = std::fs::read(rlib(&ci_target, krate)).unwrap();
        assert!(
            contains(&bytes, root.as_bytes()),
            "{krate} does not name {root}"
        );
        for foreign in [&host_wt, &host_home] {
            assert!(
                !contains(&bytes, foreign.display().to_string().as_bytes()),
                "{krate} names {}",
                foreign.display()
            );
        }
    }
    // The dep-info a restore leaves names this side's files, so cargo finds
    // everything fresh and runs no compiler at all the second time.
    let dep_info = std::fs::read_to_string(
        rlib(&ci_target, "vdep").with_file_name(
            rlib(&ci_target, "vdep")
                .file_name()
                .unwrap()
                .to_string_lossy()
                .trim_start_matches("lib")
                .replace(".rlib", ".d"),
        ),
    )
    .unwrap();
    assert!(
        dep_info.contains(&ci_home.display().to_string()) && !dep_info.contains("/forge/"),
        "{dep_info}"
    );
    let fresh = build_with(&ci_wt, &ci_target, &f.dir.join("e-fresh"), &ci_env);
    assert!(
        fresh.hits.is_empty() && fresh.misses.is_empty(),
        "cargo recompiled what it had: hits {:?} misses {:?}",
        fresh.hits,
        fresh.misses
    );

    // The defeat run: one byte of the dependency's source differs, so the
    // key does too — normalising paths never merges keys for different
    // inputs.
    vendor(&ci_home.join(REGISTRY_SRC), 8);
    let changed = build_with(&ci_wt, &f.dir.join("t-ci2"), &f.dir.join("e-ci2"), &ci_env);
    assert!(
        changed.misses.contains(&"vdep".to_string()),
        "a changed dependency was restored: hits {:?}",
        changed.hits
    );
    assert_eq!(changed.read_only_hits, vec!["runtime"]);
    assert_eq!(changed.output, "1 8", "a stale vdep was restored");
    let _ = std::fs::remove_dir_all(&f.dir);
}

// SCOUT(loop-compile-store-read-only-for-hand-runs) TEST: this second-worktree hit proof must still pass
// unchanged once restore refuses non-plain output names (acceptance criterion 3).
/// Since `ci-host-store-keys-match-paths` the workspace library is shared
/// too: the checkout's path is not in the key, so the second worktree of one
/// commit compiles nothing at all.
#[test]
fn a_second_worktree_of_the_same_commit_compiles_nothing() {
    let f = fixture("second");
    let (a, b) = (f.root.join("repo/wt-a"), f.root.join("repo/wt-b"));
    worktree(&a, &f.vendor, 1);
    worktree(&b, &f.vendor, 1);
    let ra = build(&a, &f.dir.join("ta"), &f.dir.join("ea"));
    assert!(ra.misses.contains(&"vdep".to_string()), "{:?}", ra.misses);
    let rb = build(&b, &f.dir.join("tb"), &f.dir.join("eb"));
    assert_eq!(rb.hits, vec!["runtime", "vdep"], "misses {:?}", rb.misses);
    assert!(rb.misses.is_empty(), "{:?}", rb.misses);
    assert_eq!(rb.output, "1 7");
    let status = host::status(&f.store, std::slice::from_ref(&f.root), 10);
    assert!(status.contains(" enabled wrapper="), "{status}");
    let _ = std::fs::remove_dir_all(&f.dir);
}

#[test]
fn a_changed_dependency_input_is_rebuilt_not_reused() {
    let f = fixture("dep-changed");
    let (a, b) = (f.root.join("repo/wt-a"), f.root.join("repo/wt-b"));
    worktree(&a, &f.vendor, 1);
    worktree(&b, &f.vendor, 1);
    assert_eq!(
        build(&a, &f.dir.join("ta"), &f.dir.join("ea")).output,
        "1 7"
    );
    // Same name, version, path and flags; only the source content differs.
    vendor(&f.vendor, 8);
    let rb = build(&b, &f.dir.join("tb"), &f.dir.join("eb"));
    assert!(
        rb.misses.contains(&"vdep".to_string()),
        "hits {:?}",
        rb.hits
    );
    assert_eq!(rb.output, "1 8", "a stale vdep was restored");
    let _ = std::fs::remove_dir_all(&f.dir);
}

/// Monorepo run 20261010T021849Z: one checkout path (`ci-stable-workspace-
/// path`) built main, then a branch whose `runtime` differs; the shared
/// target compiled the branch's tests against main's runtime. Here the path,
/// the crate name, version and flags are all equal; only content differs.
#[test]
fn regression_20261010t021849z_a_branch_never_gets_mains_runtime() {
    let f = fixture("wrong-artifact");
    let wt = f.root.join("monorepo/ci-checkout");
    worktree(&wt, &f.vendor, 1);
    let main = build(&wt, &f.dir.join("t-main"), &f.dir.join("e-main"));
    assert_eq!(main.output, "1 7");
    set_runtime(&wt, 2);
    let branch = build(&wt, &f.dir.join("t-branch"), &f.dir.join("e-branch"));
    assert_eq!(
        branch.output, "2 7",
        "the branch was built against main's runtime"
    );
    assert!(
        branch.misses.contains(&"runtime".to_string()),
        "{:?}",
        branch.hits
    );
    assert_eq!(branch.hits, vec!["vdep"]);
    let _ = std::fs::remove_dir_all(&f.dir);
}

/// Parallel worktree builds, each in its own target dir, never wait on each
/// other or on eviction, and an evictor emptying the store underneath them
/// costs only misses.
#[test]
fn parallel_worktree_builds_alongside_a_zero_budget_evictor_all_succeed() {
    let f = std::sync::Arc::new(fixture("parallel"));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let evictor = {
        let (store, stop) = (f.store.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                forge_rustc_cache::evict::evict(&store, 0);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })
    };
    let builds: Vec<_> = (0..3u32)
        .map(|i| {
            let f = f.clone();
            std::thread::spawn(move || {
                let wt = f.root.join(format!("repo/wt-{i}"));
                worktree(&wt, &f.vendor, 10 + i);
                for round in 0..2 {
                    let r = build(
                        &wt,
                        &f.dir.join(format!("t{i}-{round}")),
                        &f.dir.join(format!("e{i}-{round}")),
                    );
                    assert_eq!(r.output, format!("{} 7", 10 + i));
                }
            })
        })
        .collect();
    for b in builds {
        b.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    evictor.join().unwrap();
    let _ = std::fs::remove_dir_all(&f.dir);
}
