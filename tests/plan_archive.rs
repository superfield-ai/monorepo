//! What the archive looks like from outside the process.
//!
//! Completed work leaves `features/` for `archive/<YYYY>/<MM>/features/`, and
//! the two claims that makes are in tension with each other: an archived id
//! must answer *every* question about it exactly as an active one does, and
//! the commands that drive the day — `select-next`, `show-plan` — must not pay
//! to read it. Reconciling those is the whole design, so it is worth checking
//! at the boundary a human and an agent actually use, rather than only at the
//! library calls underneath.
//!
//! These run the **real binary**, for the same reason `save_exit_codes.rs`
//! does: what is under test here includes what `fctl` prints and what it
//! leaves on disk, and half of that is not observable from inside the process
//! producing it. `cargo test` builds `fctl` and hands over its path in
//! `CARGO_BIN_EXE_fctl`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("forgectl-plan-archive-{}", name));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `fctl --db <store> <args…>` with a clean environment.
///
/// `FORGECTL_CAPS` and `FORGECTL_AGENT` are unset rather than inherited: a
/// capability refusal prints nothing these tests are about, and one inherited
/// from the developer's own shell would make them pass or fail for a reason
/// that has nothing to do with the archive.
fn fctl(store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fctl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the fctl binary must be runnable")
}

/// Stdout, having insisted the command succeeded — a test that asserted on the
/// output of a command that exited 3 would be asserting about an error
/// message.
fn ok(store: &Path, args: &[&str]) -> String {
    let out = fctl(store, args);
    assert!(
        out.status.success(),
        "`fctl {}` exited {:?}\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A store with `open` still to do and `dropped` abandoned, the two of them in
/// one group — so that the archive holds a feature *and* a group, and the
/// active set is not empty.
fn store_with_an_archive(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");

    ok(
        &store,
        &[
            "add-feature",
            "open",
            "still to do",
            "feature/open",
            "--risk",
            "3",
        ],
    );
    ok(
        &store,
        &[
            "add-feature",
            "dropped",
            "not worth doing",
            "feature/dropped",
            "--risk",
            "7",
        ],
    );
    ok(
        &store,
        &["add-group", "e1", "--name", "Core", "--goal", "the core"],
    );
    ok(&store, &["group-add-feature", "e1", "open"]);
    ok(&store, &["group-add-feature", "e1", "dropped"]);
    ok(&store, &["set-status", "dropped", "wontfix"]);

    (root, store)
}

/// The single archived feature file, found by walking rather than by naming a
/// month: which month it lands in depends on the fixture's git history, and a
/// test that hardcoded one would be asserting about the clock.
fn archived_feature(store: &Path) -> PathBuf {
    let mut found = Vec::new();
    walk(&store.join("archive"), &mut found);
    found.retain(|p| p.parent().is_some_and(|d| d.ends_with("features")));
    assert_eq!(
        found.len(),
        1,
        "expected exactly one archived feature, got {:?}",
        found
    );
    found.pop().unwrap()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else if path.extension().is_some_and(|e| e == "yaml") {
            out.push(path);
        }
    }
}

/// The month the store's one archived feature was filed under, as
/// `archive-status` spells it.
fn filed_month(store: &Path) -> String {
    month_of(&archived_feature(store))
}

/// The `YYYY-MM` an `archive/<YYYY>/<MM>/<kind>/<id>.yaml` path names.
fn month_of(path: &Path) -> String {
    let month = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let year = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    format!("{}-{}", year, month)
}

/// **Criterion 3: an archived id resolves through `show-feature` and
/// `export`, identically to an active one.**
///
/// The load deliberately does not read archived files — that is criterion 4 —
/// so "identically" is a promise these two commands have to keep by going back
/// for the body themselves. What would break without that is not an error but
/// a plausible-looking lie: `show-feature` printing an empty problem and risk
/// 0, and `export` writing a backup with the whole of the project's history
/// hollowed out, which is the worse of the two by a distance because nothing
/// about it looks wrong until the restore.
#[test]
fn an_archived_id_answers_show_feature_and_export_like_an_active_one() {
    let (root, store) = store_with_an_archive("resolve");

    let shown = ok(&store, &["show-feature", "dropped"]);
    assert!(
        shown.contains("Problem: not worth doing"),
        "the record itself, not the stub the load left in its place:\n{}",
        shown
    );
    assert!(shown.contains("Status: wontfix"), "got:\n{}", shown);
    assert!(shown.contains("Risk: 7/10"), "got:\n{}", shown);
    assert!(
        shown.contains(&format!("Archived: {}", filed_month(&store))),
        "and it says where it is filed, which an active feature has nothing to \
         say about:\n{}",
        shown
    );

    let exported = ok(&store, &["export"]);
    let json: serde_json::Value =
        serde_json::from_str(&exported).expect("export must emit parseable JSON");
    let dropped = &json["db"]["features"]["dropped"];
    assert_eq!(dropped["problem"], "not worth doing", "in {}", exported);
    assert_eq!(dropped["risk"], 7);
    assert_eq!(dropped["status"], "Wontfix");
    assert!(
        dropped["archived_at"].as_u64().is_some(),
        "an export that dropped the completion date would restore into a fresh \
         store under the wrong month: {}",
        dropped
    );
    assert_eq!(
        json["db"]["features"]["open"]["problem"], "still to do",
        "and the active half is still there too"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 4: the commands that drive the day answer from the active set.**
///
/// `select-next` and the ready set are about open work by definition, so the
/// claim is not that they exclude finished features — they always did, by
/// skipping `is_done()` — but that they no longer read them to find that out.
/// The observable half of that is here; the file-level proof is
/// `the_load_does_not_open_a_single_archived_file` in `crates/core`.
///
/// `show-plan --json` is the interesting one, because it is both: its
/// `features` array is the active set, while its summary counts every record
/// including the archived ones. Both are wanted. An agent reading the array
/// wants work; a human reading `3/4 done` wants the truth about the project,
/// and a `done` count that silently reset each time history was archived would
/// make the plan look like it was going backwards.
#[test]
fn select_next_and_show_plan_answer_from_the_active_set() {
    let (root, store) = store_with_an_archive("active-only");

    let next = ok(&store, &["select-next"]);
    assert!(next.contains("open"), "got:\n{}", next);
    assert!(
        !next.contains("dropped"),
        "an abandoned feature is not the next thing to do:\n{}",
        next
    );
    let ready = ok(&store, &["show-ready"]);
    assert!(!ready.contains("dropped"), "got:\n{}", ready);

    let plan = ok(&store, &["show-plan", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&plan).expect("--json must parse");
    let ids: Vec<&str> = json["features"]
        .as_array()
        .expect("features is an array")
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["open"],
        "the array is the active set, in {}",
        plan
    );
    assert_eq!(
        json["summary"]["features_total"], 2,
        "the counts are still about the whole project: {}",
        plan
    );
    assert_eq!(json["summary"]["features_done"], 1);
    assert_eq!(json["summary"]["features_archived"], 1);

    // The human view names the archived child rather than dropping it or
    // calling it missing, and names it without needing its body.
    let tree = ok(&store, &["show-plan"]);
    assert!(
        tree.contains(&format!("dropped [archived {}]", filed_month(&store))),
        "got:\n{}",
        tree
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 5's first half: `fctl archive-status` reports what is archived
/// per month.**
///
/// The query the `<YYYY>/<MM>` layout exists to answer is "what shipped in
/// August", so `--month` listing ids is the part that earns the layout, and
/// the per-month tally is how you find out which months to ask about. The
/// trailing active line is the feature's own justification printed as a
/// number: it is what every other invocation actually reads.
#[test]
fn archive_status_reports_what_is_archived_per_month() {
    let (root, store) = store_with_an_archive("status");
    let month = filed_month(&store);

    let summary = ok(&store, &["archive-status"]);
    assert!(summary.contains(&month), "got:\n{}", summary);
    assert!(
        summary.contains("Active: 1 feature(s), 1 group(s)"),
        "`e1` still holds `open`, so it did not follow `dropped` into the archive \
         and both halves of the partition have to add up:\n{}",
        summary
    );

    let listed = ok(&store, &["archive-status", "--month", &month]);
    assert!(listed.contains("dropped"), "got:\n{}", listed);
    assert!(
        !listed.contains("open"),
        "a month lists what is filed under it and nothing else:\n{}",
        listed
    );

    let json: serde_json::Value = serde_json::from_str(&ok(&store, &["archive-status", "--json"]))
        .expect("--json must parse");
    assert_eq!(json["totals"]["features"], 1);
    assert_eq!(json["totals"]["months"], 1);
    assert_eq!(json["months"][0]["month"], month.as_str());
    assert_eq!(json["months"][0]["features"], 1);
    assert_eq!(json["active"]["features"], 1);

    // A month nobody archived into is an empty answer, not an error: asking
    // "what shipped in July" about a July when nothing did is a fair question.
    let quiet = ok(&store, &["archive-status", "--month", "1999-01"]);
    assert!(quiet.contains("1999-01"), "got:\n{}", quiet);
    assert!(!quiet.contains("dropped"), "got:\n{}", quiet);

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 5's second half: reopening a wontfix feature moves it back.**
///
/// End to end, because the two halves of a reopen are a write and a delete and
/// only the disk can show that both landed. The load resolves an id present in
/// both trees to the archived copy — the right tie-break, since only the
/// archive can record an outcome — so a reopen whose delete went missing would
/// read back as *still archived* with nothing anywhere saying so. Every
/// assertion here is therefore made by a later `fctl` invocation against the
/// files on disk, not by the one that did the reopening.
#[test]
fn reopening_a_wontfix_feature_puts_it_back_in_the_active_set() {
    let (root, store) = store_with_an_archive("reopen");
    let archived = archived_feature(&store);
    let before = std::fs::read_to_string(&archived).unwrap();

    let said = ok(&store, &["reopen", "dropped"]);
    assert!(said.contains("dropped"), "got:\n{}", said);

    assert!(
        !archived.exists(),
        "the reopen has to be a move, or the next load resolves the archived copy"
    );
    assert!(
        store.join("features/dropped.yaml").is_file(),
        "and the active copy has to actually be there"
    );
    assert_eq!(
        std::fs::read_to_string(store.join("features/dropped.yaml")).unwrap(),
        before
            .strip_suffix(&format!(
                "outcome: 'wontfix'\ncompleted_at: {}\n",
                before.rsplit_once("completed_at: ").unwrap().1.trim_end()
            ))
            .expect("the archive adds exactly two keys, last"),
        "and the file that comes back is the file that went in"
    );

    let ready = ok(&store, &["show-ready"]);
    assert!(
        ready.contains("dropped"),
        "which is what being back in the active set means:\n{}",
        ready
    );
    let status = ok(&store, &["archive-status"]);
    assert!(
        status.contains("Nothing is archived yet"),
        "and the archive is empty again:\n{}",
        status
    );

    // Reopening something that never left is refused rather than quietly
    // doing nothing, because "reopen" on an open feature is a mistake about
    // which feature was meant.
    let again = ok(&store, &["reopen", "dropped"]);
    assert!(
        again.contains("already in the active set"),
        "got:\n{}",
        again
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A backup restored into a fresh store puts everything back in the month it
/// really finished in.
///
/// This is the reason the completion date became a field on the record rather
/// than staying implicit in the path. `export` reads a store; `import` writes
/// one; and the fresh store has no git history of its own to re-derive dates
/// from, so without the date travelling in the envelope every archived record
/// would fall to the bottom of the date ladder and the entire history of the
/// project would collapse into whatever month the restore happened in — the
/// one query the `<YYYY>/<MM>` layout exists to answer, destroyed by the
/// operation that was supposed to preserve it.
///
/// A *different* store, deliberately, and with a different name so it cannot
/// find the original's sibling code repository: importing over the same store
/// would prove nothing, since the baseline it adopts still holds the original
/// files and their dates.
#[test]
fn a_restore_into_a_fresh_store_files_history_under_the_same_months() {
    let (root, store) = store_with_an_archive("restore");
    let original = archived_feature(&store);
    let month = filed_month(&store);

    let dump = root.join("backup.json");
    std::fs::write(&dump, ok(&store, &["export"])).unwrap();

    let restored = root.join("elsewhere.plan");
    let out = fctl(&restored, &["import", dump.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "import failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let landed = archived_feature(&restored);
    assert_eq!(
        filed_month(&restored),
        month,
        "the restore filed it under a month it invented; it landed at {}",
        landed.display()
    );
    assert_eq!(
        std::fs::read_to_string(&landed).unwrap(),
        std::fs::read_to_string(&original).unwrap(),
        "and a record that went through JSON and back is the same record"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Nothing ever describes an archived record from the stub the load left in
/// its place.
///
/// The stub is a deliberate imprecision — an id, a month, and `is_done()`,
/// with every other field at its zero value and the status set to `merged`
/// whichever of the two outcomes it really was. That is exactly what the
/// selection algorithms need and exactly what a human must never be shown, so
/// every command that would print a record's contents either reads the file
/// first or says where the record is filed instead of guessing at it.
///
/// The failures this pins are all quiet ones: a `wontfix` feature described as
/// `merged`, a group listed with an empty name and no children, an audit that
/// grows two spurious complaints per archived group for the life of the
/// project, and a `validate-feature` that reports a missing problem statement
/// for a feature whose file has one.
#[test]
fn no_command_describes_an_archived_record_from_its_stub() {
    let (root, store) = store_with_an_archive("stubs");
    let month = filed_month(&store);
    // Finish the second feature too, so the group follows both of them in and
    // an archived *group* is in the picture as well as an archived feature.
    ok(&store, &["set-status", "open", "wontfix"]);

    let shown = ok(&store, &["show-group", "e1"]);
    assert!(
        shown.contains("Goal: the core") && shown.contains("Children (2)"),
        "an archived group is read before it is described:\n{}",
        shown
    );
    assert!(
        shown.contains(&format!("feature dropped [archived {}]", month)),
        "and its children are named by where they are filed rather than by a \
         status the stub had to invent:\n{}",
        shown
    );
    assert!(
        !shown.contains("[merged]"),
        "`dropped` is wontfix, and nothing may say otherwise:\n{}",
        shown
    );

    let listed = ok(&store, &["list-groups"]);
    assert!(
        listed.contains("(1 archived"),
        "the listing counts what it is not showing:\n{}",
        listed
    );
    assert!(
        !listed.contains("[DONE]"),
        "rather than printing a stub with an empty name and no children:\n{}",
        listed
    );

    assert!(
        ok(&store, &["audit-groups"]).contains("All groups OK"),
        "an archived group is not a group with a missing goal and no children"
    );
    // Named one by one rather than counted, because these four are exactly
    // what a stub produces and nothing else is: risk 0, an empty problem, an
    // empty branch name, and no parent — the last because a feature's group is
    // found by scanning every group's children and a stub group has none. The
    // fixture's real gaps (no criteria, no test plan) are still reported, and
    // must be.
    let validated = ok(&store, &["validate-feature", "dropped"]);
    for invented in [
        "out of range",
        "missing problem",
        "missing branch_name",
        "not assigned to any group",
    ] {
        assert!(
            !validated.contains(invented),
            "validation judged the stub rather than the record — '{}' in:\n{}",
            invented,
            validated
        );
    }
    assert!(
        validated.contains("missing acceptance_criteria"),
        "while a real gap in the record is still a real gap:\n{}",
        validated
    );

    let _ = std::fs::remove_dir_all(&root);
}
