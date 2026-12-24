//! `control_plane:` — flowd's control-plane budgets (`control-plane-budgets`,
//! the control-plane counterpart of `crate::profile_limits`).
//!
//! The struct itself ([`ControlPlaneBudgets`]) is defined once in
//! `flowd-authority` (`flowd_authority::budgets`) and re-exported here, so
//! the same twelve keys reach every layer that enforces one of them:
//!
//! | key | enforced in |
//! |---|---|
//! | `control_rpc_deadline_secs` | `FlowdService::with_control_deadline` (server), `GrpcFlowdClient::within_control_deadline` + `grpc-timeout` (client) |
//! | `connect_timeout_secs` | `flowd_client::connect_channel` (`Endpoint::connect_timeout`) |
//! | `tls_handshake_timeout_secs` | `flowd_client::connect_channel` (timeout around `Endpoint::connect`) |
//! | `max_request_body_bytes` | `FlowdService::check_request_budgets` (named) + `create_server`'s decoder backstop |
//! | `max_metadata_bytes` | `FlowdService::check_request_budgets` |
//! | `max_output_event_bytes` | `DurableStore::append_event` |
//! | `max_watchers_per_session` | `FlowdService::register_watcher` (`WatchOperation`) |
//! | `max_delegation_depth` | `DurableStore::create_child_session` |
//! | `result_retention_secs` | `DurableStore::sweep_expired_results`, driven by [`spawn_retention_sweeper`] |
//! | `max_credential_overlap_secs` | `DurableStore::rotate_credential` |
//! | `watch_authz_recheck_millis` | the `WatchOperation` stream task's ticker |
//! | `max_concurrent_control` | `FlowdService::control_permit` (its own semaphore, never a build slot) |
//!
//! Per-attempt retained output is the execution profile's
//! `output_retained_bytes` (`crate::profile_limits::ExecutionProfile`), on
//! purpose not repeated here.
//!
//! Measurement lives at the bottom of this file: an `#[ignore]`d test that
//! measures warm control p95 and cancellation-ack p95 over a plaintext
//! loopback gRPC server and writes a markdown table. Its first run on this
//! host is recorded in `docs/technical/control-plane-budgets.md` as a
//! measured target, not a guarantee.

pub use forge_flowd_proto_grpc::budgets::{check, key_name, LimitExceeded};
pub use forge_flowd_proto_grpc::ControlPlaneBudgets;
use forge_flowd_proto_grpc::DurableStore;
use std::sync::Arc;
use std::time::Duration;

/// How often the retention sweeper runs: one hundredth of the retention
/// window, clamped to `[1 s, 1 h]`. Seven days hits the hourly ceiling;
/// a test retention of a few seconds sweeps every second.
pub fn sweep_interval(budgets: &ControlPlaneBudgets) -> Duration {
    Duration::from_secs((budgets.result_retention_secs / 100).clamp(1, 3600))
}

/// Unix seconds now — the real clock the sweeper thread feeds
/// `sweep_expired_results`; tests pass their own.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `control_plane.result_retention_secs`: a background thread that drops
/// completed results once their window closes. One line per non-empty
/// sweep; errors are logged and the next tick tries again (a failed sweep
/// must never take the daemon down — the records stay refusable-by-expiry
/// at admission and lookup regardless).
pub fn spawn_retention_sweeper(
    durable: Arc<DurableStore>,
    budgets: &ControlPlaneBudgets,
) -> std::thread::JoinHandle<()> {
    let interval = sweep_interval(budgets);
    std::thread::Builder::new()
        .name("flowd-retention-sweep".to_string())
        .spawn(move || loop {
            std::thread::sleep(interval);
            match durable.sweep_expired_results(unix_now()) {
                Ok(report) if !report.removed.is_empty() => eprintln!(
                    "flowd: retention sweep removed {} completed result(s) past {}",
                    report.removed.len(),
                    key_name("result_retention_secs")
                ),
                Ok(_) => {}
                Err(e) => eprintln!("flowd: retention sweep failed, will retry: {e}"),
            }
        })
        .expect("spawn retention sweeper")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_interval_is_a_hundredth_of_retention_clamped() {
        let seven_days = ControlPlaneBudgets::default();
        assert_eq!(sweep_interval(&seven_days), Duration::from_secs(3600));
        let short = ControlPlaneBudgets {
            result_retention_secs: 5,
            ..Default::default()
        };
        assert_eq!(sweep_interval(&short), Duration::from_secs(1));
        let long = ControlPlaneBudgets {
            result_retention_secs: 365 * 86_400 * 10,
            ..Default::default()
        };
        assert_eq!(sweep_interval(&long), Duration::from_secs(3600));
    }

    /// The sweeper thread actually removes an expired result on its own
    /// clock: retention 1 s, sweep interval 1 s.
    #[test]
    fn retention_sweeper_thread_removes_a_completed_result() {
        use forge_flowd_proto_grpc::DurableConfig;
        use forge_flowd_protocol::OperationStatus;
        let budgets = ControlPlaneBudgets {
            result_retention_secs: 1,
            ..Default::default()
        };
        let store = Arc::new(
            DurableStore::new_in_memory(
                "sweep-thread",
                DurableConfig::with_control_plane(budgets.clone()),
            )
            .unwrap(),
        );
        store
            .register_simple_session("tok", "s-1", vec!["operation.read".to_string()], u64::MAX)
            .unwrap();
        let (op, _, _) = store
            .admit_operation("tok", "operation.read", None, "k", "d", "read", "{}", false)
            .unwrap();
        store
            .transition_operation_status(&op, OperationStatus::Running)
            .unwrap();
        store
            .transition_operation_status(&op, OperationStatus::Succeeded)
            .unwrap();
        let _sweeper = spawn_retention_sweeper(Arc::clone(&store), &budgets);
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while std::time::Instant::now() < deadline {
            if store.get_operation(&op).unwrap().is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("sweeper did not remove the completed result within 6 s");
    }
}

/// Measurement, not a guarantee. Run with:
///
/// ```text
/// CONTROL_PLANE_BENCH_OUT=/tmp/bench.md cargo test -p forge-flowd control_plane::bench -- --ignored --nocapture
/// ```
///
/// Serves `FlowdService` over plaintext HTTP/2 on loopback (no TLS, so the
/// number is the service + carrier floor, not the installed daemon), then
/// times `GetServerInfo` warm and `CancelExecution` with every build slot
/// held (`MAX_CONCURRENT_BUILDS` permits acquired) to stand in for
/// "saturated builds". Writes a markdown table naming the hardware.
#[cfg(test)]
mod bench {
    use super::*;
    use forge_flowd_proto_grpc::pb;
    use forge_flowd_proto_grpc::{FlowdService, ServerSession};
    use forge_flowd_protocol::{
        AttemptRecord, AttemptStatus, BeginExecutionIntent, BeginExecutionOutcome,
        CandidateBinding, CandidateRequest, ExecutionBackend, ExecutionManifest, OperationId,
        ProtocolError, StepSubmissionOutcome, SubmitStepIntent,
    };
    use std::time::Instant;

    const SESSION: &str = "bench-session";
    const TOKEN: &str = "bench-token";

    /// Answers `get_attempt`/`cancel_attempt` instantly so the measurement
    /// is the control path, not an executor.
    struct AckBackend;

    impl ExecutionBackend for AckBackend {
        fn begin(
            &self,
            _intent: &BeginExecutionIntent,
            _execution_id: OperationId,
            _preparation_operation_id: OperationId,
        ) -> Result<BeginExecutionOutcome, ProtocolError> {
            Err(ProtocolError::Unavailable("bench backend".to_string()))
        }
        fn submit_step(
            &self,
            _intent: &SubmitStepIntent,
        ) -> Result<StepSubmissionOutcome, ProtocolError> {
            Err(ProtocolError::Unavailable("bench backend".to_string()))
        }
        fn get_attempt(&self, execution_id: OperationId) -> Result<AttemptRecord, ProtocolError> {
            Ok(AttemptRecord {
                execution_id,
                preparation_operation_id: OperationId::new(),
                session_id: SESSION.to_string(),
                project_id: "ctl".to_string(),
                status: AttemptStatus::RunningStep,
                intent_digest: String::new(),
                manifest: ExecutionManifest::default(),
                manifest_digest: String::new(),
                workspace: String::new(),
                slot: 1,
                steps: Vec::new(),
                created_at: 0,
                updated_at: 0,
                started_at: None,
                finished_at: None,
                failure_reason: None,
                lease_until: None,
                absolute_deadline: None,
                active_watchdog_id: None,
                output_bytes: 0,
                degraded: false,
                receipt: None,
                profile: Default::default(),
                execution_profile: String::new(),
                stop_cause: None,
                lifecycle: None,
                lifecycle_history: Vec::new(),
                runtime_name: None,
                step_runs: Vec::new(),
                selection: None,
            })
        }
        fn cancel_attempt(
            &self,
            _execution_id: OperationId,
        ) -> Result<AttemptStatus, ProtocolError> {
            Ok(AttemptStatus::Cancelled)
        }
        fn verify_candidate(
            &self,
            _request: &CandidateRequest,
        ) -> Result<CandidateBinding, ProtocolError> {
            Err(ProtocolError::Unavailable("bench backend".to_string()))
        }
    }

    fn percentile(sorted: &[Duration], p: usize) -> Duration {
        let idx = (sorted.len() * p / 100).min(sorted.len().saturating_sub(1));
        sorted[idx]
    }

    fn ms(d: Duration) -> String {
        format!("{:.3}", d.as_secs_f64() * 1000.0)
    }

    fn host_line() -> String {
        let model = std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split(':').nth(1))
                    .map(|m| m.trim().to_string())
            })
            .unwrap_or_else(|| "unknown cpu".to_string());
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0);
        let kernel = std::process::Command::new("uname")
            .arg("-r")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "unknown kernel".to_string());
        format!("{model}, {threads} hardware threads, Linux {kernel}")
    }

    fn authed<T>(message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
        request
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "measurement, run on demand: cargo test -p forge-flowd control_plane::bench -- --ignored --nocapture"]
    async fn measure_control_plane_p95() {
        let svc = FlowdService::new("bench")
            .with_execution_backend(Arc::new(AckBackend))
            .with_session(
                TOKEN,
                ServerSession {
                    session_id: SESSION.to_string(),
                    actions: vec!["server.info".to_string(), "operation.cancel".to_string()],
                    nbf: 0,
                    exp: u64::MAX,
                },
            );
        let build_semaphore = Arc::clone(svc.build_semaphore());

        // A free loopback port: bind, read, release, serve. The tiny race is
        // acceptable for a measurement harness.
        let addr = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap()
        };
        let server = svc.clone().create_server();
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(server)
                .serve(addr)
                .await;
        });

        let mut client = None;
        for _ in 0..50 {
            if let Ok(c) = pb::flowd_client::FlowdClient::connect(format!("http://{addr}")).await {
                client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut client = client.expect("bench server did not come up");

        const WARMUP: usize = 200;
        const N: usize = 2000;
        for _ in 0..WARMUP {
            client
                .get_server_info(authed(pb::GetServerInfoRequest {}))
                .await
                .unwrap();
        }
        let mut control = Vec::with_capacity(N);
        for _ in 0..N {
            let t = Instant::now();
            client
                .get_server_info(authed(pb::GetServerInfoRequest {}))
                .await
                .unwrap();
            control.push(t.elapsed());
        }

        // "Saturated builds": every execution slot held for the whole run.
        let _held = build_semaphore
            .acquire_many(forge_flowd_proto_grpc::MAX_CONCURRENT_BUILDS as u32)
            .await
            .unwrap();
        let execution_id = OperationId::new();
        for _ in 0..WARMUP {
            client
                .cancel_execution(authed(pb::CancelExecutionRequest {
                    execution_id: Some(execution_id.into()),
                }))
                .await
                .unwrap();
        }
        let mut cancel = Vec::with_capacity(N);
        for _ in 0..N {
            let t = Instant::now();
            client
                .cancel_execution(authed(pb::CancelExecutionRequest {
                    execution_id: Some(execution_id.into()),
                }))
                .await
                .unwrap();
            cancel.push(t.elapsed());
        }
        control.sort();
        cancel.sort();

        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let mut table = String::new();
        table.push_str(&format!("Host: {}\n\n", host_line()));
        table.push_str(&format!(
            "Conditions: plaintext HTTP/2 over loopback (no TLS), in-process `FlowdService` with an \
             instant-ack backend, cargo `{profile}` profile, {N} samples after {WARMUP} warm-up calls; \
             cancellation measured with all {} build slots held.\n\n",
            forge_flowd_proto_grpc::MAX_CONCURRENT_BUILDS
        ));
        table.push_str("| Measurement | n | p50 (ms) | p95 (ms) | p99 (ms) | p95 target (ms) |\n");
        table.push_str("|---|---|---|---|---|---|\n");
        table.push_str(&format!(
            "| warm control RPC (`GetServerInfo`) | {N} | {} | {} | {} | 100 |\n",
            ms(percentile(&control, 50)),
            ms(percentile(&control, 95)),
            ms(percentile(&control, 99))
        ));
        table.push_str(&format!(
            "| cancellation ack (`CancelExecution`, build slots saturated) | {N} | {} | {} | {} | 250 |\n",
            ms(percentile(&cancel, 50)),
            ms(percentile(&cancel, 95)),
            ms(percentile(&cancel, 99))
        ));
        println!("{table}");
        if let Ok(path) = std::env::var("CONTROL_PLANE_BENCH_OUT") {
            std::fs::write(&path, &table).expect("write bench table");
        }
    }
}
