//! `forgectl show` and `forgectl next` at binary scale
//! (`forgectl-unified-show-and-next`).
//!
//! The coherence property (next is a subset of show --ready, counts equal rows,
//! include-claimed is a superset) is proved over generated plans in
//! `crates/core/src/dag_tests/view.rs`. What only exists at binary scale is the
//! text and JSON a reader gets, so these are golden-output tests on one plan
//! that has everything the owner's decision names: a touchpoint overlap, an
//! unblocked feature another caller has claimed, a blocked feature and a done
//! one.
//!
//! The plan, by group and feature (touchpoints in brackets):
//!
//! - `g1`: `base` [src/lib.rs] (done), `lead` [src/lib.rs],
//!   `after-lead` [docs/a.md] (needs `lead`)
//! - `g2`: `clash` [src/lib.rs] (same file as `lead`)
//! - `g3`: `docs` [docs/b.md]
//! - `g4`: `held` [web/x.ts] (claimed by `worker`)
//!
//! Since the owner decisions of 12 November 2026 (`ctl/docs/decisions.md`)
//! forgectl stores and reports, and integrators enforce: `clash` is picked
//! beside `lead`, and the overlap is reported rather than refused.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-show-next-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn sh(dir: &Path, script: &str) {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .expect("failed to run shell");
    assert!(
        out.status.success(),
        "`{}` failed: {}",
        script,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run(dir: &Path, store: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env(
            "FORGECTL_STATE_DIR",
            store
                .parent()
                .expect("store sits in the scratch root")
                .join("state"),
        );
    if let Some(a) = agent {
        cmd.env("FORGECTL_AGENT", a);
    }
    crate::support::lib_helpers::allow_force_close(&mut cmd, args);
    cmd.output().expect("the forgectl binary must be runnable")
}

fn ok(dir: &Path, store: &Path, args: &[&str]) -> Output {
    let out = run(dir, store, Some("tester"), args);
    assert!(
        out.status.success(),
        "`forgectl {}` failed: {}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn add(repo: &Path, store: &Path, group: &str, id: &str, touch: &str, deps: &[&str]) {
    if !out(&run(repo, store, Some("tester"), &["list-groups"])).contains(&format!("{group} ")) {
        ok(
            repo,
            store,
            &["add-group", group, "--name", group, "--goal", "g"],
        );
    }
    let problem = format!("problem of {id}");
    let branch = format!("feature/{id}");
    let mut args = vec![
        "add-feature",
        id,
        &problem,
        &branch,
        "--acceptance-criteria",
        "c",
        "--test-plan",
        "t",
    ];
    // An empty `touch` declares nothing: the undeclared case.
    if !touch.is_empty() {
        args.extend_from_slice(&["--touchpoints", touch]);
    }
    ok(repo, store, &args);
    for d in deps {
        ok(repo, store, &["add-dependency", id, "--depends-on", d]);
    }
    ok(repo, store, &["group-add-feature", group, id]);
}

fn fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = scratch(name);
    let repo = root.join("work");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(
        &repo,
        "echo one > tracked.txt && git add -A && git commit -qm init",
    );
    let store = root.join("work.plan");
    add(&repo, &store, "g1", "base", "src/lib.rs", &[]);
    add(&repo, &store, "g1", "lead", "src/lib.rs", &["base"]);
    add(&repo, &store, "g1", "after-lead", "docs/a.md", &["lead"]);
    add(&repo, &store, "g2", "clash", "src/lib.rs", &[]);
    add(&repo, &store, "g3", "docs", "docs/b.md", &[]);
    add(&repo, &store, "g4", "held", "web/x.ts", &[]);
    ok(
        &repo,
        &store,
        &["force-close", "base", "--wontfix", "--reason", "test"],
    );
    // `workctl-dev-queue-from-forgectl-scores`: groups order nothing, so the
    // ranks write down the order the group layout used to give.
    for (id, rank) in [("lead", "-3"), ("clash", "-2"), ("docs", "-1")] {
        ok(&repo, &store, &["set-priority-rank", id, "--rank", rank]);
    }
    let claimed = run(&repo, &store, Some("worker"), &["claim", "held"]);
    assert!(
        claimed.status.success(),
        "{}",
        String::from_utf8_lossy(&claimed.stdout)
    );
    (root, repo, store)
}

/// Read as a caller that is none of the above, like the cheap-loop coordinator.
fn show(repo: &Path, store: &Path, args: &[&str]) -> String {
    let mut a = vec!["show"];
    a.extend_from_slice(args);
    let o = run(repo, store, Some("coordinator"), &a);
    assert!(
        o.status.success(),
        "{}{}",
        out(&o),
        String::from_utf8_lossy(&o.stderr)
    );
    out(&o)
}

/// Feature ids on the rows of a text view, in print order, from the lines that
/// start with a state mark.
fn row_ids(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.trim_start().splitn(3, ' ');
            let mark = it.next()?;
            let id = it.next()?;
            matches!(mark, "+" | ">" | "=" | "~" | ".").then(|| id.to_string())
        })
        .collect()
}

#[test]
fn show_default_is_the_tree_of_incomplete_work_with_honest_counts() {
    let (root, repo, store) = fixture("default");
    let text = show(&repo, &store, &[]);
    assert!(
        text.contains("SHOW \u{2014} 5 feature(s): 3 ready, 1 unblocked but claimed, 1 blocked, 0 spinning, 0 done"),
        "{text}"
    );
    // The done feature is hidden; ready work is listed first in pick order.
    assert!(
        !text.contains("base"),
        "done work is not in the default view:\n{text}"
    );
    assert!(
        text.contains("READY, in pick order\n  > lead [specced] risk=5"),
        "{text}"
    );
    assert!(
        text.contains("UNBLOCKED BUT CLAIMED (1), held by someone else\n  = held"),
        "{text}"
    );
    assert!(
        text.contains(
            "  . after-lead [specced] risk=5 \u{2014} problem of after-lead  waits on: lead"
        ),
        "{text}"
    );
    let rows = row_ids(&text);
    // Header says 5; the tree and the ready/claimed sections print the same rows.
    let tree: Vec<&String> = rows.iter().collect();
    assert!(tree.len() >= 5, "{rows:?}");
    for id in ["lead", "clash", "docs", "held", "after-lead"] {
        assert!(rows.iter().any(|r| r == id), "{id} missing from {rows:?}");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn show_filters_ready_completed_claimed_blocked_group() {
    let (root, repo, store) = fixture("filters");
    let ready = show(&repo, &store, &["--ready"]);
    assert!(ready.contains("3 feature(s): 3 ready"), "{ready}");
    assert!(
        !ready.contains("held"),
        "a claimed feature is not ready:\n{ready}"
    );

    let wide = show(&repo, &store, &["--ready", "--include-claimed"]);
    assert!(
        wide.contains("4 feature(s): 3 ready, 1 unblocked but claimed"),
        "{wide}"
    );

    let done = show(&repo, &store, &["--completed"]);
    assert!(
        done.contains("1 feature(s)") && done.contains("+ base"),
        "{done}"
    );

    let claimed = show(&repo, &store, &["--claimed"]);
    assert!(
        claimed.contains("1 feature(s)") && claimed.contains("= held"),
        "{claimed}"
    );
    assert!(claimed.contains("claimed by"), "{claimed}");

    let blocked = show(&repo, &store, &["--blocked"]);
    assert!(
        blocked.contains("1 feature(s)") && blocked.contains(". after-lead"),
        "{blocked}"
    );

    let group = show(&repo, &store, &["--group", "g1"]);
    assert!(group.contains("2 feature(s)"), "{group}");
    assert!(
        group.contains("lead") && !group.contains("clash"),
        "{group}"
    );

    let both = show(&repo, &store, &["--ready", "--claimed"]);
    assert!(
        both.contains("Nothing matches."),
        "filters compose by intersection:\n{both}"
    );

    let all = show(&repo, &store, &["--all"]);
    assert!(
        all.contains("6 feature(s)") && all.contains("1 done"),
        "{all}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn show_json_counts_equal_the_rows_and_mark_the_claimed_state() {
    let (root, repo, store) = fixture("json");
    let v: serde_json::Value = serde_json::from_str(&show(&repo, &store, &["--json"])).unwrap();
    let rows = v["features"].as_array().unwrap();
    let s = &v["summary"];
    assert_eq!(s["features_shown"].as_u64().unwrap() as usize, rows.len());
    let n = |state: &str| rows.iter().filter(|r| r["state"] == state).count() as u64;
    assert_eq!(s["features_ready"].as_u64().unwrap(), n("ready"));
    assert_eq!(
        s["features_claimed_unblocked"].as_u64().unwrap(),
        n("claimed")
    );
    assert_eq!(s["features_blocked"].as_u64().unwrap(), n("blocked"));
    assert_eq!(v["ready"], serde_json::json!(["lead", "clash", "docs"]));
    assert_eq!(v["claimed_unblocked"], serde_json::json!(["held"]));
    let held = rows.iter().find(|r| r["id"] == "held").unwrap();
    assert_eq!(held["state"], "claimed");
    assert_eq!(held["ready"], false);
    assert!(held["claimed_by"].as_str().unwrap().contains("worker"));
    assert_eq!(v["next"]["id"], "lead");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn next_is_one_by_default_and_a_subset_of_show_ready() {
    let (root, repo, store) = fixture("next-one");
    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "--allow-dirty"],
    );
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("PRIMARY lead [specced]"), "{text}");
    assert!(!text.contains("SPEC"), "{text}");
    assert!(text.contains("2 more ready beyond -n 1"), "{text}");
    assert!(
        !text.contains("SKIP (skipped)"),
        "a full wave is not itemised:\n{text}"
    );
    assert!(
        text.contains("SKIP (claimed) held: claimed by worker"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn next_n_picks_a_touchpoint_overlap_reports_it_and_skips_only_the_claim() {
    let (root, repo, store) = fixture("next-three");
    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "3", "--allow-dirty"],
    );
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("PRIMARY lead"), "{text}");
    assert!(
        text.contains("SPEC clash"),
        "clash shares src/lib.rs with lead and is picked anyway:\n{text}"
    );
    assert!(text.contains("SPEC docs"), "{text}");
    assert!(!text.contains("Asked for 3"), "{text}");
    assert!(text.contains("OVERLAP lead clash: src/lib.rs"), "{text}");
    assert!(text.contains("OVERLAP clash lead: src/lib.rs"), "{text}");
    assert!(!text.contains("SKIP (conflict)"), "{text}");
    assert!(text.contains("SKIP (claimed) held: claimed by"), "{text}");
    assert!(
        text.contains("SKIP (blocked) after-lead: waits on lead"),
        "{text}"
    );
    // Every pick is in `show --ready`.
    let ready = show(&repo, &store, &["--ready"]);
    for id in ["lead", "clash", "docs"] {
        assert!(ready.contains(&format!("> {id} ")), "{ready}");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn next_n_larger_than_the_ready_set_returns_every_ready_feature_and_does_not_claim() {
    let (root, repo, store) = fixture("next-big");
    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "50", "--json", "--allow-dirty"],
    );
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    let picks: Vec<&str> = v["picks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(picks, vec!["lead", "clash", "docs"]);
    // Read-only without --claim: the plan is unchanged.
    let after = show(&repo, &store, &["--claimed"]);
    assert!(after.contains("1 feature(s)"), "{after}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn next_claim_takes_every_pick_and_the_picks_leave_the_ready_set() {
    let (root, repo, store) = fixture("next-claim");
    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &[
            "next",
            "-n",
            "3",
            "--claim",
            "--allow-dirty",
            "--allow-stale-release",
        ],
    );
    let text = out(&o);
    assert!(
        o.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        text.contains("Claimed lead for")
            && text.contains("Claimed clash for")
            && text.contains("Claimed docs for"),
        "every pick is claimed as picked, overlap included:\n{text}"
    );
    assert!(text.contains("OVERLAP lead clash: src/lib.rs"), "{text}");
    // Claimed by the caller itself, they still show as its own ready work;
    // a different caller sees them as unblocked but claimed.
    let other = out(&run(
        &repo,
        &store,
        Some("someone-else"),
        &["show", "--claimed"],
    ));
    assert!(
        other.contains("= lead") && other.contains("= clash") && other.contains("= docs"),
        "{other}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_old_read_commands_agree_with_show_and_say_they_are_deprecated() {
    let (root, repo, store) = fixture("aliases");
    let summary = run(&repo, &store, Some("coordinator"), &["status-summary"]);
    assert!(
        out(&summary).contains("3 ready"),
        "status-summary counts what show --ready lists:\n{}",
        out(&summary)
    );
    assert!(String::from_utf8_lossy(&summary.stderr).contains("deprecated"));
    let ready = run(&repo, &store, Some("coordinator"), &["show-ready"]);
    let ids: Vec<String> = out(&ready)
        .lines()
        .map(|l| l.split(' ').next().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec!["lead", "clash", "docs"]);
    assert!(String::from_utf8_lossy(&ready.stderr).contains("use `forgectl show --ready`"));
    let _ = std::fs::remove_dir_all(root);
}

/// Claim ages are wall-clock: `(0s ago)` in one run is `(1s ago)` in the next
/// when two commands straddle a second. Replace exactly that token, in both
/// strings, and keep every other byte compared.
fn without_claim_age(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(" (") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 2..];
        match tail.find(" ago)") {
            Some(j)
                if !tail[..j].is_empty()
                    && tail[..j]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == ' ') =>
            {
                out.push_str(" (<age> ago)");
                rest = &tail[j + " ago)".len()..];
            }
            _ => {
                out.push_str(" (");
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn the_claim_age_token_is_the_only_thing_normalised() {
    assert_eq!(
        without_claim_age("x claimed by worker (0s ago) y (kept) z (2m 3s ago)"),
        "x claimed by worker (<age> ago) y (kept) z (<age> ago)"
    );
}

#[test]
fn show_plan_is_show_full_plus_the_alias_note() {
    let (root, repo, store) = fixture("full");
    let plan = run(&repo, &store, Some("coordinator"), &["show-plan"]);
    let full = run(&repo, &store, Some("coordinator"), &["show", "--full"]);
    assert!(plan.status.success() && full.status.success());
    assert_eq!(
        without_claim_age(&out(&plan)),
        without_claim_age(&out(&full)),
        "show-plan is exactly show --full"
    );
    let note = String::from_utf8_lossy(&plan.stderr);
    assert!(
        note.contains("`forgectl show-plan` is deprecated")
            && note.contains("use `forgectl show --full`"),
        "{note}"
    );
    assert!(!String::from_utf8_lossy(&full.stderr).contains("deprecated"));
    let text = out(&full);
    // Nothing the old report had is lost, and the claimed work is named.
    for part in [
        "PLAN \u{2014}",
        "NEXT\n  lead (risk 5)",
        "READY NOW (3 ready, wave of 3)",
        "THE PLAN",
        "HOW TO WORK THIS",
    ] {
        assert!(text.contains(part), "missing {part:?}:\n{text}");
    }
    assert!(
        text.contains("UNBLOCKED BUT CLAIMED (1)")
            && text.contains("held [in-progress] risk=5 claimed by worker"),
        "{text}"
    );
    // The JSON form agrees too.
    let pj = run(&repo, &store, Some("coordinator"), &["show-plan", "--json"]);
    let fj = run(
        &repo,
        &store,
        Some("coordinator"),
        &["show", "--full", "--json"],
    );
    assert_eq!(out(&pj), out(&fj));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_next_line_of_show_plan_is_the_first_row_of_next() {
    let (root, repo, store) = fixture("next-line");
    let text = out(&run(
        &repo,
        &store,
        Some("coordinator"),
        &["show", "--full"],
    ));
    let line = text
        .lines()
        .skip_while(|l| *l != "NEXT")
        .nth(1)
        .unwrap()
        .trim()
        .to_string();
    let next = out(&run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "--allow-dirty", "--json"],
    ));
    let v: serde_json::Value = serde_json::from_str(&next).unwrap();
    let id = v["picks"][0]["id"].as_str().unwrap();
    assert!(
        line.starts_with(&format!("{id} ")),
        "NEXT says {line:?}, next says {id}"
    );
    let ready = show(&repo, &store, &["--ready"]);
    assert_eq!(row_ids(&ready).first().map(String::as_str), Some(id));
    let _ = std::fs::remove_dir_all(root);
}

/// A feature whose files a claimed one holds is still offered (owner
/// decisions of 12 November 2026): the overlap with the claim is reported on
/// the pick, `claimed`, and `show` keeps its conflict column as a report.
#[test]
fn next_offers_a_feature_that_overlaps_a_claimed_one_and_reports_the_claim() {
    let (root, repo, store) = fixture("claimed-overlap");
    add(&repo, &store, "g5", "inflight", "api", &[]);
    add(&repo, &store, "g6", "sibling", "api/x.rs", &[]);
    let claimed = run(&repo, &store, Some("worker"), &["claim", "inflight"]);
    assert!(claimed.status.success(), "{}", out(&claimed));
    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "5", "--allow-dirty"],
    );
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("SPEC sibling"), "{text}");
    assert!(
        text.contains("OVERLAP sibling inflight: api/x.rs (claimed, in flight)"),
        "{text}"
    );
    assert!(!text.contains("SKIP (conflict)"), "{text}");
    let json = out(&run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "5", "--json", "--allow-dirty"],
    ));
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let sibling = v["picks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "sibling")
        .unwrap_or_else(|| panic!("{json}"));
    assert_eq!(
        sibling["overlaps"],
        serde_json::json!([{"with": "inflight", "paths": ["api/x.rs"], "claimed": true}])
    );
    let ready = show(&repo, &store, &["--ready"]);
    let line = ready
        .lines()
        .find(|l| l.contains("> sibling "))
        .unwrap_or_else(|| panic!("{ready}"));
    assert!(
        line.contains("conflict: touchpoints overlap inflight (claimed, in flight) at api/x.rs"),
        "{line}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// `forgectl-external-plan-dependency`: an unresolved external dependency
/// takes a feature out of `next` and `show --ready`, and both name the ref.
/// Recording evidence puts it back.
#[test]
fn external_dependency_unresolved_keeps_a_feature_out_of_next_and_show_ready() {
    let (root, repo, store) = fixture("external");
    ok(
        &repo,
        &store,
        &["add-external-dependency", "docs", "--on", "web:login-page"],
    );

    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "3", "--allow-dirty"],
    );
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(!text.contains("SPEC docs"), "{text}");
    assert!(!text.contains("PRIMARY docs"), "{text}");
    assert!(
        text.contains("SKIP (blocked) docs: waits on external:web:login-page"),
        "{text}"
    );

    let ready = show(&repo, &store, &["--ready"]);
    assert!(!ready.contains("> docs "), "{ready}");
    let blocked = show(&repo, &store, &["--blocked"]);
    assert!(
        blocked.contains(". docs") && blocked.contains("waits on: external:web:login-page"),
        "{blocked}"
    );
    let v: serde_json::Value = serde_json::from_str(&show(&repo, &store, &["--json"])).unwrap();
    assert!(
        !v["ready"].as_array().unwrap().iter().any(|id| id == "docs"),
        "{v}"
    );

    ok(
        &repo,
        &store,
        &[
            "resolve-external-dependency",
            "docs",
            "--on",
            "web:login-page",
            "--evidence",
            "web merged login-page at abc123",
        ],
    );
    let ready = show(&repo, &store, &["--ready"]);
    assert!(ready.contains("> docs "), "{ready}");
    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "3", "--allow-dirty"],
    );
    let text = out(&o);
    assert!(text.contains("SPEC docs"), "{text}");
    assert!(!text.contains("external:web:login-page"), "{text}");
    let _ = std::fs::remove_dir_all(root);
}

/// One group, no dependencies: `a` and `b` both declare `src/lib.rs`, `c`
/// declares nothing, `d` declares `docs/d.md`. Plan order inside the group is
/// id order, since every risk is equal.
fn same_group_fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = scratch(name);
    let repo = root.join("work");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(
        &repo,
        "echo one > tracked.txt && git add -A && git commit -qm init",
    );
    let store = root.join("work.plan");
    add(&repo, &store, "one", "a", "src/lib.rs", &[]);
    add(&repo, &store, "one", "b", "src/lib.rs", &[]);
    add(&repo, &store, "one", "c", "", &[]);
    add(&repo, &store, "one", "d", "docs/d.md", &[]);
    (root, repo, store)
}

/// Owner decisions of 12 November 2026: depends_on is the only ordering, and
/// forgectl reports overlaps and empty declarations rather than refusing them.
/// A same-group plan therefore yields a full wave, each pick carrying its
/// report, and none of the retired refusals is printed anywhere.
#[test]
fn a_same_group_overlapping_wave_is_full_and_reports_instead_of_refusing() {
    let (root, repo, store) = same_group_fixture("same-group");

    let o = run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "3", "--json", "--allow-dirty"],
    );
    assert!(o.status.success(), "{}", out(&o));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    let picks = v["picks"].as_array().unwrap();
    let ids: Vec<&str> = picks.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["a", "b", "c"], "one group is no longer serial");
    for p in picks {
        assert!(p["overlaps"].is_array(), "every pick carries overlaps: {p}");
    }
    let pick = |id: &str| picks.iter().find(|p| p["id"] == id).unwrap();
    assert_eq!(
        pick("a")["overlaps"],
        serde_json::json!([{"with": "b", "paths": ["src/lib.rs"], "claimed": false}])
    );
    assert_eq!(
        pick("b")["overlaps"],
        serde_json::json!([{"with": "a", "paths": ["src/lib.rs"], "claimed": false}])
    );
    assert_eq!(pick("c")["overlaps"], serde_json::json!([]));
    assert_eq!(pick("a")["touchpoints_declared"], true);
    assert_eq!(pick("c")["touchpoints_declared"], false);

    let retired = |text: &str| {
        assert!(!text.contains("same group as the primary"), "{text}");
        assert!(!text.contains("not parallel-safe"), "{text}");
        assert!(!text.contains("SKIP (conflict)"), "{text}");
        assert!(
            !text.contains("touchpoints overlap"),
            "no touchpoint SKIP line:\n{text}"
        );
        assert!(!text.contains("no expected_touchpoints"), "{text}");
    };

    let next = out(&run(
        &repo,
        &store,
        Some("coordinator"),
        &["next", "-n", "3", "--allow-dirty"],
    ));
    assert!(next.contains("OVERLAP a b: src/lib.rs"), "{next}");
    assert!(next.contains("OVERLAP b a: src/lib.rs"), "{next}");
    assert!(next.contains("UNDECLARED c"), "{next}");
    retired(&next);

    let explain = out(&run(
        &repo,
        &store,
        Some("coordinator"),
        &["select-batch", "--explain", "--allow-dirty"],
    ));
    assert!(explain.contains("OVERLAP a b: src/lib.rs"), "{explain}");
    assert!(explain.contains("UNDECLARED c"), "{explain}");
    assert!(
        explain.contains("d: max_speculative was already filled"),
        "{explain}"
    );
    retired(&explain);

    let sb = out(&run(
        &repo,
        &store,
        Some("coordinator"),
        &["select-batch", "--json", "--allow-dirty"],
    ));
    let v: serde_json::Value = serde_json::from_str(&sb).unwrap();
    assert_eq!(v["picks"][1]["overlaps"][0]["with"], "a", "{sb}");
    assert_eq!(v["picks"][2]["touchpoints_declared"], false, "{sb}");

    for id in ["a", "c"] {
        let shown = out(&ok(&repo, &store, &["show-feature", id]));
        assert!(!shown.contains("Parallel safe"), "{shown}");
        assert!(!shown.contains("Parallel group"), "{shown}");
    }
    let _ = std::fs::remove_dir_all(root);
}
