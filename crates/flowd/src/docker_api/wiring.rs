//! How flowd gives a `docker_api` run its proxy
//! (`docs/technical/ci-docker-proxy.md`, "Who runs it, and when").
//!
//! Before the job container starts: the per-run internal network, the
//! proxy, the job's `TMPDIR` under its workspace, and the job's argv
//! additions (the socket mounted read-only at `/forge/docker-api.sock`,
//! `DOCKER_HOST`, `TMPDIR`, `FORGE_DOCKER_API_CHILD`, and the caller's
//! `TRACEPARENT` when the run has one), and its networks
//! ([`attach_job_networks`]). With the `network` grant, the egress relay
//! the children reach the job's proxy through ([`super::egress_relay`]), and
//! `FORGE_EGRESS_PROXY` naming it.
//! After it exits, however it exits: teardown, then the run network, then
//! the summary lines.

use super::engine::Engine;
use super::run_network::{create_run_network, remove_run_network, run_network_name};
use super::server::{Proxy, ProxyConfig, Quotas};
use super::{ChildLimits, DockerApiNodeConfig, RunReport, RunScope, CHILD_GID, CHILD_UID};
use forge_core::SandboxConfig;
use std::path::{Path, PathBuf};

/// Where the socket appears inside the job.
pub const JOB_SOCKET: &str = "/forge/docker-api.sock";
/// The job's `TMPDIR`: under the workspace, so its scratch directories are
/// bind sources the proxy can move.
pub const JOB_TMPDIR: &str = "/workspace/.forge-tmp";

/// A live `docker_api` run.
pub struct DockerApiRun {
    proxy: Proxy,
    scope: RunScope,
    engine: Engine,
    binds_dir: Option<PathBuf>,
    connect: Vec<String>,
}

/// Put the job on its networks (`docker-api-job-keeps-granted-egress`).
///
/// Without the `network` grant the job runs on the run network only, and a
/// `--network` of its own in `docker_args` is refused rather than allowed to
/// replace it. With the grant the job is created on its egress network (the
/// node's `egress_network`, which `HTTPS_PROXY` is reached through) and the
/// run network is returned, to be connected after `docker create` and before
/// `docker start` ([`crate::spawn::run_step_commands`]). A second `--network`
/// cannot do this: `docker_argv` emits its own `--network` only when
/// `docker_args` names none, so the egress network was dropped, and docker
/// refuses the default bridge beside a user-defined network in one run. A
/// pairing docker cannot connect is refused here, by name
/// ([`forge_sandbox::check_connectable`]).
pub fn attach_job_networks(
    sandbox: &mut SandboxConfig,
    run_network: &str,
    egress_granted: bool,
) -> Result<Vec<String>, String> {
    if !egress_granted {
        if forge_sandbox::flag_supplied(&sandbox.docker_args, &["--network", "--net"]) {
            return Err(format!(
                "the job's docker_args name network {:?}, and a docker_api job without the \
                 network grant runs on its run network {run_network} only",
                forge_sandbox::effective_network(sandbox)
            ));
        }
        sandbox.network = run_network.to_string();
        return Ok(Vec::new());
    }
    let connect = vec![run_network.to_string()];
    forge_sandbox::check_connectable(&forge_sandbox::effective_network(sandbox), &connect)?;
    Ok(connect)
}

fn parse_size(s: &str) -> Option<i64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mult) = match s.chars().last()? {
        'k' => (&s[..s.len() - 1], 1i64 << 10),
        'm' => (&s[..s.len() - 1], 1 << 20),
        'g' => (&s[..s.len() - 1], 1 << 30),
        'b' => (&s[..s.len() - 1], 1),
        _ => (s.as_str(), 1),
    };
    num.parse::<f64>().ok().map(|n| (n * mult as f64) as i64)
}

/// The job's own share, which every child is capped at.
///
/// Every fallback here is the `forge_sandbox` default's own value, because
/// the job itself is confined by that default: a child capped below the job's
/// share would make [`super::create_policy`]'s "absent or zero is forced to
/// the job's share" a smaller number than the share. `agent-container-reaps-zombies`
/// raised the pid default from docker's 512 to 4096, so the pid cap moved
/// with it.
pub fn child_limits(sandbox: &SandboxConfig) -> ChildLimits {
    let or = |v: &str, d: &str| {
        if v.is_empty() || v == "unlimited" {
            d.to_string()
        } else {
            v.to_string()
        }
    };
    let cpus: f64 = or(&sandbox.cpus, forge_sandbox::DEFAULT_SANDBOX_CPUS)
        .parse()
        .unwrap_or(2.0);
    ChildLimits {
        memory: parse_size(&or(&sandbox.memory, forge_sandbox::DEFAULT_SANDBOX_MEMORY))
            .unwrap_or(4 << 30),
        nano_cpus: (cpus * 1e9) as i64,
        pids: or(&sandbox.pids, forge_sandbox::DEFAULT_SANDBOX_PIDS)
            .parse()
            .unwrap_or(4096),
    }
}

/// Everything flowd needs to start one.
pub struct Prepare<'a> {
    pub run_id: &'a str,
    pub project: &'a str,
    pub flowd_instance: &'a str,
    pub node: &'a DockerApiNodeConfig,
    /// `<run_root>/<run-id>`.
    pub run_dir: &'a Path,
    /// The host worktree mounted at `/workspace`.
    pub workdir: &'a Path,
    pub job_uid: u32,
    pub egress_granted: bool,
    /// The job's own egress proxy URL (its `HTTPS_PROXY`), when it holds the
    /// `network` grant. The run's relay sends the children's connections
    /// there and nowhere else.
    pub egress_proxy: Option<String>,
    pub engine: Engine,
    /// `ci-node-oci-registry`: when the node hosts a registry, the run gets
    /// a registry container on its network and the job gets its endpoint.
    pub registry: Option<RegistrySetup>,
    /// `docker-api-job-carries-trace-context`: the run's W3C `traceparent`
    /// exactly as the client sent it, or `None` for a run with no trace
    /// context. Judged by [`trace_context_args`], never here.
    pub traceparent: Option<&'a str>,
}

/// The store and pins a run's registry container serves.
pub struct RegistrySetup {
    pub store: PathBuf,
    pub pins: Vec<forge_oci::Pin>,
    /// The host listener's address (`oci_registry.listen`): what the daemon
    /// pulls `docker_api.images` from.
    pub host: String,
    /// `oci_registry.server`, when the node names one.
    pub server: Option<PathBuf>,
}

/// The job's `TRACEPARENT` argument, and the warning for a value that cannot
/// be one (`docker-api-job-carries-trace-context`).
///
/// A run whose caller gave a valid `traceparent` starts its job with that
/// exact value in `TRACEPARENT`, so a span the job emits — or anything the
/// monorepo's OTLP receiver correlates afterwards — joins the trace of the
/// run that started it. ctl itself links no OpenTelemetry crate and emits no
/// span: all this does is carry the header.
///
/// Nothing is pushed for a run with no trace context, and a value
/// `forge_core::trace_context` cannot accept is **dropped with a warning**
/// rather than refusing the run: an unusable trace header is a lost trace,
/// never a lost CI result. The warning names why, because a silently dropped
/// header is indistinguishable from one that was never sent.
pub fn trace_context_args(traceparent: Option<&str>) -> (Vec<String>, Option<String>) {
    let Some(raw) = traceparent.map(str::trim).filter(|v| !v.is_empty()) else {
        return (Vec::new(), None);
    };
    match forge_core::trace_context::parse(raw) {
        Ok(context) => (
            vec![
                "-e".to_string(),
                format!(
                    "{}={}",
                    forge_core::trace_context::TRACEPARENT_ENV,
                    context.traceparent
                ),
            ],
            None,
        ),
        Err(why) => (
            Vec::new(),
            Some(format!(
                "docker_api: dropping the run's traceparent {raw:?} because {why}; the job \
                 runs with no {} and its work will not join the caller's trace",
                forge_core::trace_context::TRACEPARENT_ENV
            )),
        ),
    }
}

/// Every argument this lane adds to the job's own `docker run` once its
/// proxy exists: the proxy socket mounted read-only at [`JOB_SOCKET`],
/// `DOCKER_HOST` naming it, the job's `TMPDIR` under its workspace,
/// `FORGE_DOCKER_API_CHILD`, and — when the run was given a usable one —
/// `TRACEPARENT` (`docker-api-job-carries-trace-context`). The second half
/// of the pair is the warning owed for a `traceparent` that was dropped.
///
/// One function rather than four pushes inside [`DockerApiRun::start`] so the
/// job's argv is assertable without a docker daemon: `start` itself cannot run
/// in the `docker_api` lane that CI uses (see `egress_relay_tests`), so a
/// pushed argument that no pure function names is an argument no recorded run
/// can check.
pub fn job_args(proxy_socket: &Path, traceparent: Option<&str>) -> (Vec<String>, Option<String>) {
    let mut args = vec![
        "-v".to_string(),
        format!("{}:{JOB_SOCKET}:ro", proxy_socket.display()),
        "-e".to_string(),
        format!("DOCKER_HOST=unix://{JOB_SOCKET}"),
        "-e".to_string(),
        format!("TMPDIR={JOB_TMPDIR}"),
        "-e".to_string(),
        format!(
            "{}={CHILD_UID}:{CHILD_GID}",
            forge_sandbox::backend::DOCKER_API_CHILD_ENV
        ),
    ];
    // The caller's trace context goes in beside those `-e` args, and a value
    // that cannot be one costs a warning and nothing else.
    let (trace_args, warning) = trace_context_args(traceparent);
    args.extend(trace_args);
    (args, warning)
}

impl DockerApiRun {
    /// Start the run's proxy and rewrite the job's sandbox to use it.
    pub fn start(p: Prepare<'_>, sandbox: &mut SandboxConfig) -> Result<DockerApiRun, String> {
        let host_tmp: PathBuf = p.workdir.join(".forge-tmp");
        std::fs::create_dir_all(&host_tmp)
            .map_err(|e| format!("cannot create the job TMPDIR {}: {e}", host_tmp.display()))?;
        super::server::give_to_job(&host_tmp, p.job_uid)?;
        // Before any proxy, network or container exists: an image nothing can
        // supply is refused by name here.
        let engine = &p.engine;
        let images = super::supply::supply(
            &p.node.images,
            p.registry.as_ref(),
            &|r| super::supply::engine_present(engine, r),
            &|r| super::supply::engine_pull(engine, r),
        )?;
        let scope = RunScope {
            run_id: p.run_id.to_string(),
            project: p.project.to_string(),
            flowd_instance: p.flowd_instance.to_string(),
            images,
            limits: child_limits(sandbox),
            containers: Default::default(),
            volumes: Default::default(),
            networks: Default::default(),
            bind_root: host_tmp.clone(),
        };
        // Which networks the job sits on is decided, and a combination docker
        // cannot make refused, before any run object exists.
        let connect = attach_job_networks(sandbox, &run_network_name(p.run_id), p.egress_granted)?;
        // So is the children's way out: a granted run whose proxy cannot be
        // relayed is refused here, never run with its children cut off.
        let relay = if p.egress_granted {
            let proxy = p.egress_proxy.as_deref().ok_or(
                "the job holds the network grant but has no egress proxy, so its children \
                 could reach nothing",
            )?;
            let target = super::egress_relay::proxy_target(proxy)?;
            let bin = super::egress_relay::locate_relay(p.node.egress_relay.as_deref())?;
            Some((target, bin, forge_sandbox::effective_network(sandbox)))
        } else {
            None
        };
        let network = create_run_network(&p.engine, &scope)?;
        let mut job_scope = scope.clone();
        job_scope.networks.insert(network.clone());
        let proxy = match Proxy::start(ProxyConfig {
            run_dir: p.run_dir.to_path_buf(),
            scope: job_scope,
            job_uid: p.job_uid,
            job_tmpdir: PathBuf::from(JOB_TMPDIR),
            binds_dir: p.node.binds_root.as_ref().map(|r| r.join(p.run_id)),
            egress_relay: relay
                .as_ref()
                .map(|_| super::egress_relay::relay_name(p.run_id)),
            quotas: Quotas::default(),
            engine: p.engine.clone(),
            #[cfg(test)]
            ancestry_stop: None,
            #[cfg(test)]
            strip_isolation: false,
        }) {
            Ok(proxy) => proxy,
            Err(e) => {
                let _ = remove_run_network(&p.engine, &scope);
                return Err(e);
            }
        };
        if let Some((target, bin, egress_network)) = &relay {
            let started = super::egress_relay::start(
                &p.engine,
                &super::egress_relay::RelaySpec {
                    image: &sandbox.image,
                    relay: bin,
                    target,
                },
                &scope,
                egress_network,
                &network,
            );
            if let Err(e) = started {
                let _ = proxy.teardown();
                let _ = remove_run_network(&p.engine, &scope);
                return Err(format!("the egress relay: {e}"));
            }
            sandbox.docker_args.push("-e".to_string());
            sandbox.docker_args.push(format!(
                "{}={}",
                super::egress_relay::ENV,
                super::egress_relay::endpoint()
            ));
        }
        if let Some(registry) = &p.registry {
            let started = super::registry_container::locate_server(registry.server.as_deref())
                .and_then(|server| {
                    super::registry_container::start(
                        &p.engine,
                        &super::registry_container::RegistrySpec {
                            image: &sandbox.image,
                            server: &server,
                            store: &registry.store,
                            pins: &registry.pins,
                        },
                        &scope,
                        &network,
                    )
                });
            if let Err(e) = started {
                let _ = proxy.teardown();
                let _ = remove_run_network(&p.engine, &scope);
                return Err(format!("the node registry: {e}"));
            }
            sandbox.docker_args.push("-e".to_string());
            sandbox.docker_args.push(format!(
                "{}={}",
                super::registry_container::ENV,
                super::registry_container::endpoint()
            ));
        }
        let (args, trace_warning) = job_args(proxy.socket(), p.traceparent);
        if let Some(warning) = trace_warning {
            eprintln!("{warning}");
        }
        for arg in args {
            sandbox.docker_args.push(arg);
        }
        Ok(DockerApiRun {
            proxy,
            scope,
            connect,
            engine: p.engine,
            binds_dir: p.node.binds_root.as_ref().map(|r| r.join(p.run_id)),
        })
    }

    /// The networks connected to the job after it is created and before it
    /// starts: the run network when the job holds the `network` grant.
    pub fn connect_networks(&self) -> &[String] {
        &self.connect
    }

    /// The socket's host path.
    pub fn socket(&self) -> &Path {
        self.proxy.socket()
    }

    /// Tear the run down after the job exits, however it exited.
    pub fn finish(self) -> RunReport {
        let mut report = self.proxy.teardown();
        if let Err(e) = remove_run_network(&self.engine, &self.scope) {
            report.leaked.push(e);
        }
        // The run's binds directory goes only once nothing is left in it:
        // a directory that could not be returned stays, with its ledger.
        if let Some(dir) = &self.binds_dir {
            let empty = std::fs::read_dir(dir.join("binds"))
                .map(|mut d| d.next().is_none())
                .unwrap_or(true);
            if empty {
                let _ = std::fs::remove_file(dir.join("binds.ledger"));
                let _ = std::fs::remove_dir(dir.join("binds"));
                let _ = std::fs::remove_dir(dir);
            }
        }
        report
    }
}

/// The run-summary lines for a finished `docker_api` run.
pub fn summary_lines(report: &RunReport) -> Vec<String> {
    let mut lines = vec![format!(
        "docker proxy: {} requests, {} refused; peaks {} containers, {} volumes, {} networks",
        report.requests,
        report.refused,
        report.peak_containers,
        report.peak_volumes,
        report.peak_networks
    )];
    for l in &report.leaked {
        lines.push(format!("docker proxy: teardown could not remove {l}"));
    }
    for b in &report.bind_problems {
        lines.push(format!("docker proxy: {b}"));
    }
    lines
}

/// flowd startup: remove every proxy object this flowd instance left, and
/// return or report every bound directory under `binds_root`.
pub fn reconcile_at_startup(
    engine: &Engine,
    flowd_instance: &str,
    binds_root: Option<&Path>,
) -> Vec<String> {
    let mut out = super::server::sweep_orphans(engine, flowd_instance, &Default::default());
    let Some(binds_root) = binds_root else {
        return out;
    };
    if let Ok(entries) = std::fs::read_dir(binds_root) {
        for e in entries.flatten() {
            let dir = e.path();
            if dir.join("binds.ledger").exists() {
                for r in super::binds::reconcile(&dir) {
                    if let super::binds::Reconciled::Kept { leaf, why } = r {
                        out.push(format!("bound directory kept at {}: {why}", leaf.display()));
                    }
                }
            }
        }
    }
    out
}
