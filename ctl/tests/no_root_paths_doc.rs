//! `ctl-unprivileged-by-default`: the docs describe the user layout, and no
//! doc example names a path under the root `etc`, `var`, `run` or `tmp`
//! folders for a user-mode run.
//!
//! The one place such a path may appear is a section whose heading says
//! `System install` — the explicit `--system` / `--profile protected` opt-in —
//! up to the next heading of the same or a higher level. Anything else is
//! either rewritten to the user layout or named, with its reason, in
//! `tests/no_root_paths_allowlist.tsv`. A row that matches no line fails too,
//! so the list cannot go stale.
//!
//! Dated records are exempt: `docs/code-reviews/` (and its misspelled twin)
//! and `docs/plan/` describe what the tree was, not how to run it.

use std::path::{Path, PathBuf};

const ALLOWLIST: &str = "tests/no_root_paths_allowlist.tsv";

/// The classes a row's reason may open with.
const CLASSES: [&str; 4] = [
    "container:",
    "docker-socket:",
    "system-file:",
    "not-a-path:",
];

fn root() -> &'static Path {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

/// Whether `rel` is one of the dated records the gate does not read.
fn exempt(rel: &str) -> bool {
    ["docs/code-reviews/", "docs/code-reivew/", "docs/plan/"]
        .iter()
        .any(|p| rel.starts_with(p))
}

fn markdown_under(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            markdown_under(&path, found);
        } else if path.extension().is_some_and(|e| e == "md") {
            found.push(path);
        }
    }
}

/// Every doc the gate reads, repo-relative and sorted.
fn docs() -> Vec<String> {
    let mut found = Vec::new();
    markdown_under(&root().join("docs"), &mut found);
    markdown_under(&root().join("plugins"), &mut found);
    for top in ["README.md", "AGENTS.md"] {
        found.push(root().join(top));
    }
    let mut rels: Vec<String> = found
        .iter()
        .filter(|p| p.is_file())
        .map(|p| p.strip_prefix(root()).unwrap().display().to_string())
        .filter(|rel| !exempt(rel))
        .collect();
    rels.sort();
    rels
}

/// Whether `line` names a path under one of the root folders: `/etc`,
/// `/var`, `/run` or `/tmp` as the first component of an absolute path. A
/// component under some other directory (`${PREFIX}/run/flowd`,
/// `<cache>/run/x`, `~/.local/run`) is not one.
fn names_root_path(line: &str) -> bool {
    let bytes = line.as_bytes();
    for (at, _) in line.match_indices('/') {
        let before = if at == 0 { b' ' } else { bytes[at - 1] };
        if before.is_ascii_alphanumeric() || b"_.~$/-}>)]*%".contains(&before) {
            continue;
        }
        let rest = &line[at + 1..];
        for dir in ["etc", "var", "run", "tmp"] {
            if let Some(after) = rest.strip_prefix(dir) {
                let next = after.bytes().next();
                if next.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == b'_' || c == b'-')) {
                    return true;
                }
            }
        }
    }
    false
}

/// The 1-based numbers of the lines of `doc` that name a root path outside
/// a `System install` section. A `#` line inside a code fence is not a
/// heading, so a YAML comment never opens or closes a section.
fn hits_outside_system_install(doc: &str) -> Vec<(usize, String)> {
    let mut hits = Vec::new();
    let mut in_fence = false;
    // The level of the open `System install` heading, if one is open.
    let mut system_level: Option<usize> = None;
    for (index, line) in doc.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence && line.starts_with('#') {
            let level = line.bytes().take_while(|b| *b == b'#').count();
            if line.as_bytes().get(level) == Some(&b' ') {
                if system_level.is_some_and(|open| level <= open) {
                    system_level = None;
                }
                if system_level.is_none() && line.to_lowercase().contains("system install") {
                    system_level = Some(level);
                    continue;
                }
            }
        }
        if system_level.is_none() && names_root_path(line) {
            hits.push((index + 1, line.to_string()));
        }
    }
    hits
}

struct Row {
    file: String,
    needle: String,
    reason: String,
}

fn allowlist() -> Vec<Row> {
    std::fs::read_to_string(root().join(ALLOWLIST))
        .unwrap_or_else(|e| panic!("cannot read {ALLOWLIST}: {e}"))
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut cols = l.splitn(3, '\t');
            let (Some(file), Some(needle), Some(reason)) = (cols.next(), cols.next(), cols.next())
            else {
                panic!("{ALLOWLIST}: a row needs file<TAB>needle<TAB>reason: {l}");
            };
            Row {
                file: file.to_string(),
                needle: needle.to_string(),
                reason: reason.to_string(),
            }
        })
        .collect()
}

#[test]
fn no_doc_names_a_root_path_outside_a_system_install_section() {
    let rows = allowlist();
    let mut used = vec![false; rows.len()];
    let mut offenders = Vec::new();
    for rel in docs() {
        let text = std::fs::read_to_string(root().join(&rel)).unwrap();
        for (number, line) in hits_outside_system_install(&text) {
            let allowed: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.file == rel && line.contains(&r.needle))
                .map(|(i, _)| i)
                .collect();
            if allowed.is_empty() {
                offenders.push(format!("{rel}:{number}: {}", line.trim()));
            }
            for i in allowed {
                used[i] = true;
            }
        }
    }
    let stale: Vec<String> = rows
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|(r, _)| format!("{}\t{}", r.file, r.needle))
        .collect();
    assert!(
        offenders.is_empty(),
        "these lines name a root path for a user-mode run. Describe the user layout \
         (docs/technical/daemon.md §5.0), move the line under a `System install` heading, \
         or allowlist it in {ALLOWLIST} with its reason:\n{}",
        offenders.join("\n")
    );
    assert!(
        stale.is_empty(),
        "{ALLOWLIST} rows that match no line any more; remove them:\n{}",
        stale.join("\n")
    );
}

#[test]
fn every_allowlist_row_names_its_class() {
    for row in allowlist() {
        assert!(
            CLASSES.iter().any(|c| row.reason.starts_with(c)),
            "{ALLOWLIST}: the reason for {} `{}` must open with one of {CLASSES:?}",
            row.file,
            row.needle
        );
        assert!(
            names_root_path(&row.needle),
            "{ALLOWLIST}: the needle `{}` names no root path, so it allows nothing",
            row.needle
        );
    }
}

/// The docker socket is the one host root path a user-mode run touches by
/// default, and it is a carve-out the user layout states by name.
#[test]
fn the_user_layout_states_the_docker_socket_carve_out() {
    let doc = std::fs::read_to_string(root().join("docs/technical/daemon.md")).unwrap();
    let start = doc
        .find("### 5.0 Default paths")
        .expect("daemon.md lacks §5.0");
    let section = &doc[start..];
    let section = &section[..section[4..].find("\n### ").map_or(section.len(), |e| e + 4)];
    assert!(section.contains("DOCKER_HOST"), "{section}");
    assert!(section.contains("docker.sock"), "{section}");
    assert!(section.contains("connects"), "{section}");
}

#[test]
fn the_scanner_finds_root_paths_and_honours_only_a_system_install_section() {
    // A defeat case for each rule the gate relies on.
    assert!(names_root_path("config lives in /etc/flowd/config.yaml"));
    assert!(names_root_path("`/run/flowd/`"));
    assert!(names_root_path("under /tmp."));
    assert!(names_root_path("(/var/log/flowd)"));
    assert!(!names_root_path("${PREFIX}/run/flowd"));
    assert!(!names_root_path("~/.local/state/flowd/run/"));
    assert!(!names_root_path("<cache>/run/run-1"));
    assert!(!names_root_path("/etcetera and /tmpfs"));
    assert!(!names_root_path("a/var/b"));

    let doc = "\
# Top
user /etc/a
## System install
system /etc/b
```yaml
# comment heading /etc/c
```
### Detail
nested /var/d
## Next
after /run/e
";
    let hits: Vec<usize> = hits_outside_system_install(doc)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(hits, vec![2, 11], "{hits:?}");
}
