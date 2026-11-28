//! The reference worker (feature `melt-native-reference-app-grant-host-e2e`, `melt/docs/design/deploy.md`,
//! "Worker scaling"). The scheduler starts it. It reads its queue API identity from its lease socket, claims
//! `reference.echo` tasks over QUIC and completes them. It holds no database setting.
//!
//! A temporary refusal from the api is a retry: the queue runs the task again after a backoff that doubles, and ends
//! it as dead once it used its attempts. A permanent refusal fails the task at once.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use melt_core::Config;
use melt_worker::{
    Outcome, QuicWorkerApi, ReplicaLease, Report, Shutdown, Task, Worker, WorkerConfig, WorkerScope,
};
use serde_json::{json, Value};

static WORKER_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// The api's app op that enqueues one follow-up task on a live claim's behalf.
const FOLLOWUP_OP: &str = "reference.followup";

/// Calls an app op on the queue API over QUIC: `(op, body)` to `(status, reply)`.
type AppCall<'a> = dyn Fn(&str, &Value) -> Result<(u16, Value), String> + 'a;

/// Whether the same request may pass later: the api's own trouble (any 5xx), a timeout (408) or too many calls
/// (429). Every other refusal would be given again.
fn temporary(status: u16) -> bool {
    status >= 500 || status == 408 || status == 429
}

/// The one job type this worker serves. A task with `follow_up` in its payload first asks the api, over QUIC, to
/// enqueue one more task.
fn handle(task: &Task, call: &AppCall<'_>) -> Outcome {
    if task.job_type == "reference.echo" {
        if task.payload["follow_up"].as_bool() == Some(true) {
            let body = json!({"task_id": task.id, "token": task.token});
            match call(FOLLOWUP_OP, &body) {
                Ok((200, reply)) => println!(
                    "worker {}: the api enqueued {} over QUIC",
                    WORKER_ID.get().map_or("?", |s| s.as_str()),
                    reply["id"].as_str().unwrap_or("?")
                ),
                Ok((status, reply)) => {
                    let why = format!("{FOLLOWUP_OP} answered {status}: {reply}");
                    return if temporary(status) {
                        Outcome::Retry(why)
                    } else {
                        Outcome::Terminal(why)
                    };
                }
                Err(e) => return Outcome::Retry(format!("{FOLLOWUP_OP}: {e}")),
            }
        }
        let hold = task.payload["hold_ms"].as_u64().unwrap_or(0).min(20_000);
        std::thread::sleep(Duration::from_millis(hold));
        println!(
            "worker {}: completed {}",
            WORKER_ID.get().map_or("?", |s| s.as_str()),
            task.id
        );
        Outcome::Done(b"done".to_vec())
    } else {
        Outcome::Terminal(format!("unknown job type {}", task.job_type))
    }
}

fn connect(c: &Config, cfg: &WorkerConfig) -> Result<QuicWorkerApi, String> {
    let get = |k: &str| c.require(k).map(str::to_string).map_err(|e| e.to_string());
    let addr: std::net::SocketAddr = get("MELT_WORKER_API_ADDR")?
        .parse()
        .map_err(|e| format!("MELT_WORKER_API_ADDR: {e}"))?;
    let lease = ReplicaLease::from_lookup(|k| c.require(k).ok().map(str::to_string))
        .ok_or("MELT_CRED_SOCKET is not set: this worker holds no certificate file")?;
    let (identity, trust) = lease.identity()?;
    let server_name = c
        .require("MELT_WORKER_API_NAME")
        .unwrap_or("api.internal")
        .to_string();
    QuicWorkerApi::connect(
        addr,
        server_name,
        &identity,
        &trust,
        WorkerScope {
            tenant: get("MELT_WORKER_TENANT")?,
            agent_type: cfg.agent_type.clone(),
            worker_id: cfg.worker_id.clone(),
            incarnation: cfg.incarnation.clone().unwrap_or_default(),
        },
    )
    .map_err(|e| format!("cannot reach the API server at {addr}: {e}"))
}

/// Claim and run tasks over `api` until `stop`.
fn work(cfg: WorkerConfig, api: Arc<QuicWorkerApi>, stop: &Shutdown) -> Report {
    let ops = Arc::clone(&api);
    let handler = move |task: &Task| {
        handle(task, &|op, body| {
            ops.raw_call(op, body).map_err(|e| format!("{e:?}"))
        })
    };
    Worker::new(cfg, api, Arc::new(handler)).run(stop)
}

fn run() -> Result<(), String> {
    let env = Config::from_env();
    let mut cfg = WorkerConfig::from_config(&env).map_err(|e| e.to_string())?;
    if cfg.incarnation.is_none() {
        cfg.incarnation = env.require("MELT_INCARNATION_ID").ok().map(str::to_string);
    }
    let id = cfg.worker_id.clone();
    let _ = WORKER_ID.set(id.clone());
    let api = Arc::new(connect(&env, &cfg)?);
    println!("worker {id}: started");
    let stop = Shutdown::new();
    let watch = stop.clone();
    std::thread::spawn(move || {
        while !STOP.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }
        watch.trigger();
    });
    let r = work(cfg, api, &stop);
    println!(
        "worker {id}: stopped: {} completed, {} retried, {} dead, {} abandoned, registered {}",
        r.completed, r.retried, r.dead_by_worker, r.abandoned, r.registered
    );
    if r.registration_refused {
        return Err("the API server refused the registration".into());
    }
    Ok(())
}

fn main() {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
    }
    if let Err(e) = run() {
        eprintln!("worker: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod testkit;

#[cfg(test)]
mod tests {
    use super::testkit::{until, Db, Pki};
    use super::*;
    use melt_pg::Pool;
    use melt_queue::api::{AppOpCall, WorkerApiHandler, WorkerApiServer, WorkerBinding};
    use melt_queue::{NewTask, Queue};
    use std::sync::Mutex;
    use std::time::Instant;

    fn refuse(_: &str, _: &Value) -> Result<(u16, Value), String> {
        Err("no call expected".into())
    }

    fn task(job: &str) -> Task {
        Task {
            id: "t".into(),
            job_type: job.into(),
            payload: serde_json::json!({}),
            idempotency_key: "k".into(),
            attempt: 1,
            max_attempts: 5,
            token: "x".into(),
            traceparent: None,
        }
    }

    #[test]
    fn the_handler_completes_echo_and_refuses_the_rest() {
        assert_eq!(
            handle(&task("reference.echo"), &refuse),
            Outcome::Done(b"done".to_vec())
        );
        assert!(matches!(
            handle(&task("other"), &refuse),
            Outcome::Terminal(_)
        ));
    }

    #[test]
    fn a_follow_up_is_asked_for_on_the_live_claim_before_the_task_completes() {
        let mut t = task("reference.echo");
        t.payload = json!({"follow_up": true});
        let ok = |op: &str, body: &Value| {
            assert_eq!(op, FOLLOWUP_OP);
            assert_eq!(body, &json!({"task_id": "t", "token": "x"}));
            Ok((200, json!({"id": "next"})))
        };
        assert_eq!(handle(&t, &ok), Outcome::Done(b"done".to_vec()));
        let refused = |_: &str, _: &Value| Ok((409, json!({"error": "invalid_token"})));
        assert!(matches!(handle(&t, &refused), Outcome::Terminal(_)));
        assert!(!matches!(handle(&t, &refuse), Outcome::Done(_)));
    }

    #[test]
    fn only_a_server_error_a_timeout_or_too_many_calls_is_temporary() {
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(temporary(status), "{status}");
        }
        for status in [400, 401, 403, 404, 409, 422] {
            assert!(!temporary(status), "{status}");
        }
        let mut t = task("reference.echo");
        t.payload = json!({"follow_up": true});
        let busy = |_: &str, _: &Value| Ok((503, json!({"error": "busy"})));
        assert!(matches!(handle(&t, &busy), Outcome::Retry(_)));
    }

    // ---- the real worker loop over QUIC, on a real queue ------------------------------------------------

    /// What one run of the worker against an api that answers the follow-up op `answers`, in order and then the
    /// last one for good, left behind.
    struct Ran {
        status: String,
        attempts: String,
        calls: Vec<Instant>,
        report: Report,
    }

    fn run_against(answers: &'static [u16], max_attempts: u8) -> Ran {
        let db = Db::start();
        let opts = melt_pg::ConnectOptions::from_config(&db.admin()).unwrap();
        melt_queue::apply(&mut melt_pg::Connection::connect(&opts).unwrap()).unwrap();
        let queue = Arc::new(Queue::new(Pool::new(opts, 4)));
        let handler = WorkerApiHandler::new(Arc::clone(&queue));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        handler
            .register_app_op(
                FOLLOWUP_OP,
                &["worker"],
                Arc::new(move |_: &AppOpCall| {
                    let mut seen = seen.lock().unwrap();
                    let status = answers[seen.len().min(answers.len() - 1)];
                    seen.push(Instant::now());
                    (status, json!({"id": "next"}))
                }),
            )
            .unwrap();
        let pki = Pki::new();
        let identity = pki.identity("replica");
        handler.enroll_worker(
            identity.fingerprint(),
            WorkerBinding {
                tenant: "reference".into(),
                agent_type: "worker".into(),
                worker_id: "replica".into(),
                incarnation: "replica-1".into(),
            },
        );
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &pki.identity("api"),
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        let payload = json!({"follow_up": true});
        let mut task = NewTask::new("worker", "reference.echo", &payload, "retry");
        task.max_attempts = max_attempts;
        let id = queue.enqueue(&task).unwrap().id;
        let api = QuicWorkerApi::connect(
            server.local_addr(),
            "api.internal",
            &identity,
            &pki.trust(),
            WorkerScope {
                tenant: "reference".into(),
                agent_type: "worker".into(),
                worker_id: "replica".into(),
                incarnation: "replica-1".into(),
            },
        )
        .unwrap();
        let cfg = WorkerConfig::from_config(&Config::from_pairs([
            ("MELT_AGENT_TYPE", "worker"),
            ("MELT_WORKER_ID", "replica"),
            ("MELT_INCARNATION_ID", "replica-1"),
            ("MELT_POLL_MS", "100"),
        ]))
        .unwrap();
        let stop = Shutdown::new();
        let stopped = stop.clone();
        let worker = std::thread::spawn(move || work(cfg, Arc::new(api), &stopped));
        let column = |name: &str| {
            db.pg
                .psql(&format!("select {name} from task_queue where id = '{id}'"))
                .unwrap()
        };
        until("the task to end", 60, || {
            matches!(column("status").as_str(), "completed" | "dead")
        });
        stop.trigger();
        let report = worker.join().unwrap();
        let calls = calls.lock().unwrap().clone();
        Ran {
            status: column("status"),
            attempts: column("attempts"),
            calls,
            report,
        }
    }

    #[test]
    fn a_temporary_server_error_is_retried_after_a_backoff_and_the_task_completes() {
        let r = run_against(&[503, 200], 5);
        assert_eq!((r.status.as_str(), r.attempts.as_str()), ("completed", "2"));
        assert_eq!((r.report.retried, r.report.completed), (1, 1));
        assert_eq!(r.calls.len(), 2);
        let waited = r.calls[1] - r.calls[0];
        assert!(waited >= Duration::from_millis(1900), "{waited:?}");
    }

    #[test]
    fn a_temporary_error_that_does_not_end_is_dead_after_the_last_attempt() {
        let r = run_against(&[500], 2);
        assert_eq!((r.status.as_str(), r.attempts.as_str()), ("dead", "2"));
        assert_eq!(r.calls.len(), 2);
    }

    #[test]
    fn a_permanent_error_fails_the_task_at_once() {
        let r = run_against(&[400], 5);
        assert_eq!((r.status.as_str(), r.attempts.as_str()), ("dead", "1"));
        assert_eq!((r.report.retried, r.report.dead_by_worker), (0, 1));
        assert_eq!(r.calls.len(), 1);
    }
}
