// wire_agent_job.rs — the native agent host frames answered for a REAL job, over a real unix socket against the
// real in-process server (feature `ctl-native-agent-turn-run`, fastenv side).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The native agent host frames, as implemented" and "The native agent
//     turn, as observed"
//   - ctl/docs/architecture.md, "The native agent sandbox"
//
// What is real here: the server, the token gate, the journal, the relay table, the redacting log pipeline, the
// socket, and a forked `/bin/sh` that the server prepares, activates, stops and removes. The job prints a reply
// line and the three frames are driven while it lives and after it ends.
//
// What is a fixture: the cgroup tree (files, `wire_server::fixture`) and the launcher (a forked child that holds
// at the same barrier code fastenv-ns runs and whose stdout is the capture pipe). No isolation, no mount and no
// network namespace is claimed. The cgroup holds the one pid the fixture placed, so a grandchild the job forks is
// NOT in its inventory here. That is the real cgroup's job and is not observed at this tier.
//
// Mounts (feature `fastenv-agent-job-mounts-and-exit`): the launcher fixture says it mounts, records the binds the
// server handed it, and "mounts" each by rewriting its target path in the job's argv to the host source path. That
// proves which host directory the server chose, read-write or read-only, and nothing about a mount namespace: no
// mount happens here. Mounting inside a real namespaced job needs a grant-tier host and was not run.
//
// Defeat runs:
//   - `defeat_run_recording_the_exit_only_through_stop_leaves_a_self_exit_running`: with the supervisor off a job
//     that exits by itself stays `running` with no exit.
//   - `defeat_run_skipping_child_cleanup_on_cancel_leaks_the_process`: a cancel that never removes the job leaves
//     the process alive and the inventory non-empty, and the leak check this file uses catches it.
//   - `defeat_run_without_the_agent_switch_the_job_frames_are_refused`: a server with `Config::agent` off refuses
//     the frames for the same live job.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

#[path = "support/agent_rig.rs"]
mod agent_rig;
use agent_rig::*;

#[test]
fn the_three_frames_answer_for_a_job_that_runs_prints_and_ends() {
    let r = rig(true);
    let e = r.call(json!({"protocol": 1, "query": "agent_endpoint", "name": "vendor"}));
    assert_eq!(e["ok"], true, "{e}");
    assert_eq!(e["result"]["class"], "vendor_connect");
    assert_eq!(e["result"]["hosts"], json!(HOSTS));

    // The job prints a reply line and exits 0 after a short pause, so there is a window in which it lives.
    let (inc, pid) = r.start(&format!("echo {REPLY}; sleep 2"));

    // While it lives: its pid is in the inventory, and its output is not a reply yet, refused by name.
    let inv = r.frame("agent_inventory");
    assert_eq!(inv["ok"], true, "{inv}");
    assert_eq!(inv["result"]["incarnation"], json!(inc));
    assert_eq!(inv["result"]["complete"], true);
    assert!(
        inv["result"]["descendants"]
            .as_array()
            .unwrap()
            .contains(&json!(pid)),
        "the running job's pid is listed: {inv}"
    );
    let live_out = r.frame("agent_output");
    assert_eq!(
        refusal_name(&live_out),
        "output-incomplete",
        "a running job's output is not a reply: {live_out}"
    );

    // After its output stream ends: the output is the redacted public stream, bound by length and digest.
    r.wait_for("the output stream to end", |r| {
        r.frame("agent_output")["ok"] == json!(true)
    });
    let out = r.frame("agent_output");
    let hex = out["result"]["output_hex"].as_str().unwrap();
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    assert!(
        String::from_utf8_lossy(&bytes).contains(REPLY),
        "the job's printed line reached the frame: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(out["result"]["bytes"], json!(bytes.len()));
    assert!(out["result"]["sha256"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));

    // The job ended by itself. Its exit is recorded without a `stop`, and the frames report an ended job.
    assert!(
        exit_recorded(&r, Duration::from_secs(30)),
        "the job's own exit was not recorded: {}",
        r.row()
    );
    assert_eq!(r.row()["exit"], json!({"code": 0}));
    // SCOUT(fastenv-every-release-confirms-cleanup) TEST: this asserts ok and lifecycle exited for an
    // exited, not-yet-removed incarnation. Once exit goes through confirm_cleanup the cgroup dir is gone,
    // so this fails unless agent_wire.rs inventory_of_dir changes.
    let ended = r.frame("agent_inventory");
    assert_eq!(ended["ok"], true, "{ended}");
    assert_eq!(ended["result"]["lifecycle"], "exited", "{ended}");
    // No stop: the exited incarnation is removed directly, and nothing is left.
    r.mutate(Some(1), Some(&inc), json!({"op": "remove"}))
        .expect("remove");
    assert_eq!(leak_check(&r, pid), Ok(()));
}

const WT: &str = "ctl-agent-turn1-worktree";
const LOGIN: &str = "ctl-agent-turn1-login";

fn vols(wt_ro: bool, login_ro: bool) -> Value {
    json!([
        {"name": WT, "path": "/workspace", "read_only": wt_ro},
        {"name": LOGIN, "path": "/login", "read_only": login_ro},
    ])
}

#[test]
fn a_job_writes_into_the_worktree_copy_and_login_home_and_its_exit_is_recorded() {
    let r = rig_with(true, &[WT, LOGIN], false);
    r.volume_create(WT);
    r.volume_create(LOGIN);
    let seed = r.frame_with(
        json!({"query": "agent_volume_put", "name": WT, "path": "seed.txt",
        "kind": "file", "offset": 0, "data_hex": "6869"}),
    );
    assert_eq!(seed["ok"], true, "{seed}");

    let (inc, _pid) = r
        .start_with(
            &format!(
                "cat /workspace/seed.txt > /workspace/out.txt; echo changed >> /workspace/out.txt; \
                 echo token > /login/home.txt; echo {REPLY}; exit 3"
            ),
            vols(false, false),
        )
        .expect("start with both agent volumes");

    // The server chose the principal's own trees, read-write.
    let binds = r.binds.lock().unwrap().clone();
    assert_eq!(binds.len(), 2, "{binds:?}");
    let wt = tree_of(&r, WT);
    let login = tree_of(&r, LOGIN);
    assert!(binds.contains(&(wt.clone(), PathBuf::from("/workspace"), false)));
    assert!(binds.contains(&(login.clone(), PathBuf::from("/login"), false)));

    // The job exited by itself with code 3. The exit is recorded with no stop.
    assert!(
        exit_recorded(&r, Duration::from_secs(30)),
        "the job's own exit was not recorded: {}",
        r.row()
    );
    assert_eq!(r.row()["exit"], json!({"code": 3}));
    assert_eq!(
        std::fs::read_to_string(wt.join("out.txt")).unwrap(),
        "hichanged\n"
    );
    assert_eq!(
        std::fs::read_to_string(login.join("home.txt")).unwrap(),
        "token\n"
    );

    // agent_output and agent_inventory report the ended job.
    r.wait_for("the output stream to end", |r| {
        r.frame("agent_output")["ok"] == json!(true)
    });
    // SCOUT(fastenv-every-release-confirms-cleanup) TEST: exited, not-yet-removed incarnation; this
    // fails once exit removes the cgroup dir unless agent_wire.rs inventory_of_dir changes.
    let inv = r.frame("agent_inventory");
    assert_eq!(inv["result"]["lifecycle"], "exited", "{inv}");

    // Removing the job leaves the volumes, which the turn then removes through the frames.
    r.mutate(Some(1), Some(&inc), json!({"op": "remove"}))
        .expect("remove");
    assert!(
        wt.is_dir() && login.is_dir(),
        "a job's removal keeps the data"
    );
    for n in [WT, LOGIN] {
        let v = r.frame_with(json!({"query": "agent_volume_remove", "name": n}));
        assert_eq!(v["result"]["removed"], true, "{v}");
    }
}

#[test]
fn a_read_only_mount_is_bound_read_only() {
    let r = rig_with(true, &[WT, LOGIN], false);
    r.volume_create(WT);
    r.volume_create(LOGIN);
    r.start_with("exit 0", vols(false, true)).expect("start");
    let binds = r.binds.lock().unwrap().clone();
    assert!(binds.contains(&(tree_of(&r, WT), PathBuf::from("/workspace"), false)));
    assert!(binds.contains(&(tree_of(&r, LOGIN), PathBuf::from("/login"), true)));
    assert!(exit_recorded(&r, Duration::from_secs(30)));
}

#[test]
fn a_volume_the_grant_does_not_name_is_refused_by_name() {
    // The grant names the worktree copy only. Another turn's login home exists but is not named.
    let r = rig_with(true, &[WT], false);
    r.volume_create(WT);
    r.volume_create(LOGIN);
    let refused = r
        .start_with("exit 0", vols(false, false))
        .expect_err("an unnamed volume must be refused");
    assert!(
        refused.contains("not-granted"),
        "the gate refuses the unnamed volume: {refused}"
    );
    assert!(r.binds.lock().unwrap().is_empty(), "nothing was mounted");
}

#[test]
fn a_foreign_or_unknown_volume_is_refused_as_unknown_volume() {
    // The grant names both volumes, so the gate admits them. One belongs to another principal, one is nowhere.
    let r = rig_with(true, &[WT, LOGIN], false);
    r.volume_create(WT);
    let store = fastenv::agent_volume_wire::VolumeStore::new(
        fastenv::agent_volume_wire::store_root(&r.state),
        fastenv::agent_volume_wire::VolumeDefeat::None,
    );
    store
        .serve(
            "someone-else",
            "agent_volume_create",
            &json!({"name": LOGIN, "quota_bytes": 1024}),
        )
        .expect("another principal makes a volume of that name");
    let refused = r
        .start_with("exit 0", vols(false, false))
        .expect_err("a foreign volume must be refused");
    assert!(
        refused.contains("unknown-volume") && refused.contains(LOGIN),
        "{refused}"
    );
    assert!(r.binds.lock().unwrap().is_empty(), "nothing was mounted");
    // A name nobody made is refused the same way.
    let r2 = rig_with(true, &[WT], false);
    let refused = r2
        .start_with(
            "exit 0",
            json!([{"name": WT, "path": "/workspace", "read_only": false}]),
        )
        .expect_err("an absent volume must be refused");
    assert!(refused.contains("unknown-volume"), "{refused}");
}

#[test]
fn a_daemon_without_the_volume_frames_mounts_no_agent_volume() {
    // `Config::agent_volumes` off: the name is not served, even when the volume is on disk.
    let r = rig_full(true, false, &[WT], false);
    let store = fastenv::agent_volume_wire::VolumeStore::new(
        fastenv::agent_volume_wire::store_root(&r.state),
        fastenv::agent_volume_wire::VolumeDefeat::None,
    );
    store
        .serve(
            PRINCIPAL,
            "agent_volume_create",
            &json!({"name": WT, "quota_bytes": 1024}),
        )
        .expect("the volume exists on disk");
    let refused = r
        .start_with(
            "exit 0",
            json!([{"name": WT, "path": "/workspace", "read_only": false}]),
        )
        .expect_err("a daemon without the frames serves no agent volume");
    assert!(refused.contains("unknown-volume"), "{refused}");
    assert!(r.binds.lock().unwrap().is_empty());
}

/// Defeat run: with the exit supervisor off, the exit is recorded only through `stop`. A job that exits by itself
/// stays `running` with no exit, so the check the tests above rely on reports it.
#[test]
fn defeat_run_recording_the_exit_only_through_stop_leaves_a_self_exit_running() {
    let r = rig_with(true, &[WT, LOGIN], true);
    r.volume_create(WT);
    r.volume_create(LOGIN);
    let (inc, _pid) = r
        .start_with("echo done; exit 0", vols(false, false))
        .expect("start");
    assert!(
        !exit_recorded(&r, Duration::from_secs(3)),
        "the defeated server must not record the self-exit: {}",
        r.row()
    );
    assert_eq!(r.row()["lifecycle"], "running");
    assert!(r.row()["exit"].is_null());
    // Only a stop records it.
    cancel(&r, &inc, true);
    assert_eq!(r.row()["lifecycle"], "removed");
}

#[test]
fn cancel_mid_turn_leaves_no_process() {
    let r = rig(true);
    let (inc, pid) = r.start(&format!("echo {REPLY}; exec sleep 600"));
    assert!(alive(pid), "the job runs before the cancel");
    cancel(&r, &inc, true);
    assert_eq!(
        leak_check(&r, pid),
        Ok(()),
        "cancel and remove leak nothing"
    );
}

/// Defeat run: skip the child cleanup on cancel. The process lives on, the inventory lists it, and the leak check
/// this file relies on reports it, so the test above is load-bearing.
#[test]
fn defeat_run_skipping_child_cleanup_on_cancel_leaks_the_process() {
    let r = rig(true);
    let (inc, pid) = r.start(&format!("echo {REPLY}; exec sleep 600"));
    cancel(&r, &inc, false);
    let leak = leak_check(&r, pid);
    assert!(leak.is_err(), "the defeated cancel must leak: {leak:?}");
    // Clean up the leak this defeat made so the test host keeps no stray process.
    // SAFETY: the pid is the child this test's server forked.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    r.wait_for("the leaked job to die", |_| !alive(pid));
}

#[test]
fn a_scope_the_grant_does_not_name_is_refused_for_the_job_frames() {
    let r = rig(true);
    let (_inc, pid) = r.start("exec sleep 600");
    for q in ["agent_output", "agent_inventory"] {
        let v = r.call(json!({
            "protocol": 1, "query": q,
            "scope": {"deployment_id": DEPLOYMENT, "service_id": "another-worktrees-job"},
        }));
        assert_eq!(v["ok"], false, "{q}: {v}");
        assert_eq!(v["error"]["kind"], "refused", "{q}: {v}");
    }
    // The same frames with a scope that is granted but has no job of this principal are no such scope.
    // SAFETY: the pid is the child this test's server forked.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

#[test]
fn defeat_run_without_the_agent_switch_the_job_frames_are_refused() {
    let off = rig(false);
    let on = rig(true);
    let (_i1, p1) = off.start("exec sleep 600");
    let (_i2, p2) = on.start("exec sleep 600");
    for q in ["agent_output", "agent_inventory"] {
        let v = off.frame(q);
        assert_eq!(v["ok"], false, "{q}: {v}");
        assert_eq!(v["error"]["kind"], "refused", "{q}: {v}");
    }
    assert_eq!(on.frame("agent_inventory")["ok"], true);
    for p in [p1, p2] {
        // SAFETY: each pid is a child a test server forked.
        unsafe { libc::kill(p as i32, libc::SIGKILL) };
    }
}

/// ctl's job spec, the file `ctl/crates/sandbox/tests/fixtures/native_ci_job_spec.json` that ctl's own test pins to
/// what `native_wire.rs` sends. Two fields are changed. The profile, because this rig serves `native-agent`. And
/// `limits.wall_clock_secs`, set to 0, because a timed job is refused at prepare as `watchdog-unavailable` unless a
/// live domain watchdog holds the domain, and this rig runs none (a finding, recorded in the seam document). The
/// memory, cpus, pids and disk bounds, the tier, image, network and credentials are ctl's, verbatim.
fn ctl_spec() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../ctl/crates/sandbox/tests/fixtures/native_ci_job_spec.json");
    let mut spec: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("ctl's spec"))
            .expect("ctl's spec is JSON");
    spec["profile"] = json!("native-agent");
    spec["limits"]["wall_clock_secs"] = json!(0);
    spec
}

/// `ctl-native-wire-limits-and-unattested-runner`: the real server accepts ctl's bounded job spec at prepare.
#[test]
fn ctl_job_spec_with_bounded_limits_is_accepted_at_prepare() {
    let r = rig(true);
    r.mutate(None, None, json!({"op": "create", "spec": ctl_spec()}))
        .expect("create");
    let prepared = r
        .mutate(Some(1), None, json!({"op": "prepare"}))
        .expect("the real server accepts ctl's limits at prepare");
    let inc = prepared["incarnation"].as_str().unwrap().to_owned();
    let activated = r
        .mutate(Some(1), Some(&inc), json!({"op": "activate"}))
        .expect("activate");
    let pid = activated["pid"].as_u64().unwrap() as u32;
    cancel(&r, &inc, true);
    assert_eq!(leak_check(&r, pid), Ok(()));
}

/// Defeat run: the spec ctl used to send, `limits.cpus: null`, is refused at prepare, naming `limits.cpus`.
#[test]
fn defeat_run_ctl_spec_with_null_cpus_is_refused_at_prepare_by_name() {
    let r = rig(true);
    let mut spec = ctl_spec();
    spec["limits"]["cpus"] = Value::Null;
    r.mutate(None, None, json!({"op": "create", "spec": spec}))
        .expect("create");
    let err = r
        .mutate(Some(1), None, json!({"op": "prepare"}))
        .expect_err("prepare must refuse an unbounded cpus");
    assert!(err.contains("limits.cpus"), "{err}");
    assert!(err.contains("unbounded-limit"), "{err}");
}

// ---- the job shape of a workctl native turn (`ctl-native-agent-turn-run`) ----------------------------------------
//
// ctl links no fastenv, so this drives the frames ctl's `native_agent_turn::run_turn` sends, in its order, by hand:
// a worktree copy and a login-role home, the prompt as a file in the copy, the login as the one file the login home
// admits, the job argv `sh -c 'cd /workspace && exec "$@" < prompt' ctl-agent-turn <vendor> ...`, the three frames,
// the read-back of the copy, and the removals. The vendor is a scripted stand-in shell script. The login is a
// synthetic string, never a real credential. The live claude login turn is the owner's supervised step.

const TURN_WT: &str = "ctl-agent-tturn-wt";
const TURN_HOME: &str = "ctl-agent-tturn-home";
const SYNTHETIC_LOGIN: &str = "{\"synthetic\":\"not-a-login-7f3a\"}";

#[test]
fn a_workctl_turn_runs_through_the_real_server_and_its_edits_read_back() {
    let r = rig_with(true, &[TURN_WT, TURN_HOME], false);
    // 1. The two volumes, as `prepare_turn_volumes` makes them: a worktree copy, then a login-role home.
    r.volume_create(TURN_WT);
    let made = r.frame_with(json!({"query": "agent_volume_create", "name": TURN_HOME,
        "quota_bytes": 1 << 20, "role": "login"}));
    assert_eq!(made["result"]["role"], "login", "{made}");
    // 2. The worktree copy's files, the prompt as a file, and the login as the one file the login home admits.
    assert_eq!(r.put_file(TURN_WT, "a.txt", b"hello\n")["ok"], true);
    assert_eq!(r.put_file(TURN_WT, "gone.txt", b"bye\n")["ok"], true);
    assert_eq!(
        r.put_file(TURN_WT, ".ctl-agent-prompt", b"fix the bug")["ok"],
        true
    );
    assert_eq!(r.put_dir(TURN_HOME, ".claude")["ok"], true);
    assert_eq!(
        r.put_file(
            TURN_HOME,
            ".claude/.credentials.json",
            SYNTHETIC_LOGIN.as_bytes()
        )["ok"],
        true
    );
    // 3. The hostile vectors, each refused by name by the real server.
    let login_dir_in_copy = r.put_dir(TURN_WT, ".claude");
    assert_eq!(login_dir_in_copy["ok"], true, "{login_dir_in_copy}");
    let v = r.put_file(TURN_WT, ".claude/.credentials.json", b"x");
    assert_eq!(
        refusal_name(&v),
        "path-secret",
        "the login is not admitted in the copy: {v}"
    );
    assert_eq!(
        refusal_name(&r.put_file(TURN_WT, "../escape.txt", b"x")),
        "path-escape"
    );
    assert_eq!(
        refusal_name(&r.put_file(TURN_WT, "/root/abs.txt", b"x")),
        "path-escape"
    );
    assert_eq!(
        refusal_name(&r.put_file(TURN_WT, ".env", b"x")),
        "path-secret"
    );
    assert_eq!(
        refusal_name(&r.put_file(TURN_WT, "deploy.pem", b"x")),
        "path-secret"
    );
    let link = r.frame_with(
        json!({"query": "agent_volume_put", "name": TURN_WT, "path": "out",
        "kind": "symlink", "target": "../../outside"}),
    );
    assert_eq!(refusal_name(&link), "symlink-escapes-volume", "{link}");
    // The login home is never read back.
    let read_login = r.read_frame(json!({"name": TURN_HOME, "what": "tree"}));
    assert_eq!(
        refusal_name(&read_login),
        "read-login-volume",
        "{read_login}"
    );

    // 4. The job, with ctl's argv shape. The stand-in checks the login file is where the vendor looks for it,
    // reads the prompt from stdin, edits the copy and prints a reply. It prints no byte of the login.
    let script = r._tmp.path().join("stand-in-vendor");
    std::fs::write(
        &script,
        "#!/bin/sh\nprompt=$(cat)\n[ -s \"$1\" ] || exit 9\necho edited >> a.txt\nrm -f gone.txt\n\
         mkdir -p new && echo \"$prompt\" > new/sub.txt\nprintf '{\"result\":\"done\"}'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "cd /workspace && exec \"$@\" < /workspace/.ctl-agent-prompt".to_string(),
        "ctl-agent-turn".to_string(),
        script.display().to_string(),
        "/login/.claude/.credentials.json".to_string(),
    ];
    let volumes = json!([
        {"name": TURN_WT, "path": "/workspace", "read_only": false},
        {"name": TURN_HOME, "path": "/login", "read_only": false},
    ]);
    let (inc, pid) = r.start_argv(argv, volumes).expect("the turn's job starts");
    assert_eq!(r.binds.lock().unwrap().len(), 2, "both volumes were bound");

    // 5. The three frames for the ended job.
    let e = r.call(json!({"protocol": 1, "query": "agent_endpoint", "name": "vendor"}));
    assert_eq!(e["result"]["class"], "vendor_connect", "{e}");
    assert!(exit_recorded(&r, Duration::from_secs(30)), "{}", r.row());
    assert_eq!(
        r.row()["exit"],
        json!({"code": 0}),
        "the stand-in found the login and exited 0"
    );
    r.wait_for("the output stream to end", |r| {
        r.frame("agent_output")["ok"] == json!(true)
    });
    let out = r.frame("agent_output");
    let hex = out["result"]["output_hex"].as_str().unwrap();
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    let text = String::from_utf8_lossy(&bytes).to_string();
    assert!(text.contains("\"result\":\"done\""), "{text}");
    assert!(
        !text.contains("not-a-login-7f3a"),
        "the login is in no output: {text}"
    );
    // SCOUT(fastenv-every-release-confirms-cleanup) TEST: exited, not-yet-removed incarnation; this
    // fails once exit removes the cgroup dir unless agent_wire.rs inventory_of_dir changes.
    let inv = r.frame("agent_inventory");
    assert_eq!(inv["result"]["lifecycle"], "exited", "{inv}");

    // 6. The job is removed, then the copy is read back: the edit, the new file and the deletion are there.
    r.mutate(Some(1), Some(&inc), json!({"op": "remove"}))
        .expect("remove");
    let tree = r.read_frame(json!({"name": TURN_WT, "what": "tree"}));
    assert_eq!(tree["ok"], true, "{tree}");
    let entries = tree["result"]["entries"].as_array().unwrap().clone();
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"a.txt") && paths.contains(&"new/sub.txt"),
        "{paths:?}"
    );
    assert!(
        !paths.contains(&"gone.txt"),
        "the deletion shows: {paths:?}"
    );
    let a = r.read_frame(json!({"name": TURN_WT, "what": "file", "path": "a.txt", "offset": 0}));
    assert_eq!(a["result"]["data_hex"], hex_of(b"hello\nedited\n"), "{a}");
    let sub =
        r.read_frame(json!({"name": TURN_WT, "what": "file", "path": "new/sub.txt", "offset": 0}));
    assert_eq!(sub["result"]["data_hex"], hex_of(b"fix the bug\n"), "{sub}");
    // No byte of the login is anywhere in the worktree copy.
    let wt = tree_of(&r, TURN_WT);
    fn contains_login(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().flatten().any(|e| {
            let p = e.path();
            if p.is_dir() {
                contains_login(&p)
            } else {
                std::fs::read_to_string(&p)
                    .unwrap_or_default()
                    .contains("not-a-login-7f3a")
            }
        })
    }
    assert!(
        !contains_login(&wt),
        "the login never reaches the worktree copy"
    );

    // 7. Cleanup: both volumes are removed over the frames, and nothing of the job is left.
    for n in [TURN_WT, TURN_HOME] {
        let v = r.frame_with(json!({"query": "agent_volume_remove", "name": n}));
        assert_eq!(v["result"]["removed"], true, "{v}");
    }
    assert!(!wt.exists());
    let listed = r.frame_with(json!({"query": "agent_volume_list", "prefix": "ctl-agent-"}));
    assert_eq!(listed["result"]["volumes"], json!([]), "{listed}");
    assert_eq!(leak_check(&r, pid), Ok(()));
}
