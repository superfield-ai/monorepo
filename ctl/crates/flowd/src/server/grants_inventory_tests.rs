use super::*;
use crate::config::{load_policy_config, FlowdConfig};
use crate::grants_inventory::{GrantsListRequest, GrantsListResponse};
use forge_core::bound::wire;

const CONFIG: &str = r#"
capability_grants:
  - capability: network
  - capability: { image: "ops:pw0rd@reg.example/deploy:1" }
    step: push-image
  - capability: { docker_arg: "--env=API_KEY=plaintext-pw" }
network_grants:
  - step: ""
    proxy: "http://proxyuser:proxypw@proxy:3128"
    allow: ["index.crates.io"]
secret_grants:
  - name: registry-token
    project: ctl
    step: push-image
    source: { file: /etc/flowd/secrets/hunter2-file }
  - name: deploy-key
    project: "*"
    source: { env_var: HUNTER2_ENV_VAR }
"#;

const POLICY: &str = r#"
gate:
  - uid: 1001
    project: ctl
    commands: [merge-feature]
    expires_at: 2030-01-01T00:00:00Z
"#;

struct Fixture {
    grants: NodeGrants,
    ctx: crate::gate::GateContext,
    _dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.yaml");
    std::fs::write(&policy_path, POLICY).unwrap();
    let config: FlowdConfig = serde_saphyr::from_str(CONFIG).unwrap();
    let grants = NodeGrants {
        config_path: Default::default(),
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants: config.capability_grants,
        network_grants: config.network_grants,
        egress_network: config.egress_network,
        secret_grants: config.secret_grants,
        host_registry: None,
    };
    let ctx = crate::gate::GateContext {
        policy: load_policy_config(&policy_path).unwrap().gate,
        policy_path: Some(policy_path),
        ..Default::default()
    };
    Fixture {
        grants,
        ctx,
        _dir: dir,
    }
}

fn me() -> u32 {
    unsafe { libc::geteuid() }
}

fn call(f: &Fixture, uid_is_admin: bool) -> GrantsListResponse {
    let uid = if uid_is_admin { me() } else { me() + 1 };
    crate::grants_inventory::resolve(uid, None, &f.grants, &f.ctx)
}

fn done(r: GrantsListResponse) -> (String, Vec<crate::grants_inventory::GrantEntry>) {
    match r {
        GrantsListResponse::Done {
            policy_generation,
            grants,
        } => (policy_generation, grants),
        other => panic!("expected a listing, got {other:?}"),
    }
}

/// Snapshot over the fixture config: every grant, with its id, name, scope,
/// expiry and policy generation.
#[test]
fn the_inventory_of_a_fixture_config_matches_the_snapshot() {
    let f = fixture();
    let (generation, rows) = done(call(&f, true));
    assert_eq!(
        generation,
        forge_flowd_protocol::jcs::digest(POLICY),
        "generation is the digest of policy.yaml"
    );
    let table = crate::grants_inventory::render_table("G", &rows);
    let table = table.replace(&generation, "G");
    let expected = include_str!("grants_inventory_snapshot.txt").trim_end();
    assert_eq!(table.trim_end(), expected, "\n{table}");
    assert!(rows.iter().all(|r| r.policy_generation == generation));
}

/// Plaintext values and key material are never shown, in any rendering.
#[test]
fn no_plaintext_value_or_key_material_is_listed() {
    let f = fixture();
    let (generation, rows) = done(call(&f, true));
    let json = serde_json::to_string(&rows).unwrap();
    let table = crate::grants_inventory::render_table(&generation, &rows);
    for hidden in [
        "hunter2",
        "HUNTER2_ENV_VAR",
        "/etc/flowd/secrets",
        "plaintext-pw",
        "API_KEY",
        "pw0rd",
        "proxypw",
        "proxyuser",
        "proxy:3128",
    ] {
        assert!(!json.contains(hidden), "{hidden} leaked into {json}");
        assert!(!table.contains(hidden), "{hidden} leaked into {table}");
    }
    // The reference names are still shown.
    assert!(json.contains("registry-token") && json.contains("deploy-key"));
}

/// A peer that is neither root nor flowd's own uid gets a refusal, not rows.
#[test]
fn a_non_admin_peer_is_refused() {
    let f = fixture();
    match call(&f, false) {
        GrantsListResponse::Refused { reason } => {
            assert!(reason.contains("not a local administrator"))
        }
        other => panic!("expected refusal, got {other:?}"),
    }
}

/// Session-routed mode: a uid alone is not authority.
#[test]
fn session_routed_mode_requires_an_authorized_token() {
    let f = fixture();
    let r = crate::grants_inventory::resolve(me(), Some(false), &f.grants, &f.ctx);
    assert!(matches!(r, GrantsListResponse::Refused { .. }), "{r:?}");
    let r = crate::grants_inventory::resolve(me(), Some(true), &f.grants, &f.ctx);
    assert!(matches!(r, GrantsListResponse::Done { .. }), "{r:?}");
}

/// Editing policy.yaml moves the generation.
#[test]
fn the_policy_generation_changes_when_policy_changes() {
    let f = fixture();
    let (before, _) = done(call(&f, true));
    std::fs::write(f.ctx.policy_path.as_ref().unwrap(), "gate: []\n").unwrap();
    let (after, _) = done(call(&f, true));
    assert_ne!(before, after);
}

/// The real wire path: a `grants_list` frame over a socket pair.
#[test]
fn grants_list_over_the_socket_returns_the_inventory() {
    let f = fixture();
    let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
    let roots = ServerRoots {
        run_root: f._dir.path().join("run"),
        cache_root: f._dir.path().join("cache"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
        log_root: f._dir.path().join("logs"),
    };
    let (grants, ctx) = (f.grants.clone(), f.ctx.clone());
    let handle = std::thread::spawn(move || {
        handle_connection(server_side, &grants, &roots, &ctx).unwrap();
    });
    let request = GrantsListRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "grants_list".to_string(),
        session_token: None,
    };
    wire::write_frame(&mut client, &serde_json::to_vec(&request).unwrap()).unwrap();
    let response: GrantsListResponse =
        serde_json::from_slice(&wire::read_frame(&mut client).unwrap()).unwrap();
    handle.join().unwrap();
    let (_, rows) = done(response);
    assert_eq!(rows.len(), 3 + 1 + 2 + 1);
}

/// The listing over the real socket path, with a session store: an operator
/// token authorized for `grants.list` is served, a bogus token is refused.
#[test]
fn session_routed_grants_list_serves_the_bootstrap_operator_token() {
    let f = fixture();
    let (store, boot) = crate::bootstrap::bootstrap_operator("giv-installation", "root-operator");
    let mut ctx = f.ctx.clone();
    ctx.legacy_listener_mode = Some(crate::config::LegacyListenerMode::SessionRouted);
    ctx.session_store = Some(store);
    let roots = ServerRoots {
        run_root: f._dir.path().join("run"),
        cache_root: f._dir.path().join("cache"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
        log_root: f._dir.path().join("logs"),
    };
    let ask = |token: &str| {
        let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let (grants, ctx, roots) = (f.grants.clone(), ctx.clone(), roots.clone());
        let handle = std::thread::spawn(move || {
            handle_connection(server_side, &grants, &roots, &ctx).unwrap();
        });
        let request = GrantsListRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "grants_list".to_string(),
            session_token: Some(token.to_string()),
        };
        wire::write_frame(&mut client, &serde_json::to_vec(&request).unwrap()).unwrap();
        let response: GrantsListResponse =
            serde_json::from_slice(&wire::read_frame(&mut client).unwrap()).unwrap();
        handle.join().unwrap();
        response
    };
    let (_, rows) = done(ask(boot.bearer_token.as_str()));
    assert_eq!(rows.len(), 7);
    assert!(
        matches!(ask("not-a-token"), GrantsListResponse::Refused { .. }),
        "a bad token must be refused in session-routed mode"
    );
}

/// Every literal action name `server.rs` passes to `authenticate_and_authorize`
/// is held by the bootstrap operator, so a new route cannot ship with an action
/// the operator session lacks.
#[test]
fn every_action_the_server_authorizes_is_in_the_operator_vocabulary() {
    let source = include_str!("../server.rs");
    let marker = "authenticate_and_authorize(";
    let mut actions = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find(marker) {
        rest = &rest[at + marker.len()..];
        let call: String = rest.chars().take(120).collect();
        let quoted: Vec<&str> = call.split('"').collect();
        if quoted.len() >= 3 {
            actions.push(quoted[1].to_string());
        }
    }
    for expected in ["run.submit", "gate.perform", "grants.list"] {
        assert!(
            actions.iter().any(|a| a == expected),
            "scan lost {expected}: {actions:?}"
        );
    }
    let (store, boot) = crate::bootstrap::bootstrap_operator("giv-vocab", "root-operator");
    for action in &actions {
        store
            .authenticate_and_authorize(boot.bearer_token.as_str(), action, None)
            .unwrap_or_else(|e| panic!("operator lacks {action}: {e:?}"));
    }
}

/// `no-root-assumptions`: the daemon's own uid is the only admin peer. Root is
/// not special, so a root peer is refused unless the daemon itself is root.
#[test]
fn only_the_daemons_own_uid_is_an_admin_peer() {
    use crate::grants_inventory::is_admin_peer;
    assert!(is_admin_peer(me()));
    assert!(!is_admin_peer(me().wrapping_add(1)));
    if me() != 0 {
        assert!(
            !is_admin_peer(0),
            "root is not an admin peer of a non-root daemon"
        );
    }
}
