//! Architecture lints run by `melt check` (blueprint ARCH-C-002, C-003, C-005, C-014, C-017, C-020).
//!
//! - Every direct dependency of every workspace crate has a line in the dependency document (Buy or DIY, and why).
//! - Every crate directory is named in `docs/architecture.md`, and the crate list there names only crates that exist.
//! - The browser crate depends on no server-side crate, and the server crate on no browser crate.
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

/// Every architecture lint, in order.
pub fn check_all(root: &Path) -> Vec<String> {
    let mut out = check_dependencies(root);
    out.extend(check_architecture(root));
    out.extend(check_isolation(root));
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

    const CORE: &str = "[package]\nname = \"app-core\"\n[dependencies]\nserde = \"1\"\nlocal = { path = \"../x\" }\n[dev-dependencies]\ntempfile = \"3\"\n";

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

    #[test]
    fn a_documented_tree_has_no_findings() {
        let root = tree(
            "ok",
            &[
                ("crates/core/Cargo.toml", CORE),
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
            ("crates/web/Cargo.toml", "[package]\nname = \"a-web\"\n[dependencies]\napp-core = { path = \"../core\" }\napp-db = { path = \"../db\" }\nwasm-bindgen = \"0.2\"\n"),
            ("crates/server/Cargo.toml", "[package]\nname = \"a-server\"\n[dependencies]\napp-core = { path = \"../core\" }\nweb-sys = \"0.3\"\napp-web = { path = \"../web\" }\n"),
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
            ("crates/core/Cargo.toml", "[package]\nname = \"c\"\n[dependencies]\na = { path=\"../a\" }\nb = { path = \"../b\" }\n"),
            ("examples/demo/Cargo.toml", "[package]\nname = \"demo\"\n"),
            ("docs/dependencies.md", ""),
            ("docs/architecture.md", "## Crates\n- `crates/core`\n"),
        ]);
        assert_eq!(check_all(&root), Vec::<String>::new());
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
        crate::new::generate(&app, "demo").unwrap();
        assert_eq!(check_all(&app), Vec::<String>::new());
        let _ = fs::remove_dir_all(&root);
    }
}
