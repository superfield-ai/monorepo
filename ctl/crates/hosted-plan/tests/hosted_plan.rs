//! `ctl-hosted-plan-adapter`: the real program over real HTTP, on a real plan store, with several writers.

forge_core::scratch_home_ctor!();

#[path = "hosted_plan/queue.rs"]
mod queue;
mod support;

use std::os::unix::fs::MetadataExt;

use serde_json::json;
use support::{git, request, wait_for, World, MEMBER};

#[test]
fn this_process_and_the_program_touch_nothing_of_the_operators() {
    forge_core::test_home::assert_scratch_home_installed();
    let world = World::new("home");
    let adapter = world.start();
    let log = std::fs::read_to_string(&adapter.log).unwrap();
    assert!(
        log.contains(&format!("plan {}", world.store.display())),
        "{log}"
    );
    let env = std::fs::read(format!("/proc/{}/environ", adapter.child.id())).unwrap();
    let real = std::env::var("FORGECTL_TEST_REAL_HOME").unwrap();
    for var in String::from_utf8_lossy(&env).split('\0') {
        let Some((key, value)) = var.split_once('=') else {
            continue;
        };
        assert!(
            value != real && !value.starts_with(&format!("{real}/.")),
            "{key}={value} is the operator's"
        );
    }
}

/// The program reads and writes the plan forgectl reads and writes: one file per feature, one commit per write.
#[test]
fn a_ticket_is_a_feature_of_the_plan() {
    let world = World::new("ticket");
    let adapter = world.start();
    let opened = adapter.call(
        "c-open",
        json!({ "call": "open-ticket", "ticket": "login", "branch": "ticket/login", "member": MEMBER,
                "fields": { "problem": "People cannot log in\nsince Monday", "criteria": "it works\n\n  it is fast \n",
                            "test_plan": "log in", "risk": "7", "touchpoints": "src/a.rs\nsrc/b.rs",
                            "handoff": "start at main.rs" } }),
    );
    assert_eq!(opened.ticket()["title"], "People cannot log in");
    assert_eq!(opened.body["call_id"], "c-open");

    let feature = world.database().features["login"].clone();
    assert_eq!(feature.problem, "People cannot log in\nsince Monday");
    assert_eq!(feature.acceptance_criteria, ["it works", "it is fast"]);
    assert_eq!(feature.open_checklist_items().len(), 2);
    assert_eq!(feature.expected_touchpoints, ["src/a.rs", "src/b.rs"]);
    assert_eq!(
        (feature.risk, feature.branch_name.as_str()),
        (7, "ticket/login")
    );
    assert!(world.store.join("features/login.yaml").is_file());

    // The revision a write answers is the one the next read shows, so it can be used at once.
    let read = adapter.read("login");
    for key in ["revision", "state", "title", "branch"] {
        assert_eq!(read.ticket()[key], opened.ticket()[key], "{key}");
    }
    assert_eq!(read.ticket()["fields"]["criteria"], "it works\nit is fast");

    let revision = read.ticket()["revision"].as_str().unwrap().to_string();
    let edited = adapter.edit(
        "c-edit",
        "login",
        &revision,
        json!({ "problem": "Fixed words", "risk": "2" }),
    );
    assert_ne!(edited.ticket()["revision"], json!(revision));
    let feature = world.database().features["login"].clone();
    assert_eq!((feature.problem.as_str(), feature.risk), ("Fixed words", 2));
    assert_eq!(
        feature.agent_handoff, "start at main.rs",
        "an unnamed field stays"
    );

    // Who asked is on the commit, in words no other commit carries.
    let message = git(&world.store, &["log", "-1", "--format=%B"]);
    assert!(
        message.starts_with("hosted edit-ticket login\n"),
        "{message}"
    );
    assert!(
        message.contains(&format!("\nHosted-Member: {MEMBER}")),
        "{message}"
    );
    assert!(message.contains("\nHosted-Call: c-edit\n"), "{message}");

    let listed = adapter.call("r", json!({ "call": "list-tickets" }));
    assert_eq!(listed.reply()["tickets"].as_array().unwrap().len(), 1);
}

/// A repeat after a lost reply is the same call, also after a restart and after somebody else's later write.
#[test]
fn a_repeated_call_answers_the_same_and_writes_once() {
    let world = World::new("repeat");
    let first = {
        let adapter = world.start();
        adapter.open("c-1", "a")
    };
    let revision = first.ticket()["revision"].as_str().unwrap().to_string();
    let adapter = world.start();
    let commits = world.plan_commits();
    assert_eq!(adapter.open("c-1", "a").body, first.body);
    assert_eq!(world.plan_commits(), commits);

    adapter
        .edit("c-2", "a", &revision, json!({ "problem": "newer" }))
        .ticket();
    let replayed = adapter.open("c-1", "a");
    assert_eq!(replayed.body, first.body);
    // The old revision came back, so a caller that trusts it cannot write over the newer text unseen.
    adapter
        .edit("c-3", "a", &revision, json!({ "problem": "over it" }))
        .refused(409, "stale_revision", false);
    assert_eq!(world.database().features["a"].problem, "newer");

    // The id alone is not the call.
    adapter
        .open("c-1", "b")
        .refused(409, "call_id_reused", false);
    assert!(!world.database().features.contains_key("b"));
    // A new call for a ticket that exists is a new call, and the plan refuses it.
    adapter
        .open("c-4", "a")
        .refused(409, "ticket_exists", false);
    // A problem that quotes the trailer is not a record of the call.
    let quoted = json!({ "call": "open-ticket", "ticket": "q", "branch": "ticket/q", "member": MEMBER,
                         "fields": { "problem": "x\nHosted-Call: c-9" } });
    adapter.call("c-8", quoted).ticket();
    adapter.open("c-9", "z").ticket();
}

#[test]
fn a_sync_or_a_claim_does_not_make_a_revision_stale() {
    let world = World::new("derived");
    let adapter = world.start();
    let revision = adapter.open("c-1", "a").ticket()["revision"].clone();
    let mut db = world.database();
    let feature = db.features.get_mut("a").unwrap();
    feature.branch_sha = Some("a".repeat(40));
    feature.draft = false;
    feature.claimed_by = Some("someone".into());
    feature.claimed_at = Some(forge_core_now());
    db.save(&world.store).unwrap();
    let read = adapter.read("a");
    assert_eq!(read.ticket()["state"], "in-progress");
    assert_eq!(read.ticket()["revision"], revision);
}

fn forge_core_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Two programs on one store, many callers each. Every ticket opened is there, every refusal is one of the named
/// retryable or stale answers, and of two edits of one revision exactly one lands.
#[test]
fn concurrent_writers_lose_nothing_silently() {
    let world = World::new("writers");
    let adapters = [world.start(), world.start()];
    std::thread::scope(|scope| {
        for (a, adapter) in adapters.iter().enumerate() {
            for t in 0..3 {
                scope.spawn(move || {
                    for i in 0..2 {
                        let ticket = format!("t-{a}-{t}-{i}");
                        loop {
                            let answer = adapter.open(&format!("open-{ticket}"), &ticket);
                            if answer.status == 200 {
                                break;
                            }
                            answer.refused(409, "lost_write", true);
                        }
                    }
                });
            }
        }
    });
    let db = world.database();
    assert_eq!(db.features.len(), 12);
    // Each one is on the branch too, and the checkout agrees with it.
    assert_eq!(
        git(
            &world.store,
            &["ls-tree", "--name-only", "HEAD", "features/"]
        )
        .lines()
        .count(),
        12
    );
    assert_eq!(git(&world.store, &["status", "--porcelain"]), "");

    for round in 0..4 {
        let revision = adapters[0].read("t-0-0-0").ticket()["revision"]
            .as_str()
            .unwrap()
            .to_string();
        let answers: Vec<_> = std::thread::scope(|scope| {
            let running: Vec<_> = adapters
                .iter()
                .enumerate()
                .map(|(a, adapter)| {
                    let revision = &revision;
                    scope.spawn(move || {
                        adapter.edit(
                            &format!("edit-{round}-{a}"),
                            "t-0-0-0",
                            revision,
                            json!({ "problem": format!("round {round} by {a}") }),
                        )
                    })
                })
                .collect();
            running.into_iter().map(|r| r.join().unwrap()).collect()
        });
        let won: Vec<usize> = (0..2).filter(|a| answers[*a].status == 200).collect();
        assert_eq!(won.len(), 1, "round {round}: {answers:?}");
        let lost = &answers[1 - won[0]];
        assert!(
            ["lost_write", "stale_revision"].contains(&lost.error()),
            "{lost:?}"
        );
        assert_eq!(
            world.database().features["t-0-0-0"].problem,
            format!("round {round} by {}", won[0])
        );
    }
}

/// The window between a write's load and its save, held open: another writer lands there, and the write is refused
/// by name with nothing written. The same call sent again then answers what it finds.
#[test]
fn a_write_another_writer_overtook_is_refused_by_name() {
    let world = World::new("overtaken");
    let adapter = world.start();
    let revision = adapter.open("c-1", "a").ticket()["revision"]
        .as_str()
        .unwrap()
        .to_string();

    // Hold the store's own write lock, so the program loads and then waits.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .open(world.root.join("proj.plan.write-lock"))
        .unwrap();
    lock.lock().unwrap();
    let inode = lock.metadata().unwrap().ino();
    let waits = || {
        std::fs::read_dir(format!("/proc/{}/fd", adapter.child.id()))
            .unwrap()
            .flatten()
            .any(|fd| std::fs::metadata(fd.path()).is_ok_and(|m| m.ino() == inode))
    };
    assert!(!waits());
    let answer = std::thread::scope(|scope| {
        let edit =
            scope.spawn(|| adapter.edit("c-2", "a", &revision, json!({ "problem": "mine" })));
        wait_for("the program to reach the lock", || waits().then_some(()));
        let path = world.store.join("features/a.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("the work of a", "theirs")).unwrap();
        git(&world.store, &["commit", "-qam", "theirs"]);
        lock.unlock().unwrap();
        edit.join().unwrap()
    });
    answer.refused(409, "lost_write", true);
    assert_eq!(world.database().features["a"].problem, "theirs");
    assert_eq!(git(&world.store, &["log", "-1", "--format=%s"]), "theirs");
    adapter
        .edit("c-2", "a", &revision, json!({ "problem": "mine" }))
        .refused(409, "stale_revision", false);
}

/// A commit that carries a caller's name holds the caller's whole change. An ordinary save may leave a contested
/// entity out; a noted one may not, or the record would answer for a write that is half there.
#[test]
fn a_noted_save_lands_whole_or_not_at_all() {
    let world = World::new("whole");
    let adapter = world.start();
    adapter.open("c-1", "a").ticket();
    adapter.open("c-2", "b").ticket();
    let mut mine = world.database();
    for id in ["a", "b"] {
        mine.features.get_mut(id).unwrap().problem = "mine".into();
    }
    let mut theirs = world.database();
    theirs.features.get_mut("a").unwrap().problem = "theirs".into();
    theirs.save(&world.store).unwrap();
    mine.note_next_commit(forge_core::plan::CommitNote {
        subject: "hosted both".into(),
        trailers: vec![("Hosted-Call".into(), "c-both".into())],
    });
    let commits = world.plan_commits();
    mine.save(&world.store).unwrap_err();
    assert_eq!(world.plan_commits(), commits);
    let now = world.database();
    assert_eq!(now.features["a"].problem, "theirs");
    assert_eq!(now.features["b"].problem, "the work of b");
}

/// An agent closes only what landed. The other close is wontfix, and no call reaches it.
#[test]
fn only_work_on_trunk_can_be_closed() {
    let world = World::new("close").with_flowd(&["force-close"]);
    let adapter = world.start();
    adapter.open("c-1", "done").ticket();
    adapter.open("c-2", "idle").ticket();
    adapter.open("c-3", "half").ticket();
    world.commit_on("ticket/half", "half.txt", "half\n");
    world.commit_on("ticket/done", "done.txt", "done\n");
    git(
        &world.repo,
        &["merge", "-q", "--no-ff", "-m", "land", "ticket/done"],
    );

    for ticket in ["idle", "half"] {
        let commits = world.plan_commits();
        adapter
            .close(&format!("close-{ticket}"), ticket)
            .refused(403, "close_needs_owner", false);
        assert_eq!(world.plan_commits(), commits);
        assert!(!world.database().features[ticket].status.is_done());
    }
    // The wire has no word for it either.
    let revision = adapter.read("idle").ticket()["revision"].clone();
    adapter
        .call(
            "c-w",
            json!({ "call": "close-ticket", "ticket": "idle", "revision": revision, "member": MEMBER, "wontfix": true }),
        )
        .refused(400, "body_not_a_plan_call", false);

    assert_eq!(adapter.close("close-done", "done").reply()["reply"], "done");
    let mut db = world.database();
    db.thaw_feature("done").unwrap();
    let feature = &db.features["done"];
    assert_eq!(feature.status, forge_core::FeatureStatus::Merged);
    let fact = &feature.force_closes[0];
    assert_eq!(fact.kind, forge_core::ForceCloseKind::Merged);
    assert_eq!(fact.by, format!("hosted:{MEMBER}"));
    assert_eq!(adapter.read("done").ticket()["state"], "merged");
}

/// flowd's policy decides, as it does for the command line.
#[test]
fn a_close_flowd_refuses_or_never_hears_of_changes_nothing() {
    for (name, grants, status, error, retryable) in [
        (
            "refuses",
            Some(&["merge-feature"][..]),
            403,
            "gate_refused",
            false,
        ),
        ("absent", None, 409, "close_refused", true),
    ] {
        let mut world = World::new(name);
        if let Some(grants) = grants {
            world = world.with_flowd(grants);
        }
        let adapter = world.start();
        adapter.open("c-1", "a").ticket();
        world.commit_on("ticket/a", "a.txt", "a\n");
        git(
            &world.repo,
            &["merge", "-q", "--no-ff", "-m", "land", "ticket/a"],
        );
        adapter.close("c-2", "a").refused(status, error, retryable);
        assert!(!world.database().features["a"].status.is_done());
    }
}

#[test]
fn a_listener_that_is_not_loopback_never_starts() {
    let world = World::new("listen");
    for listen in ["0.0.0.0:0", "[::]:0", "192.0.2.1:7071"] {
        let mut child = world
            .program(listen)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // It ends by itself: one that listens would still be there after the wait.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{listen}");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            text.contains("is not a loopback address"),
            "{listen}: {text}"
        );
    }
    let mut elsewhere = world.program("127.0.0.1:0");
    elsewhere.arg("--db").arg(world.root.join("none.plan"));
    let out = elsewhere.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!world.root.join("none.plan").exists(), "a read made a plan");
}

#[test]
fn a_call_that_is_not_the_contract_changes_nothing() {
    let world = World::new("shape");
    let adapter = world.start();
    let commits = world.plan_commits();
    let open = |fields: serde_json::Value, branch: &str| json!({ "call": "open-ticket", "ticket": "a", "branch": branch, "fields": fields, "member": MEMBER });
    let good = open(json!({ "problem": "p" }), "ticket/a");

    adapter
        .http(
            "POST",
            "/plan/calls",
            "Origin: http://evil.example\r\n",
            &request("c", good.clone()).to_string(),
        )
        .refused(403, "origin_refused", false);
    let mut other = request("c", good.clone());
    other["project"] = json!("another-project");
    adapter
        .http("POST", "/plan/calls", "", &other.to_string())
        .refused(404, "unknown_project", false);
    let mut old = request("c", good.clone());
    old["schema"] = json!("forgectl.hosted-plan.v9");
    adapter
        .http("POST", "/plan/calls", "", &old.to_string())
        .refused(422, "invalid_call", false);
    adapter
        .http("GET", "/plan/calls", "", "")
        .refused(405, "method_not_allowed", false);
    adapter
        .http("POST", "/plan", "", "{}")
        .refused(404, "not_found", false);
    adapter
        .http("POST", "/plan/calls", "", "not json")
        .refused(400, "body_not_a_plan_call", false);
    adapter.read("ghost").refused(404, "unknown_ticket", false);
    for (fields, branch) in [
        (json!({}), "ticket/a"),
        (json!({ "problem": "  " }), "ticket/a"),
        (json!({ "problem": "p", "risk": "11" }), "ticket/a"),
        (json!({ "problem": "p", "colour": "red" }), "ticket/a"),
        (json!({ "problem": "p" }), "main"),
        (json!({ "problem": "p" }), "-f"),
        (json!({ "problem": "p" }), "a..b"),
    ] {
        adapter
            .call("c", open(fields, branch))
            .refused(422, "invalid_call", false);
    }
    // A body cut short is not served, however well the part that arrived reads.
    let body = request("c", good).to_string();
    let cut = format!(
        "POST /plan/calls HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len() + 1
    );
    assert_eq!(adapter.raw(cut.as_bytes()), b"");
    assert_eq!(world.plan_commits(), commits);
    assert!(world.database().features.is_empty());
}

/// Until the records are shared, a hosted queue write would be one node's own. It is refused, not half done.
#[test]
fn a_queue_write_is_refused_while_the_records_are_node_local() {
    let world = World::new("queue");
    let adapter = world.start_with(&[]);
    let enter = json!({ "call": "queue-enter", "ticket": "a", "branch_sha": "a".repeat(40), "entered_by": MEMBER });
    adapter
        .call("c", enter)
        .refused(501, "hosted-plan-records-node-local", false);
    assert_eq!(
        adapter.call("r", json!({ "call": "read-queue" })).reply()["entries"],
        json!([])
    );
}
