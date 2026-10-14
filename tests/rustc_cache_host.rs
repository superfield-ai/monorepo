//! `superfield-shared-compile-cache`: `forgectl cache enable | status |
//! budget | evict | disable` against a fixture `HOME` and `XDG_CACHE_HOME`.
//! Nothing here reads or writes the operator's own home or cache.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "forgectl-rustc-cache-host-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("home")).unwrap();
    d
}

fn forgectl(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .current_dir(dir)
        .arg("--db")
        .arg(dir.join("proj.plan"))
        .args(args)
        .env("HOME", dir.join("home"))
        .env("XDG_CACHE_HOME", dir.join("home/xdg"))
        .env("FORGECTL_NODE_KEY_PATH", dir.join("node.key"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .env_remove("FORGE_RUSTC_CACHE_BUDGET")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("forgectl runs")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn exe(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn enable_writes_the_xdg_store_into_the_root_config_and_status_reads_it_back() {
    let d = scratch("enable");
    let root = d.join("home/tmp/superfield-worktrees");
    let root_s = root.to_str().unwrap();
    let missing = d.join("home/bin/forge-rustc-cache");
    let o = forgectl(
        &d,
        &[
            "cache",
            "enable",
            "--force",
            "--root",
            root_s,
            "--wrapper",
            missing.to_str().unwrap(),
        ],
    );
    assert!(!o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("no forge-rustc-cache at"), "{}", text(&o));
    assert!(!root.join(".cargo/config.toml").exists());

    std::fs::create_dir_all(missing.parent().unwrap()).unwrap();
    exe(&missing);
    let o = forgectl(
        &d,
        &[
            "cache",
            "enable",
            "--force",
            "--root",
            root_s,
            "--wrapper",
            missing.to_str().unwrap(),
        ],
    );
    assert!(o.status.success(), "{}", text(&o));
    let cfg = std::fs::read_to_string(root.join(".cargo/config.toml")).unwrap();
    let store = d.join("home/xdg/forge-rustc-cache");
    assert!(
        cfg.contains(&format!("FORGE_RUSTC_CACHE_DIR = \"{}\"", store.display())),
        "{cfg}"
    );
    assert!(cfg.contains(&format!("rustc-wrapper = \"{}\"", missing.display())));

    let o = forgectl(&d, &["cache", "budget", "2G"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = forgectl(&d, &["cache", "status", "--root", root_s]);
    let s = text(&o);
    assert!(s.contains(&format!("store {}", store.display())), "{s}");
    assert!(s.contains(" enabled wrapper="), "{s}");
    assert!(s.contains(&format!("budget_bytes {}", 2u64 << 30)), "{s}");

    // Per-build counts: two cargo pids in the log.
    std::fs::write(
        store.join("events.log"),
        "miss\ta\t1\t100\nhit\tb\t1\t200\nhit\tc\t1\t200\n",
    )
    .unwrap();
    let s = text(&forgectl(&d, &["cache", "status", "--root", root_s]));
    assert!(s.contains("build 100 hits 0 misses 1"), "{s}");
    assert!(s.contains("build 200 hits 2 misses 0"), "{s}");

    let o = forgectl(&d, &["cache", "evict"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = forgectl(&d, &["cache", "disable", "--root", root_s]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!root.join(".cargo/config.toml").exists());
    let s = text(&forgectl(&d, &["cache", "status", "--root", root_s]));
    assert!(s.contains(" disabled"), "{s}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn enable_refuses_a_root_outside_home_and_a_foreign_config() {
    let d = scratch("refuse");
    let w = d.join("home/w");
    exe(&w);
    let o = forgectl(
        &d,
        &[
            "cache",
            "enable",
            "--root",
            d.join("outside").to_str().unwrap(),
            "--wrapper",
            w.to_str().unwrap(),
            "--force",
        ],
    );
    assert!(!o.status.success());
    assert!(text(&o).contains("inside $HOME"), "{}", text(&o));

    // Without --force, a root that is not this repo's is refused by name
    // (the fixture dir is no checkout, so nothing can be shown to be ours).
    let shared = d.join("home/tmp/superfield-worktrees");
    std::fs::create_dir_all(shared.join("robotmoney-a")).unwrap();
    let o = forgectl(
        &d,
        &[
            "cache",
            "enable",
            "--root",
            shared.to_str().unwrap(),
            "--wrapper",
            w.to_str().unwrap(),
        ],
    );
    assert!(!o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("--force"), "{}", text(&o));
    assert!(!shared.join(".cargo/config.toml").exists());

    let root = d.join("home/r");
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(root.join(".cargo/config.toml"), "[build]\njobs = 1\n").unwrap();
    let o = forgectl(
        &d,
        &[
            "cache",
            "enable",
            "--force",
            "--root",
            root.to_str().unwrap(),
            "--wrapper",
            w.to_str().unwrap(),
        ],
    );
    assert!(!o.status.success());
    assert!(text(&o).contains("was not written by"), "{}", text(&o));
    assert_eq!(
        std::fs::read_to_string(root.join(".cargo/config.toml")).unwrap(),
        "[build]\njobs = 1\n"
    );
    let _ = std::fs::remove_dir_all(&d);
}
