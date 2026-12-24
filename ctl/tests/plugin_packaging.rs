//! The three vendor adapters must resolve one committed workflow source.
//!
//! Claude Code and Codex install the same plugin directory through separate
//! manifests; OpenCode links its command names into that directory. These
//! assertions make a copied vendor bundle or a missing native skill fail the
//! workspace gate instead of silently drifting after release.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const SKILLS: [&str; 9] = [
    "add",
    "backup",
    "capture",
    "demo-loop",
    "done",
    "next",
    "replan",
    "spec",
    "status",
];

fn root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).to_path_buf()
}

fn json(rel: &str) -> serde_json::Value {
    let path = root().join(rel);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[test]
fn claude_and_codex_marketplaces_point_at_one_plugin_root() {
    let claude = json(".claude-plugin/marketplace.json");
    let codex = json(".agents/plugins/marketplace.json");

    assert_eq!(claude["plugins"][0]["source"], "./plugins/forgectl");
    assert_eq!(codex["plugins"][0]["source"]["path"], "./plugins/forgectl");
    assert_eq!(claude["plugins"][0]["name"], "forgectl");
    assert_eq!(codex["plugins"][0]["name"], "forgectl");
}

#[test]
fn the_shared_root_exposes_the_complete_native_skill_inventory() {
    let plugin = root().join("plugins/forgectl");
    let expected: BTreeSet<_> = SKILLS.into_iter().collect();
    let actual: BTreeSet<_> = std::fs::read_dir(plugin.join("skills"))
        .expect("shared skills directory")
        .map(|entry| {
            entry
                .expect("skill directory entry")
                .file_name()
                .into_string()
                .expect("UTF-8 skill name")
        })
        .collect();
    let actual: BTreeSet<_> = actual.iter().map(String::as_str).collect();
    assert_eq!(actual, expected);

    for name in SKILLS {
        let path = plugin.join("skills").join(name).join("SKILL.md");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        assert!(
            text.starts_with(&format!("---\nname: {name}\ndescription:")),
            "{} must have Codex-compatible native skill frontmatter",
            path.display()
        );
    }

    for manifest in [".claude-plugin/plugin.json", ".codex-plugin/plugin.json"] {
        let value = json(&format!("plugins/forgectl/{manifest}"));
        assert_eq!(value["skills"], "./skills/");
    }
}

#[test]
fn no_vendor_owns_a_materialized_workflow_copy() {
    for old_root in ["plugins/common", "plugins/claude", "plugins/codex"] {
        assert!(
            !root().join(old_root).exists(),
            "{old_root} must not return as a copied plugin bundle"
        );
    }

    // demo-loop has no OpenCode command adapter: the OpenCode loop command and
    // agent were retired with the plugin loop stopgap, and `workctl run` is the
    // only loop. The demo skill stays reachable through Claude Code and Codex.
    for name in SKILLS.into_iter().filter(|name| *name != "demo-loop") {
        let link = root()
            .join(".opencode/commands")
            .join(format!("forgectl-{name}.md"));
        let text = std::fs::read_to_string(&link)
            .unwrap_or_else(|e| panic!("read {}: {e}", link.display()));
        let resolved_name = text
            .lines()
            .find_map(|line| line.strip_prefix("name: "))
            .unwrap_or_else(|| panic!("{} has no OpenCode command name", link.display()));
        assert_eq!(resolved_name, format!("forgectl-{name}"));
        assert!(
            text.contains(&format!("@plugins/forgectl/skills/{name}/SKILL.md")),
            "{} must include the canonical workflow body",
            link.display()
        );
        assert!(
            text.contains("$ARGUMENTS"),
            "{} must forward arguments",
            link.display()
        );
        assert!(
            text.lines().count() <= 9,
            "{} must remain a naming adapter, not a workflow copy",
            link.display()
        );
    }
}

#[test]
fn vendor_specific_adapters_remain_available() {
    let hooks = json("plugins/forgectl/hooks/hooks.json");
    assert_eq!(
        hooks["hooks"]["Stop"][0]["hooks"][0]["command"],
        "${CLAUDE_PLUGIN_ROOT}/scripts/trunk-clean-check.sh"
    );
    assert!(root()
        .join("plugins/forgectl/scripts/trunk-clean-check.sh")
        .is_file());
    let guard = &hooks["hooks"]["PreToolUse"][0];
    assert_eq!(guard["matcher"], "Bash");
    assert_eq!(
        guard["hooks"][0]["command"],
        "${CLAUDE_PLUGIN_ROOT}/scripts/refuse-software-ci-on-docs.sh"
    );
    assert!(root()
        .join("plugins/forgectl/scripts/refuse-software-ci-on-docs.sh")
        .is_file());
    assert!(root()
        .join("plugins/opencode/forgectl-trunk-check.ts")
        .is_file());
}

#[test]
fn antigravity_plugin_surface_uses_the_shared_root() {
    let plugin = root().join("plugins/forgectl");
    let manifest = json("plugins/forgectl/plugin.json");
    assert_eq!(manifest["name"], "forgectl");
    assert_eq!(
        manifest["$schema"],
        "https://antigravity.google/schemas/v1/plugin.json"
    );
    assert!(plugin.join("agents/forgectl-demo-loop.md").is_file());
    assert!(plugin.join("rules/forgectl.md").is_file());
    assert!(plugin.join("hooks.json").is_file());
    assert!(plugin.join("antigravity-install.sh").is_file());
}
