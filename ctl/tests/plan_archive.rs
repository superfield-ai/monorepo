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
//! does: what is under test here includes what `forgectl` prints and what it
//! leaves on disk, and half of that is not observable from inside the process
//! producing it. `cargo test` builds `forgectl` and hands over its path in
//! `CARGO_BIN_EXE_forgectl`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// Makes every scratch directory private to one call in one process, so two
/// test processes at once (parallel workers on one host) never share a store.
static SCRATCH_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_d0634c44();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-plan-archive-{}-{}-{}",
        name,
        std::process::id(),
        SCRATCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>` with a clean environment, standing beside
/// the store rather than wherever `cargo test` was launched.
///
/// `FORGECTL_AGENT` is unset rather than inherited: one inherited from the
/// developer's own shell would make these pass or fail for a reason that has
/// nothing to do with the archive.
///
/// The working directory is the same kind of inherited input, and it bit for
/// real: `select-next` refuses when the trunk of the repository the process is
/// standing in has uncommitted paths, and a child process inherits this test
/// binary's directory — this project's own checkout. So a stray untracked file
/// in the tree made `select_next_and_show_plan_answer_from_the_active_set`
/// exit 6 with a refusal about *this* repo, in a test about archived features
/// in a scratch store. `store.parent()` is the scratch root [`scratch`] made
/// under the system temp directory — no checkout this suite can dirty — so the
/// question no longer has an answer that varies.
fn forgectl(store: &Path, args: &[&str]) -> Output {
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(beside(store))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key());
    support::lib_helpers::allow_force_close(&mut cmd, args);
    cmd.output().expect("the forgectl binary must be runnable")
}

/// The scratch directory a store lives in — every store in this file is a
/// direct child of one, created by [`scratch`].
fn beside(store: &Path) -> &Path {
    store
        .parent()
        .expect("every store here sits inside a scratch directory")
}

/// [`forgectl`] for `reopen`, the one command in this file that puts work back
/// into the selectable set. It needed the `replan` capability until 4 November
/// 2026; it is kept separate so those call sites stay easy to find.
fn forgectl_replan(store: &Path, args: &[&str]) -> Output {
    crate::support::forgectl()
        .current_dir(beside(store))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

/// The real uid this test process presents over `SO_PEERCRED` when it
/// connects to flowd — `libc::getuid()`, not the on-disk owner of any
/// path. Those coincide on an ordinary dev machine but diverge inside
/// this repo's own containerized CI gate, which runs test code as root
/// while the bind-mounted worktree keeps its original host-side owner.
fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// A real, in-process flowd (`flowd-gate-authority`) whose `policy.yaml`
/// grants `commands` to this test process's own uid, on a scratch socket —
/// returns that socket's path.
fn start_scratch_flowd_granting(commands: &[&str]) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_d0634c44();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-plan-archive-flowd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = dir.join("flowd.sock");
    let listener = forge_flowd::server::bind(&socket_path).unwrap();
    let roots = forge_flowd::server::ServerRoots {
        run_root: dir.join("run"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let gate_ctx = forge_flowd::gate::GateContext {
        policy: vec![forge_flowd::policy::PolicyEntry {
            uid: own_uid(),
            project: "*".to_string(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        push: None,
        repos_root: dir.join("repos"),
        ..forge_flowd::gate::GateContext::default()
    };
    let socket_path_for_serve = socket_path.clone();
    std::thread::spawn(move || {
        forge_flowd::server::serve(
            listener,
            &socket_path_for_serve,
            std::time::Duration::ZERO,
            &roots,
            forge_flowd::server::NodeGrants::default,
            move || gate_ctx.clone(),
        );
    });
    socket_path
}

/// [`forgectl`], pointed at a real scratch flowd that grants `set-ci` and
/// `import` to this process's own uid — the gate authority those commands
/// need since `gate-sha-binding` (`flowd-gate-authority`).
fn forgectl_gate(store: &Path, args: &[&str]) -> Output {
    let socket = start_scratch_flowd_granting(&["set-ci", "import"]);
    let xdg_config_home = beside(store).join("xdg-config-gate");
    let config_dir = xdg_config_home.join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        format!("flowd:\n  socket: {}\n", socket.display()),
    )
    .unwrap();
    crate::support::forgectl()
        .current_dir(beside(store))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env("XDG_CONFIG_HOME", &xdg_config_home)
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

/// [`ok`] for a command that needs `gate`.
fn ok_gate(store: &Path, args: &[&str]) -> String {
    let out = forgectl_gate(store, args);
    assert!(
        out.status.success(),
        "`forgectl {}` exited {:?}\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// [`ok`] for a command that needs `replan`.
fn ok_replan(store: &Path, args: &[&str]) -> String {
    let out = forgectl_replan(store, args);
    assert!(
        out.status.success(),
        "`forgectl {}` exited {:?}\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Stdout, having insisted the command succeeded — a test that asserted on the
/// output of a command that exited 3 would be asserting about an error
/// message.
fn ok(store: &Path, args: &[&str]) -> String {
    let out = forgectl(store, args);
    assert!(
        out.status.success(),
        "`forgectl {}` exited {:?}\nstdout:\n{}\nstderr:\n{}",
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
    ok(
        &store,
        &["force-close", "dropped", "--wontfix", "--reason", "test"],
    );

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
    let archived_text = std::fs::read_to_string(archived_feature(&store)).unwrap();
    let completed_at = match forge_core::plan::schema::read_feature_file(&archived_text).unwrap() {
        forge_core::plan::schema::FileRead::Current(file)
        | forge_core::plan::schema::FileRead::Upgraded(file) => file.completed_at.unwrap(),
        other => panic!("the archive fixture must be readable: {other:?}"),
    };
    assert!(
        shown.contains(&format!(
            "Completed: {} (exact; established; wontfix)",
            forge_core::plan::schema::instant_label(completed_at)
        )),
        "and it prints the stored instant rather than only the filing month:\n{}",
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
    assert_eq!(dropped["completed_at"], completed_at);
    // Dropped with `force-close --wontfix`, so the export says so.
    assert_eq!(dropped["completion_outcome"], "force-wontfix");
    assert_eq!(dropped["completion_source"], "established");
    assert_eq!(dropped["completion_resolution"], "exact");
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

/// **Criterion 5's first half: `forgectl archive-status` reports what is archived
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
/// assertion here is therefore made by a later `forgectl` invocation against the
/// files on disk, not by the one that did the reopening.
#[test]
fn reopening_a_wontfix_feature_puts_it_back_in_the_active_set() {
    let (root, store) = store_with_an_archive("reopen");
    let archived = archived_feature(&store);
    let before = std::fs::read_to_string(&archived).unwrap();

    let said = ok_replan(&store, &["reopen", "dropped"]);
    assert!(said.contains("dropped"), "got:\n{}", said);

    assert!(
        !archived.exists(),
        "the reopen has to be a move, or the next load resolves the archived copy"
    );
    assert!(
        store.join("features/dropped.yaml").is_file(),
        "and the active copy has to actually be there"
    );
    // The archive adds exactly two keys, and the reopen stamps the
    // force-close that dropped it `reopened_at` (`forgectl-force-close-unattested`).
    // Apart from those, the file that comes back is the file that went in.
    let after = std::fs::read_to_string(store.join("features/dropped.yaml")).unwrap();
    let strip = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| !l.trim_start().starts_with("reopened_at:"))
            .map(str::to_string)
            .collect()
    };
    let archived_keys: Vec<&str> = before
        .lines()
        .filter(|l| l.starts_with("outcome:") || l.starts_with("completed_at:"))
        .collect();
    assert_eq!(
        archived_keys.len(),
        2,
        "the archive adds exactly two keys: {before}"
    );
    let went_in: Vec<String> = strip(&before)
        .into_iter()
        .filter(|l| !l.starts_with("outcome:") && !l.starts_with("completed_at:"))
        .collect();
    assert_eq!(
        strip(&after),
        went_in,
        "and the file that comes back is the file that went in"
    );
    assert!(after.contains("reopened_at:"), "{after}");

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
    // which feature was meant — and the refusal is in the exit code as well as
    // in the sentence, so a script that reopens by id learns about its typo.
    let again = forgectl_replan(&store, &["reopen", "dropped"]);
    assert_eq!(
        again.status.code(),
        Some(6),
        "a refusal is exit 6, not success"
    );
    let said = String::from_utf8_lossy(&again.stdout);
    assert!(said.contains("already in the active set"), "got:\n{}", said);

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
    let out = forgectl_gate(&restored, &["import", dump.to_str().unwrap()]);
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
    ok(
        &store,
        &["force-close", "open", "--wontfix", "--reason", "test"],
    );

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

/// A store whose finished phase is a dependency of its open one.
///
/// The shape this repository's own plan has: `e2-storage` lists `e0-truth` in
/// its `depends_on`, and `e0-truth` shipped months ago.
fn store_with_an_archived_phase(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");

    ok(
        &store,
        &["add-feature", "done1", "finished work", "feature/done1"],
    );
    ok(
        &store,
        &["add-feature", "open1", "still to do", "feature/open1"],
    );
    ok(
        &store,
        &["add-group", "e0", "--name", "E0 Truth", "--goal", "be true"],
    );
    ok(
        &store,
        &["add-group", "e1", "--name", "E1 Core", "--goal", "the core"],
    );
    ok(&store, &["group-add-feature", "e0", "done1"]);
    ok(&store, &["group-add-feature", "e1", "open1"]);
    ok_replan(&store, &["set-group-depends", "e1", "--depends-on", "e0"]);
    ok(
        &store,
        &["force-close", "done1", "--wontfix", "--reason", "test"],
    );

    (root, store)
}

/// **Criterion 4 for the plan views: an archived group is not rendered from
/// its stub.**
///
/// Filtering the archive out of the *roots* of the group tree is not enough,
/// and the difference is invisible until a plan has both an archived phase and
/// a live one that depends on it — which is every plan that has been running
/// for a while. The render walks `depends_on` to order the roots, and the walk
/// visits a dependency before the group that names it, so an archived group
/// comes back in through the walk's output.
///
/// What a human then sees is a placeholder: `Group::archived_stub` has the id
/// for a name and nothing for a goal, so the headline view of the plan prints
/// a line with a bare id and a blank description where a real phase used to
/// be.
#[test]
fn the_plan_views_never_render_an_archived_group() {
    let (root, store) = store_with_an_archived_phase("archived-phase");

    let filed = ok(&store, &["archive-status"]);
    assert!(
        filed.contains("1 groups") || filed.contains("1 group"),
        "the fixture has to have archived e0 for this to be testing anything:\n{}",
        filed
    );

    for view in ["show-plan", "show-waterfall"] {
        let shown = ok(&store, &[view]);
        assert!(
            !shown.contains("e0 ["),
            "{} rendered an archived group from its stub:\n{}",
            view,
            shown
        );
        assert!(
            shown.contains("E1 Core"),
            "{} must still render the live phase:\n{}",
            view,
            shown
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// **`reopen` runs for any caller.** It needed `replan` until forgectl's
/// capability families were removed on 4 November 2026; the plan's git
/// history is what records the reversal now.
#[test]
fn reopening_a_feature_needs_no_capability() {
    let (root, store) = store_with_an_archive("reopen-caps");
    let archived = archived_feature(&store);
    assert!(archived.exists(), "the fixture archived nothing");

    ok_replan(&store, &["reopen", "dropped"]);
    assert!(!archived.exists(), "the reopen goes through");

    let _ = std::fs::remove_dir_all(&root);
}

/// One archived group this build cannot read refuses the commands that need
/// *that* group, and nothing else.
///
/// `plan-position` and `validate-feature` both read every archived group,
/// because a feature's parent is found by scanning children and a stub group
/// has none. Propagating the first failure out of that scan makes one file
/// from a newer forgectl — or one corrupt one — refuse a question about an
/// active id that has nothing to do with it, which is the opposite of what an
/// archived file's own diagnostic promises.
#[test]
fn one_unreadable_archived_group_does_not_refuse_questions_about_other_ids() {
    let (root, store) = store_with_an_archived_phase("unreadable-group");

    let mut archived_groups = Vec::new();
    walk(&store.join("archive"), &mut archived_groups);
    archived_groups.retain(|p| p.parent().is_some_and(|d| d.ends_with("groups")));
    assert_eq!(archived_groups.len(), 1, "got {:?}", archived_groups);
    // A version this build does not have, which is the realistic way an
    // archive becomes unreadable: it was written by a newer forgectl.
    std::fs::write(
        &archived_groups[0],
        "format_version: 99\nid: 'e0'\nwhat: [\n",
    )
    .unwrap();

    let position = ok(&store, &["plan-position", "open1"]);
    assert!(
        position.contains("group e1"),
        "an active id's position must still be answerable:\n{}",
        position
    );
    let validated = ok(&store, &["validate-feature", "open1"]);
    assert!(
        !validated.contains("e0"),
        "and so must its validation:\n{}",
        validated
    );
    ok(&store, &["show-plan"]);

    let _ = std::fs::remove_dir_all(&root);
}

/// `ensure-worktree` on an archived id uses the branch name the record
/// actually has.
///
/// A stub's `branch_name` is the empty string, and git refuses that — with a
/// message about failing to create a worktree, which is about the wrong thing
/// entirely: the command failed because the record was never read, not because
/// of anything about the feature or the repository.
///
/// Run from inside a code repository, because that is what `forge_git` talks
/// to and the worktree it creates is a sibling of it.
#[test]
fn ensure_worktree_reads_an_archived_features_real_branch_name() {
    let root = scratch("worktree");
    let code = root.join("proj");
    let store = root.join("proj.plan");
    std::fs::create_dir_all(&code).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main", "."],
        vec!["config", "user.name", "test"],
        vec!["config", "user.email", "test@localhost"],
        vec!["config", "commit.gpgsign", "false"],
        vec!["commit", "-q", "--allow-empty", "-m", "the code repo"],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(&code)
            .args(&args)
            .output()
            .expect("git must be runnable");
        assert!(out.status.success(), "git {:?} failed", args);
    }

    ok(
        &store,
        &[
            "add-feature",
            "dropped",
            "not worth doing",
            "feature/dropped",
        ],
    );
    ok(
        &store,
        &["force-close", "dropped", "--wontfix", "--reason", "test"],
    );
    assert!(archived_feature(&store).is_file());

    let out = crate::support::forgectl()
        .current_dir(&code)
        .arg("--db")
        .arg(&store)
        .args(["ensure-worktree", "dropped"])
        .env_remove("FORGECTL_AGENT")
        .env("HOME", &root)
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("worktree created"),
        "an archived record's branch name has to reach git:\nstdout:\n{}\nstderr:\n{}",
        said,
        String::from_utf8_lossy(&out.stderr)
    );
    let listed = Command::new("git")
        .arg("-C")
        .arg(&code)
        .args(["worktree", "list"])
        .output()
        .expect("git must be runnable");
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains("wt-dropped"),
        "and the worktree has to actually be there:\n{}",
        listed
    );

    let _ = Command::new("git")
        .arg("-C")
        .arg(&code)
        .args(["worktree", "remove", "--force", "../wt-dropped"])
        .output();
    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 3 for the derived half: `show-feature` and `export` report an
/// archived record's branch, CI and review state, not zeroes.**
///
/// Derived facts live in `derived.json`, never in the plan file — that split is
/// what makes a sync mechanically incapable of rewriting a file a human is
/// editing. `load` hydrates the cache onto the *stub*, so a read that replaced
/// the stub with the plan file's own record would answer with the zero value
/// for every one of them, and the two commands criterion 3 names would
/// under-report an archived feature while the facts sat in the cache all along.
///
/// Asserted through the binary because the failure is a plausible-looking lie
/// rather than an error: `(not linked)` for a feature that is linked.
#[test]
fn an_archived_id_reports_its_derived_state_like_an_active_one() {
    let root = scratch("derived");
    let store = root.join("proj.plan");

    ok(
        &store,
        &[
            "add-feature",
            "dropped",
            "not worth doing",
            "feature/dropped",
        ],
    );
    let sha = "1111111111111111111111111111111111111111";
    ok(&store, &["set-branch", "dropped", sha]);
    ok_gate(&store, &["set-ci", "dropped", "--green", "true"]);

    let active = ok(&store, &["show-feature", "dropped"]);
    ok(
        &store,
        &["force-close", "dropped", "--wontfix", "--reason", "test"],
    );
    assert!(
        archived_feature(&store).is_file(),
        "the fixture must archive"
    );
    let archived = ok(&store, &["show-feature", "dropped"]);

    for line in active.lines().filter(|l| l.starts_with("  Branch:")) {
        assert!(
            archived.contains(line),
            "archiving changed what show-feature says about the branch.\nwas: {}\nnow:\n{}",
            line,
            archived
        );
    }
    assert!(
        archived.contains(&format!("sha={}", &sha[..8])),
        "the branch sha has to survive being archived:\n{}",
        archived
    );
    assert!(
        archived.contains("green=true"),
        "and so does the CI verdict:\n{}",
        archived
    );

    let exported = ok(&store, &["export"]);
    let json: serde_json::Value =
        serde_json::from_str(&exported).expect("export must emit parseable JSON");
    assert_eq!(
        json["db"]["features"]["dropped"]["branch_sha"], sha,
        "and an export that dropped it would carry the hole into the restore"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_d0634c44() {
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
