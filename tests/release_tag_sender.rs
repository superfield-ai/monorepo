//! `product-release-tags-sender`: `forgectl release-tag <group> <version>`
//! sends the `release-tag` gate request to flowd and prints the tag and
//! receipt it returns.
//!
//! The flowd here is a fake on a scratch unix socket that records the request
//! it is sent: nothing in this file creates a tag, pushes anywhere, or touches
//! a real flowd.

use crate::support;
use forge_core::bound::wire;
use support::lib_helpers::*;

use std::sync::mpsc;

/// A fake flowd that answers exactly one gate request with `response` and
/// hands the request it received back over the returned channel.
fn fake_flowd(
    response: wire::GateResponse,
) -> (PathBuf, mpsc::Receiver<serde_json::Value>, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "fcs-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("f.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let frame = wire::read_frame(&mut conn).unwrap();
        tx.send(serde_json::from_slice(&frame).unwrap()).unwrap();
        wire::write_frame(&mut conn, &serde_json::to_vec(&response).unwrap()).unwrap();
    });
    (socket, rx, dir)
}

fn release(db: &mut Database) -> CommandOutcome {
    execute_command(
        db,
        Commands::ReleaseTag {
            group: "web".to_string(),
            tag_version: "3.0.0".to_string(),
            sha: Some("a".repeat(40)),
        },
        None,
        0,
    )
}

fn tag_receipt_output() -> String {
    serde_json::json!({
        "tag": "web/v3.0.0",
        "commit": "a".repeat(40),
        "pushed": true,
        "receipt": {"payload": {"tag": "web/v3.0.0"}, "signature": "00"},
    })
    .to_string()
}

#[test]
fn release_tag_sends_the_release_tag_command_with_group_version_sha_and_hash() {
    let (socket, rx, dir) = fake_flowd(wire::GateResponse::Done {
        output: tag_receipt_output(),
    });
    let mut db = Database::new();
    set_flowd_socket(&mut db, &socket, "proj");
    let expected_hash = db.config().ci_cost_workflow_hash();

    let outcome = release(&mut db);

    let sent = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(outcome, CommandOutcome::ok());
    assert_eq!(sent["kind"], "gate");
    assert_eq!(sent["command"], "release-tag");
    assert_eq!(sent["project"], "proj");
    assert_eq!(sent["feature_id"], "web", "the group is the policy id");
    assert_eq!(sent["args"]["group"], "web");
    assert_eq!(sent["args"]["version"], "3.0.0");
    assert_eq!(sent["args"]["head_sha"], "a".repeat(40));
    assert_eq!(sent["args"]["workflow_hash"], expected_hash.as_str());
    assert_eq!(sent["args"]["trunk"], db.effective_default_branch());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_flowd_refusal_is_a_capability_exit_and_nothing_is_reported_tagged() {
    let (socket, rx, dir) = fake_flowd(wire::GateResponse::Refused {
        reason: "policy: release-tag not granted".to_string(),
        fix: None,
    });
    let mut db = Database::new();
    set_flowd_socket(&mut db, &socket, "proj");
    let outcome = release(&mut db);
    rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(
        outcome,
        CommandOutcome::with_code(forgectl::exit::EXIT_CAPABILITY)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_flowd_that_predates_release_tag_is_refused_by_name_not_reported_as_tagged() {
    // An older flowd answers an unknown gate command with a bare "permitted".
    let (socket, rx, dir) = fake_flowd(wire::GateResponse::Done {
        output: "release-tag permitted for uid 1000".to_string(),
    });
    let mut db = Database::new();
    set_flowd_socket(&mut db, &socket, "proj");
    let outcome = release(&mut db);
    rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    assert_ne!(outcome.exit_code(), 0, "{outcome:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn release_tag_is_gate_family_and_forgectl_caps_never_grant_it() {
    let cmd = Commands::ReleaseTag {
        group: "web".into(),
        tag_version: "1.0.0".into(),
        sha: None,
    };
    assert_eq!(required_capability(&cmd), Some(Capability::Gate));
    let default = parse_caps(None).unwrap();
    assert!(check_capability(&cmd, &default, None).is_err());
}
