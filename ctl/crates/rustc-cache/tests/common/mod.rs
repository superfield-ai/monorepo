//! Real rustc runs through the built wrapper, each with its own store and
//! nothing of the outer build's cache settings.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

pub const STORE: &str = "FORGE_RUSTC_CACHE_DIR";
pub const READ_ONLY: &str = "FORGE_RUSTC_CACHE_READ_ONLY_DIR";
pub const COMMIT: &str = "FORGE_RUSTC_CACHE_COMMIT";

pub fn wrapper() -> &'static str {
    &*std::env::var("CARGO_BIN_EXE_forge-rustc-cache")
        .unwrap()
        .leak()
}

/// Removed when the test ends.
pub struct Scratch(pub PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn scratch(name: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("forge-rc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d.canonicalize().unwrap())
}

pub fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// `c` with every setting of this cache, and of the outer cargo, removed.
pub fn clean(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if name.starts_with("FORGE_RUSTC_CACHE_") || name.starts_with("GIT_") {
            c.env_remove(&k);
        }
    }
    c.env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
}

/// Compile `src/<krate>.rs` as a library through the wrapper. Returns the
/// event kind the wrapper logged: `hit`, `miss`, or `pass <reason>`.
pub fn rustc(src: &Path, krate: &str, out: &Path, env: &[(&str, &str)]) -> String {
    std::fs::create_dir_all(out).unwrap();
    let events = out.join("events");
    let _ = std::fs::remove_file(&events);
    let mut c = Command::new(wrapper());
    let done = clean(c.current_dir(src))
        .args(["rustc", "--crate-name", krate, "--edition=2021"])
        .arg(format!("src/{krate}.rs"))
        .args(["--crate-type", "lib", "--emit=dep-info,metadata,link"])
        .args(["-C", "metadata=1a2b", "-C", "extra-filename=-1a2b"])
        .arg("--out-dir")
        .arg(out)
        .env("FORGE_RUSTC_CACHE_EVENTS", &events)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(out.join(format!("lib{krate}-1a2b.rlib")).is_file());
    let log = std::fs::read_to_string(&events).unwrap_or_default();
    let mut f = log.lines().last().unwrap_or("").split('\t');
    match (f.next(), f.next()) {
        (Some("pass"), Some(why)) => format!("pass {why}"),
        (kind, _) => kind.unwrap_or("").to_string(),
    }
}

/// The keys in `store` whose entry is for `krate`.
pub fn keys_of(store: &Path, krate: &str) -> BTreeSet<String> {
    forge_rustc_cache::evict::entries(store)
        .into_iter()
        .filter(|e| {
            let text = std::fs::read_to_string(e.dir.join("meta.json")).unwrap();
            text.contains(&format!("\"crate_name\":\"{krate}\""))
        })
        .map(|e| e.dir.file_name().unwrap().to_str().unwrap().to_string())
        .collect()
}

/// Every path under `dir`, with its length and modification time.
pub fn snapshot(dir: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let m = std::fs::symlink_metadata(e.path()).unwrap();
            if m.is_dir() {
                stack.push(e.path());
            }
            out.push((e.path(), m.len(), m.modified().unwrap()));
        }
    }
    out.sort();
    out
}
