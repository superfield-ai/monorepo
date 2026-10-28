// docker/engine.rs — the container engine the Docker adapter drives.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Docker backend, as implemented")
//   - docs/technical/runtime-architecture/05-providers.md ("Capability matrix")
//
// `Engine` is the seam between the adapter's decisions and the Docker CLI. The
// adapter decides what to ask. The engine says what Docker did. Three outcomes
// are kept apart because the adapter treats them differently:
//
//   - `NotSent`: the request never left this process (the CLI could not start).
//     Nothing can have happened.
//   - `Failed`: the daemon answered with an error. The effect did not happen.
//   - `Lost`: the request may have reached the daemon and no usable answer came
//     back (a timeout, a killed CLI). The effect may or may not have happened.
//     The adapter reconciles by immutable container ID and never retries.
//
// The create argv is built here, by one pure function, so a test can read every
// flag. It never contains a privileged flag, a host namespace, a device, a bind
// mount or a published port. Docker is a different isolation boundary from the
// fastenv grant tier, and none of these flags changes that.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::backend::RequestId;

/// How a call to the engine ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// The request was never written to the engine. Nothing happened.
    NotSent(String),
    /// The engine answered with an error. The effect did not happen.
    Failed(String),
    /// No usable answer came back. The effect may have happened.
    Lost(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::NotSent(m) => write!(f, "not sent: {m}"),
            EngineError::Failed(m) => write!(f, "refused by the engine: {m}"),
            EngineError::Lost(m) => write!(f, "outcome lost: {m}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// What the engine says about itself. A value it does not give is `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineInfo {
    pub engine_version: String,
    pub api_version: String,
    pub os: String,
    pub arch: String,
    pub cgroup_driver: Option<String>,
    pub cgroup_version: Option<String>,
    /// The daemon runs rootless. `None` when the engine does not say.
    pub rootless: Option<bool>,
}

impl EngineInfo {
    /// One line per fact for a report. Missing facts say `unknown`.
    pub fn describe(&self) -> Vec<String> {
        let u = |o: &Option<String>| o.clone().unwrap_or_else(|| "unknown".into());
        vec![
            format!(
                "engine: docker {} api {} {}/{}",
                self.engine_version, self.api_version, self.os, self.arch
            ),
            format!(
                "engine cgroup: driver {} version {}",
                u(&self.cgroup_driver),
                u(&self.cgroup_version)
            ),
            format!(
                "engine daemon user: {}",
                match self.rootless {
                    Some(true) => "rootless",
                    Some(false) => "root (rootful daemon)",
                    None => "unknown",
                }
            ),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountSpec {
    pub host_path: String,
    pub container_path: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSpec {
    pub host_ip: String,
    pub host_port: u16,
    pub container_port: u16,
}

/// Everything `create` is given.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSpec {
    /// `repository@sha256:<digest>`.
    pub image: String,
    /// The whole argv. Empty keeps the image's entrypoint and command.
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub memory_bytes: Option<u64>,
    pub cpus: Option<f64>,
    pub pids: Option<u64>,
    /// Use the engine's default bridge. Only a defeat run sets it.
    pub bridge: bool,
    /// A human-readable name. The adapter never sets one: a name is a label,
    /// never authority. A conformance harness sets it to make a lookalike.
    pub name: Option<String>,
    pub mounts: Vec<MountSpec>,
    pub ports: Vec<PortSpec>,
}

/// A container as the engine reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerState {
    /// The immutable full ID.
    pub id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    /// `created`, `running`, `exited`, and so on.
    pub status: String,
    pub running: bool,
    /// The container was started at least once.
    pub started: bool,
    pub exit_code: Option<i32>,
    pub oom_killed: bool,
    /// `starting`, `healthy` or `unhealthy`. `None` when the image has no health check.
    pub health: Option<String>,
    pub network_mode: String,
    pub privileged: bool,
    pub memory_bytes: u64,
    pub nano_cpus: u64,
    pub pids_limit: i64,
    pub binds: Vec<String>,
    pub cap_add: Vec<String>,
}

/// The result of a command run inside a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub exit_code: i32,
    /// The engine, not the command, reported an error. Whether the command ran
    /// cannot be told from this.
    pub engine_error: Option<String>,
}

pub trait Engine: Send + Sync {
    fn info(&self) -> Result<EngineInfo, EngineError>;
    /// The image is present in the engine by this exact reference. Never pulls.
    fn image_present(&self, image: &str) -> Result<bool, EngineError>;
    /// Create a stopped container. Returns its immutable ID.
    fn create(&self, spec: &CreateSpec) -> Result<String, EngineError>;
    fn start(&self, id: &str) -> Result<(), EngineError>;
    fn stop(&self, id: &str, grace_secs: u64) -> Result<(), EngineError>;
    fn kill(&self, id: &str, signal: i32) -> Result<(), EngineError>;
    /// Run a command in a running container. `request` names the operation for
    /// a recording engine. The CLI ignores it.
    fn exec(
        &self,
        id: &str,
        request: &RequestId,
        argv: &[String],
    ) -> Result<ExecResult, EngineError>;
    /// `None` when the engine has no such container.
    fn inspect(&self, id: &str) -> Result<Option<ContainerState>, EngineError>;
    /// Every container, running or not, carrying the label `key=value`.
    fn list_by_label(&self, key: &str, value: &str) -> Result<Vec<ContainerState>, EngineError>;
    /// Every container the engine has, whoever made it. Only a defeat run uses it.
    fn list_all(&self) -> Result<Vec<ContainerState>, EngineError>;
    /// Remove a stopped container and its anonymous volumes. `force` also kills.
    fn remove(&self, id: &str, force: bool) -> Result<(), EngineError>;
    /// Retrieve logs from a container, optionally bounded to the last `tail` lines.
    fn logs(&self, id: &str, tail: Option<usize>) -> Result<Vec<String>, EngineError>;
}

// ---- the create argv ---------------------------------------------------------

/// The flags of `docker create`, in order, for `spec` and an env file.
///
/// The fixed flags are the point of this function. `--pull never` so a create
/// never pulls, `--network none` so a container has no route, and
/// `--security-opt no-new-privileges`. They are hardening inside Docker. They do
/// not make a container a grant-tier sandbox.
pub fn create_args(spec: &CreateSpec, env_file: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec!["create".into(), "--pull".into(), "never".into()];
    let bridge = spec.bridge || !spec.ports.is_empty();
    a.push("--network".into());
    a.push(if bridge { "bridge" } else { "none" }.into());
    a.push("--security-opt".into());
    a.push("no-new-privileges".into());
    if let Some(m) = spec.memory_bytes {
        a.push("--memory".into());
        a.push(m.to_string());
    }
    if let Some(c) = spec.cpus {
        a.push("--cpus".into());
        a.push(format!("{c}"));
    }
    if let Some(p) = spec.pids {
        a.push("--pids-limit".into());
        a.push(p.to_string());
    }
    if let Some(n) = &spec.name {
        a.push("--name".into());
        a.push(n.clone());
    }
    for (k, v) in &spec.labels {
        a.push("--label".into());
        a.push(format!("{k}={v}"));
    }
    if let Some(f) = env_file {
        a.push("--env-file".into());
        a.push(f.into());
    }
    for m in &spec.mounts {
        a.push("-v".into());
        let mode = if m.read_only { "ro" } else { "rw" };
        a.push(format!("{}:{}:{}", m.host_path, m.container_path, mode));
    }
    for p in &spec.ports {
        a.push("-p".into());
        a.push(format!(
            "{}:{}:{}",
            p.host_ip, p.host_port, p.container_port
        ));
    }
    if let Some((entry, rest)) = spec.argv.split_first() {
        a.push("--entrypoint".into());
        a.push(entry.clone());
        a.push(spec.image.clone());
        a.extend(rest.iter().cloned());
    } else {
        a.push(spec.image.clone());
    }
    a
}

/// A full container ID: 64 lowercase hex characters.
pub fn is_container_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---- the CLI engine ----------------------------------------------------------

/// The engine behind the `docker` command line client. It honors `DOCKER_HOST`
/// like the client does, so a policy proxy socket works without a code change.
pub struct DockerCli {
    bin: PathBuf,
    /// A private directory for env files, mode 0700.
    scratch: PathBuf,
    timeout: Duration,
}

impl DockerCli {
    pub fn new(bin: impl Into<PathBuf>, scratch: impl Into<PathBuf>) -> DockerCli {
        DockerCli {
            bin: bin.into(),
            scratch: scratch.into(),
            timeout: Duration::from_secs(120),
        }
    }

    pub fn with_timeout(mut self, t: Duration) -> DockerCli {
        self.timeout = t;
        self
    }

    fn run(
        &self,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<(Option<i32>, String, String), EngineError> {
        let mut child = Command::new(&self.bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| EngineError::NotSent(format!("cannot start {:?}: {e}", self.bin)))?;
        let mut out = child.stdout.take().expect("piped");
        let mut err = child.stderr.take().expect("piped");
        let t_out = std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = out.by_ref().take(8 << 20).read_to_end(&mut s);
            s
        });
        let t_err = std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = err.by_ref().take(1 << 20).read_to_end(&mut s);
            s
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Ok(s),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("no answer within {}s", timeout.as_secs()));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => break Err(e.to_string()),
            }
        };
        let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
        let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
        match status {
            Ok(s) => Ok((s.code(), stdout, stderr)),
            Err(m) => Err(EngineError::Lost(m)),
        }
    }

    /// Run and require exit 0. A non-zero exit is the engine's own refusal.
    fn ok(&self, args: &[&str], timeout: Duration) -> Result<String, EngineError> {
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        match self.run(&argv, timeout)? {
            (Some(0), out, _) => Ok(out),
            (Some(_), _, err) => Err(EngineError::Failed(first_line(&err))),
            (None, _, _) => Err(EngineError::Lost(
                "the client was killed by a signal".into(),
            )),
        }
    }
}

fn first_line(s: &str) -> String {
    let t = s.trim();
    t.lines()
        .next()
        .unwrap_or("no message")
        .chars()
        .take(300)
        .collect()
}

fn is_no_such(stderr: &str) -> bool {
    let l = stderr.to_ascii_lowercase();
    l.contains("no such container") || l.contains("no such object")
}

impl DockerCli {
    /// `ls` with these arguments, then `inspect` of every ID it printed.
    fn list(&self, ls: &[&str]) -> Result<Vec<ContainerState>, EngineError> {
        let ids = self.ok(ls, Duration::from_secs(30))?;
        let ids: Vec<&str> = ids
            .split_whitespace()
            .filter(|i| is_container_id(i))
            .collect();
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let mut a: Vec<OsString> = vec!["inspect".into(), "--type".into(), "container".into()];
        a.extend(ids.iter().map(OsString::from));
        match self.run(&a, Duration::from_secs(60))? {
            (Some(0), out, _) => parse_inspect(&out),
            // A container removed between the list and the inspect is not an error.
            (Some(_), out, err) if is_no_such(&err) => parse_inspect(&out),
            (Some(_), _, err) => Err(EngineError::Failed(first_line(&err))),
            (None, _, _) => Err(EngineError::Lost("the client was killed".into())),
        }
    }
}

impl Engine for DockerCli {
    fn info(&self) -> Result<EngineInfo, EngineError> {
        let v = self.ok(
            &["version", "--format", "{{json .}}"],
            Duration::from_secs(30),
        )?;
        let v: Value = serde_json::from_str(v.trim())
            .map_err(|e| EngineError::Failed(format!("unreadable version: {e}")))?;
        let s = v
            .get("Server")
            .filter(|s| !s.is_null())
            .ok_or_else(|| EngineError::Failed("no docker server answers".into()))?;
        let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let mut info = EngineInfo {
            engine_version: text(s, "Version").unwrap_or_else(|| "unknown".into()),
            api_version: text(s, "ApiVersion").unwrap_or_else(|| "unknown".into()),
            os: text(s, "Os").unwrap_or_else(|| "unknown".into()),
            arch: text(s, "Arch").unwrap_or_else(|| "unknown".into()),
            ..EngineInfo::default()
        };
        // `info` is best effort: a policy proxy may answer with a stub.
        if let Ok(i) = self.ok(&["info", "--format", "{{json .}}"], Duration::from_secs(30)) {
            if let Ok(i) = serde_json::from_str::<Value>(i.trim()) {
                info.cgroup_driver = text(&i, "CgroupDriver").filter(|s| !s.is_empty());
                info.cgroup_version = text(&i, "CgroupVersion").filter(|s| !s.is_empty());
                info.rootless = i.get("SecurityOptions").and_then(Value::as_array).map(|o| {
                    o.iter()
                        .filter_map(Value::as_str)
                        .any(|s| s.contains("rootless"))
                });
            }
        }
        Ok(info)
    }

    fn image_present(&self, image: &str) -> Result<bool, EngineError> {
        let argv: Vec<OsString> = ["image", "inspect", "--format", "{{.Id}}", image]
            .iter()
            .map(OsString::from)
            .collect();
        match self.run(&argv, Duration::from_secs(30))? {
            (Some(0), _, _) => Ok(true),
            (Some(_), _, err) if err.to_ascii_lowercase().contains("no such image") => Ok(false),
            (Some(_), _, err) => Err(EngineError::Failed(first_line(&err))),
            (None, _, _) => Err(EngineError::Lost("the client was killed".into())),
        }
    }

    fn create(&self, spec: &CreateSpec) -> Result<String, EngineError> {
        // Env goes through a private file: the values stay out of argv, and a
        // key such as DOCKER_HOST can never steer the client itself.
        let env_path = if spec.env.is_empty() {
            None
        } else {
            std::fs::create_dir_all(&self.scratch)
                .map_err(|e| EngineError::NotSent(e.to_string()))?;
            let mut name = [0u8; 8];
            // SAFETY: getrandom writes into the buffer it is given.
            let rc = unsafe { libc::getrandom(name.as_mut_ptr().cast(), name.len(), 0) };
            if rc < 0 {
                return Err(EngineError::NotSent("no random bytes".into()));
            }
            let p = self.scratch.join(format!("env-{}", hex::encode(name)));
            let mut body = String::new();
            for (k, v) in &spec.env {
                body.push_str(&format!("{k}={v}\n"));
            }
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&p)
                .and_then(|mut f| f.write_all(body.as_bytes()))
                .map_err(|e| EngineError::NotSent(e.to_string()))?;
            Some(p)
        };
        let args = create_args(spec, env_path.as_deref().and_then(|p| p.to_str()));
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        let r = self.run(&argv, self.timeout);
        if let Some(p) = &env_path {
            let _ = std::fs::remove_file(p);
        }
        match r? {
            (Some(0), out, _) => {
                let id = out.trim().to_owned();
                if is_container_id(&id) {
                    Ok(id)
                } else {
                    // Created, and the ID is unusable: reconcile by label.
                    Err(EngineError::Lost(format!(
                        "create printed {id:?}, not a container ID"
                    )))
                }
            }
            (Some(_), _, err) => Err(EngineError::Failed(first_line(&err))),
            (None, _, _) => Err(EngineError::Lost("the client was killed".into())),
        }
    }

    fn start(&self, id: &str) -> Result<(), EngineError> {
        self.ok(&["start", id], self.timeout).map(|_| ())
    }

    fn stop(&self, id: &str, grace_secs: u64) -> Result<(), EngineError> {
        let t = grace_secs.to_string();
        self.ok(
            &["stop", "-t", &t, id],
            Duration::from_secs(grace_secs.saturating_add(30)),
        )
        .map(|_| ())
    }

    fn kill(&self, id: &str, signal: i32) -> Result<(), EngineError> {
        let s = signal.to_string();
        self.ok(&["kill", "--signal", &s, id], self.timeout)
            .map(|_| ())
    }

    fn exec(
        &self,
        id: &str,
        _request: &RequestId,
        argv: &[String],
    ) -> Result<ExecResult, EngineError> {
        let mut a: Vec<OsString> = vec!["exec".into(), id.into()];
        a.extend(argv.iter().map(OsString::from));
        match self.run(&a, self.timeout)? {
            (Some(0), _, _) => Ok(ExecResult {
                exit_code: 0,
                engine_error: None,
            }),
            (Some(code), _, err) => {
                let engine = err.contains("Error response from daemon")
                    || err.contains("Cannot connect to the Docker daemon")
                    || err.contains("OCI runtime exec failed");
                Ok(ExecResult {
                    exit_code: code,
                    engine_error: engine.then(|| first_line(&err)),
                })
            }
            (None, _, _) => Err(EngineError::Lost(
                "the client was killed by a signal".into(),
            )),
        }
    }

    fn inspect(&self, id: &str) -> Result<Option<ContainerState>, EngineError> {
        let argv: Vec<OsString> = ["inspect", "--type", "container", id]
            .iter()
            .map(OsString::from)
            .collect();
        match self.run(&argv, Duration::from_secs(30))? {
            (Some(0), out, _) => Ok(parse_inspect(&out)?.into_iter().next()),
            (Some(_), _, err) if is_no_such(&err) => Ok(None),
            (Some(_), _, err) => Err(EngineError::Failed(first_line(&err))),
            (None, _, _) => Err(EngineError::Lost("the client was killed".into())),
        }
    }

    fn list_by_label(&self, key: &str, value: &str) -> Result<Vec<ContainerState>, EngineError> {
        let filter = format!("label={key}={value}");
        self.list(&[
            "container",
            "ls",
            "-a",
            "-q",
            "--no-trunc",
            "--filter",
            &filter,
        ])
    }

    fn list_all(&self) -> Result<Vec<ContainerState>, EngineError> {
        self.list(&["container", "ls", "-a", "-q", "--no-trunc"])
    }

    fn remove(&self, id: &str, force: bool) -> Result<(), EngineError> {
        let argv: Vec<OsString> = if force {
            vec!["rm".into(), "-f".into(), "-v".into(), id.into()]
        } else {
            vec!["rm".into(), "-v".into(), id.into()]
        };
        match self.run(&argv, self.timeout)? {
            (Some(0), _, _) => Ok(()),
            // Already gone is the state the caller wanted.
            (Some(_), _, err) if is_no_such(&err) => Ok(()),
            (Some(_), _, err) => Err(EngineError::Failed(first_line(&err))),
            (None, _, _) => Err(EngineError::Lost("the client was killed".into())),
        }
    }

    fn logs(&self, id: &str, tail: Option<usize>) -> Result<Vec<String>, EngineError> {
        let mut argv: Vec<OsString> = vec!["logs".into()];
        if let Some(t) = tail {
            argv.push("--tail".into());
            argv.push(t.to_string().into());
        }
        argv.push(id.into());
        match self.run(&argv, Duration::from_secs(30))? {
            (Some(0), out, err) => {
                let mut lines = Vec::new();
                for l in out.lines().chain(err.lines()) {
                    lines.push(l.to_string());
                }
                Ok(lines)
            }
            (Some(_), _, err) if is_no_such(&err) => Ok(Vec::new()),
            (Some(_), _, err) => Err(EngineError::Failed(first_line(&err))),
            (None, _, _) => Err(EngineError::Lost("the client was killed".into())),
        }
    }
}

/// Read the JSON array `docker inspect` prints.
pub fn parse_inspect(json: &str) -> Result<Vec<ContainerState>, EngineError> {
    let v: Value = serde_json::from_str(json.trim())
        .map_err(|e| EngineError::Failed(format!("unreadable inspect output: {e}")))?;
    let items = v
        .as_array()
        .ok_or_else(|| EngineError::Failed("inspect did not print an array".into()))?;
    Ok(items.iter().map(container_from_json).collect())
}

fn container_from_json(c: &Value) -> ContainerState {
    let s = |v: &Value, path: &[&str]| -> Option<String> {
        let mut cur = v;
        for p in path {
            cur = cur.get(*p)?;
        }
        cur.as_str().map(str::to_owned)
    };
    let n = |path: &[&str]| -> Option<i64> {
        let mut cur = c;
        for p in path {
            cur = cur.get(*p)?;
        }
        cur.as_i64()
    };
    let b = |path: &[&str]| -> bool {
        let mut cur = c;
        for p in path {
            match cur.get(*p) {
                Some(x) => cur = x,
                None => return false,
            }
        }
        cur.as_bool().unwrap_or(false)
    };
    let strings = |path: &[&str]| -> Vec<String> {
        let mut cur = c;
        for p in path {
            match cur.get(*p) {
                Some(x) => cur = x,
                None => return vec![],
            }
        }
        cur.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let labels = c
        .get("Config")
        .and_then(|c| c.get("Labels"))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let started_at = s(c, &["State", "StartedAt"]).unwrap_or_default();
    let status = s(c, &["State", "Status"]).unwrap_or_default();
    let started = !started_at.is_empty() && !started_at.starts_with("0001-01-01");
    ContainerState {
        id: s(c, &["Id"]).unwrap_or_default(),
        name: s(c, &["Name"])
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_owned(),
        labels,
        running: b(&["State", "Running"]),
        started,
        exit_code: if started && status != "running" {
            n(&["State", "ExitCode"]).and_then(|x| i32::try_from(x).ok())
        } else {
            None
        },
        status,
        oom_killed: b(&["State", "OOMKilled"]),
        health: s(c, &["State", "Health", "Status"]).filter(|h| h != "none"),
        network_mode: s(c, &["HostConfig", "NetworkMode"]).unwrap_or_default(),
        privileged: b(&["HostConfig", "Privileged"]),
        memory_bytes: n(&["HostConfig", "Memory"]).unwrap_or(0).max(0) as u64,
        nano_cpus: n(&["HostConfig", "NanoCpus"]).unwrap_or(0).max(0) as u64,
        pids_limit: n(&["HostConfig", "PidsLimit"]).unwrap_or(0),
        binds: strings(&["HostConfig", "Binds"]),
        cap_add: strings(&["HostConfig", "CapAdd"]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> CreateSpec {
        CreateSpec {
            image: format!("acme/app@sha256:{}", "a".repeat(64)),
            argv: vec!["/bin/sleep".into(), "60".into()],
            env: BTreeMap::new(),
            labels: BTreeMap::from([("fastenv.owner".into(), "o".into())]),
            memory_bytes: Some(1 << 26),
            cpus: Some(0.5),
            pids: Some(64),
            bridge: false,
            name: None,
            mounts: vec![],
            ports: vec![],
        }
    }

    #[test]
    fn the_create_argv_has_no_privileged_flag_and_no_route() {
        let a = create_args(&spec(), Some("/p/env"));
        let joined = a.join(" ");
        for bad in [
            "--privileged",
            "--cap-add",
            "--device",
            "--pid",
            "--ipc",
            "--userns",
            "--uts",
            "--volume",
            "-v",
            "--mount",
            "--publish",
            "-p",
            "--user",
            "-u",
        ] {
            assert!(
                !a.iter()
                    .any(|t| t == bad || t.starts_with(&format!("{bad}="))),
                "{bad} in {joined}"
            );
        }
        assert!(!joined.contains("--network host"));
        assert!(joined.contains("--pull never"));
        assert!(joined.contains("--network none"));
        assert!(joined.contains("--security-opt no-new-privileges"));
        assert!(joined.contains("--memory 67108864"));
        assert!(joined.contains("--pids-limit 64"));
        assert!(joined.contains("--entrypoint /bin/sleep"));
        assert_eq!(a.last().map(String::as_str), Some("60"));
    }

    #[test]
    fn the_argv_is_exact_and_an_empty_command_keeps_the_image_default() {
        let mut s = spec();
        s.argv = vec![];
        let a = create_args(&s, None);
        assert!(!a.contains(&"--entrypoint".to_string()));
        assert_eq!(a.last().unwrap(), &s.image);
    }

    #[test]
    fn only_a_defeat_run_puts_a_container_on_a_bridge() {
        let mut s = spec();
        assert!(create_args(&s, None).join(" ").contains("--network none"));
        s.bridge = true;
        assert!(create_args(&s, None).join(" ").contains("--network bridge"));
    }

    #[test]
    fn inspect_output_reads_into_the_facts_the_adapter_uses() {
        let json = r#"[{"Id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Name":"/x",
          "State":{"Status":"exited","Running":false,"StartedAt":"2026-10-26T01:02:03Z","ExitCode":137,"OOMKilled":true},
          "Config":{"Labels":{"fastenv.owner":"o"}},
          "HostConfig":{"NetworkMode":"none","Privileged":false,"Memory":67108864,"NanoCpus":500000000,"PidsLimit":64}}]"#;
        let c = parse_inspect(json).unwrap();
        assert_eq!(c.len(), 1);
        let c = &c[0];
        assert!(is_container_id(&c.id));
        assert!(c.started && !c.running && c.oom_killed);
        assert_eq!(c.exit_code, Some(137));
        assert_eq!(c.network_mode, "none");
        assert_eq!(c.memory_bytes, 67108864);
        assert_eq!(c.labels["fastenv.owner"], "o");
        let created = r#"[{"Id":"bbbb","State":{"Status":"created","Running":false,"StartedAt":"0001-01-01T00:00:00Z","ExitCode":0},"Config":{"Labels":null},"HostConfig":{}}]"#;
        let c = &parse_inspect(created).unwrap()[0];
        assert!(!c.started, "a created container was never started");
        assert_eq!(c.exit_code, None, "a never-started container has no exit");
    }
}
