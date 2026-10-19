//! The hygiene report against a real cargo workspace made of path
//! dependencies only (so it builds offline): a duplicated crate, a default
//! feature that pulls a crate, and a dependency nothing mentions.

use forge_rust_hygiene::{analyse, render_text, Options};
use std::path::{Path, PathBuf};

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("forge-hygiene-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn krate(root: &Path, dir: &str, name: &str, version: &str, deps: &str, features: &str, src: &str) {
    write(
        &root.join(dir).join("Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n{features}\n[dependencies]\n{deps}\n"
        ),
    );
    let file = if src.contains("fn main") {
        "src/main.rs"
    } else {
        "src/lib.rs"
    };
    write(&root.join(dir).join(file), src);
}

fn workspace(root: &Path) {
    let outside = root.parent().unwrap();
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"left\", \"right\"]\nresolver = \"2\"\n",
    );
    // Crates outside the workspace root: a workspace may not contain two
    // packages of one name, and a path dependency inside it is a member (and
    // so always in the build, whatever depends on it).
    krate(
        outside,
        "shared1",
        "shared",
        "1.0.0",
        "",
        "",
        "pub fn v() -> u32 { 1 }\n",
    );
    krate(
        outside,
        "shared2",
        "shared",
        "2.0.0",
        "",
        "",
        "pub fn v() -> u32 { 2 }\n",
    );
    krate(
        root,
        "left",
        "left",
        "0.1.0",
        "shared = { path = \"../../shared1\", version = \"1\" }\n",
        "",
        "pub fn l() -> u32 { shared::v() }\n",
    );
    krate(
        root,
        "right",
        "right",
        "0.1.0",
        "shared = { path = \"../../shared2\", version = \"2\" }\n",
        "",
        "pub fn r() -> u32 { shared::v() }\n",
    );
    // `widget`'s default feature switches on `extra-lib`.
    krate(
        outside,
        "extra-lib",
        "extra-lib",
        "0.1.0",
        "",
        "",
        &(0..400).fold(String::from("pub fn e() -> u32 { 3 }\n"), |mut src, i| {
            src.push_str(&format!(
                "pub fn pad_{i}(x: u32) -> u32 {{ x.wrapping_add({i}) }}\n"
            ));
            src
        }),
    );
    krate(
        outside,
        "widget",
        "widget",
        "0.1.0",
        "extra-lib = { path = \"../extra-lib\", optional = true }\n",
        "\n[features]\ndefault = [\"extras\"]\nextras = [\"dep:extra-lib\"]\n",
        "pub fn w() -> u32 { 4 }\n",
    );
    krate(
        outside,
        "ghost",
        "ghost",
        "0.1.0",
        "",
        "",
        "pub fn g() {}\n",
    );
    krate(
        root,
        "app",
        "app",
        "0.1.0",
        "left = { path = \"../left\" }\nright = { path = \"../right\" }\nwidget = { path = \"../../widget\" }\nghost = { path = \"../../ghost\" }\n",
        "",
        "fn main() { println!(\"{}\", left::l() + right::r() + widget::w()); }\n",
    );
}

#[test]
fn it_reports_the_duplicate_the_default_feature_and_the_unmentioned_dependency_with_bytes() {
    let top = scratch("findings");
    let dir = top.join("ws");
    workspace(&dir);
    let report = analyse(&Options {
        manifest: dir.join("Cargo.toml"),
        target_dir: Some(dir.join("target")),
    })
    .expect("analysis runs");

    let dup = report
        .findings
        .iter()
        .find(|f| f.kind == "duplicate")
        .expect("a duplicate");
    assert_eq!(dup.subject, "shared");
    assert!(
        dup.detail.contains("1.0.0") && dup.detail.contains("2.0.0"),
        "{}",
        dup.detail
    );
    assert!(dup.bytes > 0);

    let feat = report
        .findings
        .iter()
        .find(|f| f.kind == "default-features")
        .expect("a default-feature finding");
    assert_eq!(feat.subject, "app -> widget");
    assert!(feat.detail.contains("extra-lib"), "{}", feat.detail);
    assert_eq!(feat.crates, vec!["extra-lib 0.1.0".to_string()]);
    assert!(feat.bytes > 0);

    let unused: Vec<&str> = report
        .findings
        .iter()
        .filter(|f| f.kind == "possibly-unused")
        .map(|f| f.subject.as_str())
        .collect();
    assert_eq!(unused, vec!["app -> ghost"], "{unused:?}");

    // Ranked by bytes, and the text report names all three.
    assert!(report.findings.windows(2).all(|w| w[0].bytes >= w[1].bytes));
    let text = render_text(&report);
    assert!(
        text.contains("duplicate")
            && text.contains("default-features")
            && text.contains("possibly-unused"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&top);
}

#[test]
fn a_clean_workspace_reports_nothing() {
    let dir = scratch("clean");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    krate(&dir, "b", "b", "0.1.0", "", "", "pub fn b() -> u32 { 1 }\n");
    krate(
        &dir,
        "a",
        "a",
        "0.1.0",
        "b = { path = \"../b\" }\n",
        "",
        "pub fn a() -> u32 { b::b() }\n",
    );
    let report = analyse(&Options {
        manifest: dir.join("Cargo.toml"),
        target_dir: Some(dir.join("target")),
    })
    .unwrap();
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert!(render_text(&report).contains("Nothing to report"));
    let _ = std::fs::remove_dir_all(&dir);
}
