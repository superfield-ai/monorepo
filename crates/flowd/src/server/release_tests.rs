use super::*;
use forge_core::bound::wire;

/// `product-release-tags`: a `release-tag` gate request over the real wire
/// path. The peer uid is this test process's own, so a policy granting only a
/// different uid (the agent's) is refused and nothing is tagged.
#[test]
fn a_release_tag_over_the_socket_is_granted_to_the_policy_uid_only() {
    use crate::release::tests::{ctx, fleet, green, req, sh};
    let me = unsafe { libc::getuid() };
    for (granted_uid, expect_tag) in [(me, true), (me + 1, false)] {
        let f = fleet(&format!("socket-{expect_tag}"));
        green(&f, &f.x, "h");
        let gate_ctx = ctx(&f, granted_uid);
        let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let roots = {
            ServerRoots {
                run_root: f.root.join("run"),
                cache_root: f.root.join("cache"),
                default_proxy: None,
                egress: None,
                profile: Default::default(),
                log_root: f.root.join("logs"),
            }
        };
        let handle = std::thread::spawn(move || {
            handle_connection(server_side, &NodeGrants::default(), &roots, &gate_ctx).unwrap();
        });
        let request = req(&f, "web", "3.0.0", &f.x, "h");
        wire::write_frame(&mut client, &serde_json::to_vec(&request).unwrap()).unwrap();
        let response: forge_core::bound::wire::GateResponse =
            serde_json::from_slice(&wire::read_frame(&mut client).unwrap()).unwrap();
        handle.join().unwrap();
        let tags = sh(&f.bare, &["tag", "--list", "web/v3.0.0"]);
        assert_eq!(!tags.is_empty(), expect_tag, "{response:?}");
        assert_eq!(
            matches!(response, forge_core::bound::wire::GateResponse::Done { .. }),
            expect_tag,
            "{response:?}"
        );
        std::fs::remove_dir_all(&f.root).ok();
    }
}

/// `product-release-tags-sender`: the tagged commit must be reachable from the
/// trunk tip of flowd's own clone.
mod reachability {
    use crate::gate::resolve_gate;
    use crate::release::tests::{ctx, fleet, green, req, sh};
    use forge_core::bound::wire::GateResponse;

    fn tags(bare: &std::path::Path) -> String {
        sh(bare, &["tag", "--list"])
    }

    #[test]
    fn a_green_commit_on_a_side_branch_is_refused_and_pushes_nothing() {
        let f = fleet("side-branch");
        // A commit that is green but only on a side branch, never on trunk.
        sh(&f.caller, &["checkout", "-q", "-b", "side"]);
        std::fs::write(f.caller.join("a"), "side\n").unwrap();
        sh(&f.caller, &["commit", "-q", "-am", "side"]);
        let side = sh(&f.caller, &["rev-parse", "HEAD"]);
        green(&f, &side, "h");
        let logs = f.root.join("logs");
        let resp = resolve_gate(
            req(&f, "web", "1.0.0", &side, "h"),
            &ctx(&f, 1000),
            &logs,
            1000,
            9,
            50,
        );
        match resp {
            GateResponse::Refused { reason, .. } => {
                assert!(reason.contains(&side), "names the commit: {reason}");
                assert!(reason.contains("main"), "names the trunk: {reason}");
                assert!(reason.contains("not reachable"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(tags(&f.bare), "", "no tag may reach the remote");
        assert!(!logs.join("tag-receipts.jsonl").exists());
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn a_green_commit_on_trunk_is_tagged() {
        let f = fleet("on-trunk");
        green(&f, &f.x, "h"); // x is an older commit on trunk, not the tip
        let logs = f.root.join("logs");
        let resp = resolve_gate(
            req(&f, "web", "1.0.0", &f.x, "h"),
            &ctx(&f, 1000),
            &logs,
            1000,
            9,
            50,
        );
        assert!(matches!(resp, GateResponse::Done { .. }), "{resp:?}");
        assert_eq!(tags(&f.bare), "web/v1.0.0");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn a_request_that_names_no_trunk_is_refused() {
        let f = fleet("no-trunk");
        green(&f, &f.x, "h");
        let mut r = req(&f, "web", "1.0.0", &f.x, "h");
        r.args.as_object_mut().unwrap().remove("trunk");
        let resp = resolve_gate(r, &ctx(&f, 1000), &f.root.join("logs"), 1000, 9, 50);
        assert!(matches!(resp, GateResponse::Refused { .. }), "{resp:?}");
        assert_eq!(tags(&f.bare), "");
        std::fs::remove_dir_all(&f.root).ok();
    }
}

/// `product-release-tags-sender`: a green line counts for the group it was
/// recorded for, and only that group.
mod group_scoping {
    use crate::gate::resolve_gate;
    use crate::release::tests::{ctx, fleet, green_for, req, sh};
    use forge_core::bound::wire::GateResponse;

    #[test]
    fn a_passing_line_for_group_a_does_not_release_group_b_at_the_same_sha_and_hash() {
        let f = fleet("group-scope");
        green_for(&f, "api", &f.x, "h");
        let logs = f.root.join("logs");
        let c = ctx(&f, 1000);
        let resp = resolve_gate(req(&f, "web", "1.0.0", &f.x, "h"), &c, &logs, 1000, 9, 50);
        assert!(matches!(resp, GateResponse::Refused { .. }), "{resp:?}");
        assert_eq!(sh(&f.bare, &["tag", "--list"]), "");
        // The group the line was recorded for is released by the same line.
        let resp = resolve_gate(req(&f, "api", "1.0.0", &f.x, "h"), &c, &logs, 1000, 9, 50);
        assert!(matches!(resp, GateResponse::Done { .. }), "{resp:?}");
        assert_eq!(sh(&f.bare, &["tag", "--list"]), "api/v1.0.0");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn an_old_ledger_line_with_no_group_parses_and_satisfies_no_group() {
        let f = fleet("old-line");
        let logs = f.root.join("logs");
        std::fs::write(
            logs.join("runs.jsonl"),
            format!(
                "{{\"ts\":\"1\",\"run_id\":\"r\",\"uid\":1,\"project\":\"ctl\",\"sha\":\"{}\",\"workflow_hash\":\"h\",\"step_id\":\"ci\",\"exit_code\":0,\"duration_ms\":1,\"secrets\":[],\"network\":false}}\n",
                f.x
            ),
        )
        .unwrap();
        // Still a passing run for merge-feature's purposes.
        assert!(crate::ledger::has_passing_run(&logs, "ctl", &f.x, "h"));
        assert!(!crate::ledger::has_passing_run_for_group(
            &logs, "ctl", "web", &f.x, "h"
        ));
        std::fs::remove_dir_all(&f.root).ok();
    }
}
