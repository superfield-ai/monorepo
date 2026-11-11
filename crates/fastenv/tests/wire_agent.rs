// wire_agent.rs — the native agent host frames of the version 1 wire, driven over a real unix socket against
// the real in-process server (feature `ctl-native-agent-host-wire`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The native agent host frames, as implemented"
//   - ctl/docs/architecture.md, "The native agent sandbox" (the client of these frames)
//
// What is real here: the server, the token gate, the journal, the relay table the endpoint is read from, the
// capability report and the socket. What is a fixture: the host (cgroups are files) and the absence of any job.
// No job runs here, so the output and inventory of a real job are NOT observed by this file. Their logic is
// covered by the unit tests in `src/agent_wire.rs`, which drive a scripted source and real cgroup files.
//
// Defeat run: `defeat_run_a_server_without_the_switch_lists_nothing_and_a_client_would_see_it_served` checks the
// switch is load-bearing: with `Config::agent` off the same frames are refused by name.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::relay::{Class, Declarations, Declared, Target};
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

const PRINCIPAL: &str = "agent-user";
const DEPLOYMENT: &str = "monorepo";
const JOB: &str = "agent-job";
const HOSTS: [&str; 2] = ["api.anthropic.com", "github.com"];

struct Rig {
    _tmp: tempfile::TempDir,
    sock: std::path::PathBuf,
    token: String,
}

fn rig(agent: bool, granted: &[&str]) -> Rig {
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix("fe-wireagent-")
        .tempdir_in(base)
        .unwrap();
    let host = fixture::Host::new(&tmp.path().join("host")).unwrap();
    let job = tmp.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        tmp.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.agent = agent;
    cfg.relay = Some(Arc::new(
        Declarations::load(vec![Declared {
            name: "vendor".into(),
            class: Class::VendorConnect,
            protocol: "tcp".into(),
            listen_port: Some(3128),
            to: Target::Connect {
                hosts: HOSTS.iter().map(|h| h.to_string()).collect(),
                max_tunnel_bytes: 1 << 20,
                idle_timeout_ms: 10_000,
            },
            slots: 4,
            max_buffer_bytes: 64 << 10,
            health_paths: vec![],
        }])
        .expect("the relay table"),
    ));
    let server = wire_server::Server::open(
        cfg,
        Arc::new(PlainHold {
            dir: job,
            defeat: None,
        }),
        Box::new(host.probe()),
    )
    .unwrap();
    let pid = std::process::id();
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let peer = Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(Enrollment::controller(
            PRINCIPAL,
            &peer,
            &host_boot_id().unwrap(),
        ))
        .unwrap();
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    let grant = Grant {
        ops: set(granted),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[JOB]),
        images: BTreeSet::new(),
        endpoints: BTreeSet::new(),
        mounts: BTreeSet::new(),
        tiers: BTreeSet::new(),
        profiles: BTreeSet::new(),
        ceilings: Default::default(),
        mutation_budget: None,
        // SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: drop this `delegate` field when Grant.delegate is deleted.
        delegate: false,
    };
    let issued = server
        .authority()
        .issue_root(PRINCIPAL, "job-wire-agent", grant, None, None)
        .expect("issue the caller's token");
    let sock = tmp.path().join("s");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    Rig {
        token: issued.token.expose().to_owned(),
        _tmp: tmp,
        sock,
    }
}

impl Rig {
    fn call(&self, mut line: Value) -> Value {
        let s = UnixStream::connect(&self.sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut w = s.try_clone().unwrap();
        line["token"] = Value::String(self.token.clone());
        writeln!(w, "{line}").unwrap();
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
    }

    fn operations(&self) -> Vec<String> {
        let v = self.call(json!({"op": "capabilities", "hello": {"versions": [1]}}));
        assert_eq!(v["ok"], true, "{v}");
        v["result"]["capabilities"]["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o.as_str().unwrap().to_owned())
            .collect()
    }

    /// The frame as ctl writes it: `agent_endpoint` names the endpoint and no scope, the other two name the
    /// job's scope.
    fn query(&self, q: &str, service: &str) -> Value {
        if q == "agent_endpoint" {
            return self.call(json!({"protocol": 1, "query": q, "name": "vendor"}));
        }
        self.call(json!({
            "protocol": 1, "query": q,
            "scope": {"deployment_id": DEPLOYMENT, "service_id": service},
        }))
    }
}

const ALL: [&str; 4] = [
    "capabilities",
    "agent_endpoint",
    "agent_output",
    "agent_inventory",
];

#[test]
fn a_configured_server_lists_the_three_frames_and_serves_the_declared_endpoint() {
    let r = rig(true, &ALL);
    let ops = r.operations();
    for q in ["agent_endpoint", "agent_output", "agent_inventory"] {
        assert!(ops.iter().any(|o| o == q), "{q} is listed: {ops:?}");
    }
    let e = r.query("agent_endpoint", JOB);
    assert_eq!(e["ok"], true, "{e}");
    assert_eq!(e["result"]["name"], "vendor");
    assert_eq!(e["result"]["class"], "vendor_connect");
    assert_eq!(e["result"]["hosts"], json!(HOSTS));
}

#[test]
fn a_name_the_relay_table_does_not_declare_is_not_found() {
    let r = rig(true, &ALL);
    let v = r.call(json!({"protocol": 1, "query": "agent_endpoint", "name": "open-internet"}));
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error"]["kind"], "not_found", "{v}");
}

#[test]
fn output_and_inventory_of_a_scope_with_no_job_are_no_such_scope_never_empty() {
    let r = rig(true, &ALL);
    for q in ["agent_output", "agent_inventory"] {
        let v = r.query(q, JOB);
        assert_eq!(v["ok"], false, "{q}: {v}");
        assert_eq!(v["error"]["kind"], "not_found", "{q}: {v}");
    }
}

#[test]
fn a_scope_outside_the_grant_and_an_op_outside_the_grant_are_each_refused_by_the_gate() {
    let r = rig(true, &ALL);
    let v = r.query("agent_inventory", "someone-elses-job");
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error"]["kind"], "refused", "{v}");
    let narrow = rig(true, &["capabilities", "agent_endpoint"]);
    let v = narrow.query("agent_output", JOB);
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error"]["kind"], "refused", "{v}");
}

#[test]
fn defeat_run_a_server_without_the_switch_lists_nothing_and_a_client_would_see_it_served() {
    let off = rig(false, &ALL);
    let ops = off.operations();
    assert!(
        !ops.iter().any(|o| o.starts_with("agent_")),
        "an unconfigured server lists no agent frame: {ops:?}"
    );
    for q in ["agent_endpoint", "agent_output", "agent_inventory"] {
        let v = off.query(q, JOB);
        assert_eq!(v["ok"], false, "{q}: {v}");
        assert_eq!(v["error"]["kind"], "refused", "{q}: {v}");
    }
    // The switch on: the same line is served.
    let on = rig(true, &ALL);
    assert_eq!(on.query("agent_endpoint", JOB)["ok"], true);
}
