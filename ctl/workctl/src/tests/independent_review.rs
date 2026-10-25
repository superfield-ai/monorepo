// The independent review's workctl side: which flows are read-only, what a
// read-only step leaves behind, and what the forge is told
// (`workctl-independent-reviewer-readonly-verdict`).

use super::*;
use forge_core::Database;

const REVIEW_YAML: &str = "name: review\nvendor: claude-sd\nworktree: read-only\nsteps:\n  - id: review\n    prompt: |\n      Review it.\n    expect: json\n    output: verdict\n";
const AUTHOR_YAML: &str = "name: author\nsteps:\n  - id: build\n    prompt: |\n      Build, then @skill:review and @skill:plain.\n    default: done\n  - id: done\n    prompt: |\n      Done.\n";
const PLAIN_YAML: &str = "name: plain\nsteps:\n  - id: only\n    prompt: |\n      Nothing nested.\n";

fn register(db: &mut Database, id: &str, yaml: &str) {
    let flow = forge_flow::parse_flow_yaml_named(yaml, id).unwrap();
    db.register_flow(id, &flow.name, flow.vendor, yaml, flow.steps);
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("workctl-ir-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_flow_is_read_only_only_when_it_says_so_and_the_parser_accepts_it() {
    let mut db = Database::new();
    register(&mut db, "review", REVIEW_YAML);
    register(&mut db, "plain", PLAIN_YAML);
    assert!(flow_is_read_only(&db, "review"));
    assert!(!flow_is_read_only(&db, "plain"));
    assert!(!flow_is_read_only(&db, "missing"));
    // An access the parser does not know is refused at registration, so no
    // flow can carry a half-understood `worktree:`.
    let bad = REVIEW_YAML.replace("read-only", "mostly-read-only");
    let err = forge_flow::parse_flow_yaml_named(&bad, "bad").unwrap_err();
    assert!(err.contains("read-only or read-write"), "{err}");
}

#[test]
fn the_read_only_flows_of_a_run_are_found_through_skill_references() {
    let mut db = Database::new();
    register(&mut db, "review", REVIEW_YAML);
    register(&mut db, "plain", PLAIN_YAML);
    register(&mut db, "author", AUTHOR_YAML);
    assert_eq!(read_only_flows(&db, "author"), vec!["review".to_string()]);
    assert_eq!(read_only_flows(&db, "review"), vec!["review".to_string()]);
    assert!(read_only_flows(&db, "plain").is_empty());
}

#[test]
fn a_review_step_sees_only_the_read_only_wrappers_under_the_vendors_own_names() {
    let mut all = crate::vendor_policy::VendorSandboxes::new();
    all.insert("claude".into(), Some(vec!["docker".into(), "rw".into()]));
    all.insert(read_key("claude"), Some(vec!["docker".into(), "ro".into()]));
    all.insert(read_key("claude-sd"), None);
    let view = read_only_view(Some(&all));
    assert_eq!(view.get("claude"), Some(&Some(vec!["docker".to_string(), "ro".to_string()])));
    assert_eq!(view.get("claude-sd"), Some(&None));
    assert_eq!(view.len(), 2);
    // A run with no sandboxes at all has no read-only view: nothing is
    // quietly borrowed from the writable one.
    assert!(read_only_view(None).is_empty());
    let only_writable = crate::vendor_policy::VendorSandboxes::from([("claude".to_string(), Some(vec!["docker".to_string()]))]);
    assert!(read_only_view(Some(&only_writable)).is_empty());
}

fn read_key(vendor: &str) -> String {
    format!("{vendor}{}", crate::vendor_policy::READ_ONLY_SANDBOX_SUFFIX)
}

#[test]
fn the_reply_is_kept_beside_its_sha_and_replaced_by_a_newer_one() {
    let dir = scratch("record");
    let db_path = dir.join("plan.db");
    let first = record(&db_path, "exec-1", "review", "review", "aaa", "{\"pass\": true, \"findings\": []}", vec![]).unwrap();
    assert_eq!(load(&db_path, "exec-1"), Some(first));
    let second = record(
        &db_path,
        "exec-1",
        "review",
        "review",
        "bbb",
        "Here is my verdict:\n```json\n{\"pass\": false, \"findings\": [{\"cites\": \"c\", \"problem\": \"p\"}]}\n```",
        vec!["write attempt: x".into()],
    )
    .unwrap();
    let loaded = load(&db_path, "exec-1").unwrap();
    assert_eq!(loaded, second);
    assert_eq!(loaded.sha, "bbb");
    assert_eq!(loaded.write_attempts, vec!["write attempt: x".to_string()]);
    // The object is stored, not the prose and fence around it.
    assert!(loaded.verdict.starts_with('{') && loaded.verdict.contains("\"pass\":false"), "{}", loaded.verdict);
    assert_eq!(load(&db_path, "other-exec"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_reply_that_is_not_a_verdict_is_stored_as_it_came_and_told_to_the_ledger_as_none() {
    let dir = scratch("malformed");
    let db_path = dir.join("plan.db");
    let kept = record(&db_path, "exec-2", "review", "review", "ccc", "Looks good to me!", vec![]).unwrap();
    assert_eq!(kept.verdict, "Looks good to me!");
    assert_eq!(ledger_verdict(&kept.verdict), "none");
    assert_eq!(ledger_verdict("{\"pass\": true, \"findings\": []}"), "pass");
    assert_eq!(ledger_verdict("{\"pass\": false, \"findings\": [{\"cites\": \"c\", \"problem\": \"p\"}]}"), "fail");
    // A failing verdict that cites nothing is unknown, not a fail the author
    // could argue with, and never a pass.
    assert_eq!(ledger_verdict("{\"pass\": false, \"findings\": [{\"problem\": \"p\"}]}"), "none");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_round_with_no_review_publishes_nothing() {
    let dir = scratch("none");
    let db_path = dir.join("plan.db");
    assert_eq!(publish(&db_path, "/nonexistent/forgectl", "f", "no-such-exec").unwrap(), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_forge_is_handed_the_verdict_file_the_sha_and_the_ledger_word() {
    let dir = scratch("publish");
    let db_path = dir.join("plan.db");
    record(&db_path, "exec-3", "review", "review", "abc123", "{\"pass\": true, \"findings\": []}", vec![]).unwrap();
    // A stand-in forge that writes its arguments down.
    let forge = dir.join("fake-forgectl");
    let log = dir.join("argv.txt");
    std::fs::write(&forge, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n", log.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let published = publish(&db_path, forge.to_str().unwrap(), "feat-1", "exec-3").unwrap().unwrap();
    assert_eq!(published.sha, "abc123");
    let argv: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
    assert_eq!(&argv[..3], ["set-review", "feat-1", "pass"]);
    assert_eq!(argv[3], "--verdict-file");
    let stored: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&argv[4]).unwrap()).unwrap();
    assert_eq!(stored, serde_json::json!({"pass": true, "findings": []}));
    assert_eq!(&argv[5..7], ["--sha", "abc123"]);
    assert_eq!(argv[7], "--db");
    // A forge that refuses is an error that says so; the record stays.
    std::fs::write(&forge, "#!/bin/sh\necho 'policy refuses set-review'\nexit 3\n").unwrap();
    let err = publish(&db_path, forge.to_str().unwrap(), "feat-1", "exec-3").unwrap_err();
    assert!(err.contains("policy refuses set-review"), "{err}");
    assert!(load(&db_path, "exec-3").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}
