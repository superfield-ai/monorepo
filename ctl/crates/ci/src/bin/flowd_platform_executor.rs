//! The flowd adapter behind Platform's HTTP executor contract (`forge_ci::platform_executor`).
//!
//! Usage: `flowd_platform_executor --listen 127.0.0.1:<port> --state-dir <dir> [--per-project-sessions]`
//!
//! It reaches flowd the way `forgectl run-ci` does: the `flowd.*` keys of the node's config name the v2
//! endpoint, the trust anchor, and the session credential. Point Platform's `PLATFORM_EXECUTOR_URL` at the
//! listener. The listener must be loopback.
//!
//! `--per-project-sessions` makes that credential a parent that only delegates. It needs `may_delegate`, the action
//! `session.delegate`, and the three actions of `forge_ci::platform_executor::CHILD_ACTIONS`. Every call for a
//! project then goes through a child session that flowd bound to that project, so a request for one project can
//! reach no other. The children live in memory: after a restart a resumed operation gets a new child of its own
//! project. Forge prototype plan, owner decision 21 (23 December 2026). Compile only, untested.

use std::sync::Arc;

use forge_ci::platform_executor::{parse_listen, serve, Adapter};
use forge_flowd_client::GrpcFlowdClient;

/// The longest one call to flowd may take. It only has to be longer than any attempt flowd admits.
const STEP_CALL_CEILING: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

fn main() {
    if let Err(e) = run() {
        eprintln!("flowd_platform_executor: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut listen = None;
    let mut state_dir = None;
    let mut per_project = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--listen" => listen = args.next(),
            "--state-dir" => state_dir = args.next().map(std::path::PathBuf::from),
            "--per-project-sessions" => per_project = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let addr = parse_listen(&listen.ok_or("--listen <loopback addr:port> is required")?)?;
    let state_dir = state_dir.ok_or("--state-dir <dir> is required")?;
    let config =
        forge_core::config::resolve_from_process(&forge_core::config::Overrides::default())?;
    if !forge_ci::v2_attempt::v2_listener_configured(&config) {
        return Err("the node config names no flowd v2 endpoint (flowd.endpoint)".into());
    }
    let mut client_config = forge_ci::v2_attempt::client_config(&config);
    // A step is one long call, and flowd bounds it by the attempt's deadline. The client's default ceiling of 30
    // seconds would report every longer step as `step_lost` while flowd still runs it. Seen on the forge demo on
    // 23 December 2026. Control calls keep their own tighter deadline per call. Ran once there, no test.
    client_config.request_timeout = STEP_CALL_CEILING;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    rt.block_on(async move {
        // Plan: forge prototype plan, owner decision 21 (23 December 2026): one flowd session per project.
        // Intent: with the flag the configured session is never used for a project call.
        // Approach: the adapter gets the configuration, with the step ceiling above, and connects per project when
        //           a project is first asked for. So it starts while flowd is down, unlike the one-client adapter.
        // Status: implemented, compile only, untested.
        let adapter = if per_project {
            if client_config.bearer_token.is_none() {
                return Err(
                    "--per-project-sessions needs the parent session's credential in the node config".into(),
                );
            }
            eprintln!(
                "flowd_platform_executor: one flowd session per project, each a child of the configured session"
            );
            Adapter::per_project(client_config, Some(state_dir))
        } else {
            let client = GrpcFlowdClient::connect(&client_config)
                .await
                .map_err(|e| {
                    format!(
                        "flowd v2 listener {} is unreachable: {e}",
                        client_config.endpoint.address
                    )
                })?;
            Adapter::new(Arc::new(client), Some(state_dir))
        };
        let resumed = adapter.resume()?;
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("bind {addr}: {e}"))?;
        // The bound address: with `--listen 127.0.0.1:0` the caller learns the port here.
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        eprintln!("flowd_platform_executor: listening on {addr}, resumed {resumed} operation(s)");
        serve(adapter, listener).await;
        Ok(())
    })
}
