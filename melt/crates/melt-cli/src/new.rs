//! `melt new <name>`: writes the blueprint layout for a new app (ARCH-A-001, IMPL-ARCH-RS-011).
//! M0 scope: layout, docs stubs, toolchain pin, ledger. CI and rulesets arrive in M10. The deploy spec for `melt deploy`
//! on melt-runtime arrives in M9.

use std::fs;
use std::io;
use std::path::Path;

const LEDGER: &str = include_str!("../../../docs/blueprint/conformance.yaml");
/// Workflow files written to `.github/workflows`, in the same order as `doctor::CHECKS` plus the merge queue.
const WORKFLOWS: [(&str, &str); 13] = [
    (
        "rust-build.yml",
        include_str!("../templates/workflows/rust-build.yml"),
    ),
    (
        "rust-lint.yml",
        include_str!("../templates/workflows/rust-lint.yml"),
    ),
    (
        "rust-format.yml",
        include_str!("../templates/workflows/rust-format.yml"),
    ),
    (
        "rust-unit.yml",
        include_str!("../templates/workflows/rust-unit.yml"),
    ),
    (
        "rust-integration.yml",
        include_str!("../templates/workflows/rust-integration.yml"),
    ),
    (
        "rust-e2e.yml",
        include_str!("../templates/workflows/rust-e2e.yml"),
    ),
    (
        "rust-coverage.yml",
        include_str!("../templates/workflows/rust-coverage.yml"),
    ),
    (
        "pr-checklist.yml",
        include_str!("../templates/workflows/pr-checklist.yml"),
    ),
    (
        "pr-depends-on.yml",
        include_str!("../templates/workflows/pr-depends-on.yml"),
    ),
    (
        "pr-issue-checklist.yml",
        include_str!("../templates/workflows/pr-issue-checklist.yml"),
    ),
    (
        "pr-conflicts.yml",
        include_str!("../templates/workflows/pr-conflicts.yml"),
    ),
    (
        "pr-single-issue.yml",
        include_str!("../templates/workflows/pr-single-issue.yml"),
    ),
    (
        "merge-queue.yml",
        include_str!("../templates/workflows/merge-queue.yml"),
    ),
];
const RULESET: &str = include_str!("../templates/ruleset.json");
const PR_TEMPLATE: &str = include_str!("../templates/PULL_REQUEST_TEMPLATE.md");
const CRATES: [(&str, &str, &str, &[&str]); 5] = [
    (
        "core",
        "Shared types and contracts. Both server and web import this. Nothing else is shared.",
        "any",
        &["melt-core"],
    ),
    (
        "server",
        "Native only. HTTP API, auth, and agent routes.",
        "native",
        &["melt-auth", "melt-http"],
    ),
    (
        "web",
        "Builds for wasm32 only. No server dependency may resolve.",
        "wasm",
        &[],
    ),
    (
        "db",
        "Pools, migrations, and queries. Never a dependency of the worker.",
        "native",
        &["melt-data", "melt-pg"],
    ),
    (
        "worker",
        "API-only worker. No database crate, no database env vars.",
        "native",
        &["melt-worker"],
    ),
];

/// The commit on the monorepo trunk that `melt new` pins by default. Release tags for the melt group go through
/// flowd (`forgectl release-tag`), so until one exists the default is an exact rev. Move it when melt changes.
pub const DEFAULT_MELT_REV: &str = "2a27bd5c43a37fd25464b688f6633916141ebeb4";

/// How a melt dependency line is pinned. Both forms are exact: a branch is never accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pin {
    Rev(String),
    Tag(String),
}

/// Where an app outside the monorepo finds melt: a git source pinned in every melt dependency line.
/// Melt crates inherit version, edition, license and repository from the monorepo root, so they resolve only as git
/// or path dependencies of a full checkout. They cannot be copied out or published to a registry (`docs/design/new.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeltSource {
    pub git: String,
    pub pin: Pin,
}

impl MeltSource {
    fn dependency(&self, name: &str) -> String {
        let (key, value) = match &self.pin {
            Pin::Rev(v) => ("rev", v),
            Pin::Tag(v) => ("tag", v),
        };
        format!(
            "{name} = {{ git = \"{}\", {key} = \"{value}\" }}\n",
            self.git
        )
    }
}

impl Default for MeltSource {
    fn default() -> Self {
        MeltSource {
            git: "https://github.com/superfield-ai/monorepo".into(),
            pin: Pin::Rev(DEFAULT_MELT_REV.into()),
        }
    }
}

/// `cargo deny check` policy for a generated app. Registry and git sources are named, never open.
const DENY: &str = "[advisories]\nversion = 2\n\n[licenses]\nversion = 2\nallow = [\"Apache-2.0\", \"MIT\", \"BSD-3-Clause\", \"ISC\", \"Unicode-3.0\", \"Zlib\", \"CC0-1.0\"]\n\n[bans]\nmultiple-versions = \"warn\"\nwildcards = \"deny\"\n\n[sources]\nunknown-registry = \"deny\"\nunknown-git = \"deny\"\nallow-registry = [\"https://github.com/rust-lang/crates.io-index\"]\nallow-git = [\"{GIT}\"]\n";

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn write(root: &Path, rel: &str, body: &str) -> io::Result<()> {
    let p = root.join(rel);
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(p, body)
}

pub fn generate(root: &Path, name: &str, melt: &MeltSource) -> io::Result<()> {
    if root.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", root.display()),
        ));
    }
    let members: Vec<String> = CRATES
        .iter()
        .map(|(c, _, _, _)| format!("\"crates/{c}\""))
        .collect();
    write(
        root,
        "Cargo.toml",
        &format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n\n[workspace.package]\nedition = \"2021\"\nversion = \"0.1.0\"\npublish = false\n\n[workspace.lints.rust]\nunsafe_code = \"forbid\"\n\n[profile.release]\nlto = true\ncodegen-units = 1\n",
            members.join(", ")
        ),
    )?;
    write(root, "rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\ncomponents = [\"rustfmt\", \"clippy\"]\ntargets = [\"wasm32-unknown-unknown\"]\n")?;
    write(root, "deny.toml", &DENY.replace("{GIT}", &melt.git))?;
    write(
        root,
        ".gitignore",
        "/target\nnext-prompt.md\n.env\n.env.*\n",
    )?;

    for (c, purpose, target, deps) in CRATES {
        let pkg = format!("{name}-{c}");
        write(
            root,
            &format!("crates/{c}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{pkg}\"\nversion.workspace = true\nedition.workspace = true\npublish.workspace = true\n\n[lints]\nworkspace = true\n\n[dependencies]\n{}",
                deps.iter().map(|d| melt.dependency(d)).collect::<String>()
            ),
        )?;
        let guard = match target {
            "native" => "#![cfg(not(target_arch = \"wasm32\"))]\n",
            "wasm" => "#![cfg(target_arch = \"wasm32\")]\n",
            _ => "",
        };
        write(
            root,
            &format!("crates/{c}/src/lib.rs"),
            &format!("//! {purpose}\n{guard}"),
        )?;
    }

    for dir in ["unit", "integration", "e2e", "smoke", "fixtures"] {
        write(root, &format!("tests/{dir}/.gitkeep"), "")?;
    }
    write(root, "docs/prd.md", &format!("# {name} product requirements\n\nFill in from the product-owner interview. Each requirement needs a testable acceptance criterion.\n\n## Users and roles\n\n## Workflows\n\n## Integrations\n"))?;
    write(
        root,
        "docs/architecture.md",
        &format!(
            "# {name} architecture\n\nMatches the tree. Update with any change to `crates/`.\n\n{}",
            CRATES
                .iter()
                .map(|(c, p, _, _)| format!("- `crates/{c}`: {p}\n"))
                .collect::<String>()
        ),
    )?;
    write(root, "docs/dependencies.md", "# Dependencies\n\nEvery crate in `Cargo.lock` needs a line: name, used by, and why a rewrite is not worth it.\n\nNone yet.\n")?;
    write(root, "docs/blueprint/conformance.yaml", LEDGER)?;
    write(root, ".superfield/.gitkeep", "")?;
    for (file, text) in WORKFLOWS {
        write(root, &format!(".github/workflows/{file}"), text)?;
    }
    write(root, ".github/ruleset.json", RULESET)?;
    write(root, ".github/PULL_REQUEST_TEMPLATE.md", PR_TEMPLATE)?;
    let starter = crate::runbook::emit("upgrade").map_err(io::Error::other)?;
    write(root, "runbooks/upgrade.yaml", &starter)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("melt-new-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("acme-billing"));
        for bad in ["", "Acme", "1app", "a b", "a/b", "../x"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn generates_layout_and_ledger() {
        let root = scratch("layout").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        for p in [
            "Cargo.toml",
            "crates/core/src/lib.rs",
            "crates/worker/Cargo.toml",
            "tests/e2e/.gitkeep",
            "docs/prd.md",
            "docs/blueprint/conformance.yaml",
            "rust-toolchain.toml",
            "runbooks/upgrade.yaml",
            ".github/ruleset.json",
            ".github/PULL_REQUEST_TEMPLATE.md",
            ".github/workflows/rust-build.yml",
            ".github/workflows/pr-conflicts.yml",
            ".github/workflows/merge-queue.yml",
        ] {
            assert!(root.join(p).exists(), "{p}");
        }
        let web = fs::read_to_string(root.join("crates/web/src/lib.rs")).unwrap();
        assert!(web.contains("wasm32"));
        let ledger = fs::read_to_string(root.join("docs/blueprint/conformance.yaml")).unwrap();
        assert_eq!(crate::ledger::parse(&ledger).unwrap().len(), 1372);
        crate::runbook::validate_file(&root.join("runbooks/upgrade.yaml")).unwrap();
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn manifests_pin_forbid_unsafe_and_never_publish() {
        let root = scratch("manifest").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        let ws = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(ws.contains("unsafe_code = \"forbid\"") && ws.contains("publish = false"));
        let core = fs::read_to_string(root.join("crates/core/Cargo.toml")).unwrap();
        assert!(core.contains(&format!("rev = \"{DEFAULT_MELT_REV}\"")));
        assert!(core.contains("[lints]\nworkspace = true"));
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// The default pin must name a commit that is public. Outside a git checkout there is nothing to ask.
    #[test]
    fn default_rev_is_on_the_trunk() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(here)
                .args(args)
                .output()
        };
        if !git(&["rev-parse", "--git-dir"]).is_ok_and(|o| o.status.success()) {
            return;
        }
        let known = git(&["cat-file", "-e", &format!("{DEFAULT_MELT_REV}^{{commit}}")]).unwrap();
        assert!(
            known.status.success(),
            "default rev {DEFAULT_MELT_REV} is not in this repository"
        );
        for trunk in ["origin/main", "main"] {
            let o = git(&["merge-base", "--is-ancestor", DEFAULT_MELT_REV, trunk]).unwrap();
            if o.status.success() {
                return;
            }
        }
        panic!("default rev {DEFAULT_MELT_REV} is not an ancestor of the trunk");
    }

    #[test]
    fn refuses_to_overwrite() {
        let root = scratch("exists");
        fs::create_dir_all(&root).unwrap();
        assert!(generate(&root, "demo", &MeltSource::default()).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
