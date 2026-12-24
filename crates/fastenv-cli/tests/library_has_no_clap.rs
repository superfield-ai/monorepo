// library_has_no_clap.rs — the fastenv library links no clap, and the split added no feature.
//
// Canonical docs: melt/docs/decisions.md, 2026-12-22.

use std::process::Command;

fn cargo(args: &[&str]) -> String {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").into());
    let out = Command::new(cargo)
        .args(args)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .output()
        .expect("run cargo");
    assert!(
        out.status.success(),
        "cargo {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("UTF-8 output")
}

#[test]
fn no_dependent_of_the_library_links_clap() {
    const CLAP: [&str; 4] = ["clap", "clap_builder", "clap_derive", "clap_lex"];
    for package in ["melt-cli", "melt-runtime", "fastenv"] {
        let tree = cargo(&[
            "tree",
            "--locked",
            "-p",
            package,
            "-e",
            "normal,build",
            "--prefix",
            "none",
        ]);
        let names: Vec<&str> = tree
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        assert!(names.contains(&package), "no {package} in its own tree");
        let found: Vec<&&str> = CLAP.iter().filter(|c| names.contains(*c)).collect();
        assert!(found.is_empty(), "{package} links {found:?}");
    }
}

#[test]
fn neither_package_declares_a_new_feature() {
    // The features of crates/fastenv at commit b5b9d2349, before the split.
    const BASE: [&str; 4] = ["docker", "redesign-pending", "vm-snapshot", "youki"];
    let meta: serde_json::Value = serde_json::from_str(&cargo(&[
        "metadata",
        "--locked",
        "--no-deps",
        "--format-version",
        "1",
    ]))
    .expect("cargo metadata JSON");
    let packages = meta["packages"].as_array().expect("packages");
    for name in ["fastenv", "fastenv-cli"] {
        let p = packages
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("no package {name}"));
        for feature in p["features"].as_object().expect("features").keys() {
            assert!(
                BASE.contains(&feature.as_str()),
                "{name} declares the new feature {feature}"
            );
        }
    }
}
