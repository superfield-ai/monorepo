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

/// `ci-volumes-disposed-and-deduped`: a container removed without `-v`
/// keeps its anonymous volumes, by docker's design, and one such call site
/// leaked 12,800 volumes before anyone looked. Production sources spell
/// removal through `forge_sandbox::container_rm_args` or carry `-v`
/// literally; a test's cleanup of a container it made itself is exempt.
#[test]
fn no_production_source_removes_a_container_without_its_volumes() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let mut sources = Vec::new();
    for dir in ["src", "crates", "workctl"] {
        rust_sources(&root.join(dir), &mut sources);
    }
    let mut offenders = Vec::new();
    for path in sources {
        let rel = path.strip_prefix(root).unwrap().display().to_string();
        if rel.contains("/tests/") || rel.ends_with("_tests.rs") || rel.ends_with("/tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        // An inline `#[cfg(test)] mod tests` is a test too — including the one
        // in `forge_sandbox::volumes` that reproduces the leak on purpose.
        let production = text
            .lines()
            .take_while(|line| !line.contains("#[cfg(test)]"));
        for (number, line) in production.enumerate() {
            let bare_rm = (line.contains(r#""rm", "-f","#) || line.contains(r#""rm", "--force","#))
                && !line.contains(r#""-v""#);
            if bare_rm {
                offenders.push(format!("{rel}:{}: {}", number + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "docker container removal without -v (use forge_sandbox::container_rm_args):\n{}",
        offenders.join("\n")
    );
}

#[test]
fn every_workspace_source_file_stays_below_the_navigation_ceiling() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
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
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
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

/// `forgectl-tests-fewer-binaries`: `autotests = false` means a test file
/// that is not declared as a module of one of the three test executables
/// never runs. This refuses that silently-dropped file, and a file declared
/// twice.
#[test]
fn every_integration_test_file_is_a_module_of_exactly_one_test_executable() {
    let root = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(
        manifest.contains("autotests = false"),
        "Cargo.toml must keep autotests = false, or every tests/*.rs becomes its own 200 MB \
         executable again"
    );
    let mains = ["binary_tests.rs", "library_tests.rs", "docs_tests.rs"];
    let mut declared: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for main in mains {
        let text = std::fs::read_to_string(root.join("tests").join(main)).unwrap();
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("#[path = \"") {
                if let Some(file) = rest.strip_suffix("\"]") {
                    *declared.entry(file.to_string()).or_insert(0) += 1;
                }
            }
        }
    }
    let mut missing = Vec::new();
    let mut doubled = Vec::new();
    for entry in std::fs::read_dir(root.join("tests")).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".rs") || mains.contains(&name.as_str()) {
            continue;
        }
        match declared.get(&name).copied().unwrap_or(0) {
            0 => missing.push(name),
            1 => {}
            _ => doubled.push(name),
        }
    }
    missing.sort();
    doubled.sort();
    assert!(
        missing.is_empty() && doubled.is_empty(),
        "tests/*.rs not declared in exactly one of {mains:?}: missing {missing:?}, doubled \
         {doubled:?}; add `#[path = \"<file>\"] mod <stem>;` to the right executable"
    );
}
