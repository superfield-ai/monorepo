// wire_vendor_cli.rs — the real vendor CLI binaries run as the job of a native agent turn, against the real
// in-process fastenv server and a deterministic local model service the test starts itself (feature
// `native-agent-vendor-cli-conformance`, owner decision of 3 November 2026).
//
// Canonical docs: ctl/docs/architecture.md, "The native agent sandbox" and its vendor table; crates/fastenv/docs/
// service-seam.md, "The native agent turn, as observed".
//
// What is real: the vendor binary found on PATH (never a stand-in), the server, the token gate, the journal, the
// relay table, the log pipeline, the socket, the volume frames and the read-back of the worktree copy.
// What is a fixture (the rig in `support/agent_rig.rs`): the cgroup tree and the launcher. The job is a forked
// process with NO isolation: no mount, no pid namespace and NO NETWORK NAMESPACE. So "no network egress" is not
// enforced here. What the test does instead is point the vendor at a loopback model service, give it an empty
// throwaway HOME and a scrubbed environment (`env -i`), and assert the deterministic service saw the vendor's calls.
// Mounting inside a real namespaced job needs a grant-tier host and was not run.
//
// What each vendor needs, measured (see the vendor table in ctl/docs/architecture.md):
//   - opencode: a custom provider in the config file of its private HOME (`@ai-sdk/openai-compatible`, a `baseURL`,
//     no key). Wire: OpenAI chat completions over SSE. Runs offline with an empty HOME. Tested.
//   - codex: `-c model_providers.det={base_url=..., wire_api="responses", requires_openai_auth=false}`. Wire: OpenAI
//     responses over SSE. No key, no auth.json. Runs offline with an empty CODEX_HOME once `-c features.plugins=false`
//     stops its start-up fetch of github.com/openai/plugins.git (0.166.0). Tested.
//   - claude: with a login it contacts api.anthropic.com and platform.claude.com to validate the token, and with an
//     API key the native sandbox refuses it by name (`raw-key-client`). With neither it exits at once, not logged
//     in. Not observed: the turn needs a real account. This file asserts the not-logged-in exit, not a turn.
//   - agy: Google sign-in, fixed Google endpoints, no base-URL setting. Not observed: only `--version` runs.
//   - gemini: not installed on the measuring node.
//
// None of this reads the owner's real login or any credential file. Every HOME here is an empty directory under
// the rig's own scratch tree.
//
// Defeat runs: `defeat_run_a_wrong_model_response_fails_the_vendor_turn`, `defeat_run_a_cancel_that_skips_cleanup_
// leaks_the_vendor_and_the_leak_check_catches_it`.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[path = "support/agent_rig.rs"]
mod agent_rig;
use agent_rig::*;

const DONE: &str = "DETERMINISTIC-DONE";

// ---- the deterministic local model service -------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wire {
    ChatCompletions,
    Responses,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// First call: one tool call that appends a line. After the tool result: the final text.
    Scripted,
    /// The defeat: a final text that is not the expected one, and no tool call.
    Wrong,
    /// Accepts the call and never answers until shut down: the vendor is mid-turn.
    Hold,
}

/// The state the accept loop and every connection share with the test.
#[derive(Clone, Default)]
struct Shared {
    posts: Arc<Mutex<Vec<String>>>,
    seen: Arc<Mutex<Vec<String>>>,
    cred: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

struct Model {
    addr: SocketAddr,
    /// Paths of every POST to the wire path, in order.
    posts: Arc<Mutex<Vec<String>>>,
    /// Method and path of every request of any kind, in order.
    seen: Arc<Mutex<Vec<String>>>,
    /// Set when any request carried an authorization or api-key header, so a test can assert none did.
    saw_credential_header: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

fn sse_chat(delta: Value, finish: Value) -> String {
    let c = json!({"id":"c1","object":"chat.completion.chunk","created":1,"model":"det",
        "choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    format!("data: {c}\n\n")
}

fn sse_event(kind: &str, mut data: Value) -> String {
    data["type"] = json!(kind);
    format!("event: {kind}\ndata: {data}\n\n")
}

fn responses_body(items: Vec<Value>) -> String {
    let mut s = sse_event(
        "response.created",
        json!({"response":{"id":"resp_1","object":"response","status":"in_progress"}}),
    );
    for (i, it) in items.iter().enumerate() {
        s += &sse_event(
            "response.output_item.added",
            json!({"output_index":i,"item":it}),
        );
        s += &sse_event(
            "response.output_item.done",
            json!({"output_index":i,"item":it}),
        );
    }
    s + &sse_event(
        "response.completed",
        json!({"response":{"id":"resp_1","object":"response","status":"completed","usage":{
            "input_tokens":1,"input_tokens_details":{"cached_tokens":0},"output_tokens":1,
            "output_tokens_details":{"reasoning_tokens":0},"total_tokens":2}}}),
    )
}

/// One HTTP request: (method, path, lower-cased header block, body). `None` when the peer closed first.
fn read_request(s: &mut TcpStream) -> Option<(String, String, String, String)> {
    s.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
    let want: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < want {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let first = head.lines().next()?.to_owned();
    let mut it = first.split_whitespace();
    let method = it.next()?.to_ascii_uppercase();
    let path = it.next()?.to_owned();
    Some((
        method,
        path,
        head,
        String::from_utf8_lossy(&body).into_owned(),
    ))
}

impl Model {
    fn start(wire: Wire, mode: Mode, edit: &str) -> Model {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the model service");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Shared::default();
        let (sh, edit) = (shared.clone(), edit.to_owned());
        std::thread::spawn(move || {
            while !sh.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        s.set_nonblocking(false).ok();
                        let (sh, edit) = (sh.clone(), edit.clone());
                        std::thread::spawn(move || serve(s, wire, mode, &edit, &sh));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Model {
            addr,
            posts: shared.posts,
            seen: shared.seen,
            saw_credential_header: shared.cred,
            stop: shared.stop,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn calls(&self) -> usize {
        self.posts.lock().unwrap().len()
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve(mut s: TcpStream, wire: Wire, mode: Mode, edit: &str, sh: &Shared) {
    let Some((method, path, head, body)) = read_request(&mut s) else {
        return;
    };
    if head.contains("\nauthorization:") || head.contains("\nx-api-key:") {
        sh.cred.store(true, Ordering::SeqCst);
    }
    sh.seen.lock().unwrap().push(format!("{method} {path}"));
    let suffix = match wire {
        Wire::ChatCompletions => "/chat/completions",
        Wire::Responses => "/responses",
    };
    if method != "POST" || !path.ends_with(suffix) {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
        return;
    }
    sh.posts.lock().unwrap().push(path);
    if mode == Mode::Hold {
        while !sh.stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
        return;
    }
    let answered_tool =
        body.contains("\"role\":\"tool\"") || body.contains("\"type\":\"function_call_output\"");
    // opencode calls its shell tool `bash` up to 1.x and `shell` from 2.0.
    let chat_tool = ["bash", "shell"]
        .into_iter()
        .find(|t| body.contains(&format!("\"name\":\"{t}\"")));
    let can_call = match wire {
        Wire::ChatCompletions => chat_tool.is_some(),
        Wire::Responses => body.contains("\"exec_command\""),
    };
    let text = if mode == Mode::Wrong {
        "WRONG-ANSWER"
    } else {
        DONE
    };
    let call = mode == Mode::Scripted && !answered_tool && can_call;
    let payload = match (wire, call) {
        (Wire::ChatCompletions, true) => {
            let args = json!({"command": edit, "description": "edit"}).to_string();
            sse_chat(
                json!({"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function",
                    "function":{"name":chat_tool,"arguments":args}}]}),
                Value::Null,
            ) + &sse_chat(json!({}), json!("tool_calls"))
                + "data: [DONE]\n\n"
        }
        (Wire::ChatCompletions, false) => {
            sse_chat(json!({"role":"assistant","content":text}), Value::Null)
                + &sse_chat(json!({}), json!("stop"))
                + "data: [DONE]\n\n"
        }
        (Wire::Responses, true) => responses_body(vec![
            json!({"type":"function_call","id":"fc1","call_id":"call_1",
            "name":"exec_command","arguments":json!({"cmd": edit}).to_string()}),
        ]),
        (Wire::Responses, false) => {
            responses_body(vec![json!({"type":"message","role":"assistant","id":"m1",
            "content":[{"type":"output_text","text":text}]})])
        }
    };
    let _ = s.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
    );
    let _ = s.write_all(payload.as_bytes());
}

// ---- the vendors ---------------------------------------------------------------------------------------------

/// The vendor CLIs this feature measures, in table order.
const VENDORS: [&str; 5] = ["claude", "opencode", "codex", "agy", "gemini"];

/// The executable `name` in the directories of `path`, as the shell would find it.
fn find_in(path: &OsStr, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path).map(|d| d.join(name)).find(|p| {
        p.is_file()
            && p.metadata()
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    })
}

fn host_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

/// A PATH made of one directory of symlinks to every vendor binary found on `path`, except those in `without`.
fn path_without(path: &OsStr, scratch: &Path, without: &[&str]) -> std::ffi::OsString {
    let dir = scratch.join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    for v in VENDORS {
        if without.contains(&v) {
            continue;
        }
        if let Some(bin) = find_in(path, v) {
            let _ = std::os::unix::fs::symlink(bin, dir.join(v));
        }
    }
    dir.into_os_string()
}

const NOT_INSTALLED: &str = "not installed: not tested";
static NEXT: AtomicU32 = AtomicU32::new(1);

/// The job argv after `ctl-agent-turn` for `vendor`, and the files its private HOME needs: (path, bytes).
/// `/login` and `/workspace` are the mount targets. The rig rewrites them to the host directories it chose.
fn vendor_job(vendor: &str, bin: &Path, base_url: &str) -> (Vec<String>, Vec<(String, String)>) {
    let mut a: Vec<String> = vec![
        "/usr/bin/env".into(),
        "-i".into(),
        "PATH=/usr/bin:/bin".into(),
        "HOME=/login".into(),
        "TMPDIR=/login/tmp".into(),
    ];
    let mut files = Vec::new();
    match vendor {
        "opencode" => {
            for kv in [
                "XDG_CONFIG_HOME=/login/.config",
                "XDG_DATA_HOME=/login/.local/share",
                "XDG_CACHE_HOME=/login/.cache",
                "XDG_STATE_HOME=/login/.local/state",
                "OPENCODE_DISABLE_AUTOUPDATE=1",
            ] {
                a.push(kv.into());
            }
            a.push(bin.display().to_string());
            a.extend(["run", "--auto", "-m", "det/det"].map(String::from));
            files.push((
                ".config/opencode/opencode.json".into(),
                json!({"$schema":"https://opencode.ai/config.json","autoupdate":false,"share":"disabled",
                    "model":"det/det","enabled_providers":["det"],
                    "provider":{"det":{"npm":"@ai-sdk/openai-compatible","name":"det",
                        "options":{"baseURL":base_url},"models":{"det":{"name":"det"}}}},
                    "permission":{"bash":"allow","edit":"allow"}})
                .to_string(),
            ));
        }
        "codex" => {
            a.push("CODEX_HOME=/login/.codex".into());
            a.push(bin.display().to_string());
            a.extend(
                [
                    "exec",
                    "--skip-git-repo-check",
                    "--dangerously-bypass-approvals-and-sandbox",
                ]
                .map(String::from),
            );
            // codex 0.166 starts a background `git fetch` of github.com/openai/plugins.git into
            // CODEX_HOME/.tmp on every run, and that git outlives codex as an orphan. On a slow
            // or loaded link it was still running when the leak check looked, and the check
            // rightly named it (`tests-flaky-under-load`). The turn needs no plugins, so the
            // fetch is switched off rather than waited for.
            a.extend([
                "-c".into(),
                "features.plugins=false".into(),
                "-c".into(),
                "model_provider=\"det\"".into(),
                "-c".into(),
                "model=\"det\"".into(),
            ]);
            a.push("-c".into());
            a.push(format!(
                "model_providers.det={{name=\"det\",base_url=\"{base_url}\",wire_api=\"responses\",requires_openai_auth=false}}"
            ));
        }
        "claude" => {
            a.push(format!(
                "ANTHROPIC_BASE_URL={}",
                base_url.trim_end_matches("/v1")
            ));
            a.push("DISABLE_AUTOUPDATER=1".into());
            a.push("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1".into());
            a.push(bin.display().to_string());
            a.extend(["-p", "--output-format", "json"].map(String::from));
        }
        other => panic!("{other} has no scripted job"),
    }
    (a, files)
}

fn wire_of(vendor: &str) -> Wire {
    match vendor {
        "codex" => Wire::Responses,
        _ => Wire::ChatCompletions,
    }
}

// ---- the turn driver -----------------------------------------------------------------------------------------

/// Every process (other than this one) whose command line or environment names `token`: a vendor or a child it
/// forked that a stop left behind. The fixture's cgroup holds only the one pid it placed, so its inventory cannot
/// see a grandchild. This scan does.
fn procs_mentioning(token: &str) -> Vec<u32> {
    let me = std::process::id();
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let hit = ["cmdline", "environ"].iter().any(|f| {
            std::fs::read(format!("/proc/{pid}/{f}"))
                .map(|b| String::from_utf8_lossy(&b).contains(token))
                .unwrap_or(false)
        });
        if hit && alive(pid) {
            out.push(pid);
        }
    }
    out
}

fn kill_exact(pids: &[u32]) {
    for p in pids {
        // SAFETY: an exact pid this test found by its own token.
        unsafe { libc::kill(*p as i32, libc::SIGKILL) };
    }
}

fn wait_until(what: &str, within: Duration, f: impl Fn() -> bool) -> Result<(), String> {
    let deadline = Instant::now() + within;
    while !f() {
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

struct Turn {
    rig: Rig,
    wt: String,
    home: String,
    inc: String,
    pid: u32,
    token: String,
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

impl Turn {
    /// Make the two volumes, fill them and start the vendor job. The prompt is a file in the copy, as ctl does.
    fn start(vendor: &str, bin: &Path, model: &Model, prompt: &str) -> Result<Turn, String> {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let (wt, home) = (
            format!("ctl-agent-vcc{n}-wt"),
            format!("ctl-agent-vcc{n}-home"),
        );
        let rig = rig_with(true, &[&wt, &home], false);
        rig.volume_create(&wt);
        let made = rig.frame_with(json!({"query":"agent_volume_create","name":home,"quota_bytes":64u64<<20,"role":"login"}));
        if made["ok"] != json!(true) {
            return Err(format!("login home: {made}"));
        }
        let put = |vol: &str, path: &str, bytes: &[u8]| -> Result<(), String> {
            let v = rig.put_file(vol, path, bytes);
            if v["ok"] == json!(true) {
                Ok(())
            } else {
                Err(format!("put {path}: {v}"))
            }
        };
        let dir = |vol: &str, path: &str| -> Result<(), String> {
            let v = rig.put_dir(vol, path);
            if v["ok"] == json!(true) {
                Ok(())
            } else {
                Err(format!("dir {path}: {v}"))
            }
        };
        put(&wt, "a.txt", b"hello\n")?;
        put(&wt, ".ctl-agent-prompt", prompt.as_bytes())?;
        let (argv_tail, files) = vendor_job(vendor, bin, &model.base_url());
        for d in [
            "tmp",
            ".config",
            ".config/opencode",
            ".local",
            ".local/share",
            ".local/state",
            ".cache",
            ".codex",
        ] {
            dir(&home, d)?;
        }
        for (p, c) in &files {
            put(&home, p, c.as_bytes())?;
        }
        let mut argv: Vec<String> = vec![
            "/bin/sh".into(),
            "-c".into(),
            "cd /workspace && exec \"$@\" < /workspace/.ctl-agent-prompt".into(),
            "ctl-agent-turn".into(),
        ];
        argv.extend(argv_tail);
        let volumes = json!([
            {"name": wt, "path": "/workspace", "read_only": false},
            {"name": home, "path": "/login", "read_only": false},
        ]);
        let (inc, pid) = rig.start_argv(argv, volumes)?;
        let token = rig._tmp.path().display().to_string();
        Ok(Turn {
            rig,
            wt,
            home,
            inc,
            pid,
            token,
        })
    }

    fn output(&self) -> String {
        let out = self.rig.frame("agent_output");
        out["result"]["output_hex"]
            .as_str()
            .map(|h| String::from_utf8_lossy(&hex_bytes(h)).into_owned())
            .unwrap_or_else(|| format!("<no output: {out}>"))
    }

    fn file(&self, vol: &str, path: &str) -> String {
        let a = self
            .rig
            .read_frame(json!({"name": vol, "what":"file", "path": path, "offset": 0}));
        a["result"]["data_hex"]
            .as_str()
            .map(|h| String::from_utf8_lossy(&hex_bytes(h)).into_owned())
            .unwrap_or_default()
    }

    /// Nothing of the turn may remain: the pid, the inventory, any process naming the rig, and both volumes.
    fn leak_report(&self) -> Result<(), String> {
        leak_check(&self.rig, self.pid)?;
        wait_until(
            "every process of the turn to be gone",
            Duration::from_secs(10),
            || procs_mentioning(&self.token).is_empty(),
        )
        .map_err(|e| format!("{e}: {:?}", procs_mentioning(&self.token)))
    }

    fn remove_volumes(&self) -> Result<(), String> {
        for n in [&self.wt, &self.home] {
            let v = self
                .rig
                .frame_with(json!({"query":"agent_volume_remove","name":n}));
            if v["result"]["removed"] != json!(true) {
                return Err(format!("volume {n} not removed: {v}"));
            }
        }
        let listed = self
            .rig
            .frame_with(json!({"query":"agent_volume_list","prefix":"ctl-agent-"}));
        if listed["result"]["volumes"] != json!([]) {
            return Err(format!("volumes left: {listed}"));
        }
        Ok(())
    }

    /// Kill whatever this turn left, by exact pid. Only a defeat run needs it.
    fn reap(&self) {
        let mut pids = procs_mentioning(&self.token);
        pids.push(self.pid);
        kill_exact(&pids);
    }
}

/// The server's hostile vectors, each refused by name, on a rig of its own so no job scope is disturbed.
fn hostile_vectors() -> Result<(), String> {
    let (wt, home, other) = (
        "ctl-agent-hv-wt",
        "ctl-agent-hv-home",
        "ctl-agent-hv-other-worktree",
    );
    let r = rig_with(true, &[wt, home], false);
    r.volume_create(wt);
    r.volume_create(other);
    let want = |what: &str, v: Value, name: &str| -> Result<(), String> {
        let got = v["error"]["refusal"]["field"]
            .as_str()
            .unwrap_or("<not refused>")
            .to_owned();
        if got == name {
            Ok(())
        } else {
            Err(format!("{what}: want {name}, got {got}: {v}"))
        }
    };
    want(
        "path escape",
        r.put_file(wt, "../escape.txt", b"x"),
        "path-escape",
    )?;
    want(
        "absolute path",
        r.put_file(wt, "/root/abs.txt", b"x"),
        "path-escape",
    )?;
    want("secret file", r.put_file(wt, ".env", b"x"), "path-secret")?;
    want(
        "key file",
        r.put_file(wt, "deploy.pem", b"x"),
        "path-secret",
    )?;
    want(
        "login in the copy",
        r.put_file(wt, ".claude/.credentials.json", b"x"),
        "path-secret",
    )?;
    let link = r.frame_with(json!({"query":"agent_volume_put","name":wt,"path":"out","kind":"symlink","target":"../../outside"}));
    want("symlink out", link, "symlink-escapes-volume")?;
    // Another worktree's volume exists, the grant does not name it: the job is refused and nothing is mounted.
    let refused = r
        .start_with(
            "exit 0",
            json!([{"name": other, "path": "/workspace", "read_only": false}]),
        )
        .err()
        .unwrap_or_default();
    if !refused.contains("not-granted") {
        return Err(format!("cross-worktree volume: {refused}"));
    }
    if !r.binds.lock().unwrap().is_empty() {
        return Err("a refused volume was mounted".into());
    }
    Ok(())
}

/// One whole scripted turn of `vendor`: the hostile vectors, a model call, an edit that reads back, a clean end.
fn scripted_turn(vendor: &str, bin: &Path, mode: Mode, edit_word: &str) -> Result<String, String> {
    hostile_vectors()?;
    let model = Model::start(wire_of(vendor), mode, &format!("echo {edit_word} >> a.txt"));
    let result = (|| {
        let t = Turn::start(vendor, bin, &model, "make the edit")?;
        if t.rig.binds.lock().unwrap().len() != 2 {
            t.reap();
            return Err("both volumes were not bound".to_string());
        }
        if !exit_recorded(&t.rig, Duration::from_secs(120)) {
            let out = t.output();
            t.reap();
            return Err(format!(
                "the vendor did not end: {out}; the model saw {:?}",
                model.requests()
            ));
        }
        let row = t.rig.row();
        if row["exit"] != json!({"code": 0}) {
            let out = t.output();
            return Err(format!("{vendor} exited {}: {out}", row["exit"]));
        }
        wait_until("the output stream to end", Duration::from_secs(30), || {
            t.rig.frame("agent_output")["ok"] == json!(true)
        })?;
        let out = t.output();
        if !out.contains(DONE) {
            return Err(format!("the reply is not the deterministic one: {out}"));
        }
        if model.calls() < 2 {
            return Err(format!(
                "the model saw {} calls, want a tool call and its result",
                model.calls()
            ));
        }
        if model.saw_credential_header.load(Ordering::SeqCst) {
            return Err("the vendor sent a credential header".into());
        }
        t.rig
            .mutate(Some(1), Some(&t.inc), json!({"op":"remove"}))?;
        let a = t.file(&t.wt, "a.txt");
        if a != format!("hello\n{edit_word}\n") {
            return Err(format!("the edit did not read back: {a:?}"));
        }
        t.leak_report()?;
        t.remove_volumes()?;
        Ok(out)
    })();
    model.shutdown();
    result
}

/// Cancel mid-turn the way ctl does. `cleanup` false is the defeat run.
fn cancelled_turn(vendor: &str, bin: &Path, cleanup: bool) -> Result<(), String> {
    let model = Model::start(wire_of(vendor), Mode::Hold, "echo never >> a.txt");
    let result = (|| {
        let t = Turn::start(vendor, bin, &model, "make the edit")?;
        if let Err(e) = wait_until(
            "the vendor to be mid model call",
            Duration::from_secs(60),
            || model.calls() >= 1,
        ) {
            t.reap();
            return Err(e);
        }
        cancel(&t.rig, &t.inc, cleanup);
        let outcome = (|| {
            t.leak_report()?;
            // The copy was not written to: the real worktree gets nothing from a cancelled turn.
            let a = t.file(&t.wt, "a.txt");
            if a != "hello\n" {
                return Err(format!("a cancelled turn changed the copy: {a:?}"));
            }
            t.remove_volumes()
        })();
        if outcome.is_err() {
            t.reap();
        }
        outcome
    })();
    model.shutdown();
    result
}

// ---- the tests -----------------------------------------------------------------------------------------------

/// The path the suite searches. The default is the node's own PATH.
fn bin_of(vendor: &str) -> Option<PathBuf> {
    find_in(&host_path(), vendor)
}

/// Run `f` for an installed vendor, or say `not installed: not tested` and pass.
fn for_vendor(vendor: &str, f: impl FnOnce(&Path)) -> &'static str {
    match bin_of(vendor) {
        None => {
            eprintln!("VENDOR {vendor}: {NOT_INSTALLED}");
            NOT_INSTALLED
        }
        Some(bin) => {
            f(&bin);
            "ran"
        }
    }
}

fn full_turn_for(vendor: &str) {
    for_vendor(vendor, |bin| {
        // Twice, with a steering prompt between: kill the first, resume with a changed edit.
        let first = scripted_turn(vendor, bin, Mode::Scripted, "edited")
            .unwrap_or_else(|e| panic!("{vendor}: {e}"));
        eprintln!(
            "VENDOR {vendor}: tested, reply contains {DONE}: {}",
            first.contains(DONE)
        );
        cancelled_turn(vendor, bin, true).unwrap_or_else(|e| panic!("{vendor} cancel: {e}"));
        // Steer / restart: the cancelled turn wrote nothing back, and the resumed turn's edit is the only one.
        let steered = scripted_turn(vendor, bin, Mode::Scripted, "steered")
            .unwrap_or_else(|e| panic!("{vendor} steer: {e}"));
        assert!(steered.contains(DONE));
    });
}

#[test]
fn opencode_runs_a_scripted_turn_cancel_and_steer_in_the_native_job() {
    full_turn_for("opencode");
}

#[test]
fn codex_runs_a_scripted_turn_cancel_and_steer_in_the_native_job() {
    full_turn_for("codex");
}

/// claude: not observed. The real binary runs in the job with no login and no key, exits at once not logged in,
/// calls no model, and edits nothing. The turn needs a real account, which is the off-by-default live lane.
#[test]
fn claude_without_an_account_exits_not_logged_in_and_calls_no_model() {
    for_vendor("claude", |bin| {
        let model = Model::start(Wire::ChatCompletions, Mode::Scripted, "echo never >> a.txt");
        let t = Turn::start("claude", bin, &model, "make the edit").expect("start");
        let ended = exit_recorded(&t.rig, Duration::from_secs(120));
        if !ended {
            t.reap();
            panic!("claude did not end without a login");
        }
        let out = t.output();
        assert!(
            out.contains("Not logged in")
                || out.contains("\"is_error\":true")
                || t.rig.row()["exit"] != json!({"code": 0}),
            "claude must say it is not logged in: {out}"
        );
        let sent = model.requests();
        assert!(
            !sent.iter().any(|r| r.starts_with("POST")),
            "claude called a model without a login: {sent:?}: {out}"
        );
        t.rig
            .mutate(Some(1), Some(&t.inc), json!({"op":"remove"}))
            .expect("remove");
        assert_eq!(t.file(&t.wt, "a.txt"), "hello\n", "nothing was edited");
        t.leak_report().expect("no leak");
        t.remove_volumes().expect("volumes");
        model.shutdown();
        eprintln!("VENDOR claude: not observed: a turn needs a real account; ran without one, not logged in");
    });
}

/// agy: not observed. Only its version prints in the job, with an empty HOME. Its sign-in and endpoints are Google's.
#[test]
fn agy_prints_its_version_in_the_job_and_a_turn_is_not_observed() {
    for_vendor("agy", |bin| {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let home = format!("ctl-agent-vcc{n}-home");
        let r = rig_with(true, &[&home], false);
        r.volume_create(&home);
        let argv = vec![
            "/usr/bin/env".to_string(),
            "-i".into(),
            "PATH=/usr/bin:/bin".into(),
            "HOME=/login".into(),
            bin.display().to_string(),
            "--version".into(),
        ];
        let (inc, pid) = r
            .start_argv(
                argv,
                json!([{"name": home, "path": "/login", "read_only": false}]),
            )
            .expect("start");
        assert!(exit_recorded(&r, Duration::from_secs(60)));
        assert_eq!(r.row()["exit"], json!({"code": 0}));
        r.wait_for("output", |r| r.frame("agent_output")["ok"] == json!(true));
        let out = r.frame("agent_output");
        let text =
            String::from_utf8_lossy(&hex_bytes(out["result"]["output_hex"].as_str().unwrap()))
                .to_string();
        assert!(
            text.trim()
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()),
            "{text}"
        );
        r.mutate(Some(1), Some(&inc), json!({"op":"remove"}))
            .expect("remove");
        assert_eq!(leak_check(&r, pid), Ok(()));
        let gone = r.frame_with(json!({"query":"agent_volume_remove","name":home}));
        assert_eq!(gone["result"]["removed"], true, "{gone}");
        eprintln!(
            "VENDOR agy: not observed: Google sign-in, fixed endpoints, no base URL; version {}",
            text.trim()
        );
    });
}

/// The vendor that is not on the node is recorded, not skipped, and the others are unaffected.
#[test]
fn a_vendor_missing_from_path_is_recorded_not_installed_and_the_others_still_run() {
    let scratch = tempfile::Builder::new()
        .prefix("vcc-path-")
        .tempdir_in(PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp"))
        .unwrap();
    let path = path_without(&host_path(), scratch.path(), &["opencode"]);
    assert_eq!(find_in(&path, "opencode"), None, "opencode is off the PATH");
    let record = |v: &str| -> String {
        match find_in(&path, v) {
            None => NOT_INSTALLED.to_owned(),
            Some(_) => "installed".to_owned(),
        }
    };
    assert_eq!(record("opencode"), NOT_INSTALLED);
    assert_eq!(record("gemini"), NOT_INSTALLED);
    for v in ["claude", "codex", "agy"] {
        assert_eq!(
            record(v),
            if bin_of(v).is_some() {
                "installed"
            } else {
                NOT_INSTALLED
            },
            "{v}"
        );
    }
    // And a vendor still runs from that PATH: codex does when it is installed.
    if let Some(bin) = find_in(&path, "codex") {
        scripted_turn("codex", &bin, Mode::Scripted, "edited")
            .expect("codex still passes with opencode removed");
    }
}

/// Defeat run: the model service answers wrongly, and the vendor turn fails, not passes.
#[test]
fn defeat_run_a_wrong_model_response_fails_the_vendor_turn() {
    let mut ran = 0;
    for vendor in ["opencode", "codex"] {
        for_vendor(vendor, |bin| {
            let err = scripted_turn(vendor, bin, Mode::Wrong, "edited")
                .expect_err("a wrong response must fail the turn");
            assert!(
                err.contains("not the deterministic one") || err.contains("saw"),
                "{vendor}: {err}"
            );
            ran += 1;
        });
    }
    eprintln!("defeat run: {ran} vendor(s) failed the turn on a wrong response");
}

/// Defeat run: a cancel that never removes the job leaves the vendor alive, and the leak check catches it.
#[test]
fn defeat_run_a_cancel_that_skips_cleanup_leaks_the_vendor_and_the_leak_check_catches_it() {
    for vendor in ["opencode", "codex"] {
        for_vendor(vendor, |bin| {
            let err = cancelled_turn(vendor, bin, false).expect_err("the leak check must fail");
            assert!(
                err.contains("still alive") || err.contains("inventory") || err.contains("gone"),
                "{vendor}: {err}"
            );
        });
    }
}
