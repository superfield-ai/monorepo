use std::path::{Path, PathBuf};

const MAX_SOURCE_LINES: usize = 2_000;

fn rust_sources(root: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn every_workspace_source_file_stays_below_the_navigation_ceiling() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    for directory in ["src", "crates", "workctl"] {
        rust_sources(&root.join(directory), &mut sources);
    }

    let oversized: Vec<String> = sources
        .into_iter()
        .filter_map(|path| {
            let lines = std::fs::read_to_string(&path).unwrap().lines().count();
            (lines > MAX_SOURCE_LINES).then(|| {
                format!(
                    "{} has {lines} lines",
                    path.strip_prefix(root).unwrap().display()
                )
            })
        })
        .collect();

    assert!(
        oversized.is_empty(),
        "source files above {MAX_SOURCE_LINES} lines:\n{}",
        oversized.join("\n")
    );
}

#[test]
fn oversized_entrypoints_delegate_to_named_domains() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let forgectl = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(forgectl.contains("mod cmd;"));
    assert!(forgectl.contains("cmd::execute(db, command, agent, now)"));
    for domain in ["feature", "plan", "system", "workflow", "completion"] {
        assert!(root.join(format!("src/cmd/{domain}.rs")).is_file());
    }

    let plan = std::fs::read_to_string(root.join("crates/core/src/plan/mod.rs")).unwrap();
    for domain in ["schema", "sidecar", "paths", "lock", "git", "yaml"] {
        assert!(plan.contains(&format!("mod {domain};")));
    }
    assert!(!plan.contains("pub use paths::*"));
    for transitional in ["store.rs", "save.rs", "commit.rs", "completion.rs"] {
        assert!(
            !root
                .join("crates/core/src/plan")
                .join(transitional)
                .exists(),
            "{transitional} must be folded into its owning plan submodule"
        );
    }
    for (module, owned_item) in [
        ("sidecar.rs", "pub fn load("),
        ("yaml.rs", "pub fn save("),
        ("git.rs", "fn commit("),
        ("paths.rs", "pub fn bootstrap("),
        ("schema.rs", "fn completion_dates("),
    ] {
        let source =
            std::fs::read_to_string(root.join("crates/core/src/plan").join(module)).unwrap();
        assert!(
            source.contains(owned_item),
            "{module} does not own {owned_item}"
        );
        assert!(
            !source.contains("use super::*;"),
            "{module} imports its parent's internals wholesale"
        );
    }

    let workctl = std::fs::read_to_string(root.join("workctl/src/main.rs")).unwrap();
    for domain in ["harness.rs", "sandbox.rs", "governance.rs"] {
        assert!(workctl.contains(&format!("include!(\"{domain}\")")));
    }
    assert!(root.join("workctl/src/flow_engine.rs").is_file());
}
