//! What the two surfaces that describe the capability boundary say, measured
//! against what the gate does when you type the command.
//!
//! `show-plan`'s footer said reshaping the DAG "(dependencies, groups, bump)"
//! needed `FORGECTL_CAPS=replan`. `group-add-feature` has always been gated on
//! `plan`, which is granted by default. Since `AGENTS.md` tells every agent to
//! run `show-plan` first, the footer was the most-read sentence in the tool and
//! it was wrong about the one operation that decides whether new work lands in
//! the plan or behind it — an ungrouped feature sorts after everything planned.
//!
//! These run the **real binary** rather than the library: the footer is a thing
//! the process prints, and a claim about what an agent reads has to be measured
//! against what comes out of stdout.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// Exit code for a capability refusal, from `forge_core::exit::EXIT_CAPABILITY`.
/// Repeated as a literal on purpose: 3 is the part callers depend on.
const REFUSED: i32 = 3;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_bbc337f4();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-cap-surfaces-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>` in the posture this is all about: no
/// `FORGECTL_CAPS` at all, which is the default grant.
fn forgectl(store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

/// The same, under an explicit `$FORGECTL_CAPS` — the posture in which the
/// default grant and the caller's grant are different things.
fn forgectl_with_caps(store: &Path, caps: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env("FORGECTL_CAPS", caps)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// Read a rendered capability block back the way an agent reads it: which
/// family heading each command name is printed beneath.
///
/// `open_family` recognizes a heading line and yields the capability it opens;
/// everything else contributes comma-separated names to the open family.
fn families_from(
    text: &str,
    open_family: impl Fn(&str) -> Option<String>,
) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let mut family: Option<String> = None;
    for line in text.lines() {
        if let Some(cap) = open_family(line) {
            family = Some(cap);
            continue;
        }
        let Some(cap) = family.clone() else { continue };
        if !line.starts_with("    ") && !line.starts_with("      ") {
            family = None;
            continue;
        }
        for name in line.split(',') {
            let name = name.trim();
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
                out.insert(name.to_string(), cap.clone());
            }
        }
    }
    out
}

/// `show-plan`'s footer: `  <cap>   [yes] <summary>`.
fn plan_footer_families(text: &str) -> std::collections::BTreeMap<String, String> {
    families_from(text, |line| {
        let rest = line.strip_prefix("  ")?;
        if rest.starts_with(' ') {
            return None;
        }
        let cap = rest.split_whitespace().next()?;
        matches!(cap, "spec" | "plan" | "replan").then(|| cap.to_string())
    })
}

/// `show-capabilities`' table: `  [yes] plan    <summary>`.
fn show_capabilities_families(text: &str) -> std::collections::BTreeMap<String, String> {
    families_from(text, |line| {
        let rest = line.strip_prefix("  [")?;
        let cap = rest.split(']').nth(1)?.split_whitespace().next()?;
        matches!(cap, "spec" | "plan" | "replan").then(|| cap.to_string())
    })
}

/// The reported contradiction, end to end.
///
/// Two-phase on purpose: the same binary, in the same posture, is asked to run
/// both commands, so "the footer is right" is measured against a refusal that
/// actually happened and a success that actually happened — not against the
/// footer agreeing with a second copy of itself.
#[test]
fn the_plan_footer_agrees_with_what_the_default_grant_actually_permits() {
    let root = scratch("footer");
    let store = root.join("work.plan");

    assert_eq!(
        forgectl(&store, &["add-feature", "aa", "a problem", "feature/aa"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        forgectl(
            &store,
            &[
                "add-group",
                "e1-foundations",
                "--name",
                "Foundations",
                "--goal",
                "lay the base"
            ]
        )
        .status
        .code(),
        Some(0)
    );

    // What the gate does.
    let grouped = forgectl(&store, &["group-add-feature", "e1-foundations", "aa"]);
    assert_eq!(
        grouped.status.code(),
        Some(0),
        "group-add-feature must succeed with no FORGECTL_CAPS set:\n{}\n{}",
        stdout(&grouped),
        String::from_utf8_lossy(&grouped.stderr),
    );
    let bumped = forgectl(&store, &["bump-now", "aa"]);
    assert_eq!(
        bumped.status.code(),
        Some(REFUSED),
        "bump-now must be refused in the same posture:\n{}",
        stdout(&bumped),
    );

    // What the footer says about those same two commands.
    let footer = plan_footer_families(&stdout(&forgectl(&store, &["show-plan"])));
    assert_eq!(
        footer.get("group-add-feature").map(String::as_str),
        Some("plan"),
        "show-plan's footer contradicts a group-add-feature that just succeeded: {:?}",
        footer,
    );
    assert_eq!(
        footer.get("bump-now").map(String::as_str),
        Some("replan"),
        "show-plan's footer contradicts a bump-now that was just refused: {:?}",
        footer,
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The two surfaces describe one boundary, so they name one family for every
/// command. Compared as whole maps: a command that only one of them prints is
/// as much a contradiction as one they file differently.
#[test]
fn show_plan_and_show_capabilities_file_every_command_the_same_way() {
    let root = scratch("agree");
    let store = root.join("work.plan");
    assert_eq!(
        forgectl(&store, &["add-feature", "aa", "a problem", "feature/aa"])
            .status
            .code(),
        Some(0)
    );

    let footer = plan_footer_families(&stdout(&forgectl(&store, &["show-plan"])));
    let table = show_capabilities_families(&stdout(&forgectl(&store, &["show-capabilities"])));

    assert!(
        footer.contains_key("group-add-feature") && footer.contains_key("bump-now"),
        "the footer parse found nothing to compare: {:?}",
        footer
    );
    assert_eq!(footer, table);

    let _ = std::fs::remove_dir_all(&root);
}

/// The heading line the footer opens `cap`'s family with.
fn footer_heading(text: &str, cap: &str) -> String {
    text.lines()
        .find(|l| l.starts_with(&format!("  {} ", cap)))
        .unwrap_or_else(|| panic!("show-plan printed no {} heading:\n{}", cap, text))
        .to_string()
}

/// The footer describes the grant this caller is running under, not the
/// default grant.
///
/// Two-phase against the gate, twice over, in the one posture where the two
/// answers differ. `plan` is in the default grant, so with `FORGECTL_CAPS=spec`
/// a block computed from `DEFAULT_CAPS` says "granted" about a family the same
/// binary refuses on the very next line. The first version of this footer did
/// exactly that.
#[test]
fn the_footer_describes_the_callers_own_grant_not_the_default_one() {
    let root = scratch("grant");
    let store = root.join("work.plan");

    // Phase one: the default grant. group-add-feature succeeds, and the
    // footer marks plan as held.
    assert_eq!(
        forgectl(&store, &["add-feature", "aa", "a problem", "feature/aa"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        forgectl(
            &store,
            &[
                "add-group",
                "e1-foundations",
                "--name",
                "Foundations",
                "--goal",
                "lay the base"
            ]
        )
        .status
        .code(),
        Some(0)
    );
    let permitted = forgectl(&store, &["group-add-feature", "e1-foundations", "aa"]);
    assert_eq!(
        permitted.status.code(),
        Some(0),
        "group-add-feature must succeed under the default grant:\n{}",
        stdout(&permitted),
    );
    let default_plan = footer_heading(&stdout(&forgectl(&store, &["show-plan"])), "plan");
    assert!(
        default_plan.contains("[yes]"),
        "the footer withholds plan from a caller that just used it: {}",
        default_plan,
    );

    // Phase two: the same store, the same command, an explicit grant that
    // leaves plan out. The gate refuses it, so the footer must too.
    let refused = forgectl_with_caps(
        &store,
        "spec",
        &["group-add-feature", "e1-foundations", "aa"],
    );
    assert_eq!(
        refused.status.code(),
        Some(REFUSED),
        "group-add-feature must be refused under FORGECTL_CAPS=spec:\n{}",
        stdout(&refused),
    );
    let restricted = stdout(&forgectl_with_caps(&store, "spec", &["show-plan"]));
    let restricted_plan = footer_heading(&restricted, "plan");
    assert!(
        restricted_plan.contains("[NO ]"),
        "under FORGECTL_CAPS=spec the footer still grants plan, which the gate just refused: {}",
        restricted_plan,
    );
    assert!(
        footer_heading(&restricted, "spec").contains("[yes]"),
        "the footer withholds the one family FORGECTL_CAPS=spec grants: {}",
        footer_heading(&restricted, "spec"),
    );
    assert!(
        restricted.contains("FORGECTL_CAPS: spec"),
        "the footer never says which grant it is describing:\n{}",
        restricted,
    );

    // Families are still filed the same way whatever the caller holds — the
    // grant changes the marker, never the boundary.
    assert_eq!(
        plan_footer_families(&restricted),
        plan_footer_families(&stdout(&forgectl(&store, &["show-plan"]))),
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_bbc337f4() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
