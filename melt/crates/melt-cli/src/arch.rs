//! Architecture lints run by `melt check` (blueprint ARCH-C-002, C-003, C-005, C-014, C-017, C-020).
//!
//! - Every direct dependency of every workspace crate has a line in the dependency document (Buy or DIY, and why).
//! - Every crate directory is named in `docs/architecture.md`, and the crate list there names only crates that exist.
//! - The browser crate depends on no server-side crate, and the server crate on no browser crate.
//! - No crate declares a dependency its own source never names (ARCH-C-018). A crate that must keep one, such as a shell
//!   waiting for its first code, lists it under `[package.metadata.melt] unused-ok = ["name"]` with the reason beside it.
//! - A publishable crate gives every path dependency a version. cargo-deny's `wildcards = "deny"` rejects a versionless
//!   path dependency in any app that depends on the crate, and `allow-wildcard-paths` does not cover public crates.
//!
//! Manifests are read line by line, which is enough for the shapes cargo accepts in this workspace. The lint does not
//! resolve `workspace = true` inheritance, so a workspace-inherited dependency counts as a named dependency.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Crate directories under `crates/` and `examples/` that hold a manifest.
fn members(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for group in ["crates", "examples"] {
        if let Ok(rd) = fs::read_dir(root.join(group)) {
            for e in rd.flatten() {
                if e.path().join("Cargo.toml").is_file() {
                    out.push(e.path());
                }
            }
        }
    }
    out.sort();
    out
}

struct Dep {
    name: String,
    path: bool,
    version: bool,
}

/// Dependencies named in one manifest, from `[dependencies]`-style tables of any kind.
fn deps_of(manifest: &str) -> Vec<Dep> {
    let mut out = Vec::new();
    let mut in_deps = false;
    for raw in manifest.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            let header = line.trim_matches(|c| c == '[' || c == ']');
            // `[dependencies.foo]` style: the dependency is named in the header.
            if let Some((table, name)) = header.rsplit_once('.') {
                if table.ends_with("dependencies") {
                    out.push(Dep {
                        name: name.trim().trim_matches('"').to_string(),
                        path: false,
                        version: false,
                    });
                    in_deps = false;
                    continue;
                }
            }
            in_deps = header.ends_with("dependencies");
            continue;
        }
        if !in_deps || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let name = key
            .trim()
            .trim_end_matches(".workspace")
            .trim_matches('"')
            .to_string();
        if name.is_empty() {
            continue;
        }
        out.push(Dep {
            name,
            path: value.contains("path =") || value.contains("path="),
            version: value.contains("version =") || value.contains("version="),
        });
    }
    out
}

fn package_name(manifest: &str, dir: &Path) -> String {
    let mut in_package = false;
    for line in manifest.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_package = l == "[package]";
        } else if in_package {
            if let Some(v) = l.strip_prefix("name") {
                if let Some(v) = v.trim_start().strip_prefix('=') {
                    return v.trim().trim_matches('"').to_string();
                }
            }
        }
    }
    dir.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string()
}

fn word_in(doc: &str, name: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    doc.match_indices(name).any(|(i, _)| {
        let before = doc[..i].chars().next_back();
        let after = doc[i + name.len()..].chars().next();
        !before.is_some_and(is_name) && !after.is_some_and(is_name)
    })
}

fn dependency_doc(root: &Path) -> Option<(String, String)> {
    ["docs/dependencies.md", "docs/deps.md"]
        .iter()
        .find_map(|p| {
            fs::read_to_string(root.join(p))
                .ok()
                .map(|t| (p.to_string(), t))
        })
}

/// Every direct dependency has a line in the dependency document.
pub fn check_dependencies(root: &Path) -> Vec<String> {
    let members = members(root);
    if members.is_empty() {
        return vec![];
    }
    let Some((doc_path, doc)) = dependency_doc(root) else {
        return vec!["no dependency document: write docs/dependencies.md listing every external crate with a Buy or DIY reason".into()];
    };
    let mut missing: BTreeSet<(String, String)> = BTreeSet::new();
    for dir in &members {
        let Ok(text) = fs::read_to_string(dir.join("Cargo.toml")) else {
            continue;
        };
        let rel = dir.strip_prefix(root).unwrap_or(dir).display().to_string();
        for d in deps_of(&text).into_iter().filter(|d| !d.path) {
            if !word_in(&doc, &d.name) {
                missing.insert((d.name, rel.clone()));
            }
        }
    }
    missing
        .into_iter()
        .map(|(name, used_by)| {
            format!("dependency {name:?} (used by {used_by}) has no line in {doc_path}")
        })
        .collect()
}

/// Crate directories and the architecture document agree.
pub fn check_architecture(root: &Path) -> Vec<String> {
    let members = members(root);
    if members.is_empty() {
        return vec![];
    }
    let Ok(doc) = fs::read_to_string(root.join("docs/architecture.md")) else {
        return vec!["docs/architecture.md is missing".into()];
    };
    let mut known: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for dir in members
        .iter()
        .filter(|d| d.starts_with(root.join("crates")))
    {
        let text = fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
        let name = package_name(&text, dir);
        let dirname = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let by_path = format!("`crates/{dirname}`");
        let by_name = format!("`{name}`");
        if !doc.contains(&by_path) && !doc.contains(&by_name) {
            out.push(format!("crate {name} is not named in docs/architecture.md"));
        }
        known.insert(name);
        known.insert(format!("crates/{dirname}"));
    }
    // Under the Crates heading, each list item names a crate, and it must exist.
    let mut in_crates = false;
    for line in doc.lines() {
        if line.starts_with("## ") {
            in_crates = line.trim() == "## Crates";
            continue;
        }
        if !in_crates {
            continue;
        }
        if let Some(rest) = line.strip_prefix("- `") {
            if let Some((token, _)) = rest.split_once('`') {
                if !known.contains(token) {
                    out.push(format!(
                        "docs/architecture.md lists {token:?}, and no such crate exists"
                    ));
                }
            }
        }
    }
    out
}

/// The browser crate uses nothing server-side, and the server uses nothing browser-side.
pub fn check_isolation(root: &Path) -> Vec<String> {
    let server_side = |n: &str| {
        n == "server"
            || n == "db"
            || n == "worker"
            || ["-server", "-db", "-worker"].iter().any(|s| n.ends_with(s))
    };
    let browser_side = |n: &str| {
        n == "web" || n == "web-sys" || n == "wasm-bindgen" || n == "js-sys" || n.ends_with("-web")
    };
    let mut out = Vec::new();
    for (dir, bad, what) in [
        (
            "crates/web",
            &server_side as &dyn Fn(&str) -> bool,
            "a server-side crate",
        ),
        ("crates/server", &browser_side, "a browser-side crate"),
    ] {
        let Ok(text) = fs::read_to_string(root.join(dir).join("Cargo.toml")) else {
            continue;
        };
        for d in deps_of(&text) {
            if bad(&d.name) {
                out.push(format!(
                    "{dir} depends on {} ({what}), which breaks the web and server split",
                    d.name
                ));
            }
        }
    }
    out
}

/// Names listed in `[package.metadata.melt] unused-ok = ["a", "b"]`.
fn unused_ok(manifest: &str) -> Vec<String> {
    let mut in_table = false;
    for raw in manifest.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_table = line == "[package.metadata.melt]";
            continue;
        }
        if in_table {
            if let Some(rest) = line.strip_prefix("unused-ok") {
                let list = rest
                    .trim_start()
                    .strip_prefix('=')
                    .unwrap_or("")
                    .split('#')
                    .next()
                    .unwrap_or("");
                return list
                    .trim()
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .split(',')
                    .map(|n| n.trim().trim_matches('"').to_string())
                    .filter(|n| !n.is_empty())
                    .collect();
            }
        }
    }
    Vec::new()
}

/// All Rust source text under a crate directory, skipping build output.
fn crate_source(dir: &Path) -> String {
    let mut text = String::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                if e.file_name() != "target" && !e.file_name().to_string_lossy().starts_with('.') {
                    stack.push(path);
                }
            } else if path.extension().is_some_and(|x| x == "rs") {
                text.push_str(&fs::read_to_string(&path).unwrap_or_default());
                text.push('\n');
            }
        }
    }
    text
}

/// A dependency whose name, as a Rust identifier, appears in no source file of the crate that declares it.
pub fn check_unused(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for dir in members(root) {
        let Ok(manifest) = fs::read_to_string(dir.join("Cargo.toml")) else {
            continue;
        };
        let allowed = unused_ok(&manifest);
        let source = crate_source(&dir);
        let rel = dir.strip_prefix(root).unwrap_or(&dir).display().to_string();
        for d in deps_of(&manifest) {
            if allowed.contains(&d.name) {
                continue;
            }
            if !word_in(&source, &d.name.replace('-', "_")) {
                out.push(format!("{rel} declares {:?} and its source never names it. Remove it, or list it under [package.metadata.melt] unused-ok with a reason", d.name));
            }
        }
    }
    out
}

/// A manifest is publishable unless its `[package]` table sets `publish = false`.
fn publishable(manifest: &str) -> bool {
    !manifest
        .lines()
        .any(|l| l.replace(' ', "") == "publish=false")
}

/// Every publishable crate gives each path dependency a version, so an app with `wildcards = "deny"` can depend on it.
pub fn check_path_versions(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for dir in members(root) {
        let Ok(text) = fs::read_to_string(dir.join("Cargo.toml")) else {
            continue;
        };
        if !publishable(&text) {
            continue;
        }
        let rel = dir.strip_prefix(root).unwrap_or(&dir).display().to_string();
        for d in deps_of(&text).into_iter().filter(|d| d.path && !d.version) {
            out.push(format!("{rel} is publishable but its path dependency {:?} has no version. Add version = \"<its version>\" beside the path, or set publish = false", d.name));
        }
    }
    out
}

/// Every architecture lint, in order.
pub fn check_all(root: &Path) -> Vec<String> {
    let mut out = check_dependencies(root);
    out.extend(check_architecture(root));
    out.extend(check_isolation(root));
    out.extend(check_unused(root));
    out.extend(check_path_versions(root));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("melt-arch-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (rel, body) in files {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        root
    }

    const CORE: &str = "[package]\nname = \"app-core\"\n[dependencies]\nserde = \"1\"\nlocal = { version = \"0.1.0\", path = \"../x\" }\n[dev-dependencies]\ntempfile = \"3\"\n";

    #[test]
    fn manifests_are_read_in_every_table_shape() {
        let m = "[package]\nname = \"a\"\n[dependencies]\nserde = \"1\"\nuuid = { version = \"1\", features = [\"v4\"] }\nown = { path = \"../own\" }\nshared.workspace = true\n\n[dependencies.long]\nversion = \"2\"\n\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n\n[build-dependencies]\ncc = \"1\"\n\n[features]\nfast = []\n";
        let d = deps_of(m);
        let names: Vec<&str> = d.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            ["serde", "uuid", "own", "shared", "long", "libc", "cc"]
        );
        assert!(d.iter().find(|x| x.name == "own").unwrap().path);
        assert!(!d.iter().find(|x| x.name == "uuid").unwrap().path);
    }

    /// A tree from `melt new --backend-only` passes every architecture check without `crates/web`.
    #[test]
    fn a_backend_only_scaffold_has_no_findings() {
        let root = std::env::temp_dir()
            .join(format!("melt-arch-backend-{}", std::process::id()))
            .join("demo");
        let _ = fs::remove_dir_all(root.parent().unwrap());
        crate::new::generate_with(
            &root,
            "demo",
            &crate::new::MeltSource::default(),
            true,
            crate::new::CiMode::Github,
            crate::new::TEST_HOST_DIR,
        )
        .unwrap();
        assert!(!root.join("crates/web").exists());
        assert_eq!(check_all(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn a_documented_tree_has_no_findings() {
        let root = tree(
            "ok",
            &[
                ("crates/core/Cargo.toml", CORE),
                (
                    "crates/core/src/lib.rs",
                    "use serde as _; use local as _; use tempfile as _;",
                ),
                (
                    "docs/dependencies.md",
                    "| serde | app-core | Buy: ubiquitous |\n| tempfile | tests | Buy |\n",
                ),
                (
                    "docs/architecture.md",
                    "# a\n## Crates\n- `crates/core`: shared types.\n",
                ),
            ],
        );
        assert_eq!(check_all(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_undocumented_dependency_is_named_with_its_crate_and_path_deps_are_free() {
        let root = tree(
            "deps",
            &[
                ("crates/core/Cargo.toml", CORE),
                ("docs/dependencies.md", "| serde | x | y |\n"),
                ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
            ],
        );
        let f = check_dependencies(&root);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(
            f[0].contains("tempfile")
                && f[0].contains("crates/core")
                && f[0].contains("docs/dependencies.md"),
            "{f:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_dependency_name_must_be_a_whole_word_in_the_document() {
        let root = tree(
            "word",
            &[
                (
                    "crates/core/Cargo.toml",
                    "[package]\nname = \"c\"\n[dependencies]\nserde = \"1\"\n",
                ),
                (
                    "docs/dependencies.md",
                    "| serde_json | x | y |\n| my-serde | x | y |\n",
                ),
                ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
            ],
        );
        assert_eq!(
            check_dependencies(&root).len(),
            1,
            "serde_json and my-serde are not serde"
        );
        let _ = fs::remove_dir_all(&root);
        assert!(word_in("uses `serde`, and more", "serde"));
        assert!(word_in("serde", "serde"));
        assert!(word_in("(serde)", "serde"));
        assert!(!word_in("serde-json", "serde"));
        assert!(!word_in("xserde", "serde"));
    }

    #[test]
    fn a_missing_dependency_document_is_one_finding() {
        let root = tree(
            "nodoc",
            &[
                ("crates/core/Cargo.toml", CORE),
                ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
            ],
        );
        let f = check_dependencies(&root);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("no dependency document"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_older_dependency_document_name_is_accepted() {
        let root = tree(
            "deps-md",
            &[
                (
                    "crates/core/Cargo.toml",
                    "[package]\nname = \"c\"\n[dependencies]\nserde = \"1\"\n",
                ),
                ("docs/deps.md", "serde\n"),
                ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
            ],
        );
        assert_eq!(check_dependencies(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_crate_missing_from_the_architecture_and_a_listed_crate_that_does_not_exist_are_both_found()
    {
        let root = tree("arch", &[
            ("crates/core/Cargo.toml", "[package]\nname = \"melt-core\"\n"),
            ("crates/extra/Cargo.toml", "[package]\nname = \"melt-extra\"\n"),
            ("docs/dependencies.md", ""),
            ("docs/architecture.md", "# t\n## Crates\n- `melt-core`: shared.\n- `melt-ghost`: gone.\n## Other\n- `melt-elsewhere`: not a crate list.\n"),
        ]);
        let f = check_architecture(&root);
        assert!(
            f.iter()
                .any(|m| m.contains("melt-extra") && m.contains("not named")),
            "{f:?}"
        );
        assert!(
            f.iter()
                .any(|m| m.contains("melt-ghost") && m.contains("no such crate")),
            "{f:?}"
        );
        assert!(
            !f.iter().any(|m| m.contains("melt-elsewhere")),
            "only the Crates section is a crate list: {f:?}"
        );
        assert_eq!(f.len(), 2, "{f:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_architecture_lint_accepts_a_package_name_or_a_directory_path() {
        let root = tree(
            "names",
            &[
                ("crates/a/Cargo.toml", "[package]\nname = \"one\"\n"),
                ("crates/b/Cargo.toml", "[package]\nname = \"two\"\n"),
                (
                    "docs/architecture.md",
                    "## Crates\n- `one`: by name.\n- `crates/b`: by path.\n",
                ),
            ],
        );
        assert_eq!(check_architecture(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_browser_crate_may_not_use_server_crates_and_the_server_may_not_use_browser_ones() {
        let root = tree("iso", &[
            ("crates/web/Cargo.toml", "[package]\nname = \"a-web\"\n[dependencies]\napp-core = { version = \"0.1.0\", path = \"../core\" }\napp-db = { version = \"0.1.0\", path = \"../db\" }\nwasm-bindgen = \"0.2\"\n"),
            ("crates/server/Cargo.toml", "[package]\nname = \"a-server\"\n[dependencies]\napp-core = { version = \"0.1.0\", path = \"../core\" }\nweb-sys = \"0.3\"\napp-web = { version = \"0.1.0\", path = \"../web\" }\n"),
        ]);
        let f = check_isolation(&root);
        assert!(
            f.iter()
                .any(|m| m.contains("crates/web") && m.contains("app-db")),
            "{f:?}"
        );
        assert!(
            f.iter()
                .any(|m| m.contains("crates/server") && m.contains("web-sys")),
            "{f:?}"
        );
        assert!(
            f.iter()
                .any(|m| m.contains("crates/server") && m.contains("app-web")),
            "{f:?}"
        );
        assert!(
            !f.iter()
                .any(|m| m.contains("wasm-bindgen") && m.contains("crates/web")),
            "wasm-bindgen is what the browser crate is for: {f:?}"
        );
        assert_eq!(f.len(), 3, "{f:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn every_server_side_and_browser_side_name_is_recognised() {
        for dep in ["server", "db", "worker", "x-server", "x-db", "x-worker"] {
            let root = tree(
                "iso-web",
                &[(
                    "crates/web/Cargo.toml",
                    &format!("[package]\nname = \"w\"\n[dependencies]\n{dep} = \"1\"\n"),
                )],
            );
            assert_eq!(
                check_isolation(&root).len(),
                1,
                "{dep} in the browser crate"
            );
            let _ = fs::remove_dir_all(&root);
        }
        for dep in ["web", "web-sys", "wasm-bindgen", "js-sys", "x-web"] {
            let root = tree(
                "iso-srv",
                &[(
                    "crates/server/Cargo.toml",
                    &format!("[package]\nname = \"s\"\n[dependencies]\n{dep} = \"1\"\n"),
                )],
            );
            assert_eq!(check_isolation(&root).len(), 1, "{dep} in the server crate");
            let _ = fs::remove_dir_all(&root);
        }
        // Names that only look similar are fine.
        let root = tree("iso-ok", &[("crates/web/Cargo.toml", "[package]\nname = \"w\"\n[dependencies]\nnetwork = \"1\"\nwebpki = \"1\"\ndbg-print = \"1\"\n")]);
        assert_eq!(check_isolation(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn path_dependencies_are_free_however_they_are_spaced_and_examples_need_no_architecture_entry()
    {
        let root = tree("paths", &[
            ("crates/core/Cargo.toml", "[package]\nname = \"c\"\n[dependencies]\na = { version = \"0.1.0\", path=\"../a\" }\nb = { version = \"0.1.0\", path = \"../b\" }\n"),
            ("crates/core/src/lib.rs", "use a as _; use b as _;"),
            ("examples/demo/Cargo.toml", "[package]\nname = \"demo\"\n"),
            ("docs/dependencies.md", ""),
            ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
        ]);
        assert_eq!(check_all(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_dependency_the_source_never_names_is_found_and_hyphens_become_underscores() {
        let root = tree("unused", &[
            ("crates/core/Cargo.toml", "[package]\nname = \"c\"\n[dependencies]\nserde-json = \"1\"\nunused-one = \"1\"\n[dev-dependencies]\nonly-in-tests = \"1\"\nghost = \"1\"\n"),
            ("crates/core/src/lib.rs", "use serde_json::Value;\n"),
            ("crates/core/tests/t.rs", "use only_in_tests::x;\n"),
            ("docs/dependencies.md", "serde-json unused-one only-in-tests ghost\n"),
            ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
        ]);
        let f = check_unused(&root);
        assert_eq!(f.len(), 2, "{f:?}");
        assert!(
            f.iter().any(|m| m.contains("unused-one")) && f.iter().any(|m| m.contains("ghost")),
            "{f:?}"
        );
        assert!(
            f.iter()
                .all(|m| m.contains("crates/core") && m.contains("unused-ok")),
            "{f:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_inside_a_longer_word_does_not_count_as_use() {
        let root = tree(
            "longer",
            &[
                (
                    "crates/core/Cargo.toml",
                    "[package]\nname = \"c\"\n[dependencies]\nserde = \"1\"\n",
                ),
                (
                    "crates/core/src/lib.rs",
                    "use serde_json::Value; fn my_serde_thing() {}\n",
                ),
            ],
        );
        assert_eq!(check_unused(&root).len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_opt_out_names_exactly_the_listed_dependencies() {
        let manifest = "[package]\nname = \"c\"\n[package.metadata.melt]\nunused-ok = [\"a-b\", \"c\"] # a shell for now\n[dependencies]\na-b = \"1\"\nc = \"1\"\nd = \"1\"\n";
        assert_eq!(unused_ok(manifest), ["a-b", "c"]);
        assert_eq!(unused_ok("[package]\nname = \"x\"\n"), Vec::<String>::new());
        assert_eq!(
            unused_ok("[package.metadata.other]\nunused-ok = [\"a\"]\n"),
            Vec::<String>::new()
        );
        let root = tree(
            "optout",
            &[
                ("crates/core/Cargo.toml", manifest),
                ("crates/core/src/lib.rs", ""),
            ],
        );
        let f = check_unused(&root);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].contains("\"d\""), "{f:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_output_and_hidden_directories_are_not_source() {
        let root = tree(
            "skipdirs",
            &[
                (
                    "crates/core/Cargo.toml",
                    "[package]\nname = \"c\"\n[dependencies]\nhidden-use = \"1\"\n",
                ),
                ("crates/core/target/debug/x.rs", "use hidden_use::x;\n"),
                ("crates/core/.cache/y.rs", "use hidden_use::y;\n"),
            ],
        );
        assert_eq!(check_unused(&root).len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_opt_out_list_lists_nothing_and_check_all_includes_the_unused_lint() {
        assert_eq!(
            unused_ok("[package.metadata.melt]\nunused-ok = []\n"),
            Vec::<String>::new()
        );
        assert_eq!(
            unused_ok("[package.metadata.melt]\nunused-ok = [ ]\n"),
            Vec::<String>::new()
        );
        let root = tree(
            "all-unused",
            &[
                (
                    "crates/core/Cargo.toml",
                    "[package]\nname = \"c\"\n[dependencies]\nghost = \"1\"\n",
                ),
                ("crates/core/src/lib.rs", ""),
                ("docs/dependencies.md", "ghost\n"),
                ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
            ],
        );
        let f = check_all(&root);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].contains("never names it"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tree_with_no_crates_has_nothing_to_check() {
        let root = tree("empty", &[("README.md", "x")]);
        assert_eq!(check_all(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_generated_app_passes_its_own_architecture_lints() {
        let root = std::env::temp_dir().join(format!("melt-arch-gen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let app = root.join("demo");
        crate::new::generate(&app, "demo", &crate::new::MeltSource::default()).unwrap();
        assert_eq!(check_all(&app), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_publishable_crate_with_a_versionless_path_dependency_is_named() {
        let root = tree(
            "pathver",
            &[
                (
                    "crates/core/Cargo.toml",
                    "[package]\nname = \"core\"\n[dependencies]\nmelt-x = { path = \"../x\" }\n",
                ),
                ("crates/x/Cargo.toml", "[package]\nname = \"x\"\n"),
            ],
        );
        let found = check_path_versions(&root);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("crates/core") && found[0].contains("\"melt-x\""));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_versioned_path_dependency_and_an_unpublished_crate_pass() {
        let root = tree(
            "pathok",
            &[
                ("crates/core/Cargo.toml", "[package]\nname = \"core\"\n[dependencies]\nmelt-x = { version = \"0.1.0\", path = \"../x\" }\n"),
                ("crates/x/Cargo.toml", "[package]\nname = \"x\"\npublish = false\n[dependencies]\nmelt-core = { path = \"../core\" }\n"),
            ],
        );
        assert_eq!(check_path_versions(&root), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_versionless_path_dependency_in_a_dev_table_is_named() {
        let root = tree(
            "pathdev",
            &[(
                "crates/core/Cargo.toml",
                "[package]\nname = \"core\"\n[dev-dependencies]\nmelt-x = { path = \"../x\" }\n",
            )],
        );
        assert_eq!(check_path_versions(&root).len(), 1);
        let _ = fs::remove_dir_all(&root);
    }
}
