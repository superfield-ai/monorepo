//! `ctl-serial-queue-for-hosted-plan`: the line, its candidates, its questions and its admissions, through the real
//! program over HTTP. git is real, and so are flowd, its policy and its run ledger. No CI run starts here: a test
//! writes the ledger line a run would leave.

use forge_core::batches::{BatchEvidence, FLOWD_SOURCE};
use forge_core::FeatureStatus;
use forge_workflow::hosted_queue::{
    check_report, CandidateComposer, CandidateMember, CandidateRequest, PlainGit,
};
use serde_json::{json, Value};

use crate::support::{git, wait_for, Adapter, Answer, World, MEMBER};

impl World {
    /// A ticket with one commit on its branch. Returns the commit.
    fn ticket(&self, adapter: &Adapter, id: &str, file: &str, text: &str) -> String {
        adapter.open(&format!("open-{id}"), id).ticket();
        self.commit_on(&format!("ticket/{id}"), file, text)
    }

    fn main_tip(&self) -> String {
        git(&self.repo, &["rev-parse", "main"])
    }

    fn show(&self, commit: &str, file: &str) -> String {
        git(&self.repo, &["show", &format!("{commit}:{file}")])
    }
}

impl Adapter {
    fn enter(&self, call_id: &str, ticket: &str, head: &str) -> Answer {
        self.call(
            call_id,
            json!({ "call": "queue-enter", "ticket": ticket, "branch_sha": head, "entered_by": MEMBER }),
        )
    }

    fn line(&self) -> Vec<String> {
        let answer = self.call("line", json!({ "call": "read-queue" }));
        let entries = answer.reply()["entries"].as_array().unwrap().clone();
        entries
            .iter()
            .map(|e| e["ticket"].as_str().unwrap().to_string())
            .collect()
    }

    fn compose(&self, ticket: &str) -> Value {
        let call = json!({ "call": "compose-candidate", "ticket": ticket });
        self.call("compose", call).reply().clone()
    }

    fn admit(&self, call_id: &str, ticket: &str, candidate: &Value) -> Answer {
        self.call(
            call_id,
            json!({ "call": "admit-candidate", "ticket": ticket,
                    "candidate_oid": candidate["candidate"]["candidate_oid"], "member": MEMBER }),
        )
    }
}

fn oid(composed: &Value) -> String {
    composed["candidate"]["candidate_oid"]
        .as_str()
        .unwrap_or_else(|| panic!("no candidate in {composed}"))
        .to_string()
}

#[test]
fn the_line_keeps_its_order_for_every_reader() {
    let world = World::new("line");
    let adapter = world.start();
    let other = world.start();
    let heads: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|id| world.ticket(&adapter, id, &format!("{id}.txt"), id))
        .collect();
    adapter.open("open-idle", "idle").ticket();
    git(&world.repo, &["branch", "ticket/idle", "main"]);

    assert_eq!(adapter.enter("e-a", "a", &heads[0]).reply()["position"], 1);
    assert_eq!(other.enter("e-b", "b", &heads[1]).reply()["position"], 2);
    assert_eq!(adapter.enter("e-c", "c", &heads[2]).reply()["position"], 3);
    assert_eq!(adapter.enter("e-a", "a", &heads[0]).reply()["position"], 1);
    assert_eq!(adapter.enter("e-a2", "a", &heads[0]).reply()["position"], 1);
    assert_eq!(other.line(), ["a", "b", "c"]);
    let entries = other.call("r", json!({ "call": "read-queue" }));
    assert_eq!(entries.reply()["entries"][1]["entered_by"], MEMBER);
    assert_eq!(entries.reply()["entries"][1]["branch_sha"], json!(heads[1]));

    adapter
        .enter("e-x", "a", &heads[1])
        .refused(409, "branch_moved", false);
    let idle = world.main_tip();
    adapter
        .enter("e-i", "idle", &idle)
        .refused(409, "ticket_has_no_work", false);
    adapter
        .enter("e-g", "ghost", &heads[0])
        .refused(404, "unknown_ticket", false);
    let leave = json!({ "call": "queue-leave", "ticket": "b", "member": MEMBER });
    other.call("l-b", leave.clone()).reply();
    other.call("l-b", leave.clone()).reply();
    other
        .call("l-b2", leave)
        .refused(409, "not_in_queue", false);
    assert_eq!(adapter.line(), ["a", "c"]);
}

/// Tickets that enter at once through two programs all stay in the line, and both programs show one order.
#[test]
fn tickets_that_enter_at_once_all_stay() {
    let world = World::new("at-once");
    let adapters = [world.start(), world.start()];
    let ids: Vec<String> = (0..6).map(|i| format!("t{i}")).collect();
    let heads: Vec<String> = ids
        .iter()
        .map(|id| world.ticket(&adapters[0], id, &format!("{id}.txt"), id))
        .collect();
    std::thread::scope(|scope| {
        for (i, (id, head)) in ids.iter().zip(&heads).enumerate() {
            let adapter = &adapters[i % 2];
            scope.spawn(move || loop {
                let answer = adapter.enter(&format!("e-{id}"), id, head);
                if answer.status == 200 {
                    break;
                }
                answer.refused(409, "lost_write", true);
            });
        }
    });
    let line = adapters[0].line();
    assert_eq!(line, adapters[1].line());
    let mut sorted = line;
    sorted.sort();
    assert_eq!(sorted, ids);
}

/// Trunk plus the tickets ahead plus this one; flowd's ledger makes it green; trunk moves once, to that commit.
#[test]
fn a_candidate_lands_whole_once_flowd_passed_it() {
    let world = World::new("land").with_flowd(&["merge-feature"]);
    let adapter = world.start();
    let a = world.ticket(&adapter, "a", "a.txt", "a");
    let b = world.ticket(&adapter, "b", "b.txt", "b");
    let c = world.ticket(&adapter, "c", "c.txt", "c");
    for (id, head) in [("a", &a), ("b", &b), ("c", &c)] {
        adapter.enter(&format!("e-{id}"), id, head).reply();
    }
    let before = world.main_tip();
    let composed = adapter.compose("b");
    let candidate = oid(&composed);
    assert_eq!(composed["candidate"]["tickets"], json!(["a", "b"]));
    assert_eq!(composed["candidate"]["trunk_oid"], json!(before));
    assert_eq!(composed["candidate"]["verdict"], "untested");
    assert_eq!(world.show(&candidate, "a.txt"), "a");
    assert_eq!(world.show(&candidate, "b.txt"), "b");
    assert!(!git(&world.repo, &["ls-tree", "--name-only", &candidate]).contains("c.txt"));
    assert_eq!(world.main_tip(), before, "composing moves no trunk");

    // Nobody ran it.
    adapter
        .admit("ad-1", "b", &composed)
        .refused(409, "candidate_not_green", false);
    // Somebody who can write the plan says flowd did. flowd does not.
    let mut db = world.database();
    let mut record = db.batches["queue-b"].clone();
    record.evidence = Some(BatchEvidence {
        verdict: "pass".into(),
        sha: record.tip_commit.clone(),
        tree: record.tip_tree.clone(),
        packages: vec![],
        not_run: vec![],
        source: FLOWD_SOURCE.into(),
        recorded_at: 1,
        run_id: None,
        lane: None,
    });
    db.put_batch(record);
    db.save(&world.store).unwrap();
    adapter
        .admit("ad-2", "b", &composed)
        .refused(409, "candidate_not_green", false);
    // A failed run, and a pass of another commit.
    world.ledger_line(&candidate, 1);
    world.ledger_line(&b, 0);
    adapter
        .admit("ad-3", "b", &composed)
        .refused(409, "candidate_not_green", false);
    assert_eq!(world.main_tip(), before);

    world.ledger_line(&candidate, 0);
    // The same candidate again, so the run it had still counts.
    assert_eq!(oid(&adapter.compose("b")), candidate);
    let landed = adapter.admit("ad-4", "b", &composed);
    assert_eq!(landed.reply()["tickets"], json!(["a", "b"]));
    assert_eq!(landed.reply()["trunk_oid"], json!(candidate));
    assert_eq!(world.main_tip(), candidate);
    assert_eq!(adapter.line(), ["c"]);
    let db = world.database();
    for id in ["a", "b"] {
        assert_eq!(db.features[id].status, FeatureStatus::Merged, "{id}");
    }
    assert!(!db.features["c"].status.is_done());
    // The repeat, and another call for what already landed.
    assert_eq!(adapter.admit("ad-4", "b", &composed).body, landed.body);
    adapter.admit("ad-5", "b", &composed).reply();
    assert_eq!(world.main_tip(), candidate);

    // The next one starts from the new trunk.
    let next = adapter.compose("c");
    assert_eq!(next["candidate"]["tickets"], json!(["c"]));
    assert_eq!(next["candidate"]["trunk_oid"], json!(candidate));
}

/// What was tested is what lands: a trunk that moved, a ticket that left and an older candidate are all refused.
#[test]
fn a_candidate_that_is_not_the_line_on_trunk_never_lands() {
    let world = World::new("stale").with_flowd(&["merge-feature"]);
    let adapter = world.start();
    let a = world.ticket(&adapter, "a", "a.txt", "a");
    let b = world.ticket(&adapter, "b", "b.txt", "b");
    adapter.enter("e-a", "a", &a).reply();
    adapter.enter("e-b", "b", &b).reply();
    let composed = adapter.compose("b");
    world.ledger_line(&oid(&composed), 0);

    let leave = json!({ "call": "queue-leave", "ticket": "a", "member": MEMBER });
    adapter.call("l", leave).reply();
    adapter
        .admit("ad-1", "b", &composed)
        .refused(409, "line_changed", false);

    let alone = adapter.compose("b");
    assert_eq!(alone["candidate"]["tickets"], json!(["b"]));
    world.ledger_line(&oid(&alone), 0);
    adapter
        .admit("ad-2", "b", &composed)
        .refused(409, "candidate_replaced", false);

    std::fs::write(world.repo.join("other.txt"), "other\n").unwrap();
    git(&world.repo, &["add", "-A"]);
    git(&world.repo, &["commit", "-q", "-m", "somebody else"]);
    let moved = world.main_tip();
    adapter
        .admit("ad-3", "b", &alone)
        .refused(409, "trunk_moved", false);
    assert_eq!(world.main_tip(), moved);
    let again = adapter.compose("b");
    assert_eq!(again["candidate"]["trunk_oid"], json!(moved));
    assert_eq!(world.show(&oid(&again), "other.txt"), "other");
}

/// flowd's policy decides who lands, as it does for `merge-feature`.
#[test]
fn an_admission_flowd_refuses_moves_nothing() {
    let world = World::new("policy").with_flowd(&["force-close"]);
    let adapter = world.start();
    let a = world.ticket(&adapter, "a", "a.txt", "a");
    adapter.enter("e-a", "a", &a).reply();
    let composed = adapter.compose("a");
    world.ledger_line(&oid(&composed), 0);
    let before = world.main_tip();
    adapter
        .admit("ad-1", "a", &composed)
        .refused(403, "gate_refused", false);
    assert_eq!(world.main_tip(), before);
    assert_eq!(adapter.line(), ["a"]);

    let alone = World::new("no-flowd");
    let adapter = alone.start();
    let a = alone.ticket(&adapter, "a", "a.txt", "a");
    adapter.enter("e-a", "a", &a).reply();
    let composed = adapter.compose("a");
    adapter
        .admit("ad-1", "a", &composed)
        .refused(409, "evidence_unavailable", true);
}

/// A conflict is a question for one ticket's agent. The others go on, and the answer settles the same conflict.
#[test]
fn a_conflict_parks_its_ticket_and_an_answer_brings_it_back() {
    let world = World::new("question");
    let adapter = world.start();
    let a = world.ticket(&adapter, "a", "base.txt", "a's words\n");
    let b = world.ticket(&adapter, "b", "base.txt", "b's words\n");
    let c = world.ticket(&adapter, "c", "c.txt", "c");
    for (id, head) in [("a", &a), ("b", &b), ("c", &c)] {
        adapter.enter(&format!("e-{id}"), id, head).reply();
    }
    let composed = adapter.compose("c");
    assert_eq!(composed["parked"], json!(["b"]));
    assert_eq!(composed["candidate"]["tickets"], json!(["a", "c"]));
    assert_eq!(adapter.line(), ["a", "c"]);
    let question = adapter.call("q", json!({ "call": "read-question", "ticket": "b" }));
    let question = question.reply()["question"].clone();
    assert_eq!(question["path"], "base.txt");
    adapter
        .enter("e-b2", "b", &b)
        .refused(409, "question_open", false);

    let answer = |blob: &str, term: &Value| json!({ "call": "answer-question", "ticket": "b", "term": term, "resolution_blob": blob, "member": MEMBER });
    adapter
        .call("an-1", answer(&"0".repeat(40), &question["term"]))
        .refused(409, "resolution_missing", false);
    std::fs::write(world.root.join("both"), "both words\n").unwrap();
    let both = world.root.join("both");
    let blob = git(&world.repo, &["hash-object", "-w", both.to_str().unwrap()]);
    adapter
        .call("an-2", answer(&blob, &json!("f".repeat(64))))
        .refused(409, "no_such_question", false);
    adapter
        .call("an-3", answer(&blob, &question["term"]))
        .reply();
    assert_eq!(adapter.line(), ["a", "c", "b"]);

    let composed = adapter.compose("b");
    assert_eq!(composed["parked"], json!([]));
    assert_eq!(composed["candidate"]["tickets"], json!(["a", "c", "b"]));
    assert_eq!(world.show(&oid(&composed), "base.txt"), "both words");
    assert_eq!(
        adapter
            .call("q", json!({ "call": "read-question", "ticket": "b" }))
            .reply()["question"],
        Value::Null
    );
}

/// The call Platform makes when Sharp asks the question: the same call id parks again after an answer.
#[test]
fn a_ticket_can_be_parked_again_by_the_same_call() {
    let world = World::new("park");
    let adapter = world.start();
    let a = world.ticket(&adapter, "a", "a.txt", "a");
    adapter.enter("e-a", "a", &a).reply();
    let term = "ab".repeat(32);
    let park = json!({ "call": "queue-park", "ticket": "a", "term": term, "path": "a.txt" });
    for round in 0..2 {
        adapter.call("park-a", park.clone()).reply();
        adapter.call("park-a", park.clone()).reply();
        assert!(adapter.line().is_empty(), "round {round}");
        let blob = git(&world.repo, &["rev-parse", &format!("{a}:a.txt")]);
        let answer = json!({ "call": "answer-question", "ticket": "a", "term": term,
                             "resolution_blob": blob, "member": MEMBER });
        adapter.call(&format!("an-{round}"), answer).reply();
        assert_eq!(adapter.line(), ["a"], "round {round}");
    }
    adapter
        .call(
            "park-b",
            json!({ "call": "queue-park", "ticket": "b", "term": term, "path": "a.txt" }),
        )
        .refused(409, "not_in_queue", false);
}

/// A push after the entry is not what the line holds, so it is not in the candidate.
#[test]
fn a_ticket_whose_branch_moved_leaves_the_line() {
    let world = World::new("moved");
    let adapter = world.start();
    let a = world.ticket(&adapter, "a", "a.txt", "a");
    let b = world.ticket(&adapter, "b", "b.txt", "b");
    adapter.enter("e-a", "a", &a).reply();
    adapter.enter("e-b", "b", &b).reply();
    adapter.compose("b");
    let newer = world.commit_on("ticket/a", "a.txt", "newer");
    let composed = adapter.compose("b");
    assert_eq!(composed["moved"], json!(["a"]));
    assert_eq!(composed["candidate"]["tickets"], json!(["b"]));
    assert_eq!(adapter.line(), ["b"]);
    assert_eq!(adapter.enter("e-a2", "a", &newer).reply()["position"], 2);
}

/// Trunk moved and another writer was first to the plan. The answer may not say that nothing changed: the call goes
/// on and records what landed.
#[test]
fn an_admission_overtaken_at_its_save_still_records_the_landing() {
    let world = World::new("landing-save").with_flowd(&["merge-feature"]);
    let adapter = world.start();
    let a = world.ticket(&adapter, "a", "a.txt", "a");
    adapter.enter("e-a", "a", &a).reply();
    let composed = adapter.compose("a");
    let candidate = oid(&composed);
    world.ledger_line(&candidate, 0);
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .open(world.root.join("proj.plan.write-lock"))
        .unwrap();
    lock.lock().unwrap();
    let landed = std::thread::scope(|scope| {
        let admission = scope.spawn(|| adapter.admit("ad-1", "a", &composed));
        wait_for("trunk to move", || {
            (world.main_tip() == candidate).then_some(())
        });
        let path = world.store.join("features/a.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("the work of a", "theirs")).unwrap();
        git(&world.store, &["commit", "-qam", "theirs"]);
        lock.unlock().unwrap();
        admission.join().unwrap()
    });
    assert_eq!(landed.reply()["tickets"], json!(["a"]));
    let mut db = world.database();
    db.thaw_feature("a").unwrap();
    assert_eq!(db.features["a"].status, FeatureStatus::Merged);
    assert_eq!(db.features["a"].problem, "theirs");
    assert!(adapter.line().is_empty());
}

/// The queue trusts no composer: a candidate has to hold trunk and every ticket it claims.
#[test]
fn a_report_that_loses_work_is_refused() {
    let world = World::new("composer");
    let a = world.commit_on("ticket/a", "a.txt", "a");
    let b = world.commit_on("ticket/b", "b.txt", "b");
    let member = |ticket: &str, head: &str| CandidateMember {
        ticket: ticket.into(),
        branch_ref: format!("refs/heads/ticket/{ticket}"),
        head_oid: head.into(),
    };
    let request = CandidateRequest {
        repo: world.repo.clone(),
        trunk_ref: "refs/heads/main".into(),
        trunk_oid: world.main_tip(),
        members: vec![member("a", &a), member("b", &b)],
        answers: Default::default(),
    };
    let report = PlainGit.compose(&request).unwrap();
    check_report(&request, &report).unwrap();
    let mut lost = report.clone();
    lost.candidate_oid = Some(a.clone());
    assert!(check_report(&request, &lost)
        .unwrap_err()
        .contains("ticket b"));
    let mut rootless = report.clone();
    let tree = git(&world.repo, &["rev-parse", "main^{tree}"]);
    rootless.candidate_oid = Some(git(&world.repo, &["commit-tree", &tree, "-m", "x"]));
    assert!(check_report(&request, &rootless)
        .unwrap_err()
        .contains("trunk"));
    let mut other = report;
    other.members.pop();
    assert!(check_report(&request, &other).is_err());
}
