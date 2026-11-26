//! The reference worker (feature `melt-native-reference-app-grant-host-e2e`, `melt/docs/design/deploy.md`,
//! "Worker scaling"). The scheduler starts it. It reads its queue API identity from its lease socket, claims
//! `reference.echo` tasks over QUIC and completes them. It holds no database setting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use melt_core::Config;
use melt_worker::{
    Outcome, QuicWorkerApi, ReplicaLease, Shutdown, Task, Worker, WorkerConfig, WorkerScope,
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
                    return Outcome::Terminal(format!("{FOLLOWUP_OP} answered {status}: {reply}"))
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
    let ops = Arc::clone(&api);
    let handler = move |task: &Task| {
        handle(task, &|op, body| {
            ops.raw_call(op, body).map_err(|e| format!("{e:?}"))
        })
    };
    let r = Worker::new(cfg, api, Arc::new(handler)).run(&stop);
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
mod tests {
    use super::*;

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
}
