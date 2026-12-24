//! `ctx-continuation-qualification`: the end-to-end test of the first durable
//! continuation release, across real custody and recovery boundaries.
//!
//! One test stands up a **protected separate-identity deployment** — flowd as
//! its own system user, a worker account in `flowd-clients`, an intruder in
//! neither — inside a root container with an inner docker daemon, reusing
//! `clean-vm-install-test`'s own pattern
//! (`crates/flowd/tests/protected_install_support`). It then drives contextctl
//! through that deployment: the independent coding adapter
//! (`contextctl-coding`) runs as the worker account, and the authoritative
//! namespace is reached over the same authenticated TLS carrier any client
//! uses, with the worker's own scoped credential. The labelled developer
//! profile — the same-account deployment, cooperative authority only — runs
//! the same coding session in the same test, so what each deployment proves
//! stays separable.
//!
//! Every §13 case this release must survive is one named assertion here:
//! worker, executor and flowd crashes, publication retries, a cancellation
//! race, continuous intake, source and policy changes, portable workspace
//! recovery, and cross-scope access denied. [`Cases`] records each by name
//! with the deployment it ran in, prints the table, and refuses a run that
//! did not execute every declared case — so a case silently dropped fails
//! the test rather than disappearing from it.
//!
//! Where it runs: inside this project's own CI (root with
//! `nested_containers`), for real. Anywhere else [`sup::ContainerEnv::require`]
//! prints why and the test returns, recording the skip under its own name in
//! `FORGE_TEST_SKIP_LOG` — declared in `ci/skips.tsv`. It is never listed in
//! `ci/not-run-in-ci.tsv`: this test is meant to run in CI, not to be excused
//! from it.
//!
//! A failing case names itself: the recorder prints `case <name> (<deployment>)`
//! before running it, so a panic inside a support helper is attributed to the
//! case it happened in, and the end of the test prints the whole table.
//!
//! Out of scope here, and owned elsewhere: the preregistered workload, the
//! baselines and the with/without comparison that decide whether contextctl
//! *helps* (`ctx-continuation-evaluation`). This test proves the release
//! survives its custody and recovery boundaries; it makes no improvement
//! claim.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

// `clean-vm-install-test`'s protected install, unchanged: the throwaway
// prefix, the accounts, the real installer, the real daemons and the §3
// custody table. Included by path rather than copied, so one definition of
// the protected deployment serves both features.
#[path = "../../../ctl/crates/flowd/tests/protected_install_support/mod.rs"]
mod protected_install_support;

// The declared matrix, the deployment labels and the record of what ran.
mod continuation_e2e_cases;

use continuation_e2e_cases::{check, Cases, Outcome, DEVELOPER, PROTECTED};
use forge_flowd_client::{
    BeginExecutionOptions, ControlPlaneBudgets, FlowdAdminClient, FlowdClient, FlowdClientConfig,
    GrpcFlowdAdminClient, GrpcFlowdClient,
};
use forge_flowd_proto_grpc::pb::context_service_client::ContextServiceClient;
use forge_flowd_proto_grpc::pb::{
    CaptureEvent, CaptureRequest, CaptureResponse, ContextHandshakeRequest, ContextStatusRequest,
    ContextStatusResponse, PublishSourceRequest, PublishSourceResponse, ReadEvidenceRequest,
};
use forge_flowd_protocol::{BearerToken, Endpoint, ExecutionSpec, InstallProfile};
use protected_install_support as sup;
use serde_json::Value;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use sup::{gid_of, uid_of, Install};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::Code;

/// The namespace the worker's session is scoped to, and the one it is not.
const NS: &str = "alpha";
const OTHER_NS: &str = "beta";

/// The project the execution cases run under, and its two steps: one that
/// finishes at once, one that outlives any assertion so a crash or a cancel
/// can be injected while it runs.
const PROJECT: &str = "ctl";
const STEP_BUILD: (&str, &str) = ("build", "echo building");
const STEP_TEST: (&str, &str) = ("test", "sleep 300");

/// The gate flow file the seed commits to trunk and the pin the policy holds
/// for it (`flowd-gate-steps-from-pinned-flow-file`): the steps live only in
/// the file.
const GATE_FLOW_PATH: &str = ".forgectl/gate.yaml";

fn gate_flow() -> (String, forge_flowd_protocol::GateFlowPin) {
    forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, &[STEP_BUILD, STEP_TEST])
}

/// The `.forgectl.yaml` the project's seed commit carries. The gate is not
/// exercised here; the file exists because a registered project is expected
/// to have one.
const TRUNK_CONFIG: &str = "forge_protocol_version: 1\nci:\n  command: 'cargo test --workspace'\n";

/// A short control-plane call's ceiling. It bounds a wedged daemon, not a
/// speed: nothing here asserts how fast a call answers.
const RPC_BOUND: Duration = Duration::from_secs(120);
/// A call that runs a container.
const RUN_BOUND: Duration = Duration::from_secs(600);

/// Two dependency sets, one of which revalidates learned advice.
const LOCK_V1: &str = "version = 3\n\n[[package]]\nname = \"widgetlib\"\nversion = \"1.0.0\"\n";
const LOCK_V2: &str = "version = 3\n\n[[package]]\nname = \"widgetlib\"\nversion = \"2.0.0\"\n";
/// A credential in the session's dirty work. Retained as bytes, never
/// printed: the client log is scanned for it.
const SECRET: &str = "sk-e2e-not-a-real-credential-7731";

// --- who runs a client command -----------------------------------------

/// The account a client command runs as. In the protected deployment that is
/// the worker — a real second identity, in `flowd-clients` and nothing else;
/// in the developer deployment it is the account that runs this test, which
/// is also the owner of the store, which is exactly what that profile
/// advertises.
#[derive(Clone)]
enum Account {
    Worker { user: String, home: PathBuf },
    SameAccount { home: PathBuf },
}

impl Account {
    fn home(&self) -> &Path {
        match self {
            Account::Worker { home, .. } | Account::SameAccount { home } => home,
        }
    }

    fn user(&self) -> Option<&str> {
        match self {
            Account::Worker { user, .. } => Some(user),
            Account::SameAccount { .. } => None,
        }
    }

    fn command(&self, program: &Path) -> Command {
        match self {
            Account::Worker { user, home } => sup::as_user(
                user,
                home,
                program.to_str().expect("the program path is utf8"),
            ),
            Account::SameAccount { home } => {
                let mut cmd = Command::new(program);
                cmd.env("HOME", home);
                cmd
            }
        }
    }

    /// Hand `path` and everything under it to this account.
    fn own(&self, path: &Path) {
        if let Account::Worker { user, .. } = self {
            sup::chown_recursive(path, uid_of(user), gid_of(user));
        }
    }

    /// Write a file this account must then be able to read and rewrite.
    fn write(&self, path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the parent directory");
        }
        std::fs::write(path, content).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        self.own(path);
    }

    /// `git` in `dir`, as this account, with an identity of its own: the
    /// worker's HOME holds no git configuration, so the identity travels on
    /// the command line rather than depending on one.
    fn git(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        let mut cmd = self.command(Path::new("git"));
        cmd.args([
            "-c",
            "safe.directory=*",
            "-c",
            "user.name=ctx e2e",
            "-c",
            "user.email=ctx@e2e.invalid",
            "-c",
            "commit.gpgsign=false",
            "-C",
        ])
        .arg(dir)
        .args(args);
        let out = sup::run(&mut cmd);
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(format!(
                "git {:?} in {}: {}",
                args,
                dir.display(),
                sup::text(&out)
            ))
        }
    }

    fn git_ok(&self, dir: &Path, args: &[&str]) -> String {
        self.git(dir, args).unwrap_or_else(|e| panic!("{e}"))
    }
}

// --- the independent coding adapter ------------------------------------

/// One coding session, driven only through the `contextctl-coding` binary:
/// no library call, so what this test proves is what an independent harness
/// can reach. Every byte the client prints is kept, so the log scan sees all
/// of it.
struct Adapter {
    bin: PathBuf,
    config: PathBuf,
    /// The session's workspace.
    work: PathBuf,
    /// The repository a destroyed workspace is rebuilt from.
    origin: PathBuf,
    store: PathBuf,
    account: Account,
    log: RefCell<String>,
}

impl Adapter {
    /// A coding session for `account`, rooted under `base`: a repository with
    /// one source file and a lockfile, a clone of it to work in, and an
    /// initialised store. Everything belongs to the account that will drive
    /// it, as it would in the deployment being modelled.
    fn new(bin: &Path, base: &Path, account: Account) -> Adapter {
        std::fs::create_dir_all(base).expect("create the session base");
        sup::chmod(base, 0o755);
        let origin = base.join("origin");
        let work = base.join("work");
        account.write(
            &origin.join("src/billing.rs"),
            "pub fn total(t: u64) -> u64 {\n    t\n}\n",
        );
        account.write(&origin.join("Cargo.lock"), LOCK_V1);
        account.own(base);
        account.git_ok(&origin, &["init", "-q", "-b", "main"]);
        account.git_ok(&origin, &["add", "-A"]);
        account.git_ok(&origin, &["commit", "-q", "-m", "init"]);
        account.own(&origin);
        account.git_ok(
            base,
            &[
                "clone",
                "-q",
                origin.to_str().expect("utf8"),
                work.to_str().expect("utf8"),
            ],
        );
        account.own(base);
        let adapter = Adapter {
            bin: bin.to_path_buf(),
            config: base.join("coding.json"),
            work,
            origin,
            store: base.join("store"),
            account,
            log: RefCell::new(String::new()),
        };
        adapter
            .run(&[
                "init",
                "--root",
                adapter.work.to_str().expect("utf8"),
                "--store",
                adapter.store.to_str().expect("utf8"),
            ])
            .expect("the adapter initialises its own configuration and store");
        adapter.account.own(base);
        adapter
    }

    /// Run one adapter command. `Ok` is its JSON on stdout, `Err` is the one
    /// JSON object it prints on stderr as text.
    fn run(&self, args: &[&str]) -> Result<Value, String> {
        let mut cmd = self.account.command(&self.bin);
        cmd.arg("--config").arg(&self.config).args(args);
        let out = sup::run(&mut cmd);
        let text = sup::text(&out);
        self.log.borrow_mut().push_str(&text);
        if out.status.success() {
            Ok(serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
        } else {
            Err(text)
        }
    }

    fn log(&self) -> String {
        self.log.borrow().clone()
    }

    /// The journal segments the store keeps, newest last.
    fn segments(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.parent().is_some_and(|d| d.ends_with("events/commits")) {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.store, &mut out);
        out.sort();
        out
    }

    /// Record one session event and return the capture position it took.
    fn record(&self, text: &str) -> Result<u64, String> {
        let v = self.run(&["record", text])?;
        v["capture_pos"]
            .as_u64()
            .ok_or_else(|| format!("record printed no capture_pos: {v}"))
    }
}

// --- the protected deployment ------------------------------------------

/// The running protected deployment: the install, the daemons, the project
/// an attempt can run against, and the credentials this test drives it with.
struct Deployment {
    /// Declared before the install, because fields drop in declaration
    /// order: the daemon is stopped and reaped before the install removes
    /// the account it runs as. That holds on the panic path too, where
    /// nothing called `stop()` first.
    flowd: sup::Daemon,
    install: Install,
    installation: String,
    operator: String,
    /// Every context action, scoped to [`NS`] only.
    worker_token: String,
    /// The same actions, scoped to [`OTHER_NS`]: the cross-scope principal.
    other_token: String,
    /// Execution actions, scoped to [`PROJECT`].
    exec_token: String,
    /// The adapter binary, installed where the worker account can run it.
    adapter_bin: PathBuf,
    /// A commit in the registered project's repository an attempt can run
    /// against.
    head: String,
}

const CONTEXT_ACTIONS: &[&str] = &[
    "server.info",
    "context.read",
    "context.capture",
    "context.publish",
    "context.stage",
    "context.status",
];

impl Deployment {
    /// Install, start and enrol. Panics rather than returning an error: a
    /// deployment that cannot be stood up is not a failing case, it is a
    /// failing test.
    async fn start() -> Deployment {
        let mut install = Install::protected("ctxe2e");
        let (bare, head) = seed_project(&install);
        // `bare` is the registered project's repository and nothing else: the
        // gate is not exercised here, so it is named in the policy and then
        // only ever reached by flowd itself.
        install.write_policy(&[sup::ProjectSpec {
            project_id: PROJECT.into(),
            repository: bare.clone(),
            gate_flow: gate_flow().1,
            trusted_executor: None,
        }]);
        // The worker account runs the adapter from the install's own bin
        // directory, root-owned and world-executable, never from the build
        // tree it has no business reaching into.
        let adapter_bin = install.prefix.join("usr/local/bin/contextctl-coding");
        std::fs::copy(
            &*std::env::var("CARGO_BIN_EXE_contextctl-coding")
                .unwrap()
                .leak(),
            &adapter_bin,
        )
        .expect("install the coding adapter into the protected prefix");
        sup::chmod(&adapter_bin, 0o755);
        let operator = install.bootstrap_token();
        install.start_watchdog();
        let flowd = install.start_flowd_ready();
        let installation = install.installation.clone();
        let mut deployment = Deployment {
            flowd,
            install,
            installation,
            operator,
            worker_token: String::new(),
            other_token: String::new(),
            exec_token: String::new(),
            adapter_bin,
            head,
        };
        let admin = deployment.admin().await;
        let actions = |names: &[&str]| names.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let enrol = |id: &'static str, names: Vec<String>, scope: &'static str| {
            let admin = &admin;
            async move {
                let (_, _, token) = admin
                    .enroll_controller(
                        id.to_string(),
                        names,
                        Some(scope.to_string()),
                        None,
                        false,
                        3600,
                        7200,
                    )
                    .await
                    .unwrap_or_else(|e| panic!("enrol {id}: {e}"));
                token.as_str().to_string()
            }
        };
        deployment.worker_token = enrol("ctx-worker", actions(CONTEXT_ACTIONS), NS).await;
        deployment.other_token = enrol("ctx-other", actions(CONTEXT_ACTIONS), OTHER_NS).await;
        deployment.exec_token = enrol(
            "exec-worker",
            actions(&[
                "server.info",
                "run.submit",
                "operation.read",
                "operation.cancel",
            ]),
            PROJECT,
        )
        .await;
        deployment
    }

    fn config(&self, token: &str, timeout: Duration) -> FlowdClientConfig {
        FlowdClientConfig {
            endpoint: Endpoint {
                address: self.install.endpoint(),
                installation: self.installation.clone(),
                trust: "ctx-e2e-ca".to_string(),
                session: "ctx-e2e".to_string(),
            },
            ca_cert_pem: Some(self.install.ca_pem()),
            tls_domain: Some("localhost".to_string()),
            bearer_token: Some(BearerToken::new(token)),
            request_timeout: timeout,
            stream_idle_timeout: Duration::from_secs(60),
            tls_config: None,
        }
    }

    fn budgets(&self) -> ControlPlaneBudgets {
        ControlPlaneBudgets {
            control_rpc_deadline_secs: Install::CONTROL_RPC_DEADLINE_SECS,
            ..Default::default()
        }
    }

    async fn admin(&self) -> GrpcFlowdAdminClient {
        GrpcFlowdAdminClient::connect_with_budgets(
            &self.config(&self.operator, RPC_BOUND),
            &self.budgets(),
        )
        .await
        .expect("the operator's administrative client connects")
    }

    /// The context service, over the real TLS carrier, as whoever holds
    /// `token`.
    async fn context(&self, token: &str) -> Ctx {
        let channel =
            forge_flowd_client::connect_channel(&self.config(token, RPC_BOUND), &self.budgets())
                .await
                .expect("the context channel connects");
        ContextServiceClient::with_interceptor(channel, Bearer(token.to_string()))
    }

    /// The execution service as the worker session scoped to the project.
    async fn executor(&self) -> GrpcFlowdClient {
        GrpcFlowdClient::connect_with_budgets(
            &self.config(&self.exec_token, RUN_BOUND),
            &self.budgets(),
        )
        .await
        .expect("the execution client connects")
    }

    /// A coding session for the worker account, under its own home.
    fn worker_adapter(&self, name: &str) -> Adapter {
        let home = self.install.worker_home.clone();
        Adapter::new(
            &self.adapter_bin,
            &home.join(name),
            Account::Worker {
                user: self.install.accounts.worker.clone(),
                home,
            },
        )
    }

    /// The labelled developer profile: the same adapter, same account as this
    /// test, store opened directly.
    fn developer_adapter(&self, name: &str) -> Adapter {
        let home = forge_core::test_home::scratch_home().join("developer");
        std::fs::create_dir_all(&home).expect("create the developer home");
        Adapter::new(
            Path::new(
                &*std::env::var("CARGO_BIN_EXE_contextctl-coding")
                    .unwrap()
                    .leak(),
            ),
            &home.join(name),
            Account::SameAccount { home },
        )
    }

    fn worker(&self) -> Account {
        Account::Worker {
            user: self.install.accounts.worker.clone(),
            home: self.install.worker_home.clone(),
        }
    }

    fn intruder(&self) -> Account {
        Account::Worker {
            user: self.install.accounts.intruder.clone(),
            home: self.install.intruder_home.clone(),
        }
    }

    /// SIGKILL the daemon and start it again on the same state, as a restart
    /// after a crash does.
    fn crash_and_restart_flowd(&mut self) {
        self.flowd.kill();
        self.flowd = self.install.start_flowd_ready();
    }

    fn spec(&self) -> ExecutionSpec {
        ExecutionSpec {
            project_id: PROJECT.into(),
            source_oid: self.head.clone(),
            ..ExecutionSpec::default()
        }
    }
}

/// The bearer credential every context call carries.
#[derive(Clone)]
struct Bearer(String);

impl tonic::service::Interceptor for Bearer {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        let value = format!("Bearer {}", self.0)
            .parse()
            .map_err(|_| tonic::Status::internal("the bearer credential is not a header value"))?;
        req.metadata_mut().insert("authorization", value);
        Ok(req)
    }
}

type Ctx = ContextServiceClient<InterceptedService<Channel, Bearer>>;

/// The registered project: a bare repository owned by `flowd` and readable by
/// the worker group, with a seed commit on trunk and one feature commit on an
/// allowed staging ref for an attempt to run against.
fn seed_project(install: &Install) -> (PathBuf, String) {
    let bare = install.prefix.join("var/lib/flowd/project.git");
    std::fs::create_dir_all(&bare).expect("create the bare repository");
    sup::run_ok(sup::git_cmd().args(["init", "-q", "--bare"]).arg(&bare));
    sup::git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let seed = install.prefix.join("seed");
    std::fs::create_dir_all(&seed).expect("create the seed checkout");
    sup::git(&seed, &["init", "-q", "-b", "main"]);
    sup::write_file(&seed.join("README.md"), "# ctx-e2e\n");
    sup::write_file(&seed.join(".forgectl.yaml"), TRUNK_CONFIG);
    std::fs::create_dir_all(seed.join(".forgectl")).expect("create the gate flow directory");
    sup::write_file(&seed.join(GATE_FLOW_PATH), &gate_flow().0);
    sup::git(&seed, &["add", "-A"]);
    sup::git(&seed, &["commit", "-q", "-m", "initial"]);
    sup::git(
        &seed,
        &[
            "push",
            "-q",
            bare.to_str().expect("utf8"),
            "main:refs/heads/main",
        ],
    );
    sup::write_file(&seed.join("work.txt"), "the attempt's commit\n");
    sup::git(&seed, &["add", "-A"]);
    sup::git(&seed, &["commit", "-q", "-m", "feature"]);
    let head = sup::git(&seed, &["rev-parse", "HEAD"]);
    sup::git(
        &seed,
        &[
            "push",
            "-q",
            bare.to_str().expect("utf8"),
            &format!("{head}:refs/heads/staging/feature"),
        ],
    );
    sup::chown_recursive(&bare, uid_of("flowd"), gid_of("flowd-clients"));
    sup::run_ok(Command::new("sh").arg("-c").arg(format!(
        "find {b} -type d -exec chmod 0750 {{}} + && find {b} -type f -exec chmod 0640 {{}} +",
        b = bare.display()
    )));
    (bare, head)
}

// --- helpers over the context service ----------------------------------

fn publish_request(source_id: &str, content: &[u8], key: &str) -> PublishSourceRequest {
    PublishSourceRequest {
        namespace: NS.into(),
        source_id: source_id.into(),
        content: content.to_vec(),
        idempotency_key: key.into(),
        ..Default::default()
    }
}

async fn publish(
    ctx: &mut Ctx,
    req: PublishSourceRequest,
) -> Result<PublishSourceResponse, String> {
    ctx.publish_source(req)
        .await
        .map(|r| r.into_inner())
        .map_err(|e| format!("publish_source: {} ({})", e.message(), e.code()))
}

async fn status_of(ctx: &mut Ctx, namespace: &str) -> Result<ContextStatusResponse, String> {
    ctx.status(ContextStatusRequest {
        namespace: namespace.into(),
    })
    .await
    .map(|r| r.into_inner())
    .map_err(|e| format!("status: {} ({})", e.message(), e.code()))
}

async fn read_source(ctx: &mut Ctx, source_id: &str) -> Result<(Vec<u8>, String), String> {
    ctx.read_evidence(ReadEvidenceRequest {
        namespace: NS.into(),
        selector: format!("source:{source_id}"),
    })
    .await
    .map(|r| {
        let r = r.into_inner();
        (r.content, r.revision)
    })
    .map_err(|e| format!("read_evidence: {} ({})", e.message(), e.code()))
}

/// One capture admission: `seqs` of `producer`'s `incarnation`, in order.
async fn capture(
    ctx: &mut Ctx,
    stream: &str,
    producer: &str,
    incarnation: u64,
    seqs: &[u64],
) -> Result<CaptureResponse, String> {
    let events = seqs
        .iter()
        .map(|sequence| CaptureEvent {
            producer: producer.into(),
            incarnation,
            sequence: *sequence,
            source_time: *sequence,
            payload: format!("{producer}/{incarnation}/{sequence}").into_bytes(),
        })
        .collect();
    ctx.capture(CaptureRequest {
        namespace: NS.into(),
        stream: stream.into(),
        adapter: None,
        events,
    })
    .await
    .map(|r| r.into_inner())
    .map_err(|e| format!("capture: {} ({})", e.message(), e.code()))
}

/// The real uid a running process has, from `/proc`.
fn process_uid(pid: u32) -> Result<u32, String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|e| format!("read /proc/{pid}/status: {e}"))?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().next().map(str::to_string))
        .and_then(|uid| uid.parse().ok())
        .ok_or_else(|| format!("no Uid line for pid {pid}"))
}

/// Whether `user` is a member of `group` in `/etc/group`.
fn in_group(user: &str, group: &str) -> bool {
    std::fs::read_to_string("/etc/group")
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split(':').next() == Some(group))
        .any(|l| {
            l.split(':')
                .nth(3)
                .unwrap_or_default()
                .split(',')
                .any(|m| m == user)
        })
}

/// `program path` run by `account`, expected to be refused by the kernel.
fn refused(account: &Account, program: &str, path: &Path) -> Outcome {
    let mut cmd = account.command(Path::new(program));
    cmd.arg(path);
    let out = sup::run(&mut cmd);
    let text = sup::text(&out);
    check(
        !out.status.success() && text.contains("Permission denied"),
        format!(
            "{} reached {} with {program}: {text}",
            account.user().unwrap_or("this account"),
            path.display()
        ),
    )
}

// --- the cases ---------------------------------------------------------

/// flowd runs as its own system user, every §3 path has its documented owner
/// and mode, the socket admits only the worker group, the worker is in
/// `flowd-clients` and not in `docker`, and the context service came up in
/// that deployment and says which custody it guarantees.
async fn protected_separate_identity(d: &Deployment) -> Outcome {
    for (rel, owner, group, mode) in sup::SECTION_3_TABLE {
        let path = d.install.prefix.join(rel);
        let (uid, gid, found) = sup::stat(&path);
        check(
            (uid, gid, found) == (uid_of(owner), gid_of(group), *mode),
            format!("{rel}: expected {owner}:{group} {mode:04o}, found {uid}:{gid} {found:04o}"),
        )?;
    }
    let running_as = process_uid(d.flowd.pid())?;
    check(
        running_as == uid_of("flowd") && running_as != 0,
        format!("flowd runs as uid {running_as}, not as its own non-root account"),
    )?;
    let (uid, gid, mode) = sup::stat(&d.install.socket());
    check(
        (uid, gid) == (uid_of("flowd"), gid_of("flowd-clients")),
        "the socket is not owned by flowd and the worker group",
    )?;
    check(
        mode & 0o007 == 0,
        format!("socket mode {mode:04o} is world-accessible"),
    )?;
    let worker = d.install.accounts.worker.clone();
    check(
        in_group(&worker, "flowd-clients"),
        "the worker is not in flowd-clients",
    )?;
    check(
        !in_group(&worker, "docker") && !in_group(&worker, "flowd"),
        "the worker holds a group it must not",
    )?;
    let output = d.flowd.output();
    check(
        output.contains("install profile: protected"),
        format!("flowd did not qualify as protected:\n{output}"),
    )?;
    check(
        !output.contains("context service disabled"),
        format!("the context service did not open its root:\n{output}"),
    )?;
    let mut ctx = d.context(&d.worker_token).await;
    let handshake = ctx
        .handshake(ContextHandshakeRequest {
            protocol_version: 1,
            capabilities: vec!["capture/1".into(), "publish_source/1".into()],
        })
        .await
        .map_err(|e| format!("handshake: {} ({})", e.message(), e.code()))?
        .into_inner();
    check(
        handshake.install_profile == InstallProfile::Protected.as_str(),
        format!(
            "the service reports profile {:?}",
            handshake.install_profile
        ),
    )?;
    check(
        handshake.unsupported.is_empty(),
        format!(
            "the service refused capabilities: {:?}",
            handshake.unsupported
        ),
    )?;
    check(
        handshake
            .guarantees
            .iter()
            .any(|g| g.name == "store_custody"),
        "a protected deployment must guarantee store custody",
    )
}

/// The independent coding adapter, run by the worker account inside the
/// protected deployment, captures a session and checkpoints it; what the
/// session makes authoritative goes through the service on the worker's own
/// scoped credential and reads back byte for byte; and the authoritative copy
/// lives in the service account's custody, not the worker's.
async fn coding_adapter_drives_the_protected_deployment(d: &Deployment) -> Outcome {
    let adapter = d.worker_adapter("session");
    let scope = adapter.run(&["scope"])?;
    check(
        scope["commit"].as_str().is_some_and(|c| c.len() == 40),
        format!("the adapter resolved no commit: {scope}"),
    )?;
    check(
        adapter.record("goal: total includes tax")? == 1,
        "the first captured event did not take position 1",
    )?;
    let output = adapter
        .work
        .parent()
        .unwrap_or(&adapter.work)
        .join("test-output.txt");
    adapter.account.write(&output, "test result: 12 passed\n");
    let evidence = adapter.run(&[
        "evidence",
        "--command",
        "cargo test -p billing",
        "--image",
        "sha256:e2e",
        "--output-file",
        output.to_str().expect("utf8"),
        "--exit-code",
        "0",
        "--producer",
        "runner",
    ])?;
    let evidence_digest = evidence["evidence_digest"]
        .as_str()
        .ok_or_else(|| format!("no evidence digest: {evidence}"))?
        .to_string();
    let checkpoint = adapter.run(&["checkpoint"])?;
    let checkpoint_digest = checkpoint["digest"]
        .as_str()
        .ok_or_else(|| format!("no checkpoint digest: {checkpoint}"))?
        .to_string();

    let mut ctx = d.context(&d.worker_token).await;
    let content = serde_json::to_vec(&serde_json::json!({
        "checkpoint": checkpoint_digest,
        "evidence": evidence_digest,
        "commit": scope["commit"],
    }))
    .map_err(|e| e.to_string())?;
    let published = publish(
        &mut ctx,
        publish_request("coding-session", &content, "coding-session-1"),
    )
    .await?;
    let (bytes, revision) = read_source(&mut ctx, "coding-session").await?;
    check(
        bytes == content,
        "the service did not return the published bytes",
    )?;
    check(
        revision == published.revision,
        format!(
            "read revision {revision} is not the published {}",
            published.revision
        ),
    )?;
    // The session's own capture stream, through the service, under the
    // adapter's producer name.
    let view = capture(&mut ctx, "coding-session", "harness", 1, &[1, 2]).await?;
    check(
        view.outcomes.iter().all(|o| o.kind == "accepted") && view.accepted >= 2,
        format!("the service did not accept the session's events: {view:?}"),
    )?;
    // Custody: the authoritative store is the service account's, and the
    // store the adapter opens directly is the worker's own.
    let namespaces = d.install.prefix.join("var/lib/flowd/context");
    let (uid, _, mode) = sup::stat(&namespaces);
    check(
        uid == uid_of("flowd") && mode & 0o077 == 0,
        format!("the authoritative store is {uid}:{mode:04o}, not the service account's alone"),
    )?;
    let (store_uid, _, _) = sup::stat(&adapter.store);
    check(
        store_uid == uid_of(&d.install.accounts.worker),
        "the session store the adapter opened is not the worker's own",
    )
}

/// A worker process killed mid-append leaves a torn journal tail: the next
/// process trims exactly that tail, keeps every acknowledged event and
/// continues at the next position. Through the service, the same session's
/// events re-offered after the crash are duplicates at their original
/// positions, and a hole left by a crash is reported, never silently closed.
async fn worker_crash_recovered(d: &Deployment) -> Outcome {
    let adapter = d.worker_adapter("worker-crash");
    adapter.record("goal: total includes tax")?;
    adapter.record("tried: inline tax")?;
    let segment = adapter
        .segments()
        .pop()
        .ok_or("the session store kept no journal segment")?;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .map_err(|e| format!("open {}: {e}", segment.display()))?;
    std::io::Write::write_all(&mut file, b"{\"sequence\":99,\"torn").map_err(|e| e.to_string())?;
    drop(file);
    let after = adapter.record("after the crash")?;
    check(
        after == 3,
        format!("expected position 3 after trimming the torn tail, got {after}"),
    )?;

    let mut ctx = d.context(&d.worker_token).await;
    let first = capture(&mut ctx, "worker-crash", "harness", 1, &[1, 2, 3]).await?;
    check(
        first.outcomes.iter().all(|o| o.kind == "accepted"),
        format!("the service refused the first admission: {first:?}"),
    )?;
    let positions: Vec<u64> = first.outcomes.iter().map(|o| o.capture_pos).collect();
    let again = capture(&mut ctx, "worker-crash", "harness", 1, &[3]).await?;
    check(
        again.outcomes.first().map(|o| o.kind.as_str()) == Some("duplicate"),
        format!("an event re-offered after the crash was not a duplicate: {again:?}"),
    )?;
    check(
        again.outcomes.first().map(|o| o.capture_pos) == positions.last().copied(),
        format!("the duplicate took a new position: {again:?}"),
    )?;
    check(
        again.accepted == first.accepted,
        format!("the re-offer moved the frontier: {again:?}"),
    )?;
    let restarted = capture(&mut ctx, "worker-crash", "harness", 2, &[1]).await?;
    check(
        restarted.outcomes.iter().all(|o| o.kind == "accepted"),
        format!("the restarted worker's first event was refused: {restarted:?}"),
    )?;
    let hole = capture(&mut ctx, "worker-crash", "harness", 2, &[5]).await?;
    check(
        !hole.gaps.is_empty() && hole.gaps.iter().any(|g| g.contains("harness")),
        format!("a hole in the restarted worker's sequence was not reported: {hole:?}"),
    )?;
    check(
        hole.lost == 0,
        format!("the service reported lost events: {hole:?}"),
    )
}

/// A publication retried under the same idempotency key is replayed, not
/// repeated: one revision, one commit, and the namespace head where it was.
/// The same key with other content, and a stale expected revision, are
/// refused rather than becoming a second effect.
async fn publication_retry_idempotent(d: &Deployment) -> Outcome {
    let mut ctx = d.context(&d.worker_token).await;
    let mut request = publish_request("retry-notes", b"first draft", "retry-1");
    request.expect_absent = true;
    let one = publish(&mut ctx, request.clone()).await?;
    check(
        !one.replayed,
        "the first publication was reported as a replay",
    )?;
    let head = status_of(&mut ctx, NS).await?.head_commit_seq;
    let again = publish(&mut ctx, request.clone()).await?;
    check(again.replayed, "the retry was not reported as a replay")?;
    check(
        (again.revision.clone(), again.commit_seq) == (one.revision.clone(), one.commit_seq),
        format!("the retry landed as a different publication: {again:?} vs {one:?}"),
    )?;
    check(
        status_of(&mut ctx, NS).await?.head_commit_seq == head,
        "the retry moved the namespace head",
    )?;
    let mut conflicting = publish_request("retry-notes", b"something else", "retry-1");
    conflicting.expect_absent = true;
    let code = ctx
        .publish_source(conflicting)
        .await
        .map(|_| Code::Ok)
        .unwrap_or_else(|e| e.code());
    check(
        code == Code::Aborted,
        format!("the same key with other content answered {code}"),
    )?;
    let mut stale = publish_request("retry-notes", b"third draft", "retry-2");
    stale.expected_revision = "0".repeat(32);
    let code = ctx
        .publish_source(stale)
        .await
        .map(|_| Code::Ok)
        .unwrap_or_else(|e| e.code());
    check(
        code == Code::Aborted,
        format!("a stale expected revision answered {code}"),
    )?;
    let mut next = publish_request("retry-notes", b"second draft", "retry-3");
    next.expected_revision = one.revision.clone();
    let two = publish(&mut ctx, next).await?;
    check(
        two.revision != one.revision,
        "a correct expected revision did not move the head",
    )
}

/// Continuous intake: admissions keep arriving while reads of the same
/// namespace are in flight, and every acknowledged event is accounted for —
/// no gap, nothing lost, and the frontier is exactly what was admitted.
async fn continuous_intake_under_reads(d: &Deployment) -> Outcome {
    let mut writer = d.context(&d.worker_token).await;
    let mut reader = d.context(&d.worker_token).await;
    publish(
        &mut writer,
        publish_request("intake-notes", b"read me while intake runs", "intake-1"),
    )
    .await?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reads = {
        let stop = std::sync::Arc::clone(&stop);
        tokio::spawn(async move {
            let mut done: u64 = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if read_source(&mut reader, "intake-notes").await.is_err() {
                    return Err("a read failed while intake was running".to_string());
                }
                if status_of(&mut reader, NS).await.is_err() {
                    return Err("a status call failed while intake was running".to_string());
                }
                done += 1;
            }
            Ok(done)
        })
    };
    const BATCHES: u64 = 12;
    const PER_BATCH: u64 = 5;
    let mut last = 0;
    for batch in 0..BATCHES {
        let seqs: Vec<u64> = (1..=PER_BATCH).map(|s| batch * PER_BATCH + s).collect();
        let view = capture(&mut writer, "intake", "harness", 1, &seqs).await?;
        check(
            view.outcomes.iter().all(|o| o.kind == "accepted"),
            format!("batch {batch} was not accepted in full: {view:?}"),
        )?;
        check(
            view.accepted > last,
            format!("the frontier did not advance on batch {batch}: {view:?}"),
        )?;
        check(
            view.gaps.is_empty() && view.lost == 0,
            format!("batch {batch} left a gap or lost an event: {view:?}"),
        )?;
        last = view.accepted;
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let served = reads
        .await
        .map_err(|e| format!("the reader task failed: {e}"))??;
    check(
        served > 0,
        "no read completed while intake was running, so nothing was concurrent",
    )?;
    check(
        last == BATCHES * PER_BATCH,
        format!(
            "{last} events acknowledged, {} admitted",
            BATCHES * PER_BATCH
        ),
    )
}

/// The continuation contract itself, in whichever deployment drives it: an
/// interrupted session with uncommitted work resumes at a captured boundary
/// with both frontiers and its tail, a prerequisite the requirements do not
/// carry is reported by name instead of being assumed, the destroyed
/// workspace is rebuilt with the exact work it had, a boundary past capture
/// is refused rather than guessed, and the credential in the dirty work is
/// retained as bytes and never printed.
fn continuation_cycle(adapter: &Adapter) -> Outcome {
    adapter.account.write(
        &adapter.work.join("src/billing.rs"),
        "pub fn total(t: u64) -> u64 {\n    t + t / 10\n}\n",
    );
    adapter.account.write(
        &adapter.work.join("local.env"),
        &format!("TOKEN={SECRET}\n"),
    );
    let scope = adapter.run(&["scope"])?;
    check(
        scope["dirty_digest"].is_string(),
        format!("the dirty work was not resolved: {scope}"),
    )?;
    check(
        adapter.record("goal: total includes tax")? == 1,
        "the session's first event did not take position 1",
    )?;
    // The session's authoritative command result, bound to this exact
    // workspace and to a producer the configuration trusts.
    let output = adapter.store.with_file_name("test-output.txt");
    adapter.account.write(&output, "test result: 12 passed\n");
    let evidence = adapter.run(&[
        "evidence",
        "--command",
        "cargo test -p billing",
        "--image",
        "sha256:e2e",
        "--output-file",
        output.to_str().expect("utf8"),
        "--exit-code",
        "0",
        "--producer",
        "runner",
    ])?;
    let evidence_digest = evidence["evidence_digest"]
        .as_str()
        .ok_or_else(|| format!("no evidence digest: {evidence}"))?
        .to_string();
    check(
        evidence["capture_pos"] == 2,
        format!("the evidence was not captured in the session: {evidence}"),
    )?;
    let checkpoint = adapter.run(&["checkpoint"])?;
    check(
        checkpoint["prefix"] == 2,
        format!("the checkpoint does not cover the session so far: {checkpoint}"),
    )?;
    // Requirements that omit the session's own result evidence: the portable
    // profile must report the missing prerequisite, not claim a recovery.
    let incomplete_path = adapter.store.with_file_name("requirements-incomplete.json");
    let incomplete = adapter.run(&["snapshot"])?;
    adapter
        .account
        .write(&incomplete_path, &incomplete.to_string());
    check(
        adapter.record("interrupted: executor killed")? == 3,
        "the interruption was not captured after the checkpoint",
    )?;
    let without = adapter.run(&[
        "resume",
        "--boundary",
        "3",
        "--requirements",
        incomplete_path.to_str().expect("utf8"),
    ])?;
    check(
        without["available"] == false,
        format!("an incomplete recovery was offered as available: {without}"),
    )?;
    check(
        without["unavailable"].as_array().is_some_and(|u| {
            u.iter()
                .any(|r| r.as_str() == Some("MissingArtifact(ResultEvidence)"))
        }),
        format!("the missing prerequisite was not named: {without}"),
    )?;
    // The complete requirements, and only then is the workspace destroyed.
    let requirements_path = adapter.store.with_file_name("requirements.json");
    let requirements = adapter.run(&["snapshot", "--evidence", &evidence_digest])?;
    adapter
        .account
        .write(&requirements_path, &requirements.to_string());
    std::fs::remove_dir_all(&adapter.work)
        .map_err(|e| format!("destroy {}: {e}", adapter.work.display()))?;
    let resumed = adapter.run(&[
        "resume",
        "--boundary",
        "3",
        "--requirements",
        requirements_path.to_str().expect("utf8"),
    ])?;
    check(
        resumed["available"] == true,
        format!("the continuation was not available: {resumed}"),
    )?;
    check(
        resumed["receipt"]["capture_frontier"] == 3,
        format!("capture frontier: {resumed}"),
    )?;
    check(
        resumed["receipt"]["coverage_frontier"] == 2,
        format!("coverage frontier: {resumed}"),
    )?;
    check(
        resumed["tail"].as_array().map(Vec::len) == Some(1),
        format!("the tail beyond the checkpoint: {resumed}"),
    )?;
    check(
        resumed["tail"][0]["text"] == "interrupted: executor killed",
        format!("the tail is not the interrupted session's: {resumed}"),
    )?;
    let destination = adapter.store.with_file_name("restored");
    let restored = adapter.run(&[
        "restore",
        "--requirements",
        requirements_path.to_str().expect("utf8"),
        "--clone-from",
        adapter.origin.to_str().expect("utf8"),
        "--dest",
        destination.to_str().expect("utf8"),
    ])?;
    check(
        restored["dirty_digest"] == scope["dirty_digest"],
        format!("the restored workspace holds other work: {restored}"),
    )?;
    check(
        restored["commit"] == scope["commit"],
        format!("the restored workspace is at another commit: {restored}"),
    )?;
    check(
        std::fs::read_to_string(destination.join("local.env"))
            .unwrap_or_default()
            .contains(SECRET),
        "the restored workspace lost the retained untracked file",
    )?;
    let beyond = adapter.run(&[
        "resume",
        "--boundary",
        "9",
        "--requirements",
        requirements_path.to_str().expect("utf8"),
    ]);
    check(
        match &beyond {
            Ok(v) => v["available"] == false,
            Err(_) => true,
        },
        format!("a boundary beyond capture was composed: {beyond:?}"),
    )?;
    let log = adapter.log();
    check(
        log.contains("interrupted: executor killed"),
        "the client never reported the interruption it captured",
    )?;
    check(
        !log.contains(SECRET),
        "the client log printed restricted content from the dirty work",
    )
}

/// A source change: an approach this session learned had failed is current
/// advice until the dependency it depended on moves, and then it asks for
/// revalidation instead of being delivered as current.
fn advice_revalidates(adapter: &Adapter) -> Outcome {
    adapter.run(&[
        "fail",
        "half-up",
        "half-up rounding panics on the tax total",
        "--deps",
        "widgetlib",
    ])?;
    let advice = adapter.run(&["advice"])?;
    check(
        advice[0]["status"]["status"] == "applicable",
        format!("the recorded approach is not applicable here: {advice}"),
    )?;
    adapter
        .account
        .write(&adapter.work.join("Cargo.lock"), LOCK_V2);
    let advice = adapter.run(&["advice"])?;
    check(
        advice[0]["status"]["status"] == "revalidate_first",
        format!("a changed dependency was still delivered as current: {advice}"),
    )?;
    check(
        advice[0]["status"]["reasons"][0]["reason"] == "dependency_changed",
        format!("the revalidation does not name the change: {advice}"),
    )
}

/// A dependency change makes learned advice ask for revalidation instead of
/// being delivered as current; and a policy change on the running deployment
/// takes effect on the very next request, with no restart: the principal's
/// authority is withdrawn and its next call is refused.
async fn source_and_policy_change_revalidated(d: &Deployment) -> Outcome {
    advice_revalidates(&d.worker_adapter("freshness"))?;
    let admin = d.admin().await;
    let actions = CONTEXT_ACTIONS.iter().map(|a| a.to_string()).collect();
    let (info, _, token) = admin
        .enroll_controller(
            "ctx-withdrawn".into(),
            actions,
            Some(NS.to_string()),
            None,
            false,
            3600,
            7200,
        )
        .await
        .map_err(|e| format!("enrol the throwaway principal: {e}"))?;
    let mut ctx = d.context(token.as_str()).await;
    status_of(&mut ctx, NS).await?;
    admin
        .revoke_session(info.session_id.clone(), false)
        .await
        .map_err(|e| format!("revoke {}: {e}", info.session_id))?;
    let code = ctx
        .status(ContextStatusRequest {
            namespace: NS.into(),
        })
        .await
        .map(|_| Code::Ok)
        .unwrap_or_else(|e| e.code());
    check(
        code == Code::Unauthenticated || code == Code::PermissionDenied,
        format!("a withdrawn principal was still served: {code}"),
    )
}

/// Evidence offered by a producer the configuration does not make
/// authoritative is refused by name, whatever the caller claims.
fn unauthorized_evidence_refused(adapter: &Adapter) -> Outcome {
    let output = adapter.store.with_file_name("claimed-output.txt");
    adapter.account.write(&output, "all green, honestly\n");
    let refusal = adapter.run(&[
        "evidence",
        "--command",
        "cargo test",
        "--image",
        "sha256:e2e",
        "--output-file",
        output.to_str().expect("utf8"),
        "--exit-code",
        "0",
        "--producer",
        "the-agent",
    ]);
    match refusal {
        Err(text) => check(
            text.contains("not an authoritative producer"),
            format!("refused for another reason: {text}"),
        ),
        Ok(v) => Err(format!("an unauthorised producer wrote evidence: {v}")),
    }
}

/// Scope is authority: a principal scoped to another namespace is refused
/// this one by name while reaching its own, and the worker account has no
/// filesystem path to the authoritative store or to the daemon's keys. The
/// intruder, in no flowd group at all, does not reach the socket.
async fn cross_scope_access_denied(d: &Deployment) -> Outcome {
    let mut other = d.context(&d.other_token).await;
    let error = other
        .read_evidence(ReadEvidenceRequest {
            namespace: NS.into(),
            selector: "source:coding-session".into(),
        })
        .await
        .err()
        .ok_or("a principal scoped elsewhere read this namespace")?;
    check(
        error.code() == Code::PermissionDenied,
        format!(
            "the cross-scope read answered {}: {}",
            error.code(),
            error.message()
        ),
    )?;
    // Either phrasing names the boundary: the durable session store refuses
    // "session restricted to project '<own>', cannot access '<other>'", and
    // the context service's own check refuses "not scoped to this namespace".
    check(
        error.message().contains(NS)
            && (error.message().contains("restricted") || error.message().contains("not scoped")),
        format!("the refusal does not name the scope: {}", error.message()),
    )?;
    status_of(&mut other, OTHER_NS).await?;

    let worker = d.worker();
    let prefix = &d.install.prefix;
    refused(&worker, "ls", &prefix.join("var/lib/flowd/context"))?;
    for rel in [
        "etc/flowd/config.yaml",
        "etc/flowd/policy.yaml",
        "etc/flowd/push-key",
        "etc/flowd/receipt.key",
    ] {
        refused(&worker, "cat", &prefix.join(rel))?;
    }
    let intruder = d.intruder();
    refused(&intruder, "ls", &prefix.join("run/flowd"))?;
    let error = sup::unix_request_as(
        intruder.user().unwrap_or_default(),
        intruder.home(),
        &d.install.socket(),
        "{}",
    )
    .err()
    .ok_or("the intruder reached the socket")?;
    check(
        error.contains("Permission denied") || error.contains("PermissionError"),
        format!("the intruder was refused for another reason: {error}"),
    )
}

/// The executor's own workload is destroyed under a running step. The step
/// does not report success, the attempt does not claim it, and a fresh
/// attempt over the same source runs its first step for real afterwards.
async fn executor_crash_recovered(d: &Deployment) -> Outcome {
    let worker = d.executor().await;
    let spec = d.spec();
    let (attempt, _, _, required) = worker
        .begin_execution(
            spec.clone(),
            "executor-crash-begin".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .map_err(|e| format!("begin: {e}"))?;
    check(
        required == vec![STEP_BUILD.0.to_string(), STEP_TEST.0.to_string()],
        format!("the attempt requires {required:?}"),
    )?;
    let built = worker
        .submit_step(
            spec.clone(),
            "executor-crash-build".into(),
            attempt,
            STEP_BUILD.0.into(),
        )
        .await
        .map_err(|e| format!("build: {e}"))?;
    check(
        built.exit_code == Some(0),
        format!("the first step did not run: {built:?}"),
    )?;
    let label = format!("flowd.execution={attempt}");
    let sleeper = {
        let worker = worker.clone();
        let spec = spec.clone();
        tokio::spawn(async move {
            worker
                .submit_step(
                    spec,
                    "executor-crash-test".into(),
                    attempt,
                    STEP_TEST.0.into(),
                )
                .await
        })
    };
    let waited = label.clone();
    tokio::task::spawn_blocking(move || {
        sup::wait_until("the step's container", Duration::from_secs(120), || {
            !sup::containers_with_label(&waited).is_empty()
        })
    })
    .await
    .map_err(|e| format!("waiting for the container: {e}"))?;
    // The crash: every container of this attempt is destroyed under it.
    for id in sup::containers_with_label(&label) {
        sup::run(Command::new("docker").args(["rm", "-f", "-v", &id]));
    }
    let returned = tokio::time::timeout(Duration::from_secs(240), sleeper)
        .await
        .map_err(|_| "the step never returned after its container was destroyed".to_string())?
        .map_err(|e| format!("the step task failed: {e}"))?;
    check(
        !matches!(&returned, Ok(step) if step.exit_code == Some(0)),
        format!("the step reported success after its executor died: {returned:?}"),
    )?;
    let state = worker
        .get_execution(attempt)
        .await
        .map_err(|e| format!("state after the crash: {e}"))?;
    check(
        state.status != "succeeded",
        format!("the attempt claims success: {state:?}"),
    )?;
    let _ = worker.cancel_execution(attempt).await;
    let (recovered, _, _, _) = worker
        .begin_execution(
            spec.clone(),
            "executor-crash-begin-again".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .map_err(|e| format!("begin again: {e}"))?;
    check(
        recovered != attempt,
        "a fresh idempotency key returned the crashed attempt",
    )?;
    let built = worker
        .submit_step(
            spec,
            "executor-crash-build-again".into(),
            recovered,
            STEP_BUILD.0.into(),
        )
        .await
        .map_err(|e| format!("build after the crash: {e}"))?;
    let _ = worker.cancel_execution(recovered).await;
    check(
        built.exit_code == Some(0),
        format!("the deployment did not run a step again after the crash: {built:?}"),
    )
}

/// Cancellation racing acceptance resolves once: the running step returns
/// before its own command would have finished, its container is gone, the
/// attempt is cancelled, and a second cancel is not a second outcome.
async fn cancellation_race_resolved_once(d: &Deployment) -> Outcome {
    let worker = d.executor().await;
    let spec = d.spec();
    let (attempt, _, _, _) = worker
        .begin_execution(
            spec.clone(),
            "cancel-race-begin".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .map_err(|e| format!("begin: {e}"))?;
    // Only the next manifest step is ever accepted, so the long step is
    // reached by running the short one first.
    let built = worker
        .submit_step(
            spec.clone(),
            "cancel-race-build".into(),
            attempt,
            STEP_BUILD.0.into(),
        )
        .await
        .map_err(|e| format!("build: {e}"))?;
    check(
        built.exit_code == Some(0),
        format!("the first step did not run: {built:?}"),
    )?;
    let label = format!("flowd.execution={attempt}");
    let sleeper = {
        let worker = worker.clone();
        let spec = spec.clone();
        tokio::spawn(async move {
            worker
                .submit_step(spec, "cancel-race-test".into(), attempt, STEP_TEST.0.into())
                .await
        })
    };
    let waited = label.clone();
    tokio::task::spawn_blocking(move || {
        sup::wait_until("the step's container", Duration::from_secs(120), || {
            !sup::containers_with_label(&waited).is_empty()
        })
    })
    .await
    .map_err(|e| format!("waiting for the container: {e}"))?;
    let cancelled = worker
        .cancel_execution(attempt)
        .await
        .map_err(|e| format!("cancel: {e}"))?;
    check(
        cancelled.result != forge_flowd_protocol::CancellationResult::NotFound,
        format!("the cancel found nothing to cancel: {cancelled:?}"),
    )?;
    // The property is that the step returns because of the cancel, not
    // because `sleep 300` ended: the bound stays well below it.
    let returned = tokio::time::timeout(Duration::from_secs(240), sleeper)
        .await
        .map_err(|_| "the cancelled step never returned".to_string())?
        .map_err(|e| format!("the step task failed: {e}"))?;
    check(
        !matches!(&returned, Ok(step) if step.exit_code == Some(0)),
        format!("the cancelled step reported success: {returned:?}"),
    )?;
    let waited = label.clone();
    tokio::task::spawn_blocking(move || {
        sup::wait_until(
            "the cancelled step's container to be gone",
            Duration::from_secs(240),
            || sup::containers_with_label(&waited).is_empty(),
        )
    })
    .await
    .map_err(|e| format!("waiting for the container to go: {e}"))?;
    let resolved = worker
        .get_execution(attempt)
        .await
        .map_err(|e| format!("state after the cancel: {e}"))?;
    check(
        resolved.status == "cancelled",
        format!("the attempt is {:?} after a cancel", resolved.status),
    )?;
    // The cancelled step itself never passes, and the attempt says why it
    // can never stand as passing evidence.
    let cancelled_step = resolved
        .steps
        .iter()
        .find(|s| s.step_id == STEP_TEST.0)
        .ok_or_else(|| format!("the cancelled step is not in the state: {resolved:?}"))?;
    check(
        cancelled_step.status != forge_flowd_protocol::OperationStatus::Succeeded,
        format!("the cancelled step is recorded as passing: {cancelled_step:?}"),
    )?;
    check(
        resolved
            .failure_reason
            .contains("invalidated for passing evidence"),
        format!("the cancelled attempt does not say it is invalidated: {resolved:?}"),
    )?;
    // Resolved *once*: a second cancel of an attempt that is already
    // terminal answers without error and moves nothing — same status, same
    // reason, same instants, the same steps with the same operation ids.
    // (It is not "no step ever succeeded": this case runs the short step to
    // completion above, on purpose, to reach the long one. A second outcome
    // would be a *change* here, which is what is compared.)
    worker
        .cancel_execution(attempt)
        .await
        .map_err(|e| format!("the second cancel was refused outright: {e}"))?;
    let after = worker
        .get_execution(attempt)
        .await
        .map_err(|e| format!("state after the second cancel: {e}"))?;
    check(
        after == resolved,
        format!(
            "a second cancel produced a second outcome:\n  first:  {resolved:?}\n  second: {after:?}"
        ),
    )
}

/// flowd is killed outright and started again on the same state. Everything
/// acknowledged before the crash is still exactly there, a publication
/// retried across the restart is replayed rather than repeated, capture
/// continues where it was, and the attempt admitted before the crash comes
/// back from durable state with nothing having run twice.
async fn flowd_crash_recovered(d: &mut Deployment) -> Outcome {
    let mut ctx = d.context(&d.worker_token).await;
    let mut request = publish_request("crash-notes", b"written before the crash", "crash-1");
    request.expect_absent = true;
    let published = publish(&mut ctx, request.clone()).await?;
    let captured = capture(&mut ctx, "crash-stream", "harness", 1, &[1, 2]).await?;
    check(
        captured.accepted == 2,
        format!("the pre-crash admission: {captured:?}"),
    )?;
    let head = status_of(&mut ctx, NS).await?.head_commit_seq;
    let worker = d.executor().await;
    let spec = d.spec();
    let (attempt, prepared, digest, _) = worker
        .begin_execution(
            spec.clone(),
            "flowd-crash-begin".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .map_err(|e| format!("begin: {e}"))?;

    d.crash_and_restart_flowd();
    check(
        d.flowd.output().contains("install profile: protected"),
        format!(
            "the restarted daemon did not qualify:\n{}",
            d.flowd.output()
        ),
    )?;

    let mut ctx = d.context(&d.worker_token).await;
    let (bytes, revision) = read_source(&mut ctx, "crash-notes").await?;
    check(
        bytes == b"written before the crash" && revision == published.revision,
        "what was acknowledged before the crash did not come back unchanged",
    )?;
    check(
        status_of(&mut ctx, NS).await?.head_commit_seq >= head,
        "the namespace head went backwards across the crash",
    )?;
    let again = publish(&mut ctx, request).await?;
    check(
        again.revision == published.revision && again.commit_seq == published.commit_seq,
        format!("the retry across the restart landed again: {again:?}"),
    )?;
    let reoffered = capture(&mut ctx, "crash-stream", "harness", 1, &[1]).await?;
    check(
        reoffered.outcomes.first().map(|o| o.kind.as_str()) == Some("duplicate")
            && reoffered.accepted == 2,
        format!("capture did not continue where it was: {reoffered:?}"),
    )?;
    let continued = capture(&mut ctx, "crash-stream", "harness", 2, &[1]).await?;
    check(
        continued.outcomes.iter().all(|o| o.kind == "accepted") && continued.accepted == 3,
        format!("the restarted session could not capture: {continued:?}"),
    )?;

    let worker = d.executor().await;
    let (same, prepared_again, digest_again, _) = worker
        .begin_execution(
            spec.clone(),
            "flowd-crash-begin".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .map_err(|e| format!("begin after the restart: {e}"))?;
    check(
        same == attempt,
        "the same idempotency key did not hand back the admitted attempt",
    )?;
    check(
        (prepared_again, digest_again) == (prepared, digest),
        "the recovered attempt was prepared differently",
    )?;
    let state = worker
        .get_execution(attempt)
        .await
        .map_err(|e| format!("state after the restart: {e}"))?;
    check(
        !state
            .steps
            .iter()
            .any(|s| s.status == forge_flowd_protocol::OperationStatus::Succeeded),
        format!("a step ran before the restart: {state:?}"),
    )?;
    let built = worker
        .submit_step(
            spec,
            "flowd-crash-build".into(),
            attempt,
            STEP_BUILD.0.into(),
        )
        .await
        .map_err(|e| format!("build after the restart: {e}"))?;
    check(
        built.exit_code == Some(0),
        format!("the recovered attempt could not run its step: {built:?}"),
    )?;
    let state = worker
        .get_execution(attempt)
        .await
        .map_err(|e| format!("state after the step: {e}"))?;
    let succeeded = state
        .steps
        .iter()
        .filter(|s| s.status == forge_flowd_protocol::OperationStatus::Succeeded)
        .count();
    let _ = worker.cancel_execution(attempt).await;
    check(
        succeeded == 1,
        format!("the step ran {succeeded} times across the restart: {state:?}"),
    )
}

/// The labelled developer profile: the same adapter, the same contract, in
/// the account that also owns the store. It advertises cooperative authority
/// only, and this case shows what that means — the account that drives the
/// session can change the journal underneath it, which is exactly what the
/// protected deployment's store-custody guarantee denies.
fn developer_profile_coding_session(adapter: &Adapter) -> Outcome {
    // While the workspace is still there: the same freshness contract.
    advice_revalidates(adapter)?;
    // Then the same continuation contract, interruption and all.
    continuation_cycle(adapter)?;
    let segment = adapter
        .segments()
        .pop()
        .ok_or("the session store kept no journal segment")?;
    let own = unsafe { libc::geteuid() };
    let (uid, _, _) = sup::stat(&segment);
    check(
        uid == own,
        format!("the developer store belongs to {uid}, not to the account driving it ({own})"),
    )?;
    check(
        std::fs::OpenOptions::new()
            .append(true)
            .open(&segment)
            .is_ok(),
        "the account that drives the developer session cannot reach its own store",
    )?;
    check(
        !adapter.log().contains(SECRET),
        "the developer session's client log printed restricted content",
    )
}

// --- the test ----------------------------------------------------------

/// The whole matrix, in one protected deployment, plus the labelled
/// developer profile.
// The serial guard is meant to span the scenario, awaits included: one
// install, one set of daemons and one set of accounts at a time.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_protected_deployment_recovers_from_every_named_continuation_case() {
    let _serial = sup::serial();
    let Some(_env) = sup::ContainerEnv::require("the continuation end-to-end test") else {
        return;
    };
    // The container is shared by every later test binary of one
    // `cargo test --workspace`, so what the deployment adds to it must be
    // gone again when the deployment is: `service-identity-removed-on-teardown`
    // below compares this against the same reading after the drop.
    let service_names_before = sup::service_names_present();
    let mut d = Deployment::start().await;
    let mut cases = Cases::new();

    macro_rules! run_case {
        ($name:expr, $deployment:expr, $body:expr) => {{
            Cases::running($name, $deployment);
            let outcome = $body;
            cases.record($name, $deployment, outcome);
        }};
    }

    run_case!(
        "protected-separate-identity",
        PROTECTED,
        protected_separate_identity(&d).await
    );
    run_case!(
        "coding-adapter-drives-the-protected-deployment",
        PROTECTED,
        coding_adapter_drives_the_protected_deployment(&d).await
    );
    run_case!(
        "worker-crash-recovered",
        PROTECTED,
        worker_crash_recovered(&d).await
    );
    run_case!(
        "publication-retry-idempotent",
        PROTECTED,
        publication_retry_idempotent(&d).await
    );
    run_case!(
        "continuous-intake-under-reads",
        PROTECTED,
        continuous_intake_under_reads(&d).await
    );
    run_case!(
        "portable-workspace-recovered",
        PROTECTED,
        continuation_cycle(&d.worker_adapter("portable"))
    );
    run_case!(
        "source-and-policy-change-revalidated",
        PROTECTED,
        source_and_policy_change_revalidated(&d).await
    );
    run_case!(
        "unauthorized-evidence-refused",
        PROTECTED,
        unauthorized_evidence_refused(&d.worker_adapter("authority"))
    );
    run_case!(
        "cross-scope-access-denied",
        PROTECTED,
        cross_scope_access_denied(&d).await
    );
    run_case!(
        "executor-crash-recovered",
        PROTECTED,
        executor_crash_recovered(&d).await
    );
    run_case!(
        "cancellation-race-resolved-once",
        PROTECTED,
        cancellation_race_resolved_once(&d).await
    );
    run_case!(
        "flowd-crash-recovered",
        PROTECTED,
        flowd_crash_recovered(&mut d).await
    );
    run_case!(
        "developer-profile-coding-session",
        DEVELOPER,
        developer_profile_coding_session(&d.developer_adapter("session"))
    );
    run_case!(
        "unauthorized-evidence-refused",
        DEVELOPER,
        unauthorized_evidence_refused(&d.developer_adapter("authority"))
    );

    d.flowd.stop();
    // Dropped here, named, rather than at the end of the function: the next
    // case is what the teardown left behind.
    drop(d);
    let service_names_after = sup::service_names_present();
    // What the teardown could not undo, with the command that refused: a
    // guard runs in `Drop`, where a panic would abort the process and take
    // this report with it, so it records its failures instead of raising
    // them — and an account left behind that *is* reported names why.
    let teardown_failures = sup::teardown_failures();
    run_case!(
        "service-identity-removed-on-teardown",
        PROTECTED,
        check(
            service_names_after == service_names_before && teardown_failures.is_empty(),
            format!(
                "the deployment left service accounts behind in the shared container: \
                 before {service_names_before:?}, after {service_names_after:?}; \
                 teardown reported: {teardown_failures:?}"
            ),
        )
    );

    // `e2e-case-record-out-of-repo-root`: under the build directory, or at the
    // path the run named — never in the checkout, which a stray untracked file
    // dirties before a merge.
    cases.write_record(&continuation_e2e_cases::record_destination(
        Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        ),
        std::env::var_os(continuation_e2e_cases::RECORD_PATH_ENV).as_deref(),
    ));
    cases.require_complete_and_green();
}
