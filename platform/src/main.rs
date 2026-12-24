// Platform development server. The API edge runs on melt-http. It serves TLS from a configured certificate,
// or plain HTTP on loopback only (`listen.rs`). It spawns a Git worker as a separate process and reaches it
// over melt-quic with mutual TLS. The worker holds no token.
//
// Plain comments, not `//!`: the test-only defeat build (`src/bin/superfield-platform-defeat-hooks.rs`) includes
// this file whole, and an included file holds no inner attributes.

mod api_catalog;
mod backup;
mod billing;
mod blueprint;
mod cancellation;
mod ci_runs;
mod claims;
mod conversation_retention;
mod credit;
mod dave;
mod db_backup_sweep;
mod defeat;
mod deploy_executor;
mod deploy_operator;
mod discovery;
mod dispatch;
mod edge;
mod engine_promotion;
mod eula;
mod executor;
mod forge_queue;
mod forge_routes;
mod forge_store;
mod forge_worker;
mod git_audit;
mod keys;
mod listen;
mod live_traffic;
mod moves;
mod offhost_copy;
mod pairing;
// A vendor adapter behind `PaymentProvider`. Nothing selects it by configuration yet (`docs/billing.md`).
mod guide;
mod next;
#[cfg_attr(not(test), allow(dead_code))]
mod payment_adapter_stripe;
mod payment_http;
mod payments;
mod pki;
mod pre_alpha;
mod projects;
mod quota;
mod refs;
mod registry;
mod release;
mod requests;
mod reviewed_dataset;
mod scheduled_backup;
mod seed;
mod snapshot_admit;
mod surfaces;
mod task_executor;
mod telemetry;
mod tls_cert;
mod wire;
mod worker;

use std::io::BufRead;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use melt_quic::{Client, Identity, Trust};
// The forge is the library's code. The executable never declares it as a module, so it cannot make the proofs the
// library keeps private (`forge/mod.rs`).
use superfield_platform::forge::config::ForgeConfig;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

async fn git_backend_path() -> BoxResult<PathBuf> {
    let out = Command::new("git").arg("--exec-path").output().await?;
    if !out.status.success() {
        return Err(format!(
            "git --exec-path failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    let path = PathBuf::from(String::from_utf8(out.stdout)?.trim()).join("git-http-backend");
    if !path.is_file() {
        return Err("git-http-backend is unavailable".into());
    }
    Ok(path)
}

/// `PLATFORM_DATA_DIR`, at its host path when it is under a mount on a tier with no mount namespace.
async fn data_root() -> BoxResult<PathBuf> {
    let root = melt_core::mount::host_path_env(&PathBuf::from(
        std::env::var("PLATFORM_DATA_DIR").unwrap_or_else(|_| "data".into()),
    ));
    tokio::fs::create_dir_all(root.join("repos")).await?;
    Ok(root.canonicalize()?)
}

#[tokio::main]
async fn main() -> BoxResult<()> {
    // The shipped build reads nothing here. The defeat build refuses an unknown hook name (`defeat.rs`).
    defeat::check()?;
    match std::env::args().nth(1).as_deref() {
        Some("worker") => run_worker().await,
        Some("seed") => run_seed(),
        // Git runs this as the worker's `pre-receive` hook (`refs.rs`).
        Some("pre-receive") => std::process::exit(refs::run_hook()),
        Some("moves") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            moves::run_cli(&args).map_err(Into::into)
        }
        Some("prices") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            billing::run_prices(&args).map_err(Into::into)
        }
        Some(cmd @ ("backup" | "restore")) => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            // `backup::run_cli` reads the backup key from `PLATFORM_BACKUP_KEY`, never from the data directory.
            backup::run_cli(cmd, &data_root().await?, &args).map_err(Into::into)
        }
        Some(cmd @ ("backup-copy" | "backup-fetch")) => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            offhost_copy::run_cli(cmd, &args).map_err(Into::into)
        }
        Some("blueprint-release") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            blueprint::run_release_cli(&args).map_err(Into::into)
        }
        Some("engine-promote") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            engine_promotion::run_cli(&args).map_err(Into::into)
        }
        Some("cert") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            tls_cert::run_cli(&args).map_err(Into::into)
        }
        Some("release") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            release::run(&args).map_err(Into::into)
        }
        _ => run_api().await,
    }
}

/// The pre-rollout step. It applies the schema seed and exits. It never runs at API startup.
fn run_seed() -> BoxResult<()> {
    let opts = registry::db_options_from_env_with(registry::Timeouts::SEED)?
        .ok_or("MELT_DB_* settings are required")?;
    let mut conn = melt_pg::Connection::connect(&opts).map_err(|e| format!("connect: {e:?}"))?;
    seed::apply(&mut conn).map_err(|e| format!("seed failed: {e}"))?;
    println!("platform schema seeded at version {}", seed::SCHEMA_VERSION);
    Ok(())
}

/// How often the worker runs melt-queue's sweep, from `PLATFORM_QUEUE_SWEEP_SECS` (default 30).
fn sweep_interval() -> Result<Duration, String> {
    match std::env::var("PLATFORM_QUEUE_SWEEP_SECS") {
        Err(_) => Ok(Duration::from_secs(30)),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=3600).contains(&n) => Ok(Duration::from_secs(n)),
            _ => Err("PLATFORM_QUEUE_SWEEP_SECS must be a whole number from 1 to 3600".into()),
        },
    }
}

/// Keep the usage ledger fed, for as long as the worker lives. Drain queued usage events into the ledger.
/// Run melt-queue's sweep, so a task held by a worker that died goes back to the queue once its claim
/// expires, audited. Log every dead-lettered usage task with its key, once per process.
fn drain_usage(
    ledger: &billing::Ledger,
    audit: &melt_data::audit::AuditLog,
    sweep_every: Duration,
) {
    let mut reported = std::collections::HashSet::new();
    let mut last_sweep: Option<std::time::Instant> = None;
    // Report dead tasks already there when the worker starts.
    let mut check_dead = true;
    loop {
        if last_sweep.is_none_or(|t| t.elapsed() >= sweep_every) {
            last_sweep = Some(std::time::Instant::now());
            match ledger.queue.sweep(audit) {
                Ok(r) => {
                    if r.requeued > 0 {
                        eprintln!(
                            "usage ledger: the sweep returned {} expired usage task(s) to the queue",
                            r.requeued
                        );
                    }
                    check_dead |= r.dead > 0;
                }
                Err(e) => eprintln!("usage ledger: sweep: {e}"),
            }
        }
        let pause = match billing::drain(&ledger.queue, &ledger.pool, "platform-worker", 100) {
            Ok(d) => {
                check_dead |= !d.dead.is_empty();
                if d.recorded + d.replayed + d.failed > 0 {
                    Duration::from_millis(50)
                } else {
                    Duration::from_secs(1)
                }
            }
            Err(e) => {
                eprintln!("usage ledger: {e}");
                Duration::from_secs(5)
            }
        };
        if check_dead {
            match billing::dead_letters(&ledger.pool) {
                Ok(dead) => {
                    check_dead = false;
                    for d in dead
                        .into_iter()
                        .filter(|d| reported.insert(d.task_id.clone()))
                    {
                        eprintln!(
                            "usage ledger: dead-lettered usage task {} for request {} after {} attempt(s): {}. It stays in task_queue with status dead and is not billed until an operator requeues it.",
                            d.task_id, d.idempotency_key, d.attempts, d.last_error
                        );
                    }
                }
                Err(e) => eprintln!("usage ledger: cannot list dead usage tasks: {e}"),
            }
        }
        std::thread::sleep(pause);
    }
}

async fn run_worker() -> BoxResult<()> {
    // The API sends three PEM parts, each ended by a line holding `====`.
    let mut bundle = String::new();
    let mut ends = 0;
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line == "====" {
            ends += 1;
        }
        bundle.push_str(&line);
        bundle.push('\n');
        if ends == 3 {
            break;
        }
    }
    // A bad executor, Blueprint release, or dispatch setting stops the worker, so the API refuses to start.
    let blueprint_release =
        blueprint::Release::from_env().map_err(|e| format!("worker refuses to start: {e}"))?;
    let executor = blueprint::executor(
        data_root().await?,
        blueprint_release.clone(),
        executor::from_env()?,
    );
    // Task requests run on the native provider when the operator configured a task catalog (`task_executor.rs`).
    let executor = task_executor::executor(task_executor::from_env(&data_root().await?)?, executor);
    // Customer deployments run on the native provider when the operator configured a deploy policy
    // (`deploy_executor.rs`).
    let deploys = deploy_executor::from_env(&data_root().await?)?;
    let monitor_every = live_traffic::monitor_interval()?;
    let executor = deploy_executor::executor(deploys.clone(), executor);
    let dispatch_every = dispatch::interval_from_env()?;
    let ci_keys = Arc::new(
        ci_runs::TrustedKeys::from_env().map_err(|e| format!("worker refuses to start: {e}"))?,
    );
    // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14): the projects whose forge configuration takes an
    // unprotected flowd receipt. Empty unless the operator wrote `prototype_only_accept_unprotected_flowd_receipt`.
    let prototype_forge = ForgeConfig::from_env()?.map(Arc::new);
    let prototype_unprotected = prototype_forge
        .as_ref()
        .map(|f| f.prototype_unprotected_projects())
        .unwrap_or_default();
    // The same for a project that gets its plan service later (owner decision 21): asked at each receipt.
    let prototype_rule: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |project: &str| {
        prototype_forge
            .as_ref()
            .is_some_and(|f| f.prototype_accepts_unprotected_receipt(project))
    });
    let (registry, challenges, ledger, payments, audit, dispatcher) =
        match registry::options_from_env() {
            Some(opts) => {
                // A second read of the same settings: ConnectOptions is not Clone.
                let pool =
                    melt_pg::Pool::new(registry::options_from_env().ok_or("MELT_DB_* changed")?, 4);
                let registry = tokio::task::spawn_blocking(move || registry::Registry::open(opts))
                    .await?
                    .map_err(|e| format!("worker refuses to start: {e}"))?;
                // Usage events wait on melt-queue; this loop records them into the ledger, once each.
                let ledger = Arc::new(billing::Ledger::new(melt_pg::Pool::new(
                    registry::options_from_env().ok_or("MELT_DB_* changed")?,
                    2,
                )));
                // melt-queue's sweep audits each reset through melt-data's audit log, in the same database.
                // Every Git push and fetch is recorded there too (`git_audit`).
                let audit = Arc::new(melt_data::audit::AuditLog::new(
                    melt_pg::Pool::new(registry::options_from_env().ok_or("MELT_DB_* changed")?, 4),
                    Arc::new(
                        melt_cred::kms::Kms::new(vec![(1, keys::audit_key(&data_root().await?)?)])
                            .map_err(|e| format!("audit key: {e:?}"))?,
                    ),
                ));
                // Pre-alpha only: an opening balance of fake credit for every organization, off unless set
                // (`pre_alpha.rs`).
                if let Some(amount) =
                    pre_alpha::from_env().map_err(|e| format!("worker refuses to start: {e}"))?
                {
                    pre_alpha::spawn(
                        melt_pg::Pool::new(
                            registry::options_from_env().ok_or("MELT_DB_* changed")?,
                            1,
                        ),
                        amount,
                    );
                }
                let sweep_every = sweep_interval()?;
                let drainer = ledger.clone();
                let sweep_audit = audit.clone();
                std::thread::spawn(move || drain_usage(&drainer, &sweep_audit, sweep_every));
                // Each enrolled tenant's telemetry is expired under its retention policy, audited (`telemetry.rs`).
                telemetry::spawn_sweep(
                    melt_pg::Pool::new(registry::options_from_env().ok_or("MELT_DB_* changed")?, 2),
                    audit.clone(),
                    telemetry::sweep_interval()
                        .map_err(|e| format!("worker refuses to start: {e}"))?,
                );
                // Deployed services are enrolled in telemetry, and their health is watched after promotion
                // (`deploy_executor/live.rs`).
                if let Some(d) = &deploys {
                    d.set_enroller(Arc::new(telemetry::DeployEnroller {
                        pool: melt_pg::Pool::new(
                            registry::options_from_env().ok_or("MELT_DB_* changed")?,
                            2,
                        ),
                        audit: audit.clone(),
                    }));
                    d.spawn_monitor(monitor_every);
                }
                // The service request dispatcher runs only when an executor is configured. Without one, admitted
                // requests stay queued, as they did before dispatch existed.
                let dispatcher = match executor {
                    Some((executor, timeout)) => {
                        let d = Arc::new(
                            dispatch::Dispatcher::from_env(data_root().await?, executor, timeout)
                                .map_err(|e| format!("worker refuses to start: {e}"))?
                                .with_audit(audit.clone())
                                .with_ci_keys(ci_keys)
                                .with_prototype_unprotected_projects(prototype_unprotected)
                                .with_prototype_unprotected_rule(prototype_rule),
                        );
                        dispatch::spawn_loop(
                            d.clone(),
                            melt_pg::Pool::new(
                                registry::options_from_env().ok_or("MELT_DB_* changed")?,
                                2,
                            ),
                            dispatch_every,
                        );
                        Some(d)
                    }
                    None => None,
                };
                // The rows the open onboarding routes leave are purged once they can no longer be used.
                let registry = Arc::new(registry);
                let challenges = Arc::new(melt_auth::challenge::ChallengeStore::new(pool));
                registry::spawn_onboarding_purge(
                    registry.clone(),
                    challenges.clone(),
                    registry::onboarding_purge_interval()
                        .map_err(|e| format!("worker refuses to start: {e}"))?,
                );
                (
                    Some(registry),
                    Some(challenges),
                    Some(ledger),
                    // The mock, unless the environment configures a provider (`payment_http`). The vendor is an
                    // optional adapter the owner chooses at any time (`platform/docs/billing.md`).
                    Some(Arc::new(payments::Payments::from_env()?)),
                    Some(audit),
                    dispatcher,
                )
            }
            None => (None, None, None, None, None, None),
        };
    let config = worker::Config {
        root: data_root().await?,
        git_backend: git_backend_path().await?,
        registry,
        pairing_ttl: pairing::ttl_from_env()?,
        challenges,
        billing: ledger,
        payments,
        // A partial or invalid Dave setting stops the worker, so the API refuses to start.
        dave: dave::Dave::from_env()?.map(Arc::new),
        sizes: Arc::new(quota::SizeCaps::from_env()?),
        audit,
        dispatcher,
        blueprint: blueprint_release,
        deploys,
        // A bad file stops the worker, so the API refuses to start.
        forge: ForgeConfig::from_env()?.map(Arc::new),
    };
    // The catalog rows of the `pages` operations exist only with the `pages` block (owner decision 22).
    next::set_pages(config.forge.as_ref().is_some_and(|f| f.pages().is_some()));
    // Dave's expired messages are deleted on a schedule, audited (`conversation_retention.rs`).
    if let (Some(d), Some(_)) = (&config.dave, &config.billing) {
        conversation_retention::spawn_sweep(
            melt_pg::Pool::new(registry::options_from_env().ok_or("MELT_DB_* changed")?, 2),
            d.retention_days,
            conversation_retention::sweep_interval()
                .map_err(|e| format!("worker refuses to start: {e}"))?,
        );
    }
    // The head of each configured line is composed and tested, when the forge's file asks for it (`forge_queue.rs`).
    if let (Some(forge), Some(ledger)) = (&config.forge, &config.billing) {
        forge_queue::spawn(
            ledger.pool.clone(),
            forge.clone(),
            requests::Admitter {
                root: config.root.clone(),
                blueprint: config.blueprint.clone(),
                forge: config.forge.clone(),
            },
        );
    }
    // The build stores are metered and freed on a schedule, when the forge's file has any (`forge_store.rs`).
    if let (Some(forge), Some(ledger)) = (&config.forge, &config.billing) {
        forge_store::spawn_sweep(
            ledger.pool.clone(),
            forge.clone(),
            config.root.join("repos"),
            requests::Admitter {
                root: config.root.clone(),
                blueprint: config.blueprint.clone(),
                forge: config.forge.clone(),
            },
        );
    }
    worker::run(config, &bundle).await
}

async fn run_api() -> BoxResult<()> {
    // Refused database settings would turn the registry off without a word, so refuse to start instead: a retired
    // `PLATFORM_DB_*` key, `MELT_DB_PASSWORD_FILE`, or a partial setting (`registry::check_db_env`).
    registry::check_db_env()?;
    let token = registry::secret_env("PLATFORM_TOKEN")?
        .ok_or("PLATFORM_TOKEN or PLATFORM_TOKEN_FILE is required")?;
    if token.len() < 32 {
        return Err("PLATFORM_TOKEN must be at least 32 characters".into());
    }
    // The listener and its TLS settings are checked whole before anything binds. A network address
    // without a certificate is refused here.
    let listen = listen::from_env()?;
    git_backend_path().await?;
    data_root().await?;
    pairing::ttl_from_env()?;
    // The worker reads the size caps. Check them here too, so a bad setting stops the API at startup.
    quota::SizeCaps::from_env()?;
    telemetry::sweep_interval()?;
    // The scheduled backup's settings are checked whole here, so a bad one stops the API at startup.
    let scheduled_backup = scheduled_backup::Config::from_env()?;
    // The database backup schedule's settings are checked whole too (`db_backup_sweep.rs`).
    let db_backup_sweep = db_backup_sweep::Config::from_env()?;
    conversation_retention::sweep_interval()?;
    registry::onboarding_purge_interval()?;
    // The open onboarding routes are rate limited per source, and the push rate per tenant.
    let open_rate = quota::OpenRouteRate::from_env()?;
    let push_rate = quota::PushRate::from_env()?;
    // The forge is off unless its file is named. The file is checked whole here, so a bad one stops the API at startup.
    let forge_file = ForgeConfig::from_env()?;
    let forge = forge_file.is_some();
    next::set_forge(forge);
    // The board's path and the `pages` rows of the catalog exist only with the `pages` block (owner decision 22).
    next::set_pages(forge_file.as_ref().is_some_and(|f| f.pages().is_some()));
    // A bad pre-alpha setting stops the API at startup, as it stops the worker.
    pre_alpha::from_env()?;
    // A release directory is checked whole before the server starts: a bad one is never served.
    let cli_release = release::Release::from_env()?.map(Arc::new);
    // Bind before anything reads the address: with port 0 the kernel picks the port, and nobody else can
    // take it between a choice and a bind.
    let listener = tokio::net::TcpListener::bind(listen.bind).await?;
    let bound = listener.local_addr()?;
    // The customer edge carries traffic to promoted routes. It is a second listener, and it is off unless the
    // operator sets PLATFORM_CUSTOMER_BIND (`live_traffic.rs`).
    if let Some(bind) = live_traffic::bind_from_env(listen.tls.is_some())? {
        let customer = tokio::net::TcpListener::bind(bind).await?;
        let root = data_root().await?;
        let dir = root.join("deployments");
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(dir.join("edge.addr"), customer.local_addr()?.to_string()).await?;
        let mut edge = live_traffic::server(&root);
        if let Some(tls) = &listen.tls {
            edge = edge.tls(tls.clone());
        }
        tokio::spawn(async move {
            let _ = edge.serve(customer, std::future::pending::<()>()).await;
        });
    }
    let scheme = listen.scheme();
    // Pairing URLs are built on this origin. Behind a proxy, set it to the public one.
    let origin =
        std::env::var("PLATFORM_PUBLIC_ORIGIN").unwrap_or_else(|_| format!("{scheme}://{bound}"));
    if !(origin.starts_with("http://") || origin.starts_with("https://")) || origin.ends_with('/') {
        return Err(
            "PLATFORM_PUBLIC_ORIGIN must be an http(s) origin with no trailing slash".into(),
        );
    }
    edge::check_public_origin(&origin)?;
    // A server that serves TLS itself never hands out a plain origin.
    if listen.tls.is_some() && !origin.starts_with("https://") {
        return Err("PLATFORM_PUBLIC_ORIGIN must be https when the edge serves TLS".into());
    }

    // Edge refusals are recorded in the same audit log the worker writes to. Without a database there is none.
    let audit = match registry::options_from_env() {
        Some(opts) => Some(Arc::new(melt_data::audit::AuditLog::new(
            melt_pg::Pool::new(opts, 2),
            Arc::new(
                melt_cred::kms::Kms::new(vec![(1, keys::audit_key(&data_root().await?)?)])
                    .map_err(|e| format!("audit key: {e:?}"))?,
            ),
        ))),
        None => None,
    };
    if let Some(cfg) = scheduled_backup {
        scheduled_backup::spawn(data_root().await?, cfg, audit.clone());
    }
    // The worker API server stays bound for as long as the API runs.
    let _db_backup_api = match db_backup_sweep {
        Some(cfg) => {
            let audit = audit.clone();
            Some(
                tokio::task::spawn_blocking(move || db_backup_sweep::spawn(cfg, audit))
                    .await?
                    .map_err(|e| format!("the database backup schedule: {e}"))?,
            )
        }
        None => None,
    };
    let pki = pki::generate()?;
    // The worker gets its own environment: the data directory and nothing else. No token.
    let mut worker_cmd = Command::new(std::env::current_exe()?);
    worker_cmd.arg("worker").env_clear();
    // The worker owns the registry, so it gets the database settings, melt-pg's `MELT_DB_*` (chained below). It
    // never gets the token.
    for key in [
        "PLATFORM_PAIRING_TTL_SECS",
        "PLATFORM_QUEUE_SWEEP_SECS",
        // Dave's model provider. The worker calls it, so the worker reads the key file.
        "PLATFORM_DAVE_PROVIDER",
        "PLATFORM_DAVE_BASE_URL",
        "PLATFORM_DAVE_MODEL",
        "PLATFORM_DAVE_API_KEY_FILE",
        "PLATFORM_DAVE_TIMEOUT_SECS",
        // Dave's ordered provider list, which replaces the four settings above (`dave.rs`).
        "PLATFORM_DAVE_PROVIDERS_FILE",
        // The payment provider the worker opens sessions with and verifies notices and instruments through
        // (`payment_http.rs`). Without these the worker would use the mock whatever the API was given.
        "PLATFORM_PAYMENT_PROVIDER_URL",
        "PLATFORM_PAYMENT_PROVIDER_NAME",
        "PLATFORM_PAYMENT_NOTICE_KEY",
        "PLATFORM_PAYMENT_PROVIDER_TIMEOUT_SECS",
        // The conversation retention window and how often the worker deletes expired messages
        // (`conversation_retention.rs`).
        conversation_retention::WINDOW_ENV,
        conversation_retention::SWEEP_ENV,
        // A promoted engine's record (`engine_promotion.rs`). The worker judges it again at start.
        "PLATFORM_DAVE_PROMOTION_FILE",
        // The executor the dispatcher submits service requests to, and the dispatcher's settings.
        "PLATFORM_EXECUTOR_URL",
        "PLATFORM_EXECUTOR_TIMEOUT_SECS",
        "PLATFORM_DISPATCH_CLAIM_TTL_SECS",
        "PLATFORM_DISPATCH_INTERVAL_SECS",
        // The task catalog and the fastenv socket the task executor runs jobs on (`task_executor.rs`).
        "PLATFORM_TASK_CATALOG",
        "PLATFORM_TASK_FASTENV_SOCKET",
        "PLATFORM_TASK_FASTENV_TOKEN_FILE",
        "PLATFORM_TASK_FASTENV_OPERATOR_SOCKET",
        "PLATFORM_TASK_FASTENV_PRINCIPAL",
        "PLATFORM_TASK_FASTENV_DEPLOYMENT",
        "PLATFORM_TASK_DEADLINE_GRACE_SECS",
        "PLATFORM_TASK_VOLUME_ROOT",
        // The deploy policy, the fastenv socket the deployment executor runs services on, the build provenance and
        // approval directories, and the operator key file that verifies approvals (`deploy_executor.rs`).
        "PLATFORM_DEPLOY_POLICY",
        "PLATFORM_DEPLOY_FASTENV_SOCKET",
        "PLATFORM_DEPLOY_FASTENV_TOKEN_FILE",
        "PLATFORM_DEPLOY_FASTENV_DEPLOYMENT",
        "PLATFORM_DEPLOY_PROVENANCE_DIR",
        "PLATFORM_DEPLOY_APPROVALS_DIR",
        "PLATFORM_DEPLOY_OPERATOR_KEYFILE",
        // The origin deployed services send OTLP to, and how often the worker checks their health
        // (`deploy_executor/live.rs`).
        "PLATFORM_DEPLOY_TELEMETRY_ENDPOINT",
        live_traffic::MONITOR_ENV,
        // The pinned Blueprint release the dispatcher runs audits from (`blueprint.rs`).
        "PLATFORM_BLUEPRINT_RELEASE_DIR",
        "PLATFORM_BLUEPRINT_RELEASE_DIGEST",
        "PLATFORM_BLUEPRINT_BUN",
        "PLATFORM_BLUEPRINT_TIMEOUT_SECS",
        // How often the worker expires each enrolled tenant's telemetry (`telemetry.rs`).
        telemetry::SWEEP_ENV,
        // How often the worker purges expired onboarding rows (`registry.rs`).
        registry::ONBOARDING_PURGE_ENV,
    ]
    .into_iter()
    .chain(melt_pg::CONFIG_KEYS)
    .chain(quota::WORKER_ENV)
    // The pre-alpha grant of fake credit, off unless set (`pre_alpha.rs`).
    .chain(pre_alpha::WORKER_ENV.iter().copied())
    // The flowd receipt keys a green CI result must be signed by (`ci_runs.rs`).
    .chain(ci_runs::WORKER_ENV.iter().copied())
    // The forge's one setting. The worker reads the same file.
    .chain(
        superfield_platform::forge::config::WORKER_ENV
            .iter()
            .copied(),
    )
    // The armed defeat hooks. Empty in the shipped build (`defeat.rs`).
    .chain(defeat::WORKER_ENV.iter().copied())
    {
        if let Ok(value) = std::env::var(key) {
            worker_cmd.env(key, value);
        }
    }
    // Where the mounts are on a launcher tier with no mount namespace, so the worker finds its data directory and
    // its secret files the way the API does (`melt_core::mount`).
    for (key, value) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("MELT_MOUNT_") {
            worker_cmd.env(key, value);
        }
    }
    // Git in the worker reads no system configuration: a host's or an image's `/etc/gitconfig` must not change
    // how hosted repositories behave. On a launcher tier with no mount namespace that path is the host's file,
    // which Landlock refuses, and Git stops on it.
    worker_cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    let mut child = worker_cmd
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        )
        .env(
            "PLATFORM_DATA_DIR",
            std::env::var("PLATFORM_DATA_DIR").unwrap_or_else(|_| "data".into()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("worker stdin")?;
    let bundle = format!(
        "{}\n====\n{}\n====\n{}\n====\n",
        pki.ca_pem.trim_end(),
        pki.worker.cert_pem.trim_end(),
        pki.worker.key_pem.trim_end()
    );
    stdin.write_all(bundle.as_bytes()).await?;
    stdin.flush().await?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("worker stdout")?).lines();
    let ready = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .map_err(|_| "worker did not start")??
        .ok_or("worker exited before it was ready")?;
    let worker_addr: SocketAddr = ready
        .strip_prefix("READY ")
        .ok_or("worker sent an unexpected first line")?
        .parse()?;

    let identity = Identity::from_pem(pki.api.cert_pem.as_bytes(), pki.api.key_pem.as_bytes())?;
    let trust = Trust::from_ca_pem(pki.ca_pem.as_bytes())?;
    let signing = keys::load_or_create(&data_root().await?)?;
    let verifier =
        melt_auth::token::Verifier::new(vec![(keys::KEY_ID.to_string(), *signing.verifying_key())]);
    // Every token the edge takes is checked by melt-auth's Authenticator, which checks revocation on every request
    // against `revoked_tokens` in the app database (the seed creates it). A store it cannot reach denies the
    // request. Without `MELT_DB_*` there is no database to record a revocation in, so nothing can be revoked:
    // the store is explicitly `without_database`, and the Authenticator's other checks still run.
    let revocations = match registry::options_from_env() {
        Some(opts) => melt_auth::authenticator::RevocationStore::new(melt_pg::Pool::new(opts, 4)),
        None => melt_auth::authenticator::RevocationStore::without_database(),
    };
    let authenticator = Arc::new(melt_auth::authenticator::Authenticator::new(
        verifier,
        revocations,
    ));
    let api = Arc::new(edge::Api {
        link: edge::Link::new(Client::new(&identity, &trust)?, worker_addr),
        issuer: Arc::new(melt_auth::token::Issuer::new(signing, keys::KEY_ID)),
        origin,
        release: cli_release,
        authenticator: authenticator.clone(),
        push_limit: Arc::new(quota::PushLimiter::new(push_rate)),
        audit: audit.clone(),
        bootstrap: token.clone(),
        forge,
    });
    let mut server = edge::server(api, &token, authenticator, audit, open_rate.limiter())
        .map_err(|e| format!("PLATFORM_PUBLIC_ORIGIN: {e}"))?;
    if let Some(tls) = listen.tls {
        server = server.tls(tls);
    }
    // The ready line. It carries the scheme and the bound address, so a caller that asked for port 0
    // learns the port.
    println!("platform development server listening on {scheme}://{bound}");
    // Holding `stdin` open keeps the worker alive. Dropping it when this process exits stops the worker.
    let _keep = stdin;
    server
        .serve(listener, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
