//! `sandboxed-runner-builds-ctl`: `docs/workctl-development-flow.md` records the
//! sandboxed claude round that built and tested this workspace inside its own
//! container — the `sandbox set` command it ran on, the limits the container
//! actually carried, and a measured wall clock for every command. These tests
//! refuse a record that loses any of those three, and refuse the placeholder
//! that stood there before the round happened. Read through
//! `CARGO_MANIFEST_DIR`, never a cwd-relative path.

use std::path::Path;

const DOC: &str = "docs/workctl-development-flow.md";
const HEADING: &str = "### A sandboxed round builds and tests this repository";

fn read(rel: &str) -> String {
    std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(rel),
    )
    .unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

/// The lines under [`HEADING`], up to the next heading of the same level or
/// above.
fn record() -> String {
    let doc = read(DOC);
    let lines: Vec<&str> = doc.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim_end() == HEADING)
        .unwrap_or_else(|| panic!("{DOC} lacks the section `{HEADING}`"));
    lines[start + 1..]
        .iter()
        .take_while(|l| !(l.starts_with("## ") || l.starts_with("### ")))
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every data row of the first pipe table in `section`, split into cells.
/// The separator row is dropped by the filter, the header by the `skip`.
fn table_rows(section: &str) -> Vec<Vec<String>> {
    section
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('|'))
        .map(|l| {
            l.trim_matches('|')
                .split('|')
                .map(|c| c.trim().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|cells| {
            !cells
                .iter()
                .all(|c| c.chars().all(|ch| ch == '-' || ch == ':'))
        })
        .skip(1)
        .collect()
}

#[test]
fn the_record_names_the_sandbox_set_command_that_produced_it() {
    let section = record();
    for fragment in [
        "workctl sandbox set",
        "--image forge-agent-claude",
        "--egress-host index.crates.io",
        "--egress-host static.crates.io",
        "--cargo-registry",
        "--cpus 8",
        "--memory 16g",
    ] {
        assert!(
            section.contains(fragment),
            "the sandboxed-round record no longer names `{fragment}`"
        );
    }
}

#[test]
fn the_record_says_the_round_ran_with_no_no_sandbox_flag() {
    let section = record();
    assert!(section.contains("workctl run"), "{section}");
    assert!(section.contains("--debug-no-sandbox"), "{section}");
    assert!(
        section.contains("unattended-run-refuses-no-sandbox"),
        "the record no longer cites why an unattended run cannot carry the flag"
    );
}

#[test]
fn the_record_names_the_limits_the_container_carried() {
    let section = record();
    // The cgroup and mount facts, not the flags: a flag is what was asked
    // for, these are what the container was.
    for fragment in [
        "memory.max",
        "17179869184",
        "cpu.max",
        "800000 100000",
        // The one that decided what the round could not run.
        "pids.max",
        "CapEff: 0000000000000000",
        "uid=1003",
        "CARGO_HOME=/forge-cargo",
        "Read-only file system",
        "HTTPS_PROXY",
    ] {
        assert!(
            section.contains(fragment),
            "the sandboxed-round record no longer names `{fragment}`"
        );
    }
}

#[test]
fn every_recorded_command_carries_a_timing_and_a_result() {
    let section = record();
    let rows = table_rows(&section);
    assert!(
        rows.len() >= 4,
        "the sandboxed-round record times only {} commands: {rows:?}",
        rows.len()
    );
    for row in &rows {
        assert_eq!(
            row.len(),
            3,
            "a timing row is not command/time/result: {row:?}"
        );
        let (command, time, result) = (&row[0], &row[1], &row[2]);
        assert!(
            command.contains("`cargo "),
            "a timed command is not a backticked cargo command: {command}"
        );
        assert!(time.contains(" s"), "`{command}` has no wall clock: {time}");
        assert!(!result.is_empty(), "`{command}` has no recorded result");
    }
    let commands = rows
        .iter()
        .map(|r| r[0].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    // The two criteria the feature was accepted on: a build and a test subset.
    assert!(
        commands.contains("cargo build --workspace --locked"),
        "the record times no workspace build: {commands}"
    );
    assert!(
        commands.contains("cargo test -p "),
        "the record times no cargo test subset: {commands}"
    );
}

#[test]
fn the_placeholder_the_record_replaced_is_gone() {
    // Everything but the closing section, which names the placeholder in
    // order to say this test refuses it.
    let doc = read(DOC);
    let body = doc
        .split_once("## How the file is kept honest")
        .map(|(before, _)| before)
        .unwrap_or(&doc);
    assert!(
        !body.contains("Still to record"),
        "{DOC} still carries the `Still to record` placeholder alongside the record"
    );
}
