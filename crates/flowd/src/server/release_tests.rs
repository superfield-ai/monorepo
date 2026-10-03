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
