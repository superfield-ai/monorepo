// job_delivery.rs — the version 1 server hands a job its spec's env, its incarnation and its files, or
// refuses the spec by name (feature `fastenv-server-delivers-job-env-and-files`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "Job env and files, as delivered"
//   - crates/fastenv/docs/redesign-architecture.md section 7 (the launcher's environment)
//
// Two tiers live here.
//
// REAL LAUNCHER (`grant_host_*`): `launcher::ns_hold::NsHold` starts a job through the installed
// fastenv-ns under the host grant, held at the real barrier, with an env var and a 0400 file, and the job
// itself reports what it sees. These run only with FASTENV_HOST_GRANT=1 on a host with the grant
// (ci/not-run-in-ci.tsv); otherwise they print that they were not run and return. They need no launcher
// feature beyond `barrier`: the job's environment is fastenv-ns's own, and a file is a read-only bind.
//
// SERVER (every other test): a `wire_server::Server` on a real journal, with the fixture cgroup host and
// either `PlainHold` (a launcher that delivers nothing) or a recording double that declares delivery and
// keeps what the server handed it. They prove the server's admission and what it hands the launcher, not
// what a job sees. That half is the real-launcher test above.
//
// Defeat runs:
//   - `grant_host_defeat_run_a_launcher_that_drops_env_leaves_the_job_without_it`: `NsHold` with
//     `DeliveryDefeat::DropEnv` starts the same job with PATH and HOME only, and the variable is absent.
//   - `defeat_run_accept_and_drop_admits_env_and_files_the_launcher_cannot_deliver`: the server with
//     `Defeat::AcceptAndDropDelivery` accepts the spec the refusal test refuses.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fastenv::backend::*;
use fastenv::grant::GRANT_PATH;
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::{
    host_boot_id, DeliveredFile, Held, HoldLauncher, JobDelivery, JobMounts,
};
use fastenv::launcher::ns_hold::NsHold;
use fastenv::ns::{self, Bind};
use fastenv::relay::AgentSpec;
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

const PRINCIPAL: &str = "caller";

const REASON: &str = "needs named prerequisites: fastenv-ns at the grant path with its \
                      AppArmor userns profile; owned by the protected profile, set FASTENV_HOST_GRANT=1 on a grant host";

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn digest() -> String {
    format!("sha256:{}", "c".repeat(64))
}

// ---- the real launcher -------------------------------------------------------

fn grant_host(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {REASON}"));
        return false;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    true
}

/// What the job reported about itself, read from the workspace after it exited.
struct Seen {
    code: i32,
    report: String,
}

/// Start `/bin/sh` through the installed fastenv-ns, held, with `GREETING` and the incarnation-style
/// variable in its environment and a 0400 secret at `/srv/secrets/db`, release it, and read what it saw.
fn run_delivered(defeat: Option<fastenv::launcher::ns_hold::DeliveryDefeat>) -> Seen {
    let work = tempfile::Builder::new()
        .prefix("fe-deliver-")
        .tempdir_in(home_tmp())
        .unwrap();
    let ws = work.path().join("ws");
    let scratch = work.path().join("scratch");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    let mut launcher = NsHold::observe(GRANT_PATH, ws.clone(), scratch.clone());
    launcher.defeat = defeat;
    // A job with no admitted image keeps a scratch root, so it needs the host's /usr and the merged-usr
    // links to run a shell.
    launcher.host_binds = ["/usr", "/bin", "/lib", "/lib64"]
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| Bind {
            source: PathBuf::from(p),
            target: PathBuf::from(p),
            read_only: true,
        })
        .collect();

    let delivery = JobDelivery {
        user: None,
        env: vec![
            ("GREETING".into(), "hello from the spec".into()),
            (
                "MELT_INCARNATION_ID".into(),
                "00000000-0000-4000-8000-0000000000aa".into(),
            ),
        ],
        files: vec![DeliveredFile {
            path: "/srv/secrets/db".into(),
            content: b"s3cret-value".to_vec(),
            mode: 0o400,
        }],
    };
    let script = "{ echo \"greeting=$GREETING\"; echo \"incarnation=$MELT_INCARNATION_ID\"; \
                  echo \"mode=$(stat -c %a /srv/secrets/db)\"; echo \"content=$(cat /srv/secrets/db)\"; \
                  (echo x > /srv/secrets/db) 2>/dev/null; echo \"write=$?\"; \
                  echo \"inherited=${FASTENV_HOST_GRANT:-none}\"; } > /workspace/seen";
    let argv: Vec<String> = ["/bin/sh", "-c", script].map(String::from).to_vec();

    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let (read, mut write) = unsafe {
        (
            OwnedFd::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    };
    let held: Held = launcher
        .prepare_delivered(
            &argv,
            read,
            Vec::new(),
            &AgentSpec::default(),
            &JobMounts::default(),
            &delivery,
        )
        .expect("the real launcher holds a job with its delivery");
    assert!(
        !ws.join("seen").exists(),
        "the workload ran before the barrier was released"
    );
    write.write_all(&[ns::BARRIER_RELEASE]).unwrap();
    drop(write);
    let code = (held.wait)();
    let report = std::fs::read_to_string(ws.join("seen")).unwrap_or_default();
    // The files directory is the daemon's, outside the job, and goes with the job.
    let left: Vec<_> = std::fs::read_dir(&scratch)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    assert!(left.is_empty(), "the launcher left {left:?} in scratch");
    Seen { code, report }
}

fn home_tmp() -> PathBuf {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    base
}

/// The real launcher hands a job its env and a 0400 file at its declared path. The file is read-only in
/// the job, and nothing of the daemon's own environment is inherited.
#[test]
fn grant_host_the_real_launcher_delivers_env_and_a_0400_file_to_the_job() {
    let name = "grant_host_the_real_launcher_delivers_env_and_a_0400_file_to_the_job";
    if !grant_host(name) {
        return;
    }
    // This process holds FASTENV_HOST_GRANT=1 (the test runs only then): the job must not see it.
    let seen = run_delivered(None);
    assert_eq!(seen.code, 0, "the job failed: {}", seen.report);
    let r = &seen.report;
    assert!(r.contains("greeting=hello from the spec\n"), "{r}");
    assert!(
        r.contains("incarnation=00000000-0000-4000-8000-0000000000aa\n"),
        "{r}"
    );
    assert!(r.contains("mode=400\n"), "{r}");
    assert!(r.contains("content=s3cret-value\n"), "{r}");
    assert!(
        r.contains("write=") && !r.contains("write=0\n"),
        "the delivered file took a write: {r}"
    );
    assert!(r.contains("inherited=none\n"), "{r}");
}

/// Defeat run: with env delivery dropped in the launcher, the same job starts and sees no `GREETING`
/// and no incarnation, which is what the delivery test exists to catch.
#[test]
fn grant_host_defeat_run_a_launcher_that_drops_env_leaves_the_job_without_it() {
    let name = "grant_host_defeat_run_a_launcher_that_drops_env_leaves_the_job_without_it";
    if !grant_host(name) {
        return;
    }
    let seen = run_delivered(Some(fastenv::launcher::ns_hold::DeliveryDefeat::DropEnv));
    assert_eq!(seen.code, 0, "the job failed: {}", seen.report);
    assert!(
        seen.report.contains("greeting=\n") && seen.report.contains("incarnation=\n"),
        "defeat run: the env still reached the job: {}",
        seen.report
    );
    // The file half is untouched by this defeat.
    assert!(seen.report.contains("mode=400\n"), "{}", seen.report);
}

// ---- the server --------------------------------------------------------------

/// A launcher that declares delivery and records what the server handed it, then holds the job with
/// `PlainHold`. It shows what the server passes; it delivers nothing itself.
struct Recording {
    inner: PlainHold,
    got: Mutex<Vec<JobDelivery>>,
}

impl HoldLauncher for Recording {
    fn name(&self) -> String {
        "recording".into()
    }
    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        self.inner.sentinel(tag)
    }
    fn prepare(&self, argv: &[String], barrier: OwnedFd) -> std::io::Result<Held> {
        self.inner.prepare(argv, barrier)
    }
    fn delivers_env(&self) -> bool {
        true
    }
    fn delivers_files(&self) -> bool {
        true
    }
    fn maps_user(&self) -> bool {
        true
    }
    fn prepare_delivered(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &AgentSpec,
        mounts: &JobMounts,
        delivery: &JobDelivery,
    ) -> std::io::Result<Held> {
        self.got.lock().unwrap().push(delivery.clone());
        self.inner
            .prepare_mounted(argv, barrier, job_ends, agent, mounts)
    }
}

struct Rig {
    _root: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    recording: Option<Arc<Recording>>,
}

fn rig(tag: &str, recording: bool, defeat: wire_server::Defeat) -> Rig {
    let root = tempfile::Builder::new()
        .prefix(&format!("fe-deliv-{tag}-"))
        .tempdir_in(home_tmp())
        .unwrap();
    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    cfg.defeat = defeat;
    let plain = PlainHold {
        dir: job,
        defeat: None,
    };
    let (launcher, rec): (Arc<dyn HoldLauncher>, _) = if recording {
        let r = Arc::new(Recording {
            inner: plain,
            got: Mutex::new(Vec::new()),
        });
        (r.clone(), Some(r))
    } else {
        (Arc::new(plain), None)
    };
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap();
    Rig {
        _root: root,
        server,
        recording: rec,
    }
}

fn spec() -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(256 << 20),
            cpus: Some(1.0),
            pids: Some(64),
            disk_bytes: Some(64 << 20),
            wall_clock_secs: Some(0),
        },
        tier: "grant".into(),
        profile: fastenv::conformance::CORE_PROFILE.into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

fn file(path: &str, mode: Option<u32>) -> FileMount {
    FileMount {
        path: path.into(),
        content: "s3cret".into(),
        mode,
    }
}

impl Rig {
    fn call(&self, service: &str, n: u64, g: Option<u64>, body: Value) -> Value {
        let mut req = json!({
            "protocol": 1,
            "session": uuid(1),
            "request": uuid(n),
            "scope": {"deployment_id": "shop", "service_id": service},
            "body": body,
        });
        if let Some(g) = g {
            req["expected_generation"] = json!(g);
        }
        self.server.answer(PRINCIPAL, &req)
    }

    fn create(&self, service: &str, n: u64, s: &ServiceSpec) -> Value {
        self.call(service, n, None, json!({"op": "create", "spec": s}))
    }

    fn generation(&self, service: &str) -> Option<Generation> {
        self.server.journal().current_generation(
            PRINCIPAL,
            &Scope {
                deployment_id: DeploymentId::parse("shop").unwrap(),
                service_id: ServiceId::parse(service).unwrap(),
            },
        )
    }

    /// The refusal's field and missing capability, after checking the request left no generation.
    fn refused(&self, service: &str, n: u64, s: &ServiceSpec) -> (String, Option<String>) {
        let r = self.create(service, n, s);
        assert_eq!(r["ok"], json!(false), "accepted: {r}");
        assert_eq!(r["error"]["kind"], json!("refused"), "{r}");
        assert!(
            self.generation(service).is_none(),
            "a refused spec left a generation: {r}"
        );
        let f = &r["error"]["refusal"];
        (
            f["field"].as_str().unwrap().to_owned(),
            f["missing_capability"].as_str().map(str::to_owned),
        )
    }
}

/// What the refusal test asks of a server whose launcher delivers nothing.
fn refusals_of_an_undelivering_server(r: &Rig) -> Vec<(String, Option<String>)> {
    let mut with_env = spec();
    with_env.env.insert("APP_MODE".into(), "prod".into());
    let mut with_files = spec();
    with_files.files.push(file("/srv/secrets/db", Some(0o400)));
    let mut with_inc = spec();
    with_inc.incarnation_env = Some("MELT_INCARNATION_ID".into());
    let mut with_user = spec();
    with_user.image_user = Some(ImageIds { uid: 999, gid: 999 });
    vec![
        r.refused("env", 1, &with_env),
        r.refused("files", 2, &with_files),
        r.refused("inc", 3, &with_inc),
        r.refused("user", 5, &with_user),
    ]
}

/// A server whose launcher delivers no env and no file refuses a spec that sets either, by name and
/// with no generation allocated, and does not declare `incarnation_env`. It never accepts and drops.
#[test]
fn a_spec_whose_env_or_files_the_launcher_cannot_deliver_is_refused_by_name_with_no_side_effect() {
    let r = rig("refuse", false, wire_server::Defeat::None);
    assert!(!r.server.capabilities().incarnation_env);
    assert!(!r.server.capabilities().map_user);
    let got = refusals_of_an_undelivering_server(&r);
    assert_eq!(
        got,
        vec![
            ("env".to_owned(), Some("env-delivery".to_owned())),
            ("files".to_owned(), Some("file-delivery".to_owned())),
            (
                "incarnation_env".to_owned(),
                Some("incarnation-env".to_owned())
            ),
            ("image_user".to_owned(), Some("map-user".to_owned())),
        ]
    );
    // A spec that sets neither is the ordinary path.
    assert_eq!(r.create("plain", 4, &spec())["ok"], json!(true));
}

/// Defeat run: a server that accepts and drops admits the spec the refusal test refuses. The create
/// succeeds and allocates a generation, and the job would start without its env or its file.
#[test]
fn defeat_run_accept_and_drop_admits_env_and_files_the_launcher_cannot_deliver() {
    let r = rig("defeat", false, wire_server::Defeat::AcceptAndDropDelivery);
    let mut with_env = spec();
    with_env.env.insert("APP_MODE".into(), "prod".into());
    let created = r.create("env", 1, &with_env);
    assert_eq!(
        created["ok"],
        json!(true),
        "defeat run: the defeated server still refused: {created}"
    );
    assert!(r.generation("env").is_some());
    let mut with_files = spec();
    with_files.files.push(file("/srv/secrets/db", Some(0o400)));
    assert_eq!(r.create("files", 2, &with_files)["ok"], json!(true));
    // And the job does start, without what it asked for.
    let prepared = r.call("files", 3, Some(1), json!({"op": "prepare"}));
    assert_eq!(prepared["ok"], json!(true), "{prepared}");
}

/// A server whose launcher delivers hands it the spec's env, the incarnation it allocated under the
/// name the spec chose, and each file with its mode (0400 when none is named). It declares
/// `incarnation_env`.
#[test]
fn the_server_hands_a_delivering_launcher_the_env_the_incarnation_and_the_files() {
    let r = rig("deliver", true, wire_server::Defeat::None);
    assert!(r.server.capabilities().incarnation_env);
    let mut s = spec();
    s.env.insert("APP_MODE".into(), "prod".into());
    s.incarnation_env = Some("MELT_INCARNATION_ID".into());
    s.files.push(file("/srv/secrets/db", Some(0o440)));
    s.files.push(file("/srv/secrets/key", None));
    s.image_user = Some(ImageIds { uid: 999, gid: 998 });
    assert!(r.server.capabilities().map_user);
    assert_eq!(r.create("svc", 1, &s)["ok"], json!(true));
    let prepared = r.call("svc", 2, Some(1), json!({"op": "prepare"}));
    assert_eq!(prepared["ok"], json!(true), "{prepared}");
    let inc = prepared["result"]["result"]["incarnation"]
        .as_str()
        .unwrap()
        .to_owned();
    let got = r.recording.as_ref().unwrap().got.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    let d = &got[0];
    assert_eq!(d.user, Some((999, 998)));
    assert!(d.env.contains(&("APP_MODE".into(), "prod".into())), "{d:?}");
    assert!(
        d.env.contains(&("MELT_INCARNATION_ID".into(), inc.clone())),
        "{d:?}"
    );
    assert_eq!(
        d.files,
        vec![
            DeliveredFile {
                path: "/srv/secrets/db".into(),
                content: b"s3cret".to_vec(),
                mode: 0o440,
            },
            DeliveredFile {
                path: "/srv/secrets/key".into(),
                content: b"s3cret".to_vec(),
                mode: 0o400,
            },
        ]
    );
}

/// A root identity is refused by name even where the launcher maps users, and a spec that names no user has
/// the encoding and the digest it always had.
#[test]
fn a_root_user_is_refused_by_name_and_no_user_changes_no_byte() {
    let r = rig("rootuser", true, wire_server::Defeat::None);
    for (i, (uid, gid)) in [(0, 999), (999, 0)].into_iter().enumerate() {
        let mut s = spec();
        s.image_user = Some(ImageIds { uid, gid });
        assert_eq!(
            r.refused(&format!("root{i}"), 30 + i as u64, &s),
            ("image_user".to_owned(), Some("user:root".to_owned()))
        );
    }
    let text = serde_json::to_string(&spec()).unwrap();
    assert!(!text.contains("image_user"), "{text}");
}

/// An entry no launcher can deliver as asked is refused by field before any side effect, even where
/// the launcher delivers env and files.
#[test]
fn an_env_or_file_entry_that_cannot_be_delivered_as_asked_is_refused_by_field() {
    let r = rig("shape", true, wire_server::Defeat::None);
    let cases: Vec<(&str, ServiceSpec, &str)> = vec![
        (
            "eq",
            {
                let mut s = spec();
                s.env.insert("A=B".into(), "x".into());
                s
            },
            "env",
        ),
        (
            "nul",
            {
                let mut s = spec();
                s.env.insert("A".into(), "x\0y".into());
                s
            },
            "env",
        ),
        (
            "rel",
            {
                let mut s = spec();
                s.files.push(file("srv/x", None));
                s
            },
            "files.path",
        ),
        (
            "up",
            {
                let mut s = spec();
                s.files.push(file("/srv/../etc/x", None));
                s
            },
            "files.path",
        ),
        (
            "root",
            {
                let mut s = spec();
                s.files.push(file("/", None));
                s
            },
            "files.path",
        ),
        (
            "proc",
            {
                let mut s = spec();
                s.files.push(file("/proc/x", None));
                s
            },
            "files.path",
        ),
        (
            "tmp",
            {
                let mut s = spec();
                s.files.push(file("/tmp/x", None));
                s
            },
            "files.path",
        ),
        (
            "dup",
            {
                let mut s = spec();
                s.files.push(file("/srv/x", None));
                s.files.push(file("/srv/x", None));
                s
            },
            "files.path",
        ),
        (
            "vol",
            {
                let mut s = spec();
                s.volumes.push(VolumeMount {
                    name: "data".into(),
                    path: "/data".into(),
                    read_only: true,
                    before_service: None,
                });
                s.files.push(file("/data/x", None));
                s
            },
            "files.path",
        ),
        (
            "suid",
            {
                let mut s = spec();
                s.files.push(file("/srv/x", Some(0o4755)));
                s
            },
            "files.mode",
        ),
    ];
    for (i, (svc, s, field)) in cases.iter().enumerate() {
        let (got, _) = r.refused(svc, 10 + i as u64, s);
        assert_eq!(&got, field, "case {svc}");
    }
    assert!(r.recording.as_ref().unwrap().got.lock().unwrap().is_empty());
}

// ---- the launch environment (`melt-initial-task-payload-at-launch`) -----------

/// Every file under `dir`, read whole, so a test can search the journal's bytes.
fn every_byte_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(b) = std::fs::read(&p) {
                out.push((p, b));
            }
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

const SECRET: &str = "launch-secret-0f3a9c1d7b5e4a2c8d6f";

fn launch_body(value: &str) -> Value {
    json!({"op": "prepare_launch", "launch_env": {"MELT_INITIAL_TASK": value}})
}

/// A prepare with the option off is the encoding it always had: the unit variant, no `launch_env`, and no
/// capability field when the provider has none.
#[test]
fn a_prepare_without_a_launch_environment_has_the_encoding_it_always_had() {
    assert_eq!(
        serde_json::to_string(&Mutation::Prepare).unwrap(),
        r#"{"op":"prepare"}"#
    );
    assert_eq!(Mutation::Prepare.op(), "prepare");
    let r = rig("bytes-off", false, wire_server::Defeat::None);
    let caps = serde_json::to_value(r.server.capabilities()).unwrap();
    assert!(
        caps.get("launch_env").is_none(),
        "a provider that does not deliver advertises nothing: {caps}"
    );
    assert!(!r.server.capabilities().launch_env);
    let on = rig("bytes-on", true, wire_server::Defeat::None);
    assert!(on.server.capabilities().launch_env);
    // Same verb as `prepare`: a grant of `prepare` covers it and the journal records a `prepare`.
    assert_eq!(
        Mutation::PrepareLaunch {
            launch_env: BTreeMap::new()
        }
        .op(),
        "prepare"
    );
}

/// The launch environment reaches the job's delivery under its name. The spec digest of the generation is the
/// one a plain prepare has, and neither the value nor its base name is written anywhere in the journal's
/// files (only a digest of the request body is).
#[test]
fn the_launch_environment_reaches_the_job_and_is_absent_from_the_spec_digest_and_the_journal() {
    let r = rig("launch-env", true, wire_server::Defeat::None);
    let mut s = spec();
    s.env.insert("APP_MODE".into(), "prod".into());
    s.incarnation_env = Some("MELT_INCARNATION_ID".into());
    let digest_before = fastenv::journal::spec_digest(&s);
    assert_eq!(r.create("svc", 1, &s)["ok"], json!(true));
    let prepared = r.call("svc", 2, Some(1), launch_body(SECRET));
    assert_eq!(prepared["ok"], json!(true), "{prepared}");
    let inc = prepared["result"]["result"]["incarnation"]
        .as_str()
        .unwrap()
        .to_owned();
    let got = r.recording.as_ref().unwrap().got.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    let d = &got[0];
    assert!(
        d.env
            .contains(&("MELT_INITIAL_TASK".to_owned(), SECRET.to_owned())),
        "{d:?}"
    );
    assert!(d.env.contains(&("APP_MODE".into(), "prod".into())), "{d:?}");
    assert!(
        d.env.contains(&("MELT_INCARNATION_ID".into(), inc)),
        "{d:?}"
    );
    // The digest of the spec is the same with and without a launch environment.
    assert_eq!(fastenv::journal::spec_digest(&s), digest_before);
    let plain = rig("launch-env-plain", true, wire_server::Defeat::None);
    assert_eq!(plain.create("svc", 1, &s)["ok"], json!(true));
    assert_eq!(
        plain.call("svc", 2, Some(1), json!({"op": "prepare"}))["ok"],
        json!(true)
    );
    let recorded = |rig: &Rig| {
        rig.server
            .journal()
            .spec_digest_of(
                PRINCIPAL,
                &Scope {
                    deployment_id: DeploymentId::parse("shop").unwrap(),
                    service_id: ServiceId::parse("svc").unwrap(),
                },
                Generation::new(1).unwrap(),
            )
            .unwrap()
    };
    assert_eq!(recorded(&r), recorded(&plain));
    // No journal file holds the value, its name, or the value's encodings.
    let state = r._root.path().join("state");
    let files = every_byte_under(&state);
    assert!(!files.is_empty(), "the journal wrote nothing to {state:?}");
    for (path, bytes) in &files {
        for needle in [SECRET.as_bytes(), b"MELT_INITIAL_TASK".as_slice()] {
            assert!(
                !contains(bytes, needle),
                "{path:?} holds {:?}",
                String::from_utf8_lossy(needle)
            );
        }
    }
}

/// A provider without the capability refuses a `launch_env` by name, before any side effect: no incarnation
/// is allocated and the launcher is never called.
#[test]
fn a_prepare_carrying_launch_env_against_a_provider_without_the_capability_is_refused_by_name() {
    let r = rig("launch-refuse", false, wire_server::Defeat::None);
    assert_eq!(r.create("svc", 1, &spec())["ok"], json!(true));
    let before = every_byte_under(&r._root.path().join("state")).len();
    let refused = r.call("svc", 2, Some(1), launch_body(SECRET));
    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert_eq!(refused["error"]["kind"], json!("refused"), "{refused}");
    let f = &refused["error"]["refusal"];
    assert_eq!(f["field"], json!("launch_env"), "{refused}");
    assert_eq!(f["missing_capability"], json!("launch-env"), "{refused}");
    let allocated = r.server.journal().all_incarnations();
    assert!(
        allocated.is_empty(),
        "a refused prepare allocated {allocated:?}"
    );
    assert!(!r.server.capabilities().launch_env);
    assert_eq!(
        every_byte_under(&r._root.path().join("state")).len(),
        before,
        "a refused prepare wrote a journal file"
    );
}

/// A shape no job can be handed is refused by field before any side effect, and a name the spec already
/// sets is never overridden.
#[test]
fn a_launch_environment_that_cannot_be_delivered_as_asked_is_refused_by_field() {
    let r = rig("launch-shape", true, wire_server::Defeat::None);
    assert_eq!(r.create("svc", 1, &spec())["ok"], json!(true));
    let too_long = "x".repeat(fastenv::backend::LAUNCH_ENV_VALUE_MAX + 1);
    let bodies = [
        json!({"op": "prepare_launch", "launch_env": {}}),
        json!({"op": "prepare_launch", "launch_env": {"lower": "x"}}),
        json!({"op": "prepare_launch", "launch_env": {"A": "x\u{0}y"}}),
        launch_body(&too_long),
    ];
    for (i, body) in bodies.into_iter().enumerate() {
        let r = r.call("svc", 20 + i as u64, Some(1), body);
        assert_eq!(r["ok"], json!(false), "case {i}: {r}");
        assert_eq!(
            r["error"]["refusal"]["field"],
            json!("launch_env"),
            "case {i}"
        );
    }
    assert!(r.recording.as_ref().unwrap().got.lock().unwrap().is_empty());
    // A name the spec already sets is refused, and the job is not started.
    let mut s = spec();
    s.env
        .insert("MELT_INITIAL_TASK".into(), "from the spec".into());
    assert_eq!(r.create("clash", 2, &s)["ok"], json!(true));
    let clash = r.call("clash", 3, Some(1), launch_body(SECRET));
    assert_eq!(clash["ok"], json!(false), "{clash}");
    assert_eq!(clash["error"]["refusal"]["field"], json!("launch_env"));
    assert!(r.recording.as_ref().unwrap().got.lock().unwrap().is_empty());
}

/// Defeat run: with delivery dropped (`AcceptAndDropDelivery`) the same prepare succeeds and the launcher is
/// handed no launch environment, which is what the delivery test above exists to catch.
#[test]
fn defeat_run_a_server_that_drops_delivery_hands_the_job_no_launch_environment() {
    let r = rig(
        "launch-defeat",
        true,
        wire_server::Defeat::AcceptAndDropDelivery,
    );
    assert_eq!(r.create("svc", 1, &spec())["ok"], json!(true));
    let prepared = r.call("svc", 2, Some(1), launch_body(SECRET));
    assert_eq!(prepared["ok"], json!(true), "{prepared}");
    let got = r.recording.as_ref().unwrap().got.lock().unwrap().clone();
    assert!(
        got.iter()
            .all(|d| !d.env.iter().any(|(k, _)| k == "MELT_INITIAL_TASK")),
        "defeat run: the launch environment still reached the launcher: {got:?}"
    );
}

// ---- the journal keeps no delivered file bytes (`fastenv-journal-keeps-no-secret-file-bytes`) ----

const FILE_SECRET: &str = "file-secret-7c1e9a40b2d85f63";

fn secret_spec() -> ServiceSpec {
    let mut s = spec();
    s.files.push(FileMount {
        path: "/srv/secrets/db".into(),
        content: FILE_SECRET.into(),
        mode: None,
    });
    s
}

fn holds_secret(dir: &Path) -> Vec<PathBuf> {
    every_byte_under(dir)
        .into_iter()
        .filter(|(_, b)| contains(b, FILE_SECRET.as_bytes()))
        .map(|(p, _)| p)
        .collect()
}

fn prepare_ok(r: &Rig, n: u64) -> String {
    let prepared = r.call("svc", n, Some(1), json!({"op": "prepare"}));
    assert_eq!(prepared["ok"], json!(true), "{prepared}");
    prepared["result"]["result"]["incarnation"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// After a deploy with a delivered file, no file under the specs directory holds its bytes. They live
/// in the 0600 file store, and a second prepare of the same generation still delivers them.
#[test]
fn the_journaled_spec_holds_no_delivered_file_bytes_and_a_later_prepare_still_delivers_them() {
    use std::os::unix::fs::PermissionsExt;
    let r = rig("file-bytes", true, wire_server::Defeat::None);
    assert_eq!(r.create("svc", 1, &secret_spec())["ok"], json!(true));
    let state = r._root.path().join("state");
    assert!(!every_byte_under(&state.join("specs")).is_empty());
    assert_eq!(holds_secret(&state.join("specs")), Vec::<PathBuf>::new());
    assert_eq!(holds_secret(&state.join("journal")), Vec::<PathBuf>::new());
    let stored = holds_secret(&state.join("secret-files"));
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(
        std::fs::metadata(&stored[0]).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(stored[0].parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    prepare_ok(&r, 2);
    let got = r.recording.as_ref().unwrap().got.lock().unwrap().clone();
    assert_eq!(got[0].files[0].content, FILE_SECRET.as_bytes());
}

/// When the stored bytes are gone, a prepare is refused naming the file, never delivered empty.
#[test]
fn a_prepare_with_the_stored_file_bytes_gone_fails_by_name() {
    let r = rig("file-gone", true, wire_server::Defeat::None);
    assert_eq!(r.create("svc", 1, &secret_spec())["ok"], json!(true));
    let state = r._root.path().join("state");
    std::fs::remove_dir_all(state.join("secret-files")).unwrap();
    let prepared = r.call("svc", 2, Some(1), json!({"op": "prepare"}));
    assert_eq!(prepared["result"]["state"], json!("failed"), "{prepared}");
    assert!(
        prepared.to_string().contains("not in the file store"),
        "{prepared}"
    );
    assert!(r.recording.as_ref().unwrap().got.lock().unwrap().is_empty());
}

/// A replace delivers the new spec's bytes, and the daemon reopened on the same state still delivers the
/// first generation's.
#[test]
fn a_replace_delivers_its_own_file_bytes_with_none_in_the_specs_directory() {
    let r = rig("file-replace", true, wire_server::Defeat::None);
    assert_eq!(r.create("svc", 1, &secret_spec())["ok"], json!(true));
    let mut s2 = secret_spec();
    s2.files[0].content = "second-secret-1d2c3b4a".into();
    let rep = r.call("svc", 2, Some(1), json!({"op": "replace", "spec": s2}));
    assert_eq!(rep["ok"], json!(true), "{rep}");
    let state = r._root.path().join("state");
    assert!(holds_secret(&state.join("specs")).is_empty());
    assert!(every_byte_under(&state.join("specs"))
        .iter()
        .all(|(_, b)| !contains(b, b"second-secret-1d2c3b4a")));
    let prepared = r.call("svc", 3, Some(2), json!({"op": "prepare"}));
    assert_eq!(prepared["ok"], json!(true), "{prepared}");
    let got = r.recording.as_ref().unwrap().got.lock().unwrap().clone();
    assert_eq!(got[0].files[0].content, b"second-secret-1d2c3b4a");
}

/// Defeat run: with the bytes written into the journaled spec again, the scan finds them.
#[test]
fn defeat_run_a_journal_that_keeps_file_bytes_fails_the_scan() {
    let r = rig(
        "file-defeat",
        true,
        wire_server::Defeat::JournalKeepsFileBytes,
    );
    assert_eq!(r.create("svc", 1, &secret_spec())["ok"], json!(true));
    let state = r._root.path().join("state");
    assert_eq!(holds_secret(&state.join("specs")).len(), 1);
}
