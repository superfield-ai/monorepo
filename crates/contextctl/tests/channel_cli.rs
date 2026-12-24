//! The JSON/JSONL command line over channels, deliveries, evidence and change
//! notifications (`ctx-channel-deliveries`): the same library, one process per
//! command, structured output on stdout and a JSON error on stderr.

use contextctl::retrieval::{publish_revision, RevisionDoc};
use contextctl::schema::{
    Applicability, AuthorityClass, ChannelEnvelope, ChannelId, Containment, Derivation, Digest,
    Disclosure, Identifier, NamespaceId, PayloadRef, Provenance, RecordId, RevisionEnvelope,
    RevisionId, SchemaVersion, Scoped,
};
use contextctl::store::NamespaceStore;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

// The store lock is an flock. A child spawned by one test can inherit the
// locked descriptor between fork and exec, so another test's open of the same
// lock file would see `Locked`. Opening the store and spawning the CLI are
// serialised through this guard so no store is held while a child is forked.
static STORE_GUARD: Mutex<()> = Mutex::new(());

fn guard() -> std::sync::MutexGuard<'static, ()> {
    STORE_GUARD.lock().unwrap_or_else(|e| e.into_inner())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-cli-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ns() -> NamespaceId {
    NamespaceId::new("ctl").unwrap()
}

/// Open the namespace, waiting out a lock that a sibling test's `spawn` still
/// holds a duplicate of between fork and exec.
fn open_store(root: &Path) -> NamespaceStore {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match NamespaceStore::open(root, &ns()) {
            Err(contextctl::store::StoreError::Locked(_))
                if std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => return other.unwrap(),
        }
    }
}

fn publish(root: &Path, id: &str, rev: &str, text: &str, audiences: &[&str]) {
    let _guard = guard();
    let store = open_store(root);
    let doc = RevisionDoc {
        envelope: RevisionEnvelope {
            schema_version: SchemaVersion::default(),
            record_id: RecordId::new(id).unwrap(),
            revision_id: RevisionId::new(rev).unwrap(),
            content_digest: Digest::of(text.as_bytes()),
            payload: PayloadRef::Retained {
                bytes: text.len() as u64,
            },
            authority_class: AuthorityClass {
                class: "reference".into(),
                permitted_operations: BTreeSet::new(),
            },
            policy_refs: vec![],
            applicability: Applicability::default(),
            disclosure: Disclosure {
                audiences: audiences.iter().map(|s| s.to_string()).collect(),
                restricted_citations: vec![],
            },
            containment: Containment::default(),
            derivation: Derivation::default(),
            provenance: Provenance::default(),
            commit_position: 0,
        },
        kind: "note".into(),
        text: text.into(),
        relationships: vec![],
        metadata: BTreeMap::new(),
    };
    publish_revision(&store, &doc, None, "test").unwrap();
}

fn contextctl(root: &Path, who: &[&str], args: &[&str]) -> Output {
    let _guard = guard();
    Command::new(&*std::env::var("CARGO_BIN_EXE_contextctl").unwrap().leak())
        .arg("channel")
        .arg("--root")
        .arg(root)
        .arg("--namespace")
        .arg("ctl")
        .args(who)
        .args(args)
        .output()
        .unwrap()
}

fn json(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn error_code(out: &Output) -> String {
    assert!(!out.status.success(), "expected a failure");
    let v: Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
        panic!(
            "stderr is not one JSON object ({e}): {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    v["error"]["code"].as_str().unwrap().to_string()
}

const STAFF: &[&str] = &["--principal", "alice", "--audience", "staff"];
const EXECS: &[&str] = &["--principal", "bob", "--audience", "execs"];

fn definition(path: &Path, revision: &str) {
    let def = ChannelEnvelope {
        schema_version: SchemaVersion::default(),
        channel_id: ChannelId::new("onboarding").unwrap(),
        channel_revision: RevisionId::new(revision).unwrap(),
        selector: Some("text:gates".into()),
        template: None,
        required_content: vec![Scoped::new(ns(), RecordId::new("gates").unwrap())],
        delivery_policy: "on-demand".into(),
        publications: vec![],
    };
    std::fs::write(path, serde_json::to_vec(&def).unwrap()).unwrap();
}

#[test]
fn the_cli_defines_reads_replays_lists_and_inspects_evidence_as_json() {
    let root = scratch("flow");
    publish(
        &root,
        "gates",
        "r1",
        "Always run the three gates before merging.",
        &[],
    );
    publish(
        &root,
        "ci-note",
        "r1",
        "The gates take eleven minutes.",
        &[],
    );
    publish(
        &root,
        "exec-only",
        "r1",
        "gates strategy for execs only",
        &["execs"],
    );
    let def = root.join("def.json");
    definition(&def, "c1");
    let d = def.to_str().unwrap();
    let defined = json(&contextctl(
        &root,
        STAFF,
        &["define", "--file", d, "--expected-head", "none"],
    ));
    assert_eq!(
        (defined["channel"].as_str(), defined["revision"].as_str()),
        (Some("onboarding"), Some("c1"))
    );
    // A second definition without naming the head it is based on conflicts.
    definition(&def, "c2");
    assert_eq!(
        error_code(&contextctl(
            &root,
            STAFF,
            &["define", "--file", d, "--expected-head", "none"]
        )),
        "conflict"
    );
    json(&contextctl(
        &root,
        STAFF,
        &["define", "--file", d, "--expected-head", "c1"],
    ));

    let ctx = root.join("ctx.json");
    std::fs::write(&ctx, br#"{"repository":"ctl","at":1000}"#).unwrap();
    let args = [
        "read",
        "--channel",
        "onboarding",
        "--purpose",
        "onboarding",
        "--context",
        ctx.to_str().unwrap(),
        "--now",
        "1000",
    ];
    let one = json(&contextctl(&root, STAFF, &args));
    let two = json(&contextctl(&root, STAFF, &args));
    assert_ne!(
        one["delivery_id"], two["delivery_id"],
        "every read is a new delivery"
    );
    assert_eq!(one["channel_revision"], "c2");
    assert_eq!(one["rendered_digest"], two["rendered_digest"]);
    assert_eq!(one["freshness"], "current");
    assert_eq!(one["audience"], serde_json::json!(["staff"]));
    assert_eq!(one["purpose"], "onboarding");
    assert!(one["manifest_digest"].is_string() && one["variant_ref"].is_string());
    assert!(one["signals"]["adoption"].is_null() && one["signals"]["delivery"].is_string());
    // The channel head can be pinned to an older revision.
    let pinned = json(&contextctl(
        &root,
        STAFF,
        &[
            "read",
            "--channel",
            "onboarding",
            "--revision",
            "c1",
            "--now",
            "1000",
        ],
    ));
    assert_eq!(pinned["channel_revision"], "c1");

    // Replay prints the retained bytes; what staff may not see is not in them.
    let id = one["delivery_id"].as_str().unwrap();
    let replay = contextctl(&root, STAFF, &["replay", "--delivery", id]);
    assert!(replay.status.success());
    let text = String::from_utf8(replay.stdout).unwrap();
    assert!(
        text.contains("Always run the three gates") && !text.contains("execs only"),
        "{text}"
    );
    // An exec cannot tell staff's delivery exists.
    assert_eq!(
        error_code(&contextctl(&root, EXECS, &["replay", "--delivery", id])),
        "missing"
    );
    assert_eq!(
        error_code(&contextctl(
            &root,
            STAFF,
            &["replay", "--delivery", "d-nothing"]
        )),
        "missing"
    );

    // Deliveries list, one page, then the next by cursor.
    let page = json(&contextctl(
        &root,
        STAFF,
        &["deliveries", "--channel", "onboarding", "--page-size", "2"],
    ));
    assert_eq!(page["deliveries"].as_array().unwrap().len(), 2);
    let cursor = page["next_cursor"].as_str().unwrap();
    let next = json(&contextctl(
        &root,
        STAFF,
        &[
            "deliveries",
            "--channel",
            "onboarding",
            "--page-size",
            "2",
            "--cursor",
            cursor,
        ],
    ));
    assert_eq!(next["deliveries"].as_array().unwrap().len(), 1);
    assert!(next["next_cursor"].is_null());
    assert_eq!(
        error_code(&contextctl(
            &root,
            EXECS,
            &["deliveries", "--channel", "onboarding", "--cursor", cursor]
        )),
        "cursor_invalid"
    );

    // Evidence: an exact revision, a range, and the typed refusals.
    let e = json(&contextctl(
        &root,
        STAFF,
        &[
            "evidence",
            "--record",
            "gates",
            "--revision",
            "r1",
            "--from",
            "0",
            "--to",
            "6",
        ],
    ));
    assert_eq!(
        (
            e["text"].as_str(),
            e["total"].as_u64(),
            e["from"].as_u64(),
            e["to"].as_u64()
        ),
        (Some("Always"), Some(42), Some(0), Some(6))
    );
    let tail = json(&contextctl(
        &root,
        STAFF,
        &[
            "evidence",
            "--record",
            "gates",
            "--revision",
            "r1",
            "--from",
            "35",
        ],
    ));
    assert_eq!(
        tail["text"],
        "ging."
            .to_string()
            .replace("ging.", &"Always run the three gates before merging."[35..])
    );
    assert_eq!(
        error_code(&contextctl(
            &root,
            STAFF,
            &["evidence", "--record", "exec-only", "--revision", "r1"]
        )),
        "missing"
    );
    assert_eq!(
        error_code(&contextctl(
            &root,
            STAFF,
            &[
                "evidence",
                "--record",
                "gates",
                "--revision",
                "r1",
                "--max-bytes",
                "5"
            ]
        )),
        "overflow"
    );
    assert_eq!(
        error_code(&contextctl(
            &root,
            STAFF,
            &[
                "evidence",
                "--record",
                "gates",
                "--revision",
                "r1",
                "--from",
                "5",
                "--to",
                "999"
            ]
        )),
        "invalid"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn watch_streams_jsonl_with_a_cursor_and_capabilities_list_the_baseline() {
    let root = scratch("watch");
    publish(&root, "first", "r1", "first", &[]);
    let snapshot = json(&contextctl(&root, STAFF, &["watch", "--scope", "ops"]));
    assert_eq!(snapshot["snapshot"], true);
    let cursor = snapshot["next_cursor"].as_str().unwrap().to_string();
    publish(&root, "second", "r1", "second", &[]);
    publish(&root, "hidden", "r1", "execs only", &["execs"]);
    publish(&root, "third", "r1", "third", &[]);
    let out = contextctl(
        &root,
        STAFF,
        &["watch", "--scope", "ops", "--cursor", &cursor],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // One JSON object per line: two events, then the cursor to resume from.
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(
        (
            lines[0]["record"].as_str(),
            lines[0]["change"].as_str(),
            lines[0]["adopted"].as_bool()
        ),
        (Some("second"), Some("created"), Some(false))
    );
    assert_eq!(lines[1]["record"], "third");
    assert!(lines.iter().all(|l| !l.to_string().contains("hidden")));
    let next = lines[2]["next_cursor"].as_str().unwrap();
    let quiet = contextctl(&root, STAFF, &["watch", "--scope", "ops", "--cursor", next]);
    let rest: Vec<Value> = String::from_utf8(quiet.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rest.len(), 1, "only the next cursor");
    // A cursor is its principal's.
    assert_eq!(
        error_code(&contextctl(
            &root,
            EXECS,
            &["watch", "--scope", "ops", "--cursor", next]
        )),
        "cursor_invalid"
    );

    let caps = json(
        &Command::new(&*std::env::var("CARGO_BIN_EXE_contextctl").unwrap().leak())
            .args(["channel", "capabilities", "--provider", "vector"])
            .output()
            .unwrap(),
    );
    for baseline in ["exact_id", "relationship", "metadata", "text"] {
        assert_eq!(caps["capabilities"][baseline], "available", "{baseline}");
    }
    assert!(caps["capabilities"]["provider:vector"]
        .as_str()
        .unwrap()
        .starts_with("unavailable"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_missing_root_or_an_invalid_namespace_is_a_json_error_not_a_panic() {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_contextctl").unwrap().leak())
        .args(["channel", "read", "--channel", "x"])
        .output()
        .unwrap();
    assert_eq!(error_code(&out), "invalid");
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_contextctl").unwrap().leak())
        .args([
            "channel",
            "--root",
            "/tmp",
            "--namespace",
            "../etc",
            "read",
            "--channel",
            "x",
        ])
        .output()
        .unwrap();
    assert_eq!(error_code(&out), "invalid");
}
