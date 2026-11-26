//! Tests for `run_turn` (`ctl-native-agent-turn-run`). Advisory evidence. The provider is `FsHost`, a stateful double
//! that keeps every volume as a directory and runs the job's argv as a real process group with the two mounts
//! substituted by their directories (the way the fastenv fixture launcher does). The vendor is a scripted stand-in
//! shell script. No real fastenv, vendor image, claude login or model call is involved: the live login turn is the
//! owner's supervised step and is not reported by any test here. The same job shape runs against the real in-process
//! fastenv server in `crates/fastenv/tests/wire_agent_job.rs` (monorepo).

use super::*;
use crate::native_agent::{CredentialDelivery, EndpointDecl, VENDOR_CONNECT_HOSTS};
use crate::native_agent_volumes::{self as vols, EntryKind};
use crate::native_ci::NativeCiHost;
use crate::native_ci::{
    HostCapabilities, HostError, HostExit, HostPhase, NativeCiRequest, NativeGrant,
};
use crate::{AuthProfile, LOGIN_HOME};
use forge_core::SandboxConfig;
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DIGEST: &str = "sha256:00000000000000000000000000000000000000000000000000000000000000aa";
/// A synthetic login. It is never a real credential. Tests assert it appears nowhere it should not.
const LOGIN_MARK: &str = "SYNTHETIC-LOGIN-MARK-0f3a9c";

// ---- the double ---------------------------------------------------------------------------------------------------

struct Job {
    child: Child,
    pgid: i32,
    incarnation: String,
    out: PathBuf,
    removed: bool,
}

#[derive(Default)]
struct Knobs {
    /// The defeat: `remove` leaves the job's processes alive.
    skip_kill_on_remove: bool,
    /// The defeat: `stop` leaves the job's processes alive.
    skip_kill_on_stop: bool,
    /// Entries appended to the read-back, as a hostile or buggy provider would.
    extra_entries: Vec<ReadEntry>,
}

struct FsHost {
    root: PathBuf,
    jobs: Mutex<HashMap<String, Job>>,
    roles: Mutex<HashMap<String, String>>,
    knobs: Mutex<Knobs>,
    volumes_created: AtomicU32,
    jobs_started: AtomicU32,
    seen: Mutex<Vec<NativeCiRequest>>,
    saw_login_in_job: AtomicBool,
}

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let p = base.join(format!("ctl-turn-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

/// The live, non-zombie pids whose process group is one of `groups`, read from `/proc`.
fn live_in_groups(groups: &[i32]) -> Vec<i32> {
    let mut out = Vec::new();
    for e in fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let rest = stat.rsplit_once(')').unwrap().1;
        let mut f = rest.split_whitespace();
        let state = f.next().unwrap_or("");
        let pgrp: i32 = f.nth(1).and_then(|x| x.parse().ok()).unwrap_or(-1);
        if state != "Z" && state != "X" && groups.contains(&pgrp) {
            out.push(pid);
        }
    }
    out
}

/// Wait until no member of a killed process group is alive. `SIGKILL` is asynchronous, and reaping the leader says
/// nothing about the other members.
fn wait_group_gone(pgid: i32) -> Result<(), HostError> {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let left = live_in_groups(&[pgid]);
        if left.is_empty() {
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(HostError::Failed(format!(
                "processes {left:?} of group {pgid} outlived the kill"
            )));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// End a job's process group the way the real server does for `stop` and `remove`: success only once every member
/// is observed gone.
fn end_group(job: &mut Job) -> Result<(), HostError> {
    // SAFETY: signalling the process group this double started.
    unsafe { libc::kill(-job.pgid, libc::SIGKILL) };
    let _ = job.child.wait();
    wait_group_gone(job.pgid)
}

impl FsHost {
    fn new(root: &Path) -> FsHost {
        fs::create_dir_all(root.join("vols")).unwrap();
        FsHost {
            root: root.to_path_buf(),
            jobs: Mutex::new(HashMap::new()),
            roles: Mutex::new(HashMap::new()),
            knobs: Mutex::new(Knobs::default()),
            volumes_created: AtomicU32::new(0),
            jobs_started: AtomicU32::new(0),
            seen: Mutex::new(Vec::new()),
            saw_login_in_job: AtomicBool::new(false),
        }
    }
    fn tree(&self, name: &str) -> PathBuf {
        self.root.join("vols").join(name)
    }
    fn volumes_left(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.root.join("vols"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
    /// The live, non-zombie pids of every job's process group.
    fn live_pids(&self) -> Vec<i32> {
        let groups: Vec<i32> = self.jobs.lock().unwrap().values().map(|j| j.pgid).collect();
        live_in_groups(&groups)
    }
    fn kill_all(&self) {
        let mut groups = Vec::new();
        for j in self.jobs.lock().unwrap().values_mut() {
            // SAFETY: signalling the process group this double started.
            unsafe { libc::kill(-j.pgid, libc::SIGKILL) };
            let _ = j.child.wait();
            groups.push(j.pgid);
        }
        for pgid in groups {
            // Called from `Drop`, so a survivor is not a second panic.
            let _ = wait_group_gone(pgid);
        }
    }
    fn substitute(&self, s: &str, request: &NativeCiRequest) -> String {
        let mut out = s.to_string();
        let mut mounts: Vec<_> = request.mounts.iter().collect();
        mounts.sort_by_key(|m| std::cmp::Reverse(m.path.len()));
        for m in mounts {
            out = out.replace(&m.path, &self.tree(&m.volume).display().to_string());
        }
        out
    }
}

impl Drop for FsHost {
    fn drop(&mut self) {
        self.kill_all();
    }
}

impl NativeCiHost for FsHost {
    fn capabilities(&self) -> Result<HostCapabilities, HostError> {
        Ok(HostCapabilities {
            profiles: vec!["native-agent".into()],
            endpoints: vec!["vendor".into()],
            mounts: true,
            storage_limit: true,
            user_mapping: true,
            nested: Default::default(),
        })
    }
    fn start(&self, id: &str, request: &NativeCiRequest) -> Result<String, HostError> {
        if let Some(j) = self.jobs.lock().unwrap().get(id) {
            return Ok(j.incarnation.clone());
        }
        for m in &request.mounts {
            if !self.tree(&m.volume).is_dir() {
                return Err(HostError::Unsupported {
                    field: "mount-refused".into(),
                    reason: format!("{}: unknown-volume", m.volume),
                });
            }
        }
        let login = request
            .mounts
            .iter()
            .find(|m| m.path == LOGIN_HOME)
            .map(|m| self.tree(&m.volume).join(LOGIN_FILE_PATH));
        self.saw_login_in_job
            .store(login.is_some_and(|p| p.is_file()), Ordering::SeqCst);
        let argv: Vec<String> = request
            .command
            .iter()
            .map(|a| self.substitute(a, request))
            .collect();
        let n = self.jobs_started.fetch_add(1, Ordering::SeqCst);
        let out = self.root.join(format!("out-{n}"));
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(self.root.join(format!("err-{n}"))).unwrap())
            .process_group(0);
        for (k, v) in &request.env {
            cmd.env(k, self.substitute(v, request));
        }
        cmd.env("PATH", "/usr/bin:/bin");
        let child = cmd.spawn().map_err(|e| HostError::Failed(e.to_string()))?;
        let pgid = child.id() as i32;
        let incarnation = format!("inc-{n}");
        self.seen.lock().unwrap().push(request.clone());
        self.jobs.lock().unwrap().insert(
            id.to_string(),
            Job {
                child,
                pgid,
                incarnation: incarnation.clone(),
                out,
                removed: false,
            },
        );
        Ok(incarnation)
    }
    fn observe(&self, id: &str) -> Result<crate::native_ci::HostObservation, HostError> {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(j) = jobs.get_mut(id) else {
            return Ok(crate::native_ci::HostObservation {
                phase: HostPhase::Absent,
                incarnation: None,
                exit: None,
            });
        };
        if j.removed {
            return Ok(crate::native_ci::HostObservation {
                phase: HostPhase::Removed,
                incarnation: Some(j.incarnation.clone()),
                exit: None,
            });
        }
        let (phase, exit) = match j.child.try_wait().unwrap() {
            None => (HostPhase::Running, None),
            Some(st) => {
                use std::os::unix::process::ExitStatusExt;
                let exit = match (st.code(), st.signal()) {
                    (Some(c), _) => HostExit::Code(c),
                    (None, Some(s)) => HostExit::Signal(s),
                    _ => HostExit::Unobserved,
                };
                (HostPhase::Exited, Some(exit))
            }
        };
        Ok(crate::native_ci::HostObservation {
            phase,
            incarnation: Some(j.incarnation.clone()),
            exit,
        })
    }
    fn receipt(&self, _incarnation: &str) -> Result<Option<Vec<u8>>, HostError> {
        // Like the real server: no `attest`.
        Err(HostError::Unsupported {
            field: "receipt".into(),
            reason: "the server serves no attest".into(),
        })
    }
    fn stop(&self, id: &str, _incarnation: &str, _grace: u64) -> Result<(), HostError> {
        let skip = self.knobs.lock().unwrap().skip_kill_on_stop;
        let mut jobs = self.jobs.lock().unwrap();
        if let (Some(j), false) = (jobs.get_mut(id), skip) {
            end_group(j)?;
        }
        Ok(())
    }
}

impl NativeAgentHost for FsHost {
    fn endpoint(&self, _name: &str) -> Result<EndpointDecl, HostError> {
        Ok(EndpointDecl {
            class: "vendor_connect".into(),
            hosts: VENDOR_CONNECT_HOSTS.iter().map(|h| h.to_string()).collect(),
        })
    }
    fn output(&self, id: &str) -> Result<Option<Vec<u8>>, HostError> {
        let jobs = self.jobs.lock().unwrap();
        Ok(jobs.get(id).and_then(|j| fs::read(&j.out).ok()))
    }
    fn remove(&self, id: &str) -> Result<(), HostError> {
        let skip = self.knobs.lock().unwrap().skip_kill_on_remove;
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(j) = jobs.get_mut(id) {
            if !skip {
                end_group(j)?;
            }
            j.removed = true;
        }
        Ok(())
    }
    fn descendants(&self, id: &str) -> Result<Vec<u32>, HostError> {
        let pgid = match self.jobs.lock().unwrap().get(id) {
            Some(j) => j.pgid,
            None => return Ok(Vec::new()),
        };
        Ok(self
            .live_pids()
            .into_iter()
            .filter(|p| {
                fs::read_to_string(format!("/proc/{p}/stat"))
                    .ok()
                    .and_then(|s| {
                        s.rsplit_once(')')
                            .and_then(|r| r.1.split_whitespace().nth(2).map(str::to_string))
                    })
                    .and_then(|g| g.parse::<i32>().ok())
                    == Some(pgid)
            })
            .map(|p| p as u32)
            .collect())
    }
}

impl VolumeProvider for FsHost {
    fn create_volume(&self, name: &str, _quota: u64) -> Result<(), VolumeRefusal> {
        self.volumes_created.fetch_add(1, Ordering::SeqCst);
        fs::create_dir_all(self.tree(name)).unwrap();
        self.roles
            .lock()
            .unwrap()
            .insert(name.into(), "worktree".into());
        Ok(())
    }
    fn create_login_volume(&self, name: &str, _quota: u64) -> Result<(), VolumeRefusal> {
        self.volumes_created.fetch_add(1, Ordering::SeqCst);
        fs::create_dir_all(self.tree(name)).unwrap();
        self.roles
            .lock()
            .unwrap()
            .insert(name.into(), "login".into());
        Ok(())
    }
    fn import_tree(&self, name: &str, tree: &vols::TreeManifest) -> Result<(), VolumeRefusal> {
        for e in &tree.entries {
            let dest = self.tree(name).join(&e.rel);
            match &e.kind {
                EntryKind::Dir => fs::create_dir_all(&dest).unwrap(),
                EntryKind::File { .. } => {
                    fs::copy(tree.root.join(&e.rel), &dest).unwrap();
                }
                EntryKind::Symlink { .. } => {}
            }
        }
        Ok(())
    }
    fn remove_volume(&self, name: &str) -> Result<(), VolumeRefusal> {
        let _ = fs::remove_dir_all(self.tree(name));
        Ok(())
    }
    fn list_volumes(&self, prefix: &str) -> Result<Vec<String>, VolumeRefusal> {
        Ok(self
            .volumes_left()
            .into_iter()
            .filter(|n| n.starts_with(prefix))
            .collect())
    }
}

impl TurnProvider for FsHost {
    fn deliver_login(&self, volume: &str, login: &[u8]) -> Result<(), VolumeRefusal> {
        // The server admits the login at one path and only in a login-role volume.
        if self.roles.lock().unwrap().get(volume).map(String::as_str) != Some("login") {
            return Err(VolumeRefusal {
                name: "path-secret",
                detail: "the login file is admitted only in a login volume".into(),
            });
        }
        let p = self.tree(volume).join(LOGIN_FILE_PATH);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, login).unwrap();
        Ok(())
    }
    fn put_bytes(&self, volume: &str, path: &str, bytes: &[u8]) -> Result<(), VolumeRefusal> {
        fs::write(self.tree(volume).join(path), bytes).unwrap();
        Ok(())
    }
    fn read_tree(&self, volume: &str) -> Result<Vec<ReadEntry>, VolumeRefusal> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<ReadEntry>) {
            let mut names: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
            names.sort_by_key(|e| e.file_name());
            for e in names {
                let p = e.path();
                let rel = p.strip_prefix(root).unwrap().display().to_string();
                if p.is_dir() {
                    out.push(ReadEntry {
                        path: rel,
                        kind: "dir".into(),
                        size: 0,
                        mode: "755".into(),
                        sha256: String::new(),
                    });
                    walk(root, &p, out);
                } else {
                    let bytes = fs::read(&p).unwrap();
                    out.push(ReadEntry {
                        path: rel,
                        kind: "file".into(),
                        size: bytes.len() as u64,
                        mode: "644".into(),
                        sha256: crate::native_ci::hex(
                            digest::digest(&digest::SHA256, &bytes).as_ref(),
                        ),
                    });
                }
            }
        }
        let root = self.tree(volume);
        let mut out = Vec::new();
        walk(&root, &root, &mut out);
        out.extend(self.knobs.lock().unwrap().extra_entries.clone());
        Ok(out)
    }
    fn read_file(&self, volume: &str, entry: &ReadEntry) -> Result<Vec<u8>, VolumeRefusal> {
        // A hostile entry has no file behind it: serve fixed bytes whose digest it names.
        match fs::read(self.tree(volume).join(&entry.path)) {
            Ok(b) => Ok(b),
            Err(_) => Ok(b"hostile".to_vec()),
        }
    }
}

// ---- the rig --------------------------------------------------------------------------------------------------------

fn claude_profile() -> AuthProfile {
    AuthProfile {
        vendor: "claude".into(),
        credential_paths: vec![LOGIN_FILE_PATH.into()],
        api_key_env: vec!["ANTHROPIC_API_KEY".into(), "ANTHROPIC_AUTH_TOKEN".into()],
        egress_hosts: vec![
            "api.anthropic.com".into(),
            "console.anthropic.com".into(),
            "platform.claude.com".into(),
        ],
        expiry_json_path: Vec::new(),
        login_hint: String::new(),
        host_credential_files: Vec::new(),
        container_env: vec![("CLAUDE_CONFIG_DIR".into(), format!("{LOGIN_HOME}/.claude"))],
        source_note: String::new(),
    }
}

fn switched() -> SandboxConfig {
    SandboxConfig {
        image: "agent@sha256:aa".into(),
        agent_backend: "fastenv".into(),
        ..SandboxConfig::default()
    }
}

/// The scripted vendor stand-in. It reads the prompt on stdin, checks the login is in its HOME, edits the
/// worktree, and prints a JSON reply. It never prints the login.
fn write_stand_in(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("fake-vendor");
    fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

const EDITING_VENDOR: &str = r#"
prompt=$(cat)
[ -s "$HOME/.claude/.credentials.json" ] || { echo no-login; exit 9; }
[ -z "$ANTHROPIC_API_KEY" ] || { echo raw-key; exit 8; }
[ "$HTTPS_PROXY" = "http://127.0.0.1:3128" ] || { echo bad-proxy; exit 7; }
echo "edited" >> a.txt
mkdir -p new && echo "$prompt" > new/sub.txt
rm -f gone.txt
printf '{"result":"done","is_error":false}'
exit "${VENDOR_EXIT:-0}"
"#;

struct Rig {
    dir: PathBuf,
    root: PathBuf,
    wt: PathBuf,
    host: FsHost,
    config: SandboxConfig,
    profile: AuthProfile,
    login: LoginBytes,
    vendor: PathBuf,
    journal: PathBuf,
}

impl Rig {
    fn new(tag: &str, vendor_body: &str) -> Rig {
        let dir = scratch(tag);
        let root = dir.join("worktrees");
        let wt = root.join("a");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join("a.txt"), "hello\n").unwrap();
        fs::write(wt.join("gone.txt"), "bye\n").unwrap();
        fs::write(wt.join(".git"), "gitdir: /elsewhere/.git/worktrees/a\n").unwrap();
        let vendor = write_stand_in(&dir, vendor_body);
        Rig {
            host: FsHost::new(&dir.join("provider")),
            journal: dir.join("journal"),
            dir,
            root,
            wt,
            config: switched(),
            profile: claude_profile(),
            login: LoginBytes(LOGIN_MARK.as_bytes().to_vec()),
            vendor,
        }
    }

    fn spec<'a>(
        &'a self,
        host_env: &'a dyn Fn(&str) -> Option<String>,
        prompt: Option<&'a [u8]>,
    ) -> TurnSpec<'a> {
        TurnSpec {
            job: AgentJobSpec {
                config: &self.config,
                profile: Some(&self.profile),
                vendor_argv: vec![self.vendor.display().to_string(), "-p".into()],
                worktree: &self.wt,
                worktree_volume: String::new(),
                login_volume: String::new(),
                head_sha: "abc123".into(),
                grant: NativeGrant {
                    principal: "agent-user".into(),
                    domain: "monorepo".into(),
                },
                controller_epoch: NonZeroU64::new(7).unwrap(),
                image_repository: "registry.example/agent".into(),
                image_digest: DIGEST.into(),
                uid: 1003,
                gid: 1003,
                wall_clock_secs: 60,
                credential: CredentialDelivery::PrivateLoginCopy,
                host_env,
            },
            turn_id: "t1",
            worktrees_root: &self.root,
            prompt,
            login: &self.login,
            journal: Some(&self.journal),
        }
    }

    fn run(&self, cancel_after_polls: Option<u32>, pause: &dyn Fn()) -> TurnOutcome {
        let polls = AtomicU32::new(0);
        let now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };
        let cancelled = || match cancel_after_polls {
            Some(n) => polls.fetch_add(1, Ordering::SeqCst) >= n,
            None => false,
        };
        let env = RunEnv {
            now_secs: &now,
            pause,
            cancelled: &cancelled,
        };
        let no_env = |_: &str| None;
        run_turn(&self.host, &self.spec(&no_env, Some(b"fix the bug")), &env)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.host.kill_all();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn sleep_a_little() {
    std::thread::sleep(std::time::Duration::from_millis(20));
}

/// Everything a finished turn must leave behind: no process, no volume. `Err` says what leaked.
fn leak_check(h: &FsHost) -> Result<(), String> {
    let live = h.live_pids();
    if !live.is_empty() {
        return Err(format!("processes {live:?} are still alive"));
    }
    let left = h.volumes_left();
    if !left.is_empty() {
        return Err(format!("volumes {left:?} are left behind"));
    }
    Ok(())
}

fn refused_name(o: &TurnOutcome) -> &'static str {
    match o {
        TurnOutcome::Refused(r) => r.name,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// ---- the turn runs ------------------------------------------------------------------------------------------------

#[test]
fn a_native_turn_runs_the_vendor_on_the_copy_and_brings_the_edits_back() {
    let rig = Rig::new("run", EDITING_VENDOR);
    let o = rig.run(None, &sleep_a_little);
    let TurnOutcome::Reply {
        exit_code,
        stdout,
        tier,
        written,
        deleted,
    } = &o
    else {
        panic!("not a reply: {o:?}");
    };
    assert_eq!(*exit_code, 0);
    assert_eq!(
        *tier,
        EvidenceTier::Advisory,
        "no receipt: advisory, never attested"
    );
    assert!(String::from_utf8_lossy(stdout).contains("\"result\":\"done\""));
    // The edits came back: a changed file, a new one in a new directory, and a deletion.
    assert_eq!(
        fs::read_to_string(rig.wt.join("a.txt")).unwrap(),
        "hello\nedited\n"
    );
    assert_eq!(
        fs::read_to_string(rig.wt.join("new/sub.txt")).unwrap(),
        "fix the bug\n",
        "the prompt reached the vendor's stdin through the copy, not an argv"
    );
    assert!(!rig.wt.join("gone.txt").exists());
    assert!(written.contains(&"a.txt".to_string()) && written.contains(&"new/sub.txt".to_string()));
    assert_eq!(deleted, &vec!["gone.txt".to_string()]);
    // The prompt file and `.git` never reach the worktree. `.git` was never in the copy.
    assert!(!rig.wt.join(PROMPT_FILE).exists());
    assert_eq!(
        fs::read_to_string(rig.wt.join(".git")).unwrap(),
        "gitdir: /elsewhere/.git/worktrees/a\n"
    );
    // The login was in the job's HOME, and the stand-in saw no raw key and the loopback proxy.
    assert!(rig.host.saw_login_in_job.load(Ordering::SeqCst));
    // Nothing is left: no process, no volume, no journal record.
    assert_eq!(leak_check(&rig.host), Ok(()));
    assert_eq!(
        fs::read_dir(&rig.journal).map(|d| d.count()).unwrap_or(0),
        0
    );
}

#[test]
fn the_job_request_mounts_exactly_two_volumes_and_one_endpoint_and_no_secret() {
    let rig = Rig::new("shape", EDITING_VENDOR);
    assert!(matches!(
        rig.run(None, &sleep_a_little),
        TurnOutcome::Reply { .. }
    ));
    let seen = rig.host.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let r = &seen[0];
    let paths: Vec<_> = r.mounts.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, [STABLE_WORKDIR, LOGIN_HOME]);
    assert_eq!(r.egress, vec!["vendor".to_string()]);
    assert_eq!(r.profile, "native-agent");
    assert!(r
        .env
        .iter()
        .any(|(k, v)| k == "HTTPS_PROXY" && v == "http://127.0.0.1:3128"));
    assert!(r
        .env
        .iter()
        .all(|(k, _)| !k.contains("API_KEY") && !k.contains("TOKEN")));
    // Neither the prompt nor the login is in the argv or the environment.
    let all = format!("{:?} {:?}", r.command, r.env);
    assert!(!all.contains("fix the bug"), "{all}");
    assert!(!all.contains(LOGIN_MARK), "{all}");
    // The job's command is the `sh` wrapper: it enters the copy and reads the prompt file.
    assert_eq!(r.command[0], "/bin/sh");
    assert!(r.command[2].contains("cd /workspace") && r.command[2].contains(PROMPT_FILE));
}

#[test]
fn a_vendor_that_exits_nonzero_is_still_a_reply_and_its_edits_still_return() {
    let rig = Rig::new("nonzero", &EDITING_VENDOR.replace("${VENDOR_EXIT:-0}", "3"));
    let TurnOutcome::Reply {
        exit_code, written, ..
    } = rig.run(None, &sleep_a_little)
    else {
        panic!("a non-zero vendor exit is a reply");
    };
    assert_eq!(exit_code, 3);
    assert!(written.contains(&"a.txt".to_string()));
    assert_eq!(leak_check(&rig.host), Ok(()));
}

#[test]
fn no_prompt_gives_the_vendor_an_empty_stdin() {
    let rig = Rig::new("noprompt", "cat > /dev/null; printf ok");
    let no_env = |_: &str| None;
    let now = || 0u64;
    let never = || false;
    let pause = || sleep_a_little();
    let env = RunEnv {
        now_secs: &now,
        pause: &pause,
        cancelled: &never,
    };
    let o = run_turn(&rig.host, &rig.spec(&no_env, None), &env);
    assert!(
        matches!(&o, TurnOutcome::Reply { stdout, .. } if stdout == b"ok"),
        "{o:?}"
    );
    assert!(!rig.host.tree("ctl-agent-t1-wt").exists());
}

// ---- refusals, by name, before any volume or job -------------------------------------------------------------------

fn assert_untouched(rig: &Rig) {
    assert_eq!(
        rig.host.volumes_created.load(Ordering::SeqCst),
        0,
        "a volume was made"
    );
    assert_eq!(
        rig.host.jobs_started.load(Ordering::SeqCst),
        0,
        "a job was started"
    );
    assert_eq!(
        fs::read_dir(&rig.journal).map(|d| d.count()).unwrap_or(0),
        0
    );
}

#[test]
fn hostile_vectors_are_refused_by_name_before_any_side_effect() {
    // A raw API key in the host environment.
    let rig = Rig::new("raw", EDITING_VENDOR);
    let with_key = |n: &str| (n == "ANTHROPIC_API_KEY").then(|| "sk-test".to_string());
    let (now, never, pause) = (|| 0u64, || false, || ());
    let env = RunEnv {
        now_secs: &now,
        pause: &pause,
        cancelled: &never,
    };
    let o = run_turn(&rig.host, &rig.spec(&with_key, Some(b"p")), &env);
    assert_eq!(refused_name(&o), "raw-key-client");
    assert_untouched(&rig);

    // A forwarded `--env` name.
    let mut rig = Rig::new("env", EDITING_VENDOR);
    rig.config.env = vec!["GITHUB_TOKEN".into()];
    let no_env = |_: &str| None;
    let o = run_turn(&rig.host, &rig.spec(&no_env, Some(b"p")), &env);
    assert_eq!(refused_name(&o), "raw-key-client");
    assert_untouched(&rig);

    // A secret inside the worktree.
    let rig = Rig::new("secret", EDITING_VENDOR);
    fs::write(rig.wt.join(".env"), "TOKEN=x").unwrap();
    let o = run_turn(&rig.host, &rig.spec(&no_env, Some(b"p")), &env);
    assert_eq!(refused_name(&o), "secret-path");
    assert_untouched(&rig);

    // A symlink out of the worktree.
    let rig = Rig::new("symlink", EDITING_VENDOR);
    std::os::unix::fs::symlink("/etc", rig.wt.join("etc-link")).unwrap();
    let o = run_turn(&rig.host, &rig.spec(&no_env, Some(b"p")), &env);
    assert_eq!(refused_name(&o), "symlink-escapes-worktree");
    assert_untouched(&rig);

    // A worktree outside the approved root, and the root itself.
    let rig = Rig::new("cross", EDITING_VENDOR);
    let other = rig.dir.join("elsewhere");
    fs::create_dir_all(&other).unwrap();
    let mut spec = rig.spec(&no_env, Some(b"p"));
    spec.job.worktree = &other;
    assert_eq!(
        refused_name(&run_turn(&rig.host, &spec, &env)),
        "cross-worktree-path"
    );
    spec.job.worktree = &rig.root;
    assert_eq!(
        refused_name(&run_turn(&rig.host, &spec, &env)),
        "cross-worktree-path"
    );
    assert_untouched(&rig);

    // A path with `..` in it.
    let dotted = rig.root.join("a/../a");
    spec.job.worktree = &dotted;
    let name = refused_name(&run_turn(&rig.host, &spec, &env));
    assert!(
        name == "worktree-not-isolated" || name == "cross-worktree-path",
        "{name}"
    );
    assert_untouched(&rig);

    // Broader network, docker-only settings, a vendor with no profile, an unsettled host, a monitored proxy.
    let mut rig = Rig::new("net", EDITING_VENDOR);
    rig.config.network = "bridge".into();
    assert_eq!(
        refused_name(&run_turn(&rig.host, &rig.spec(&no_env, Some(b"p")), &env)),
        "broader-network"
    );
    let mut rig2 = Rig::new("hosts", EDITING_VENDOR);
    rig2.profile.egress_hosts.push("evil.example".into());
    assert_eq!(
        refused_name(&run_turn(&rig2.host, &rig2.spec(&no_env, Some(b"p")), &env)),
        "connect-host-not-settled"
    );
    let rig3 = Rig::new("monitored", EDITING_VENDOR);
    let mut spec3 = rig3.spec(&no_env, Some(b"p"));
    spec3.job.credential = CredentialDelivery::MonitoredProxy;
    assert_eq!(
        refused_name(&run_turn(&rig3.host, &spec3, &env)),
        "monitored-proxy-not-proven"
    );
    let rig4 = Rig::new("noprofile", EDITING_VENDOR);
    let mut spec4 = rig4.spec(&no_env, Some(b"p"));
    spec4.job.profile = None;
    assert_eq!(
        refused_name(&run_turn(&rig4.host, &spec4, &env)),
        "vendor-has-no-login-profile"
    );
    for r in [&rig, &rig2, &rig3, &rig4] {
        assert_untouched(r);
    }

    // A login path the native login home does not admit, and an empty login.
    let mut rig5 = Rig::new("loginpath", EDITING_VENDOR);
    rig5.profile.credential_paths = vec![".codex/auth.json".into()];
    assert_eq!(
        refused_name(&run_turn(&rig5.host, &rig5.spec(&no_env, Some(b"p")), &env)),
        "login-path-not-served"
    );
    let mut rig6 = Rig::new("nologin", EDITING_VENDOR);
    rig6.login = LoginBytes(Vec::new());
    assert_eq!(
        refused_name(&run_turn(&rig6.host, &rig6.spec(&no_env, Some(b"p")), &env)),
        "login-missing"
    );
    assert_untouched(&rig5);
    assert_untouched(&rig6);
}

#[test]
fn the_login_goes_only_to_the_login_volume_and_is_never_in_a_message() {
    let rig = Rig::new("loginonly", EDITING_VENDOR);
    // Delivering to a worktree-role volume is refused by name, with no byte of the login in the refusal.
    rig.host.create_volume("ctl-agent-x-wt", 1 << 20).unwrap();
    let err = rig
        .host
        .deliver_login("ctl-agent-x-wt", LOGIN_MARK.as_bytes())
        .unwrap_err();
    assert_eq!(err.name, "path-secret");
    assert!(!err.to_string().contains(LOGIN_MARK));
    assert!(!format!("{:?}", rig.login).contains(LOGIN_MARK));
    // A whole turn: the login is in no stdout, and the worktree volume never held it.
    let TurnOutcome::Reply {
        stdout, written, ..
    } = rig.run(None, &sleep_a_little)
    else {
        panic!()
    };
    assert!(!String::from_utf8_lossy(&stdout).contains(LOGIN_MARK));
    assert!(written.iter().all(|w| !w.contains("credentials")));
    for e in fs::read_dir(&rig.wt).unwrap().flatten() {
        let t = fs::read_to_string(e.path()).unwrap_or_default();
        assert!(!t.contains(LOGIN_MARK), "{:?}", e.path());
    }
}

// ---- cancel and restart --------------------------------------------------------------------------------------------

const SLEEPING_VENDOR: &str = "cat > /dev/null; sleep 300 & sleep 300 & wait";

#[test]
fn cancel_mid_turn_leaves_no_process_no_volume_and_writes_nothing_back() {
    let rig = Rig::new(
        "cancel",
        &format!("echo changed >> a.txt; {SLEEPING_VENDOR}"),
    );
    let o = rig.run(Some(5), &sleep_a_little);
    let TurnOutcome::NotReply {
        why,
        cleanup_confirmed,
        ..
    } = &o
    else {
        panic!("a cancelled turn is not a reply: {o:?}");
    };
    assert_eq!(*why, NotReply::Cancelled);
    assert!(*cleanup_confirmed, "{o:?}");
    assert_eq!(leak_check(&rig.host), Ok(()));
    assert_eq!(
        fs::read_to_string(rig.wt.join("a.txt")).unwrap(),
        "hello\n",
        "no partial edit came back"
    );
    assert_eq!(
        fs::read_dir(&rig.journal).map(|d| d.count()).unwrap_or(0),
        0
    );
}

#[test]
fn cancel_before_the_job_starts_still_removes_both_volumes() {
    let rig = Rig::new("cancel0", SLEEPING_VENDOR);
    let o = rig.run(Some(0), &sleep_a_little);
    assert!(
        matches!(
            &o,
            TurnOutcome::NotReply {
                why: NotReply::Cancelled,
                ..
            }
        ),
        "{o:?}"
    );
    assert_eq!(rig.host.jobs_started.load(Ordering::SeqCst), 0);
    assert_eq!(leak_check(&rig.host), Ok(()));
}

/// Defeat run: a provider that skips child cleanup on cancel (no kill on stop, none on remove) leaves the vendor's
/// processes alive. The turn is then never reported as cleaned up, and the leak check the cancel test uses fails.
#[test]
fn defeat_run_skipping_child_cleanup_on_cancel_leaks_and_the_leak_test_fails() {
    let rig = Rig::new("defeat-kill", SLEEPING_VENDOR);
    {
        let mut k = rig.host.knobs.lock().unwrap();
        k.skip_kill_on_remove = true;
        k.skip_kill_on_stop = true;
    }
    let o = rig.run(Some(5), &sleep_a_little);
    let TurnOutcome::NotReply {
        why,
        cleanup_confirmed,
        detail,
    } = &o
    else {
        panic!("{o:?}")
    };
    assert_eq!(*why, NotReply::Unconfirmed, "{detail}");
    assert!(
        !*cleanup_confirmed,
        "a surviving child is never a confirmed cleanup"
    );
    assert!(detail.contains("survived"), "{detail}");
    let err = leak_check(&rig.host).unwrap_err();
    assert!(err.contains("still alive"), "{err}");
    // The record stays, so a restart finds the job.
    assert_eq!(fs::read_dir(&rig.journal).unwrap().count(), 1);
    rig.host.kill_all();
}

/// The leak test, shown to fail: a started job whose removal skips the kill leaves processes the check names.
#[test]
fn defeat_run_a_job_removed_without_killing_its_children_is_caught_by_the_leak_check() {
    let rig = Rig::new("defeat-leak", SLEEPING_VENDOR);
    rig.host.knobs.lock().unwrap().skip_kill_on_remove = true;
    let request = {
        let no_env = |_: &str| None;
        let mut spec = rig.spec(&no_env, None).job;
        spec.worktree_volume = "ctl-agent-d-wt".into();
        spec.login_volume = "ctl-agent-d-home".into();
        spec.vendor_argv = wrap_command(&[rig.vendor.display().to_string()], false);
        build_request(&spec).unwrap()
    };
    rig.host.create_volume("ctl-agent-d-wt", 1 << 20).unwrap();
    rig.host
        .create_login_volume("ctl-agent-d-home", 1 << 20)
        .unwrap();
    let id = request.job.job_id();
    rig.host.start(&id, &request.job).unwrap();
    // The cancel path: remove, then the inventory.
    rig.host.remove(&id).unwrap();
    let left = rig.host.descendants(&id).unwrap();
    assert!(!left.is_empty(), "the defeat leaves processes");
    assert!(
        leak_check(&rig.host).is_err(),
        "the leak check catches them"
    );
    // Undefeated, the same sequence leaves nothing.
    rig.host.knobs.lock().unwrap().skip_kill_on_remove = false;
    rig.host.remove(&id).unwrap();
    rig.host.remove_volume("ctl-agent-d-wt").unwrap();
    rig.host.remove_volume("ctl-agent-d-home").unwrap();
    assert_eq!(rig.host.descendants(&id).unwrap(), Vec::<u32>::new());
    assert_eq!(leak_check(&rig.host), Ok(()));
}

/// Defeat run: the cancel path that never removes the volumes (`native_agent_volumes::Defeat`) leaves them, and the
/// same leak check reports it.
#[test]
fn defeat_run_cancel_that_skips_volume_removal_leaves_volumes_and_the_leak_test_fails() {
    let rig = Rig::new("defeat-vol", SLEEPING_VENDOR);
    vols::DEFEAT.with(|d| d.set(vols::Defeat::SkipRemoveOnCancel));
    let o = rig.run(Some(5), &sleep_a_little);
    vols::DEFEAT.with(|d| d.set(vols::Defeat::None));
    assert!(
        matches!(
            o,
            TurnOutcome::NotReply {
                why: NotReply::Cancelled,
                ..
            }
        ),
        "{o:?}"
    );
    let err = leak_check(&rig.host).unwrap_err();
    assert!(err.contains("volumes"), "{err}");
}

#[test]
fn a_dead_controllers_turn_is_stopped_and_removed_at_restart_and_a_live_ones_is_not() {
    let rig = Rig::new("restart", SLEEPING_VENDOR);
    // A turn that was running when its controller died: volumes, a live job, a record naming a pid that is gone.
    rig.host
        .create_volume("ctl-agent-dead-wt", 1 << 20)
        .unwrap();
    rig.host
        .create_login_volume("ctl-agent-dead-home", 1 << 20)
        .unwrap();
    let no_env = |_: &str| None;
    let mut spec = rig.spec(&no_env, None).job;
    spec.worktree_volume = "ctl-agent-dead-wt".into();
    spec.login_volume = "ctl-agent-dead-home".into();
    spec.vendor_argv = wrap_command(&[rig.vendor.display().to_string()], false);
    let request = build_request(&spec).unwrap();
    let id = request.job.job_id();
    rig.host.start(&id, &request.job).unwrap();
    assert!(!rig.host.live_pids().is_empty());
    let me = std::process::id();
    let dead = TurnRecord {
        turn_id: "dead".into(),
        job_id: id.clone(),
        worktree_volume: "ctl-agent-dead-wt".into(),
        login_volume: "ctl-agent-dead-home".into(),
        pid: me,
        start_ticks: proc_start_ticks(me).unwrap() + 1, // a different start time: the pid was reused
    };
    // A second record whose controller is this live process.
    rig.host
        .create_volume("ctl-agent-live-wt", 1 << 20)
        .unwrap();
    let live = TurnRecord {
        turn_id: "live".into(),
        job_id: "ci-live".into(),
        worktree_volume: "ctl-agent-live-wt".into(),
        login_volume: "ctl-agent-live-home".into(),
        pid: me,
        start_ticks: proc_start_ticks(me).unwrap(),
    };
    write_record(&rig.journal, &dead).unwrap();
    write_record(&rig.journal, &live).unwrap();
    let cleaned = reap_dead_turns(&rig.host, &rig.journal, &sleep_a_little).unwrap();
    assert_eq!(cleaned, vec!["dead".to_string()]);
    assert!(
        rig.host.live_pids().is_empty(),
        "the dead turn's processes are gone"
    );
    assert_eq!(
        rig.host.volumes_left(),
        vec!["ctl-agent-live-wt".to_string()],
        "only the live turn's volume remains"
    );
    assert!(record_path(&rig.journal, "live").exists());
    assert!(!record_path(&rig.journal, "dead").exists());
}

// ---- the edits coming back ----------------------------------------------------------------------------------------

#[test]
fn a_host_edit_made_during_the_turn_is_not_overwritten_and_nothing_is_written() {
    let rig = Rig::new("conflict", &format!("sleep 1; {EDITING_VENDOR}"));
    let wt = rig.wt.clone();
    // The operator edits a.txt on the host while the job runs.
    let pause = move || {
        let _ = fs::write(wt.join("a.txt"), "host edit\n");
        sleep_a_little();
    };
    let o = rig.run(None, &pause);
    let TurnOutcome::NotReply {
        why,
        detail,
        cleanup_confirmed,
    } = &o
    else {
        panic!("{o:?}")
    };
    assert_eq!(*why, NotReply::Unconfirmed);
    assert!(detail.contains("worktree-changed-during-turn"), "{detail}");
    assert!(
        *cleanup_confirmed,
        "the job and volumes are still shown gone"
    );
    assert_eq!(
        fs::read_to_string(rig.wt.join("a.txt")).unwrap(),
        "host edit\n"
    );
    assert!(
        rig.wt.join("gone.txt").exists(),
        "no deletion was applied either"
    );
    assert!(!rig.wt.join("new").exists());
    assert_eq!(leak_check(&rig.host), Ok(()));
}

#[test]
fn a_hostile_read_back_cannot_write_outside_or_into_git_or_over_a_secret() {
    for (tag, path, expect) in [
        ("up", "../escaped.txt", "write-back-path-refused"),
        ("abs", "/tmp/escaped.txt", "write-back-path-refused"),
        ("git", ".git/hooks/pre-commit", "write-back-path-refused"),
        ("gitfile", ".git", "write-back-path-refused"),
        ("secret", "sub/.env", "secret-path"),
        ("key", "deploy.pem", "secret-path"),
    ] {
        let rig = Rig::new(&format!("hostile-{tag}"), "cat > /dev/null; printf ok");
        rig.host.knobs.lock().unwrap().extra_entries = vec![ReadEntry {
            path: path.into(),
            kind: "file".into(),
            size: 7,
            mode: "644".into(),
            sha256: "00".repeat(32),
        }];
        let o = rig.run(None, &sleep_a_little);
        let TurnOutcome::NotReply { why, detail, .. } = &o else {
            panic!("{tag}: {o:?}")
        };
        assert_eq!(*why, NotReply::Unconfirmed, "{tag}");
        assert!(detail.contains(expect), "{tag}: {detail}");
        assert!(!rig.dir.join("escaped.txt").exists(), "{tag}");
        assert_eq!(
            fs::read_to_string(rig.wt.join(".git")).unwrap(),
            "gitdir: /elsewhere/.git/worktrees/a\n",
            "{tag}"
        );
        assert_eq!(leak_check(&rig.host), Ok(()), "{tag}");
    }
}

#[test]
fn a_symlink_on_the_way_into_the_worktree_is_refused_at_write_back() {
    let rig = Rig::new("symway", "cat > /dev/null; sleep 1; printf ok");
    // The host worktree gained a symlink after the copy was planned: `d` now points outside.
    let outside = rig.dir.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let wt = rig.wt.clone();
    let target = outside.clone();
    let pause = move || {
        if !wt.join("d").exists() {
            let _ = std::os::unix::fs::symlink(&target, wt.join("d"));
        }
        sleep_a_little();
    };
    rig.host.knobs.lock().unwrap().extra_entries = vec![ReadEntry {
        path: "d/planted.txt".into(),
        kind: "file".into(),
        size: 7,
        mode: "644".into(),
        sha256: "00".repeat(32),
    }];
    let o = rig.run(None, &pause);
    let TurnOutcome::NotReply { detail, .. } = &o else {
        panic!("{o:?}")
    };
    assert!(detail.contains("symlink"), "{detail}");
    assert!(!outside.join("planted.txt").exists());
}

#[test]
fn the_image_must_be_pinned_by_digest() {
    let digest = format!("sha256:{}", "ab".repeat(32));
    assert_eq!(
        split_pinned_image(&format!("registry.example/agent@{digest}")),
        Ok(("registry.example/agent".to_string(), digest))
    );
    for bad in [
        "agent:1",
        "agent",
        "agent@sha256:abc",
        "@sha256:00",
        "agent@md5:00",
    ] {
        assert_eq!(
            split_pinned_image(bad).unwrap_err().name,
            "image-not-pinned",
            "{bad}"
        );
    }
}

// ---- a keyless vendor (workctl-native-vendor-login-profiles) ----------------------------------------------------

const KEYLESS_VENDOR: &str = r#"
prompt=$(cat)
[ ! -e "$HOME/.claude/.credentials.json" ] || { echo login-present; exit 9; }
[ "$CODEX_HOME" = "$HOME/.codex" ] || { echo bad-home; exit 8; }
[ "$HTTPS_PROXY" = "http://127.0.0.1:3128" ] || { echo bad-proxy; exit 7; }
echo "edited" >> a.txt
printf '{"result":"done"}'
"#;

fn keyless_profile() -> AuthProfile {
    AuthProfile {
        vendor: "codex".into(),
        credential_paths: Vec::new(),
        api_key_env: vec!["OPENAI_API_KEY".into()],
        egress_hosts: Vec::new(),
        expiry_json_path: Vec::new(),
        login_hint: String::new(),
        host_credential_files: Vec::new(),
        container_env: vec![("CODEX_HOME".into(), format!("{LOGIN_HOME}/.codex"))],
        source_note: String::new(),
    }
}

#[test]
fn a_keyless_vendor_runs_a_native_turn_with_no_login_delivered() {
    let mut rig = Rig::new("keyless", KEYLESS_VENDOR);
    rig.profile = keyless_profile();
    rig.login = LoginBytes(Vec::new());
    let o = rig.run(None, &sleep_a_little);
    let TurnOutcome::Reply { exit_code, .. } = &o else {
        panic!("not a reply: {o:?}");
    };
    assert_eq!(*exit_code, 0);
    assert_eq!(
        fs::read_to_string(rig.wt.join("a.txt")).unwrap(),
        "hello\nedited\n"
    );
    assert_eq!(leak_check(&rig.host), Ok(()));
}

#[test]
fn a_keyless_vendor_handed_a_login_is_refused_and_a_login_vendor_without_one_still_is() {
    let mut rig = Rig::new("keyless-login", KEYLESS_VENDOR);
    rig.profile = keyless_profile();
    assert_eq!(
        refused_name(&rig.run(None, &sleep_a_little)),
        "login-path-not-served"
    );
    let mut rig = Rig::new("login-empty", EDITING_VENDOR);
    rig.login = LoginBytes(Vec::new());
    assert_eq!(
        refused_name(&rig.run(None, &sleep_a_little)),
        "login-missing"
    );
    assert_eq!(leak_check(&rig.host), Ok(()));
}

#[test]
fn a_keyless_vendor_with_a_raw_key_set_is_refused_as_raw_key_client() {
    let mut rig = Rig::new("keyless-rawkey", KEYLESS_VENDOR);
    rig.profile = keyless_profile();
    rig.login = LoginBytes(Vec::new());
    let env = |n: &str| (n == "OPENAI_API_KEY").then(|| "sk-test".to_string());
    let now = || 0u64;
    let pause = sleep_a_little;
    let cancelled = || false;
    let renv = RunEnv {
        now_secs: &now,
        pause: &pause,
        cancelled: &cancelled,
    };
    let o = run_turn(&rig.host, &rig.spec(&env, None), &renv);
    assert_eq!(refused_name(&o), "raw-key-client");
    assert_eq!(leak_check(&rig.host), Ok(()));
}
