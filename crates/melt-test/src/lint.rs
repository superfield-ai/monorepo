//! The no-doubles lint (TEST-C-018, TEST-P): test code holds no mock, no spy, and no stub framework.
//!
//! What it reads: Rust files under a `tests` directory (every line), other Rust files from their first
//! `#[cfg(test)]` line to the end, JavaScript and TypeScript test files, and dev-dependencies in `Cargo.toml`.
//! Like the blueprint's own check it is a plain text search, so a comment that uses the banned word also fails.
//! That keeps the rule easy to see and impossible to argue around.

use std::fs;
use std::path::{Path, PathBuf};

/// Lower-case fragments that mark a double. Matched anywhere in a line.
const BANNED: &[&str] = &["mock", "jest.fn", "vi.fn", "sinon", "faux"];
const SKIP_DIRS: &[&str] = &["target", ".git", "node_modules", "vendor"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub file: String,
    pub line: usize,
    pub text: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.text.trim())
    }
}

fn hit(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    BANNED.iter().any(|b| l.contains(b))
}

fn is_test_file(rel: &Path) -> bool {
    let in_tests_dir = rel.components().any(|c| c.as_os_str() == "tests");
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let script = matches!(
        rel.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mjs")
    );
    (in_tests_dir && (name.ends_with(".rs") || script))
        || (script && (name.contains(".test.") || name.contains(".spec.")))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        if p.is_dir() {
            if !SKIP_DIRS.contains(&name.as_ref()) && !name.starts_with('.') {
                walk(&p, out);
            }
        } else {
            out.push(p);
        }
    }
}

/// Every double in the tree at `root`.
pub fn scan(root: &Path) -> Vec<Finding> {
    let mut files = Vec::new();
    walk(root, &mut files);
    files.sort();
    let mut out = Vec::new();
    for path in files {
        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let shown = rel.display().to_string();
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let whole_file = is_test_file(&rel);
        let rust_source = name.ends_with(".rs") && !whole_file;
        let manifest = name == "Cargo.toml";
        if !whole_file && !rust_source && !manifest {
            continue;
        }
        let mut in_dev_deps = false;
        let mut in_test_module = false;
        for (i, line) in text.lines().enumerate() {
            if manifest {
                let t = line.trim();
                if t.starts_with('[') {
                    in_dev_deps = t.contains("dev-dependencies");
                }
                if in_dev_deps && hit(line) {
                    out.push(Finding {
                        file: shown.clone(),
                        line: i + 1,
                        text: line.to_string(),
                    });
                }
                continue;
            }
            if rust_source && line.trim_start().starts_with("#[cfg(test)]") {
                in_test_module = true;
            }
            if (whole_file || in_test_module) && hit(line) {
                out.push(Finding {
                    file: shown.clone(),
                    line: i + 1,
                    text: line.to_string(),
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("melt-lint-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (rel, body) in files {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        root
    }

    // The banned words are built from parts so this file does not trip its own lint.
    fn m() -> String {
        ["mo", "ck"].concat()
    }

    #[test]
    fn a_clean_tree_has_no_findings() {
        let root = tree(
            "clean",
            &[
                (
                    "src/lib.rs",
                    "pub fn a() {}\n#[cfg(test)]\nmod tests { #[test] fn t() {} }\n",
                ),
                ("tests/it.rs", "#[test]\nfn real() { assert_eq!(1, 1); }\n"),
                (
                    "Cargo.toml",
                    "[dependencies]\nserde = \"1\"\n[dev-dependencies]\ntempfile = \"3\"\n",
                ),
            ],
        );
        assert_eq!(scan(&root), vec![]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn each_kind_of_double_is_found_with_file_and_line() {
        let word = m();
        let (jest, vi, sin) = (
            ["je", "st"].concat(),
            ["v", "i"].concat(),
            ["sin", "on"].concat(),
        );
        let root = tree("found", &[
            ("tests/it.rs", &format!("fn ok() {{}}\nuse {word}all::auto{word};\n")),
            ("crates/x/src/lib.rs", &format!("pub fn a() {{}}\n#[cfg(test)]\nmod tests {{\n    fn s() {{ let _ = \"{word}_thing\"; }}\n}}\n")),
            ("web/app.test.ts", &format!("const f = {jest}.fn();\nconst g = {vi}.fn();\n")),
            ("web/other.spec.js", &format!("import {sin} from '{sin}';\n")),
            ("Cargo.toml", &format!("[dev-dependencies]\nwire{word} = \"0.6\"\nplain = \"1\"\n")),
        ]);
        let found = scan(&root);
        let at = |f: &str, l: usize| found.iter().any(|x| x.file == f && x.line == l);
        assert!(at("tests/it.rs", 2), "{found:?}");
        assert!(at("crates/x/src/lib.rs", 4), "{found:?}");
        assert!(
            at("web/app.test.ts", 1) && at("web/app.test.ts", 2),
            "{found:?}"
        );
        assert!(at("web/other.spec.js", 1), "{found:?}");
        assert!(at("Cargo.toml", 2), "{found:?}");
        assert!(!at("Cargo.toml", 3));
        assert_eq!(found.len(), 6, "{found:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn production_code_before_the_test_module_is_not_scanned() {
        let word = m();
        let root = tree(
            "prod",
            &[(
                "src/lib.rs",
                &format!("// the {word} word in production docs\npub fn a() {{}}\n"),
            )],
        );
        assert_eq!(scan(&root), vec![], "only test code is judged");
        let root2 = tree(
            "prod2",
            &[(
                "src/lib.rs",
                &format!("pub fn a() {{}}\n#[cfg(test)]\nmod tests {{}}\n// {word} after\n"),
            )],
        );
        assert_eq!(scan(&root2).len(), 1);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
    }

    #[test]
    fn a_word_is_found_in_any_case_and_inside_a_longer_word() {
        let word = m();
        let root = tree(
            "case",
            &[(
                "tests/a.rs",
                &format!(
                    "let x = {};\nlet y = Some{}Thing;\n",
                    word.to_uppercase(),
                    word
                ),
            )],
        );
        assert_eq!(scan(&root).len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dev_dependencies_only_count_and_other_sections_are_ignored() {
        let word = m();
        let root = tree(
            "deps",
            &[(
                "Cargo.toml",
                &format!("[package]\nname = \"{word}-server\"\n[dependencies]\nx = \"1\"\n"),
            )],
        );
        assert_eq!(
            scan(&root),
            vec![],
            "a package or normal dependency name is not test code"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_output_and_hidden_directories_are_skipped() {
        let word = m();
        let root = tree(
            "skip",
            &[
                ("target/debug/tests/x.rs", &format!("{word}\n")),
                (".git/tests/x.rs", &format!("{word}\n")),
                ("node_modules/pkg/tests/x.js", &format!("{word}\n")),
            ],
        );
        assert_eq!(scan(&root), vec![]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stand_in_library_dev_dependency_is_found() {
        let lib = ["fa", "ux"].concat();
        let root = tree(
            "standin",
            &[(
                "Cargo.toml",
                &format!("[dev-dependencies]\n{lib} = \"0.1\"\n"),
            )],
        );
        assert_eq!(scan(&root).len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_root_is_an_empty_scan_not_a_panic() {
        assert_eq!(scan(Path::new("/definitely/not/here")), vec![]);
    }
}
