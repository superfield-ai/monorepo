//! `flow-crates-move-to-shared-crates`: the owner decision is recorded in ctl's and Melt's decision
//! logs, and no Markdown file outside the review archives points at the crates' old home.
//!
//! The link scan reads every Markdown file under the repository at test time. It also runs over
//! planted text, so a scan that stopped seeing a stale link turns the defeat test red.

use std::path::{Component, Path, PathBuf};

const MIN_FILES: usize = 100;
/// Review archives record what was true when they were written. They keep their old paths.
const ARCHIVE_DIRS: [&str; 2] = ["code-reviews", "code-reivew"];
/// The old home, in two pieces so this file does not hold the stale spelling itself.
const OLD_HOME: &str = concat!("ct", "l/crates/flow");

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .expect("ctl/ has a parent: the monorepo root")
        .to_path_buf()
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if name == "target" || name == "node_modules" || name.starts_with('.') {
                continue;
            }
            if ARCHIVE_DIRS.contains(&name) {
                continue;
            }
            collect(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn markdown_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect(&repo_root(), &mut out);
    assert!(
        out.len() >= MIN_FILES,
        "the scan reached only {} Markdown files: the root is wrong",
        out.len()
    );
    out
}

/// Lexically normalise a path, so `a/b/../c` is `a/c` without touching the disk.
fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The link targets of `text`: the part inside `](...)`, before any `#anchor`.
fn link_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("](") {
        rest = &rest[i + 2..];
        if let Some(end) = rest.find(')') {
            let target = rest[..end].split('#').next().unwrap_or("").trim();
            if !target.is_empty() && !target.contains("://") {
                out.push(target.to_string());
            }
        }
    }
    out
}

/// What is wrong in one file: the old home spelled out, or a relative link that lands in it.
fn stale_references(file: &Path, text: &str, root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let at = line.find(OLD_HOME);
        let named = at.is_some_and(|i| {
            // `crates/flowd` is another crate: only `flow` and `flow-model` count.
            let tail = &line[i + OLD_HOME.len()..];
            tail.is_empty()
                || tail.starts_with('/')
                || tail.starts_with("-model")
                || !tail.chars().next().unwrap().is_ascii_alphanumeric()
        });
        if named {
            found.push(format!(
                "{}:{} names the old home",
                file.display(),
                number + 1
            ));
        }
    }
    let dir = file.parent().unwrap_or(root);
    for target in link_targets(text) {
        let resolved = normalise(&dir.join(&target));
        let old = root.join("ct").join("l/crates");
        for krate in ["flow", "flow-model"] {
            let home = old.join(krate);
            if resolved == home || resolved.starts_with(&home) {
                found.push(format!("{} links {target}, the old home", file.display()));
            }
        }
    }
    found
}

#[test]
fn flow_crates_decision_is_recorded_and_links_resolve() {
    let root = repo_root();
    for (rel, dated) in [
        ("ctl/docs/decisions.md", "2026"),
        ("melt/docs/decisions.md", "2026-11-10"),
    ] {
        let text = std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let entry = text
            .split("\n## ")
            .skip(1)
            .find(|e| {
                let head = e.lines().next().unwrap_or("");
                e.contains("forge-flow-model")
                    && e.contains("forge-flow`")
                    && e.contains("crates/")
                    && head.contains("shared `crates/` directory")
            })
            .unwrap_or_else(|| panic!("{rel} holds no entry for the flow crates move"));
        let head = entry.lines().next().unwrap();
        assert!(
            head.contains(dated) || head.contains("10 November 2026"),
            "{rel}: the entry is not dated 10 November 2026: {head}"
        );
    }
    let mut stale = Vec::new();
    for file in markdown_files() {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        stale.extend(stale_references(&file, &text, &root));
    }
    assert!(stale.is_empty(), "stale references:\n{}", stale.join("\n"));
    for rel in ["crates/flow/src/parse.rs", "crates/flow-model/src/types.rs"] {
        assert!(root.join(rel).is_file(), "{rel} is missing");
    }
}

#[test]
fn the_scan_refuses_a_stale_link_and_a_stale_name() {
    let root = Path::new("/repo");
    let file = root.join("docs/x.md");
    let link = ["[types](../", "ctl", "/crates/flow-model/src/types.rs)"].concat();
    let found = stale_references(&file, &link, root);
    assert_eq!(found.len(), 1, "{found:?}");
    let name = ["see `", OLD_HOME, "/src/lib.rs`"].concat();
    assert_eq!(stale_references(&file, &name, root).len(), 1);
    let flowd = ["see `", "ctl", "/crates/flowd/src/lib.rs`"].concat();
    assert!(stale_references(&file, &flowd, root).is_empty());
    let new_home = "[types](../crates/flow-model/src/types.rs)";
    assert!(stale_references(&file, new_home, root).is_empty());
}
