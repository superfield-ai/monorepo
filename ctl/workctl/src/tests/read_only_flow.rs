// Read-only flows: which flows declare `worktree: read-only`, and the sandboxes
// their steps may see.

use super::*;
use forge_core::Database;

const REVIEW_YAML: &str = "name: review\nvendor: claude-sd\nworktree: read-only\nsteps:\n  - id: review\n    prompt: |\n      Review it.\n    expect: json\n    output: verdict\n";
const AUTHOR_YAML: &str = "name: author\nsteps:\n  - id: build\n    prompt: |\n      Build, then @skill:review and @skill:plain.\n    default: done\n  - id: done\n    prompt: |\n      Done.\n";
const PLAIN_YAML: &str = "name: plain\nsteps:\n  - id: only\n    prompt: |\n      Nothing nested.\n";

fn register(db: &mut Database, id: &str, yaml: &str) {
    let flow = forge_flow::parse_flow_yaml_named(yaml, id).unwrap();
    db.register_flow(id, &flow.name, flow.vendor, yaml, flow.steps);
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
fn a_read_only_step_sees_only_the_read_only_wrappers_under_the_vendors_own_names() {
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
