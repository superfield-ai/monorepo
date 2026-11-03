//! Tests for the native agent sandbox against a stateful provider double. Advisory: no real fastenv, vendor image,
//! claude login or model call ran (see `docs/architecture.md`, "The native agent sandbox", "Not observed").

use super::*;
use crate::native_ci::{
    test_keys, HostCapabilities, HostExit, HostObservation, HostPhase, NativeReceipt,
};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Mutex;

const DIGEST: &str = "sha256:00000000000000000000000000000000000000000000000000000000000000aa";

struct DefeatGuard;
impl DefeatGuard {
    fn set(d: Defeat) -> DefeatGuard {
        DEFEAT.with(|c| c.set(d));
        DefeatGuard
    }
}
impl Drop for DefeatGuard {
    fn drop(&mut self) {
        DEFEAT.with(|c| c.set(Defeat::None));
    }
}

fn claude_profile() -> AuthProfile {
    AuthProfile {
        vendor: "claude".into(),
        credential_paths: vec![".claude/.credentials.json".into()],
        api_key_env: vec!["ANTHROPIC_API_KEY".into(), "ANTHROPIC_AUTH_TOKEN".into()],
        egress_hosts: vec![
            "api.anthropic.com".into(),
            "console.anthropic.com".into(),
            "platform.claude.com".into(),
        ],
        expiry_json_path: Vec::new(),
        login_hint: String::new(),
        host_credential_files: Vec::new(),
        container_env: vec![("CLAUDE_CONFIG_DIR".into(), format!("{LOGIN_HOME}/.claude"))],
        source_note: String::new(),
    }
}

fn codex_profile() -> AuthProfile {
    AuthProfile {
        vendor: "codex".into(),
        api_key_env: vec!["OPENAI_API_KEY".into()],
        egress_hosts: vec!["api.openai.com".into()],
        ..claude_profile()
    }
}

fn switched() -> SandboxConfig {
    SandboxConfig {
        image: "agent:1".into(),
        agent_backend: AGENT_BACKEND_FASTENV.into(),
        egress_hosts: vec!["index.crates.io".into(), "static.crates.io".into()],
        ..SandboxConfig::default()
    }
}

fn no_env(_: &str) -> Option<String> {
    None
}

fn spec<'a>(
    config: &'a SandboxConfig,
    profile: Option<&'a AuthProfile>,
    worktree: &'a Path,
    host_env: &'a dyn Fn(&str) -> Option<String>,
) -> AgentJobSpec<'a> {
    AgentJobSpec {
        config,
        profile,
        vendor_argv: vec![
            "claude".into(),
            "-p".into(),
            "--output-format".into(),
            "json".into(),
        ],
        worktree,
        worktree_volume: "wt-a".into(),
        login_volume: "login-a".into(),
        head_sha: "abc123".into(),
        grant: NativeGrant {
            principal: "agent-user".into(),
            domain: "monorepo".into(),
        },
        controller_epoch: NonZeroU64::new(1).unwrap(),
        image_repository: "registry.example/agent".into(),
        image_digest: DIGEST.into(),
        uid: 1003,
        gid: 1003,
        wall_clock_secs: 30,
        credential: CredentialDelivery::PrivateLoginCopy,
        host_env,
    }
}

fn worktree_a() -> PathBuf {
    PathBuf::from("/srv/worktrees/a")
}

pub(crate) fn good_request() -> NativeAgentRequest {
    let c = switched();
    let p = claude_profile();
    let wt = worktree_a();
    build_request(&spec(&c, Some(&p), &wt, &no_env)).expect("the claude login request builds")
}

/// The volumes the operator approved for worktree `a` only.
pub(crate) fn approval() -> NativeApproval {
    NativeApproval {
        mounts: vec![
            NativeMount {
                volume: "wt-a".into(),
                path: STABLE_WORKDIR.into(),
                read_only: false,
            },
            NativeMount {
                volume: "login-a".into(),
                path: LOGIN_HOME.into(),
                read_only: false,
            },
        ],
        endpoints: vec![VENDOR_ENDPOINT.into()],
        provider_key: Some(test_keys::provider_key()),
    }
}

struct Fake {
    s: Mutex<St>,
}

struct St {
    endpoint: EndpointDecl,
    starts: u32,
    started_env: Vec<(String, String)>,
    started_egress: Vec<String>,
    script: Vec<HostObservation>,
    cursor: usize,
    stopped: bool,
    stops: Vec<String>,
    removed: Vec<String>,
    /// Pids that survive removal.
    survivors: Vec<u32>,
    /// Pids alive until a removal.
    children: Vec<u32>,
    inventory_error: bool,
    stdout: Option<Vec<u8>>,
    request: NativeCiRequest,
}

fn obs(phase: HostPhase, exit: Option<HostExit>) -> HostObservation {
    HostObservation {
        phase,
        incarnation: Some("inc-1".into()),
        exit,
    }
}

impl Fake {
    fn new(script: Vec<HostObservation>) -> Fake {
        Fake {
            s: Mutex::new(St {
                endpoint: EndpointDecl {
                    class: VENDOR_ENDPOINT_CLASS.into(),
                    hosts: VENDOR_CONNECT_HOSTS.iter().map(|h| h.to_string()).collect(),
                },
                starts: 0,
                started_env: Vec::new(),
                started_egress: Vec::new(),
                script,
                cursor: 0,
                stopped: false,
                stops: Vec::new(),
                removed: Vec::new(),
                survivors: Vec::new(),
                children: vec![41, 42],
                inventory_error: false,
                stdout: Some(br#"{"result":"done"}"#.to_vec()),
                request: good_request().job,
            }),
        }
    }
    fn exits(code: i32) -> Fake {
        Fake::new(vec![
            obs(HostPhase::Running, None),
            obs(HostPhase::Exited, Some(HostExit::Code(code))),
        ])
    }
    fn running() -> Fake {
        Fake::new(vec![obs(HostPhase::Running, None)])
    }
    fn with(self, f: impl FnOnce(&mut St)) -> Fake {
        f(&mut self.s.lock().unwrap());
        self
    }
    fn st<R>(&self, f: impl FnOnce(&St) -> R) -> R {
        f(&self.s.lock().unwrap())
    }
}

impl NativeCiHost for Fake {
    fn capabilities(&self) -> Result<HostCapabilities, HostError> {
        Ok(HostCapabilities {
            profiles: vec![NATIVE_AGENT_PROFILE.into()],
            endpoints: vec![VENDOR_ENDPOINT.into(), "open-internet".into()],
            mounts: true,
            storage_limit: true,
            user_mapping: true,
            nested: Default::default(),
        })
    }
    fn start(&self, _id: &str, r: &NativeCiRequest) -> Result<String, HostError> {
        let mut s = self.s.lock().unwrap();
        s.starts += 1;
        s.started_env = r.env.clone();
        s.started_egress = r.egress.clone();
        s.request = r.clone();
        Ok("inc-1".into())
    }
    fn observe(&self, _id: &str) -> Result<HostObservation, HostError> {
        let mut s = self.s.lock().unwrap();
        if s.stopped {
            return Ok(obs(HostPhase::Removed, None));
        }
        let at = s.cursor.min(s.script.len() - 1);
        s.cursor += 1;
        Ok(s.script[at].clone())
    }
    fn receipt(&self, incarnation: &str) -> Result<Option<Vec<u8>>, HostError> {
        let s = self.s.lock().unwrap();
        let code = match s.script.last().and_then(|o| o.exit) {
            Some(HostExit::Code(c)) => c,
            _ => 0,
        };
        let r = &s.request;
        let rc = NativeReceipt::seal(
            &r.sha,
            incarnation,
            &r.profile,
            &r.image_digest,
            r.controller_epoch.get(),
            code,
        );
        Ok(Some(
            rc.signed_by(test_keys::KEY_ID, test_keys::provider_pair())
                .to_bytes(),
        ))
    }
    fn stop(&self, _id: &str, incarnation: &str, _grace: u64) -> Result<(), HostError> {
        let mut s = self.s.lock().unwrap();
        s.stops.push(incarnation.into());
        s.stopped = true;
        Ok(())
    }
}

impl NativeAgentHost for Fake {
    fn endpoint(&self, name: &str) -> Result<EndpointDecl, HostError> {
        if name != VENDOR_ENDPOINT {
            return Err(HostError::Unsupported {
                field: "endpoint".into(),
                reason: name.into(),
            });
        }
        Ok(self.s.lock().unwrap().endpoint.clone())
    }
    fn output(&self, _id: &str) -> Result<Option<Vec<u8>>, HostError> {
        Ok(self.s.lock().unwrap().stdout.clone())
    }
    fn remove(&self, id: &str) -> Result<(), HostError> {
        let mut s = self.s.lock().unwrap();
        s.removed.push(id.into());
        s.children = s.survivors.clone();
        Ok(())
    }
    fn descendants(&self, _id: &str) -> Result<Vec<u32>, HostError> {
        let s = self.s.lock().unwrap();
        if s.inventory_error {
            return Err(HostError::Unavailable("inventory is gone".into()));
        }
        Ok(s.children.clone())
    }
}

fn run_with(host: &Fake, req: &NativeAgentRequest, cancel_at: Option<u32>) -> NativeAgentOutcome {
    run_approved(host, req, &approval(), cancel_at)
}

fn run_approved(
    host: &Fake,
    req: &NativeAgentRequest,
    approval: &NativeApproval,
    cancel_at: Option<u32>,
) -> NativeAgentOutcome {
    let clock = Cell::new(100u64);
    let polls = Cell::new(0u32);
    let now = || clock.get();
    let pause = || clock.set(clock.get() + 1);
    let cancelled = || {
        polls.set(polls.get() + 1);
        cancel_at.is_some_and(|n| polls.get() >= n)
    };
    run_native_agent_turn(
        host,
        req,
        approval,
        &RunEnv {
            now_secs: &now,
            pause: &pause,
            cancelled: &cancelled,
        },
    )
}

fn refused_name(out: &NativeAgentOutcome) -> &'static str {
    match out {
        NativeAgentOutcome::Refused(r) => r.name,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// ---- the switch -----------------------------------------------------------------------------------------------

#[test]
fn docker_is_the_agent_sandbox_default_and_the_switch_is_explicit() {
    let mut c = SandboxConfig::default();
    assert_eq!(selected_agent_backend(&c), Ok(AgentBackend::Docker));
    assert_eq!(
        agent_route(&c, || panic!("Docker never asks native")),
        Ok(AgentBackend::Docker)
    );
    c.agent_backend = AGENT_BACKEND_DOCKER.into();
    assert_eq!(selected_agent_backend(&c), Ok(AgentBackend::Docker));
    c.agent_backend = AGENT_BACKEND_FASTENV.into();
    assert_eq!(selected_agent_backend(&c), Ok(AgentBackend::Fastenv));
    c.agent_backend = "podman".into();
    assert_eq!(
        selected_agent_backend(&c).unwrap_err().name,
        "agent-backend-unknown"
    );
    // The stored config of a project that never set the switch keeps no key, so nothing defaults it to fastenv.
    let stored = serde_json::to_value(SandboxConfig::default()).unwrap();
    assert!(stored.get("agent_backend").is_none(), "{stored}");
    let old: SandboxConfig = serde_json::from_str(r#"{"image":"a","docker_args":[]}"#).unwrap();
    assert_eq!(selected_agent_backend(&old), Ok(AgentBackend::Docker));
}

#[test]
fn a_selected_native_sandbox_is_refused_by_name_and_never_routed_to_docker() {
    let c = switched();
    let not_ready =
        agent_route(&c, || Err("missing piece: installed launcher".into())).unwrap_err();
    assert_eq!(not_ready.name, "native-agent-not-ready");
    assert!(
        not_ready.detail.contains("installed launcher"),
        "{not_ready}"
    );
    assert!(
        not_ready.to_string().contains("no fallback to Docker"),
        "{not_ready}"
    );
    // A ready provider has a host over the wire now. It routes to fastenv, never to Docker, and the caller must
    // run the turn or refuse it by name.
    assert_eq!(agent_route(&c, || Ok(())), Ok(AgentBackend::Fastenv));
    let unrun = turn_not_wired();
    assert_eq!(unrun.name, "native-agent-turn-not-wired");
    assert!(
        unrun.to_string().contains("no fallback to Docker"),
        "{unrun}"
    );
}

/// Defeat run: a selected native sandbox that refuses falls back to Docker. The route test above must see Docker
/// come back for a fastenv config, which is the silent fallback it exists to refuse.
#[test]
fn defeat_run_falling_back_to_docker_when_native_refuses_is_caught() {
    let c = switched();
    let g = DefeatGuard::set(Defeat::FallBackToDocker);
    assert_eq!(
        agent_route(&c, || Err("missing piece".into())),
        Ok(AgentBackend::Docker),
        "the defeat must produce the silent fallback the route test catches"
    );
    drop(g);
    assert!(agent_route(&c, || Err("missing piece".into())).is_err());
}

// ---- the request ----------------------------------------------------------------------------------------------

#[test]
fn the_claude_login_request_is_bounded_to_the_vendor_endpoint_and_its_own_worktree() {
    let r = good_request();
    assert_eq!(r.job.profile, NATIVE_AGENT_PROFILE);
    assert_eq!(r.job.egress, vec![VENDOR_ENDPOINT.to_string()]);
    assert_eq!(
        r.hosts,
        [
            "api.anthropic.com",
            "console.anthropic.com",
            "platform.claude.com",
            "index.crates.io",
            "static.crates.io"
        ]
    );
    let paths: Vec<_> = r
        .job
        .mounts
        .iter()
        .map(|m| (m.volume.as_str(), m.path.as_str()))
        .collect();
    assert_eq!(paths, [("wt-a", STABLE_WORKDIR), ("login-a", LOGIN_HOME)]);
    let env = |k: &str| {
        r.job
            .env
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(env("HTTPS_PROXY").as_deref(), Some("http://127.0.0.1:3128"));
    assert_eq!(env("HOME").as_deref(), Some(LOGIN_HOME));
    assert!(env("ANTHROPIC_API_KEY").is_none());
    assert_eq!((r.job.uid, r.job.gid), (1003, 1003));
    assert!(!r.job.nested_containers);
    assert_eq!(r.credential, CredentialDelivery::PrivateLoginCopy);
    assert!(r.credential.exposure().contains("not advertised"));
}

#[test]
fn every_settled_host_is_the_docker_sandbox_list_and_an_unsettled_vendor_is_refused() {
    assert_eq!(VENDOR_CONNECT_HOSTS.len(), 9);
    for h in claude_profile().egress_hosts {
        assert!(VENDOR_CONNECT_HOSTS.contains(&h.as_str()), "{h}");
    }
    let c = switched();
    let p = codex_profile();
    let wt = worktree_a();
    let e = build_request(&spec(&c, Some(&p), &wt, &no_env)).unwrap_err();
    assert_eq!(e.name, "connect-host-not-settled");
    assert!(e.detail.contains("api.openai.com"), "{e}");
    let mut wide = switched();
    wide.egress_hosts.push("example.com".into());
    let p = claude_profile();
    assert_eq!(
        build_request(&spec(&wide, Some(&p), &wt, &no_env))
            .unwrap_err()
            .name,
        "connect-host-not-settled"
    );
}

#[test]
fn docker_only_settings_a_broader_network_and_host_mounts_are_refused_by_name() {
    let p = claude_profile();
    let wt = worktree_a();
    let cases: Vec<(SandboxConfig, &str)> = vec![
        (
            SandboxConfig {
                docker_args: vec!["--privileged".into()],
                ..switched()
            },
            "docker-only-setting",
        ),
        (
            SandboxConfig {
                network: "bridge".into(),
                ..switched()
            },
            "broader-network",
        ),
        (
            SandboxConfig {
                nested_containers: true,
                ..switched()
            },
            "docker-only-setting",
        ),
        (
            SandboxConfig {
                cargo_registry: "/home/u/.cargo/registry".into(),
                ..switched()
            },
            "host-mount-not-approved",
        ),
        (
            SandboxConfig {
                agent_backend: String::new(),
                ..switched()
            },
            "agent-backend-not-selected",
        ),
    ];
    for (c, name) in cases {
        assert_eq!(
            build_request(&spec(&c, Some(&p), &wt, &no_env))
                .unwrap_err()
                .name,
            name,
            "{c:?}"
        );
    }
    let c = switched();
    assert_eq!(
        build_request(&spec(&c, None, &wt, &no_env))
            .unwrap_err()
            .name,
        "vendor-has-no-login-profile"
    );
    let rel = PathBuf::from("/srv/worktrees/a/../b");
    assert_eq!(
        build_request(&spec(&c, Some(&p), &rel, &no_env))
            .unwrap_err()
            .name,
        "worktree-not-isolated"
    );
}

#[test]
fn a_raw_key_client_and_the_unproven_monitored_proxy_are_refused_by_name() {
    let c = switched();
    let p = claude_profile();
    let wt = worktree_a();
    let keyed = |n: &str| (n == "ANTHROPIC_API_KEY").then(|| "sk-ant-secret".to_string());
    let e = build_request(&spec(&c, Some(&p), &wt, &keyed)).unwrap_err();
    assert_eq!(e.name, "raw-key-client");
    assert!(!e.to_string().contains("sk-ant-secret"), "{e}");
    let forwarded = SandboxConfig {
        env: vec!["GITHUB_TOKEN".into()],
        ..switched()
    };
    assert_eq!(
        build_request(&spec(&forwarded, Some(&p), &wt, &no_env))
            .unwrap_err()
            .name,
        "raw-key-client"
    );
    let mut s = spec(&c, Some(&p), &wt, &no_env);
    s.credential = CredentialDelivery::MonitoredProxy;
    assert_eq!(
        build_request(&s).unwrap_err().name,
        "monitored-proxy-not-proven"
    );
    // Hand-built requests meet the same acceptance right before the job starts.
    let mut r = good_request();
    r.job.env.push(("ANTHROPIC_AUTH_TOKEN".into(), "t".into()));
    let host = Fake::exits(0);
    assert_eq!(refused_name(&run_with(&host, &r, None)), "raw-key-client");
    assert_eq!(host.st(|s| s.starts), 0);
}

/// Defeat run: fall back to raw credentials when native refuses. With the defeat on, the key the host holds
/// reaches the provider's job environment, which the raw-key refusal above exists to stop.
#[test]
fn defeat_run_falling_back_to_a_raw_credential_is_caught() {
    let c = switched();
    let p = claude_profile();
    let wt = worktree_a();
    let keyed = |n: &str| (n == "ANTHROPIC_API_KEY").then(|| "sk-ant-canary".to_string());
    assert!(build_request(&spec(&c, Some(&p), &wt, &keyed)).is_err());
    let g = DefeatGuard::set(Defeat::RawCredentialFallback);
    let r = build_request(&spec(&c, Some(&p), &wt, &keyed)).expect("the defeat serves the raw key");
    let host = Fake::exits(0);
    let _ = run_with(&host, &r, None);
    assert!(
        host.st(|s| s
            .started_env
            .iter()
            .any(|(k, v)| k == "ANTHROPIC_API_KEY" && v == "sk-ant-canary")),
        "the defeat must deliver the canary key the refusal catches"
    );
    drop(g);
    assert_eq!(
        build_request(&spec(&c, Some(&p), &wt, &keyed))
            .unwrap_err()
            .name,
        "raw-key-client"
    );
}

// ---- isolation and endpoints at the provider ------------------------------------------------------------------

#[test]
fn another_worktrees_volume_and_an_extra_mount_are_refused_before_anything_starts() {
    let host = Fake::exits(0);
    let mut other = good_request();
    other.job.mounts[0].volume = "wt-b".into();
    let out = run_with(&host, &other, None);
    assert_eq!(refused_name(&out), "native-admission");
    let mut extra = good_request();
    extra.job.mounts.push(NativeMount {
        volume: "host-home".into(),
        path: "/host".into(),
        read_only: true,
    });
    assert_eq!(
        refused_name(&run_with(&host, &extra, None)),
        "worktree-not-isolated"
    );
    let mut root = good_request();
    root.job.uid = 0;
    assert_eq!(
        refused_name(&run_with(&host, &root, None)),
        "native-admission"
    );
    assert_eq!(host.st(|s| s.starts), 0);
}

#[test]
fn a_provider_endpoint_wider_than_settled_or_of_another_class_is_refused() {
    let wide = Fake::exits(0).with(|s| s.endpoint.hosts.push("example.com".into()));
    assert_eq!(
        refused_name(&run_with(&wide, &good_request(), None)),
        "endpoint-wider-than-settled"
    );
    let class = Fake::exits(0).with(|s| s.endpoint.class = "relay".into());
    assert_eq!(
        refused_name(&run_with(&class, &good_request(), None)),
        "endpoint-class-not-vendor-connect"
    );
    let narrow = Fake::exits(0).with(|s| s.endpoint.hosts = vec!["api.anthropic.com".into()]);
    assert_eq!(
        refused_name(&run_with(&narrow, &good_request(), None)),
        "endpoint-missing-host"
    );
    let mut open = good_request();
    open.job.egress.push("open-internet".into());
    let host = Fake::exits(0);
    assert_eq!(
        refused_name(&run_with(&host, &open, None)),
        "broader-network"
    );
    for h in [&wide, &class, &narrow, &host] {
        assert_eq!(h.st(|s| s.starts), 0);
    }
}

/// Defeat run: broader networking. Even where the operator approved an open endpoint and the provider offers it,
/// the agent acceptance refuses it. With the endpoint checks skipped, the job starts with that egress on a provider
/// whose vendor endpoint declares an unsettled host.
#[test]
fn defeat_run_broader_networking_is_caught() {
    let mut open = good_request();
    open.job.egress.push("open-internet".into());
    let mut wide_approval = approval();
    wide_approval.endpoints.push("open-internet".into());
    let wide = || Fake::exits(0).with(|s| s.endpoint.hosts.push("example.com".into()));
    let host = wide();
    assert_eq!(
        refused_name(&run_approved(&host, &open, &wide_approval, None)),
        "broader-network"
    );
    let g = DefeatGuard::set(Defeat::BroaderNetwork);
    let host = wide();
    let _ = run_approved(&host, &open, &wide_approval, None);
    assert!(
        host.st(|s| s.started_egress.contains(&"open-internet".to_string())),
        "the defeat must start the job with the open endpoint the acceptance refuses"
    );
    drop(g);
    let host = wide();
    assert!(matches!(
        run_approved(&host, &open, &wide_approval, None),
        NativeAgentOutcome::Refused(_)
    ));
    assert_eq!(host.st(|s| s.starts), 0);
}

// ---- the turn, cancellation and cleanup -----------------------------------------------------------------------

#[test]
fn a_bound_exit_with_output_and_an_empty_subtree_is_a_reply() {
    let host = Fake::exits(0);
    let out = run_with(&host, &good_request(), None);
    assert_eq!(out.reply(), Some(&br#"{"result":"done"}"#[..]), "{out:?}");
    let NativeAgentOutcome::Finished { job, cleanup, .. } = &out else {
        panic!("{out:?}")
    };
    assert!(job.is_green());
    assert_eq!(*cleanup, Cleanup::Clean);
    assert_eq!(host.st(|s| s.removed.len()), 1);
    assert_eq!(host.st(|s| s.starts), 1);
}

#[test]
fn cancellation_stops_the_exact_incarnation_and_removes_its_children() {
    let host = Fake::running();
    let out = run_with(&host, &good_request(), Some(2));
    let NativeAgentOutcome::Finished {
        job,
        cleanup,
        stdout,
    } = &out
    else {
        panic!("{out:?}")
    };
    assert!(
        matches!(
            job,
            NativeCiOutcome::Cancelled {
                started: true,
                stopped: true
            }
        ),
        "{job:?}"
    );
    assert_eq!(*cleanup, Cleanup::Clean);
    assert!(stdout.is_none());
    assert!(out.reply().is_none());
    assert_eq!(host.st(|s| s.stops.clone()), ["inc-1"]);
    assert_eq!(host.st(|s| s.removed.len()), 1);
    // Cancelled before start: nothing exists and nothing is started.
    let early = Fake::running();
    let out = run_with(&early, &good_request(), Some(1));
    assert!(
        matches!(
            &out,
            NativeAgentOutcome::Finished {
                cleanup: Cleanup::NotStarted,
                ..
            }
        ),
        "{out:?}"
    );
    assert_eq!(early.st(|s| s.starts), 0);
}

#[test]
fn the_deadline_stops_the_job_and_its_children_are_removed() {
    let host = Fake::running();
    let mut r = good_request();
    r.job.wall_clock_secs = 3;
    let out = run_with(&host, &r, None);
    let NativeAgentOutcome::Finished { job, cleanup, .. } = &out else {
        panic!("{out:?}")
    };
    assert!(
        matches!(job, NativeCiOutcome::DeadlineExceeded { stopped: true }),
        "{job:?}"
    );
    assert_eq!(*cleanup, Cleanup::Clean);
    assert!(out.reply().is_none());
}

#[test]
fn a_surviving_child_or_an_unreadable_inventory_is_never_a_reply() {
    let host = Fake::exits(0).with(|s| s.survivors = vec![42]);
    let out = run_with(&host, &good_request(), None);
    assert!(
        matches!(&out, NativeAgentOutcome::Finished { cleanup: Cleanup::Survivors(p), .. } if p == &[42]),
        "{out:?}"
    );
    assert!(out.reply().is_none());
    let blind = Fake::exits(0).with(|s| s.inventory_error = true);
    let out = run_with(&blind, &good_request(), None);
    assert!(
        matches!(
            &out,
            NativeAgentOutcome::Finished {
                cleanup: Cleanup::Unconfirmed(_),
                ..
            }
        ),
        "{out:?}"
    );
    assert!(out.reply().is_none());
}

/// Defeat run: skip the descendant inventory. A surviving child then reads as clean and the turn is a reply,
/// which the cleanup test above exists to refuse.
#[test]
fn defeat_run_skipping_the_child_inventory_is_caught() {
    let survivor = || Fake::exits(0).with(|s| s.survivors = vec![42]);
    assert!(run_with(&survivor(), &good_request(), None)
        .reply()
        .is_none());
    let g = DefeatGuard::set(Defeat::SkipChildInventory);
    assert!(
        run_with(&survivor(), &good_request(), None)
            .reply()
            .is_some(),
        "the defeat must turn a surviving child into a reply"
    );
    drop(g);
    assert!(run_with(&survivor(), &good_request(), None)
        .reply()
        .is_none());
}

#[test]
fn a_restarted_controller_resends_the_same_job_id() {
    let a = good_request();
    let b = good_request();
    assert_eq!(a.job.job_id(), b.job.job_id());
}
