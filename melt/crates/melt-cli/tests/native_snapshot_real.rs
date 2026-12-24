//! The native snapshot, its restore and the backup check against a real fastenv server, testpg and a real CCSD
//! broker (feature `melt-native-snapshot-grant-tier-run`; `docs/design/deploy.md`, "Native replacements"; ccsd ADR
//! 0013, step 12). Advisory developer-host evidence at grant tier, never protected-runner proof.
//!
//! What is real. The throwaway rootless server (`fastenv::throwaway`) on the fastenv-ns named in
//! `FASTENV_THROWAWAY_NS` (else built from this workspace), started by this test as its own user. The `melt` binary,
//! enrolled with that server for every command it runs. testpg (`melt_runtime::testpg::start`), with the admin role
//! `app_admin` owning the database `app` and holding a SCRAM verifier only. CCSD core behind its real daemon socket,
//! with the admin role's password in its vault, and the real CCSD Postgres broker, one per database the snapshot's
//! tools touch (`app`, `template1`, `melt_restore`, `melt_verify`), all from the shared helper `melt_test::ccsd`.
//!
//! How a tool reaches Postgres. The brokers listen in the data directory of the fastenv volume `pgb`, which this
//! test registers as the operator does: shared read-only across service scopes, owned by the deploy principal, and
//! holding only the broker sockets. Each tool job (`db-snapshot`) runs `pg_dump`, `pg_restore` or `psql` from the
//! database service's image, with `pgb` mounted read-only at `/run/pg-brokers`, the snapshot volume `snaps` mounted
//! writable at `/run/snapshot`, no egress and no password. The broker reads the job's kernel UID from the socket
//! (`SO_PEERCRED`) across fastenv-ns's user namespace, and core admits the connection only when that UID is the
//! session's principal.
//!
//! The database service `db` runs the image's `melt-pg-anchor`: a Postgres on the job's own `/tmp` that answers the
//! service's tcp health check and holds no data. A native snapshot, restore and backup each start only once the
//! provider reports `db` running and healthy. The data the snapshot takes is testpg's.
//!
//! The run, in order. `melt deploy` takes the snapshot before the migration through the brokers. The test then
//! changes the database, and `melt deploy restore` brings it back to the snapshot. `melt deploy backup` takes a
//! backup, restores it into `melt_verify` and drops it again. Every connection the brokers saw was allowed, and
//! none was refused. No `.pgpass` file and no file holding the password is written.
//!
//! The defeat run: the brokers' sessions, policy and vault entry belong to another UID, so no broker admits the
//! job's peer UID. The dump is refused, the deploy fails before the migration, and core journals only refusals.
//!
//! This test never fails for a host that cannot run it. It prints one `not run: <step>: <reason>` line for each step
//! the host does not allow (no inputs, no server, no testpg), and then the tier it recorded. Once the server and
//! testpg are up, every later step is asserted. `melt/scripts/native-real-env.sh snapshot` builds the inputs (the
//! image with its `/run/snapshot` and `/run/pg-brokers` mount points, the registry stand-in and the profile
//! evidence) and runs this test. `MELT_NATIVE_REAL_INTEGRATIONS` names the image registry, and
//! `MELT_NATIVE_REAL_PG_IMAGE` the image. The test replaces the volume registry with its own.

mod support_ccsd;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use fastenv::socket_grant::Grant;
use fastenv::throwaway::{Integrations, Launcher, Options, ThrowawayServer};
use fastenv::wire_serve::VolumesConfig;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::TestPg;
use support_ccsd::{files_holding, me, KeepAlive, TestCcsd, PROVIDER};
use zeroize::Zeroizing;

/// Every step of the run, in order.
const STEPS: [&str; 7] = [
    "inputs: MELT_NATIVE_REAL_INTEGRATIONS and MELT_NATIVE_REAL_PG_IMAGE name the image registry and the image",
    "server: the throwaway server starts on the named fastenv-ns with this run's volume registry",
    "brokers: testpg, the admin role and its database, and CCSD with the admin role's four brokers in the broker volume",
    "deploy: melt deploy takes the snapshot before the migration through the brokers, from tool jobs on the real server",
    "restore: melt deploy restore brings the database back to the snapshot",
    "backup: melt deploy backup takes a backup, restores it into melt_verify and drops it again",
    "peer uid: core allowed every connection the brokers saw from the tool jobs across fastenv-ns, and refused none",
];

/// The steps of the defeat run.
const DEFEAT_STEPS: [&str; 4] = [
    STEPS[0],
    STEPS[1],
    "brokers: testpg and the admin role's four brokers, whose sessions belong to another UID",
    "refused: melt deploy fails at the dump, before the migration, and core journaled only refusals",
];

const PG_BIN: &str = "/usr/lib/postgresql/16/bin";
const ROLE: &str = "app_admin";
const DATABASE: &str = "app";
/// The vault path of the admin role's password.
const ADMIN_PATH: &str = "/melt/db/app_admin";
/// The numbers in the brokers' socket names in the broker volume: main, maintenance, staging, scratch. No TCP port
/// is opened for any of them.
const BROKERS: [u16; 4] = [6591, 6592, 6593, 6594];
/// The database each broker serves, in the order of [`BROKERS`].
const BROKER_DBS: [&str; 4] = [DATABASE, "template1", "melt_restore", "melt_verify"];

/// The one host controller every `melt` command of a run is enrolled as. The deployer persists its session across
/// runs, and the server refuses a session another principal opened. The volumes are this principal's.
const DEPLOY_PRINCIPAL: &str = "melt-deploy";
/// How long one `melt` command may run before it is killed.
const COMMAND_DEADLINE: Duration = Duration::from_secs(900);

/// Two runs at once would double the load on a host whose disk is the bottleneck, so the tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

/// The repository root: `melt/crates/melt-cli` is three levels below it.
fn workspace() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .ancestors()
        .nth(3)
        .unwrap()
        .to_path_buf()
}

/// The cargo target dir of this test: the melt binary is at `<target>/<profile>/melt`.
fn target_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

/// What the operator names: the integrations and the image.
struct Inputs {
    integrations: Integrations,
    image: String,
}

fn inputs() -> Result<Inputs, String> {
    let integ = std::env::var_os("MELT_NATIVE_REAL_INTEGRATIONS")
        .ok_or("MELT_NATIVE_REAL_INTEGRATIONS is not set; no image registry is named (melt/scripts/native-real-env.sh snapshot sets it)")?;
    let integrations = Integrations::read(Path::new(&integ)).map_err(|e| e.to_string())?;
    if integrations.images.is_none() {
        return Err("MELT_NATIVE_REAL_INTEGRATIONS names no image registry".into());
    }
    let image = std::env::var("MELT_NATIVE_REAL_PG_IMAGE")
        .map_err(|_| "MELT_NATIVE_REAL_PG_IMAGE is not set; no Postgres image is named")?;
    if !image.contains("@sha256:") {
        return Err(format!(
            "MELT_NATIVE_REAL_PG_IMAGE {image} is not pinned by digest"
        ));
    }
    Ok(Inputs {
        integrations,
        image,
    })
}

fn launcher() -> Launcher {
    match std::env::var_os("FASTENV_THROWAWAY_NS") {
        Some(p) => Launcher::Named(PathBuf::from(p)),
        None => Launcher::Workspace {
            workspace: workspace(),
            target_dir: target_dir().join("fastenv-throwaway-ns"),
        },
    }
}

/// The directory the server's private root and this run's volume registry go under. A socket path is short.
fn parent() -> Result<PathBuf, String> {
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => Ok(PathBuf::from(p)),
        None => Ok(
            PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?)
                .join("tmp")
                .join("ft"),
        ),
    }
}

/// This run's volume registry: `snaps`, written only by the snapshot's tool job, and `pgb`, the broker volume,
/// shared read-only across service scopes. Both are the deploy principal's. Removed on drop.
struct VolumeRegistry(PathBuf);

impl VolumeRegistry {
    fn new(parent: &Path, deployment: &str) -> Result<VolumeRegistry, String> {
        let dir = parent.join(format!("sv-{}-{deployment}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for v in ["snaps", "pgb"] {
            fs::create_dir_all(dir.join("data").join(v)).map_err(|e| e.to_string())?;
        }
        for d in [
            dir.join("data"),
            dir.join("data/snaps"),
            dir.join("data/pgb"),
        ] {
            fs::set_permissions(&d, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        let tool = format!("{deployment}/db-snapshot");
        let volume = |id: &str, shared: bool| {
            serde_json::json!({
                "id": id,
                "owner": DEPLOY_PRINCIPAL,
                "scope": tool,
                "byte_budget": 1u64 << 30,
                "inode_budget": 10_000,
                "retain": "retain",
                "shared_readonly": shared,
                "generation": 0,
                "attachments": [],
            })
        };
        let state = serde_json::json!({
            "version": 1,
            "volumes": {"snaps": volume("snaps", false), "pgb": volume("pgb", true)},
        });
        fs::write(dir.join("volumes.json"), state.to_string()).map_err(|e| e.to_string())?;
        Ok(VolumeRegistry(dir))
    }

    fn snaps(&self) -> PathBuf {
        self.0.join("data").join("snaps")
    }

    fn brokers(&self) -> PathBuf {
        self.0.join("data").join("pgb")
    }
}

impl Drop for VolumeRegistry {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status();
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The deploy token's grant: the deployment, its service, job and tool job, the image, and the two volumes.
fn grant(deployment: &str, image: &str) -> Grant {
    let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    let digest = image.split_once('@').map(|(_, d)| d).unwrap_or_default();
    Grant {
        ops: set(&[
            "capabilities",
            "status",
            "operation",
            "pull",
            "create",
            "prepare",
            "activate",
            "replace",
            "stop",
            "signal",
            "exec",
            "remove",
            "acquire_controller",
            "renew_controller",
            "reserve_replica",
            "release_replica",
        ]),
        deployments: set(&[deployment]),
        services: set(&["db", "migrate", "db-snapshot"]),
        replica_families: Default::default(),
        images: set(&[digest]),
        endpoints: BTreeSet::new(),
        mounts: set(&["snaps", "pgb"]),
        tiers: set(&["grant"]),
        profiles: set(&["native-service", "native-worker"]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 64_000),
            ("pids", 65_536),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect::<BTreeMap<_, _>>(),
        mutation_budget: None,
    }
}

/// testpg, the admin role and its database, CCSD with the role's password, and one broker per database in the
/// broker volume. `principal` is the UID the brokers' sessions, policy and vault entry belong to: this process's
/// UID, or another one in the defeat run.
struct Brokers {
    // Field order is drop order: the renewers, then the brokers and core, then Postgres.
    _renew: Vec<KeepAlive>,
    ccsd: TestCcsd,
    pg: TestPg,
    password: Zeroizing<String>,
}

impl Brokers {
    fn start(dir: &Path, principal: u32) -> Result<Brokers, String> {
        let pg = TestPg::start().map_err(|e| format!("testpg: {e:?}"))?;
        let mut raw = [0u8; 24];
        getrandom::fill(&mut raw).map_err(|e| e.to_string())?;
        let password = Zeroizing::new(raw.iter().map(|b| format!("{b:02x}")).collect::<String>());
        // Postgres gets the verifier only.
        let verifier = melt_pg::scram_verifier(&password);
        pg.psql(&format!(
            "create role {ROLE} login createdb password '{verifier}'"
        ))?;
        pg.psql(&format!("create database {DATABASE} owner {ROLE}"))?;
        let upstream = format!("{}:{}", pg.host, pg.port)
            .parse()
            .map_err(|e| format!("{e}"))?;
        let ccsd = TestCcsd::start_for(upstream, &[principal], &[ADMIN_PATH], &[]);
        ccsd.rt
            .init_vault(me())
            .map_err(|e| format!("make the vault: {e:?}"))?;
        ccsd.rt
            .import_secret(
                me(),
                principal,
                ADMIN_PATH,
                1,
                PROVIDER,
                Zeroizing::new(password.as_bytes().to_vec()),
            )
            .map_err(|e| format!("import the admin password: {e:?}"))?;
        let mut renew = Vec::new();
        for (number, database) in BROKERS.iter().zip(BROKER_DBS) {
            let mut incarnation = [0u8; 16];
            getrandom::fill(&mut incarnation).map_err(|e| e.to_string())?;
            let session = ccsd.session_as(principal, ADMIN_PATH, incarnation);
            ccsd.broker(
                dir,
                *number,
                (session, incarnation),
                (ADMIN_PATH, ROLE, database),
            );
            renew.push(ccsd.keep_alive_as(principal, session, incarnation));
        }
        // Each broker binds its socket on its own runtime; wait until all four listen.
        let until = Instant::now() + Duration::from_secs(10);
        while BROKERS
            .iter()
            .any(|n| !dir.join(format!(".s.PGSQL.{n}")).exists())
        {
            if Instant::now() > until {
                return Err(format!("the brokers did not bind in {}", dir.display()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(Brokers {
            _renew: renew,
            ccsd,
            pg,
            password,
        })
    }

    /// A superuser connection to `app`, for the test's own reads and changes only. The tools never use it.
    fn app(&self) -> Connection {
        Connection::connect(&ConnectOptions {
            host: self.pg.host.into(),
            port: self.pg.port,
            user: melt_runtime::testpg::USER.into(),
            password: Redacted::new(self.pg.password.clone()),
            database: DATABASE.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        })
        .expect("connect to app as the superuser")
    }

    /// Run SQL in `app` as the admin role, so what it makes is the role's, as a migration's would be.
    fn as_role(&self, sql: &str) {
        self.app()
            .batch_execute(&format!("set role {ROLE}; {sql}"))
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn kept(&self) -> Vec<String> {
        self.app()
            .query("select v from kept order by v", &[])
            .expect("read kept")
            .rows
            .into_iter()
            .map(|r| r[0].clone().unwrap_or_default())
            .collect()
    }

    /// Every database connection core decided: the UID each record names and whether it was allowed.
    fn connects(&self) -> Vec<(u32, bool)> {
        let mut out = Vec::new();
        ccsd_core::journal::replay_readonly(&self.ccsd.store.0.join("journal.log"), |_, a| {
            if let Some(sa) = a {
                let r = AuditRecord::decode(&sa.bytes).unwrap();
                if r.action == AuditAction::DbConnect as u8 {
                    out.push((r.principal_uid, r.outcome == OUTCOME_ALLOWED));
                }
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

/// The spec: a database service whose image the tools run from, one migration job after it, and the native
/// snapshot section through the broker volume.
fn spec(
    server: &ThrowawayServer,
    token: &Path,
    deployment: &str,
    image: &str,
    v: &VolumeRegistry,
) -> String {
    let [main, maintenance, staging, scratch] = BROKERS;
    format!(
        "release: snap-1\n\
         provider: fastenv\n\
         tier: grant\n\
         fastenv: {{socket: \"{socket}\", token_file: \"{token}\", deployment: {deployment}}}\n\
         runtime:\n  root: \"{root}\"\n  cgroup: /sys/fs/cgroup/melt\n\
         snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, timeout_secs: 180, volume: snaps, volume_dir: \"{snaps}\", user: {ROLE}, database: {DATABASE}, broker_volume: {{volume: pgb, volume_dir: \"{brokers}\", main: {main}, maintenance: {maintenance}, staging: {staging}, scratch: {scratch}}}}}\n\
         jobs:\n\
         \x20 - name: migrate\n\
         \x20   image: {image}\n\
         \x20   entrypoint: [/bin/true]\n\
         \x20   profile: native-service\n\
         \x20   after: [db]\n\
         \x20   timeout_secs: 120\n\
         \x20   limits: {{memory_mb: 256, pids: 64, cpu_millis: 500, disk_mb: 256}}\n\
         services:\n\
         \x20 - name: db\n\
         \x20   image: {image}\n\
         \x20   entrypoint: [/usr/local/bin/melt-pg-anchor]\n\
         \x20   profile: native-service\n\
         \x20   health: {{kind: tcp, port: 6543}}\n\
         \x20   limits: {{memory_mb: 512, pids: 128, cpu_millis: 1000, disk_mb: 1024}}\n",
        socket = server.socket().display(),
        token = token.display(),
        root = server.root().join("melt").display(),
        snaps = v.snaps().display(),
        brokers = v.brokers().display(),
    )
}

struct Ran {
    code: Option<i32>,
    out: String,
}

/// One `melt deploy …` command, enrolled with the server as [`DEPLOY_PRINCIPAL`].
fn melt(server: &ThrowawayServer, args: &[&str], grant: &Grant, token: &Path) -> Ran {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    cmd.arg("deploy").args(args);
    let mut child = server
        .spawn_enrolled(&cmd, DEPLOY_PRINCIPAL, grant, token)
        .unwrap_or_else(|e| panic!("enroll melt deploy {args:?}: {e}"));
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let ereader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().expect("wait for melt") {
            break Some(st);
        }
        if start.elapsed() > COMMAND_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let out = format!(
        "{}{}",
        reader.join().unwrap_or_default(),
        ereader.join().unwrap_or_default()
    );
    let code = status.and_then(|s| s.code());
    if status.is_none() {
        panic!("melt deploy {args:?} ran past {COMMAND_DEADLINE:?} and was killed: {out}");
    }
    println!("melt deploy {args:?} exited {code:?}:\n{out}");
    Ran { code, out }
}

/// Every file under `dir` named `.pgpass`.
fn pgpass_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                _ if e.file_name() == ".pgpass" => out.push(e.path()),
                _ => {}
            }
        }
    }
    out
}

/// The run's record: what ran, what did not and why.
struct Run {
    steps: &'static [&'static str],
    ran: Vec<String>,
    not_run: Vec<(String, String)>,
}

impl Run {
    fn new(steps: &'static [&'static str]) -> Run {
        Run {
            steps,
            ran: Vec::new(),
            not_run: Vec::new(),
        }
    }

    fn ran(&mut self, i: usize) {
        self.ran.push(self.steps[i].to_string());
    }

    fn skip_from(&mut self, i: usize, why: &str) {
        for (n, s) in self.steps.iter().enumerate().skip(i) {
            let reason = if n == i {
                why.to_owned()
            } else {
                format!(
                    "needs step {} ({})",
                    i + 1,
                    self.steps[i].split(':').next().unwrap()
                )
            };
            self.not_run.push((s.to_string(), reason));
        }
    }

    fn print(&self, tier: Option<&str>) {
        for s in &self.ran {
            println!("ran: {s}");
        }
        for (s, why) in &self.not_run {
            println!("step not run: {s}: {why}");
        }
        // As in native_typical_real.rs: a run that did no step at all is a test that did not run.
        if self.ran.is_empty() {
            let why = self
                .not_run
                .first()
                .map(|(_, why)| why.as_str())
                .unwrap_or("no step ran");
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!("no step ran: {why}"),
            );
        }
        match tier {
            Some(t) => println!("tier: {t}"),
            None => println!("tier: none recorded; this host did not allow the run"),
        }
        assert_eq!(self.ran.len() + self.not_run.len(), self.steps.len());
    }
}

/// The parts every run starts with, or the step that could not start and why.
struct Rig {
    // Field order is drop order: the brokers, then the server, then the volumes it served.
    brokers: Brokers,
    server: ThrowawayServer,
    volumes: VolumeRegistry,
    image: String,
    deployment: &'static str,
}

fn rig(run: &mut Run, deployment: &'static str, principal: u32) -> Option<Rig> {
    let mut inputs = match inputs() {
        Ok(i) => i,
        Err(e) => {
            run.skip_from(0, &e);
            return None;
        }
    };
    run.ran(0);
    let parent = match parent() {
        Ok(p) => p,
        Err(e) => {
            run.skip_from(1, &e);
            return None;
        }
    };
    let volumes = match fs::create_dir_all(&parent)
        .map_err(|e| e.to_string())
        .and_then(|()| VolumeRegistry::new(&parent, deployment))
    {
        Ok(v) => v,
        Err(e) => {
            run.skip_from(1, &format!("the volume registry: {e}"));
            return None;
        }
    };
    inputs.integrations.volumes = Some(VolumesConfig {
        dir: volumes.0.clone(),
    });
    let server = match ThrowawayServer::start(&Options {
        launcher: launcher(),
        parent,
        integrations: inputs.integrations,
    }) {
        Ok(s) => s,
        Err(e) => {
            run.skip_from(1, &e.to_string());
            return None;
        }
    };
    run.ran(1);
    let brokers = match Brokers::start(&volumes.brokers(), principal) {
        Ok(b) => b,
        Err(e) => {
            run.skip_from(2, &e);
            return None;
        }
    };
    run.ran(2);
    Some(Rig {
        brokers,
        server,
        volumes,
        image: inputs.image,
        deployment,
    })
}

impl Rig {
    fn token(&self) -> PathBuf {
        self.server.root().join("deploy.token")
    }

    fn write_spec(&self) -> PathBuf {
        let path = self.server.root().join("snapshot.yaml");
        let text = spec(
            &self.server,
            &self.token(),
            self.deployment,
            &self.image,
            &self.volumes,
        );
        fs::write(&path, text).unwrap();
        path
    }

    fn grant(&self) -> Grant {
        grant(self.deployment, &self.image)
    }

    fn melt(&self, args: &[&str]) -> Ran {
        melt(&self.server, args, &self.grant(), &self.token())
    }

    /// Labels under the snapshot volume that hold a whole snapshot.
    fn labels(&self) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(self.volumes.snaps())
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().join("snapshot.json").exists())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    /// No password file, and no file holding the admin password, under any directory of the run.
    fn assert_no_password_written(&self) {
        for dir in [self.server.root(), self.volumes.0.as_path()] {
            assert_eq!(
                pgpass_files(dir),
                Vec::<PathBuf>::new(),
                "{}",
                dir.display()
            );
            assert_eq!(
                files_holding(dir, self.brokers.password.as_bytes()),
                Vec::<PathBuf>::new(),
                "a file under {} holds the admin password",
                dir.display()
            );
        }
    }
}

fn real_run() -> (Run, Option<String>) {
    let mut run = Run::new(&STEPS);
    let Some(rig) = rig(&mut run, "snapreal", me()) else {
        return (run, None);
    };
    let b = &rig.brokers;
    b.as_role("create table kept (v text primary key); insert into kept values ('before')");
    let spec = rig.write_spec();
    let spec_arg = spec.to_str().unwrap();

    // 4. The deploy takes the snapshot before the migration.
    let deployed = rig.melt(&[spec_arg]);
    assert_eq!(deployed.code, Some(0), "{}", deployed.out);
    let label = deployed
        .out
        .lines()
        .find_map(|l| {
            l.strip_prefix("snapshot ")
                .and_then(|r| r.split_once(": taken before job migrate"))
                .map(|(label, _)| label.to_string())
        })
        .unwrap_or_else(|| panic!("the deploy took no snapshot: {}", deployed.out));
    assert!(
        deployed
            .out
            .lines()
            .any(|l| l == "job migrate: ran to exit 0"),
        "{}",
        deployed.out
    );
    assert_eq!(rig.labels(), vec![label.clone()]);
    let record: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(rig.volumes.snaps().join(&label).join("snapshot.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["database"], DATABASE);
    assert_eq!(record["before_job"], "migrate");
    assert!(record["dump_bytes"].as_u64().unwrap_or(0) > 0, "{record}");
    run.ran(3);

    // 5. The database changes, and the restore brings it back.
    b.as_role("insert into kept values ('after'); create table added_after (x int)");
    assert_eq!(b.kept(), vec!["after".to_string(), "before".to_string()]);
    let restored = rig.melt(&["restore", spec_arg, &label]);
    assert_eq!(restored.code, Some(0), "{}", restored.out);
    assert!(
        restored
            .out
            .contains(&format!("database {DATABASE} is back at snapshot {label}")),
        "{}",
        restored.out
    );
    assert_eq!(b.kept(), vec!["before".to_string()]);
    let added = b
        .app()
        .query("select to_regclass('added_after')::text", &[])
        .unwrap();
    assert_eq!(
        added.rows,
        vec![vec![None]],
        "the restore kept a table made after the snapshot"
    );
    run.ran(4);

    // 6. The backup and its check.
    let backed = rig.melt(&["backup", spec_arg]);
    assert_eq!(backed.code, Some(0), "{}", backed.out);
    let backup = backed
        .out
        .lines()
        .find_map(|l| {
            l.strip_prefix("backup ")
                .and_then(|r| r.split_once(": taken, and restored into a scratch database"))
                .map(|(label, _)| label.to_string())
        })
        .unwrap_or_else(|| panic!("the backup printed no label: {}", backed.out));
    let record: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(rig.volumes.snaps().join(&backup).join("snapshot.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["kind"], "backup", "{record}");
    assert_eq!(record["restored_into"], "melt_verify", "{record}");
    assert_eq!(
        b.pg.psql("select count(*) from pg_database where datname = 'melt_verify'")
            .unwrap(),
        "0",
        "the scratch database was not dropped"
    );
    run.ran(5);

    // 7. The peer UID: core admits a connection only when the broker's SO_PEERCRED UID is the session's principal.
    let connects = b.connects();
    let allowed = connects.iter().filter(|(_, ok)| *ok).count();
    assert!(
        connects.iter().all(|(_, ok)| *ok),
        "core refused a connection: {connects:?}"
    );
    // The dump, its restore (prepare, pg_restore, swap) and the backup's dump and check (create, pg_restore, drop).
    assert!(allowed >= 7, "{connects:?}");
    assert!(connects.iter().all(|(uid, _)| *uid == me()), "{connects:?}");
    run.ran(6);
    rig.assert_no_password_written();

    let base = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let tier = format!(
        "grant, advisory developer-host evidence, never protected-runner proof: on {base}, fastenv-ns {}, {allowed} broker connections allowed from uid {} across fastenv-ns, none refused",
        rig.server.launcher().display(),
        me()
    );
    (run, Some(tier))
}

#[test]
fn the_native_snapshot_restore_and_backup_check_pass_through_real_brokers_on_a_real_server_where_the_host_allows(
) {
    let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (run, tier) = real_run();
    run.print(tier.as_deref());
    // A tier is recorded only when every step ran.
    assert_eq!(tier.is_some(), run.not_run.is_empty());
}

fn defeat_run() -> (Run, Option<String>) {
    let mut run = Run::new(&DEFEAT_STEPS);
    let other = me().wrapping_add(1);
    let Some(rig) = rig(&mut run, "snapdefeat", other) else {
        return (run, None);
    };
    let b = &rig.brokers;
    b.as_role("create table kept (v text primary key); insert into kept values ('before')");
    let spec = rig.write_spec();
    let deployed = rig.melt(&[spec.to_str().unwrap()]);
    assert_ne!(deployed.code, Some(0), "{}", deployed.out);
    assert!(
        deployed.out.contains(
            "snapshot of db before job migrate could not be taken, so the job did not run"
        ),
        "{}",
        deployed.out
    );
    assert!(
        !deployed.out.contains("job migrate: ran to exit 0"),
        "{}",
        deployed.out
    );
    assert_eq!(
        rig.labels(),
        Vec::<String>::new(),
        "a refused dump left a snapshot"
    );
    let connects = b.connects();
    assert!(!connects.is_empty(), "no connection reached core");
    assert!(
        connects.iter().all(|(_, ok)| !*ok),
        "core allowed a connection from a UID the session does not name: {connects:?}"
    );
    run.ran(3);
    rig.assert_no_password_written();
    (
        run,
        Some(format!(
            "grant, advisory developer-host evidence: {} connections from uid {} refused by brokers whose sessions are uid {other}'s",
            connects.len(),
            me()
        )),
    )
}

/// Defeat run: no broker admits the job's peer UID, because the sessions, the policy and the vault entry are another
/// UID's. The dump is refused and the deploy stops before the migration.
#[test]
fn defeat_run_a_broker_that_does_not_admit_the_jobs_peer_uid_refuses_the_dump() {
    let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (run, tier) = defeat_run();
    run.print(tier.as_deref());
    assert_eq!(tier.is_some(), run.not_run.is_empty());
}

#[test]
fn the_grant_and_the_spec_name_the_tool_job_and_both_volumes() {
    let g = grant("snapreal", "registry.local/melt-real/postgres@sha256:00");
    assert!(g.services.contains("db-snapshot"));
    assert!(g.mounts.contains("snaps") && g.mounts.contains("pgb"));
    assert_eq!(g.images, BTreeSet::from(["sha256:00".to_string()]));
    assert_eq!(BROKERS.len(), BROKER_DBS.len());
}
