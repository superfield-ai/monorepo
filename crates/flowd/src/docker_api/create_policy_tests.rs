//! The create-field refusals (`ci-docker-test-lane` order (a)). One test per
//! rule tag. Each asserts the rule tag, not only that something refused, so
//! a defeat of one check fails its own test even when a later check would
//! still have refused the body.

use super::create_policy::{
    check_bind_source, check_container_create, check_network_create, check_volume_create, is_empty,
};
use super::{ChildLimits, RunScope, LABEL_RUN};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const PINNED: &str =
    "alpine@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1";

pub(crate) fn scope() -> RunScope {
    RunScope {
        run_id: "run-1".into(),
        project: "ctl".into(),
        flowd_instance: "flowd-a".into(),
        images: [("alpine:3".to_string(), PINNED.to_string())].into(),
        limits: ChildLimits {
            memory: 1 << 30,
            nano_cpus: 2_000_000_000,
            pids: 512,
        },
        containers: ["own-c".to_string()].into(),
        volumes: ["own-v".to_string()].into(),
        networks: ["own-net".to_string()].into(),
        bind_root: PathBuf::from("/srv/run-1/tmp"),
        egress_projects: ["ctl".to_string()].into(),
    }
}

/// What docker CLI 29 sends for `docker run --rm alpine:3 true`, trimmed to
/// the fields that matter and padded with the empties it always sends.
pub(crate) fn cli_body() -> Value {
    serde_json::from_str(
        r#"{
        "Hostname": "", "Domainname": "", "User": "",
        "AttachStdin": false, "AttachStdout": true, "AttachStderr": true,
        "Tty": false, "OpenStdin": false, "StdinOnce": false,
        "Env": null, "Cmd": ["true"], "Image": "alpine:3", "Volumes": {},
        "WorkingDir": "", "Entrypoint": null, "OnBuild": null, "Labels": {},
        "HostConfig": {
            "Binds": null, "ContainerIDFile": "",
            "LogConfig": {"Type": "", "Config": {}},
            "NetworkMode": "default", "PortBindings": {},
            "RestartPolicy": {"Name": "no", "MaximumRetryCount": 0},
            "AutoRemove": true, "VolumeDriver": "", "VolumesFrom": null,
            "ConsoleSize": [0, 0], "CapAdd": null, "CapDrop": null,
            "CgroupnsMode": "", "Dns": [], "DnsOptions": [], "DnsSearch": [],
            "ExtraHosts": null, "GroupAdd": null, "IpcMode": "", "Cgroup": "",
            "Links": null, "OomScoreAdj": 0, "PidMode": "", "Privileged": false,
            "PublishAllPorts": false, "ReadonlyRootfs": false, "SecurityOpt": null,
            "UTSMode": "", "UsernsMode": "", "ShmSize": 0, "Isolation": "",
            "CpuShares": 0, "Memory": 0, "NanoCpus": 0, "CgroupParent": "",
            "BlkioWeight": 0, "CpuPeriod": 0, "CpuQuota": 0, "CpusetCpus": "",
            "CpusetMems": "", "Devices": [], "DeviceCgroupRules": null,
            "DeviceRequests": null, "MemoryReservation": 0, "MemorySwap": 0,
            "MemorySwappiness": null, "OomKillDisable": null, "PidsLimit": null,
            "Ulimits": [], "MaskedPaths": null, "ReadonlyPaths": null
        },
        "NetworkingConfig": {"EndpointsConfig": {}}
    }"#,
    )
    .unwrap()
}

fn with_host(field: &str, value: Value) -> Value {
    let mut b = cli_body();
    b["HostConfig"][field] = value;
    b
}

fn rule_of(body: &Value) -> &'static str {
    match check_container_create(body, &scope()) {
        Ok(_) => "accepted",
        Err(r) => r.rule,
    }
}

#[test]
fn the_cli_default_body_is_accepted_stamped_pinned_and_capped() {
    let plan = check_container_create(&cli_body(), &scope()).expect("the CLI default passes");
    let b = &plan.body;
    assert_eq!(b["Image"], PINNED);
    assert_eq!(b["Labels"][LABEL_RUN], "run-1");
    assert_eq!(b["Labels"]["forge.owned"], "1");
    assert_eq!(b["HostConfig"]["Memory"], 1i64 << 30);
    assert_eq!(b["HostConfig"]["MemorySwap"], 1i64 << 30);
    assert_eq!(b["HostConfig"]["NanoCpus"], 2_000_000_000i64);
    assert_eq!(b["HostConfig"]["PidsLimit"], 512);
    assert_eq!(b["HostConfig"]["SecurityOpt"], json!(["no-new-privileges"]));
    // Empty unknowns are dropped, not forwarded.
    assert!(b.get("OnBuild").is_none());
    assert!(b["HostConfig"].get("Privileged").is_none());
}

#[test]
fn refuses_unknown_field() {
    let mut b = cli_body();
    b["SomethingNew"] = json!({"x": 1});
    assert_eq!(rule_of(&b), "unknown-field");
    assert_eq!(
        rule_of(&with_host("BrandNewKnob", json!(true))),
        "unknown-field"
    );
    assert!(is_empty(&json!({"Type": "", "Config": {}})));
}

#[test]
fn refuses_privileged() {
    assert_eq!(rule_of(&with_host("Privileged", json!(true))), "privileged");
}

#[test]
fn refuses_cap_add() {
    assert_eq!(
        rule_of(&with_host("CapAdd", json!(["SYS_ADMIN"]))),
        "cap-add"
    );
}

#[test]
fn refuses_devices() {
    let dev = json!([{"PathOnHost": "/dev/sda", "PathInContainer": "/dev/sda", "CgroupPermissions": "rwm"}]);
    assert_eq!(rule_of(&with_host("Devices", dev)), "devices");
    let gpu = json!([{"Driver": "nvidia", "Count": -1}]);
    assert_eq!(rule_of(&with_host("DeviceRequests", gpu)), "devices");
}

#[test]
fn refuses_host_pid() {
    assert_eq!(rule_of(&with_host("PidMode", json!("host"))), "host-pid");
}

#[test]
fn refuses_host_ipc() {
    assert_eq!(rule_of(&with_host("IpcMode", json!("host"))), "host-ipc");
}

#[test]
fn refuses_host_uts() {
    assert_eq!(rule_of(&with_host("UTSMode", json!("host"))), "host-uts");
}

#[test]
fn refuses_host_userns() {
    assert_eq!(
        rule_of(&with_host("UsernsMode", json!("host"))),
        "host-userns"
    );
}

#[test]
fn refuses_host_cgroupns() {
    assert_eq!(
        rule_of(&with_host("CgroupnsMode", json!("host"))),
        "host-cgroupns"
    );
}

#[test]
fn refuses_host_network() {
    assert_eq!(
        rule_of(&with_host("NetworkMode", json!("host"))),
        "host-network"
    );
}

#[test]
fn refuses_foreign_container_ns() {
    let b = with_host("NetworkMode", json!("container:someone-else"));
    assert_eq!(rule_of(&b), "foreign-container-ns");
    let b = with_host("PidMode", json!("container:someone-else"));
    assert_eq!(rule_of(&b), "foreign-container-ns");
    assert_eq!(
        rule_of(&with_host("PidMode", json!("container:own-c"))),
        "accepted"
    );
}

#[test]
fn refuses_foreign_network() {
    assert_eq!(
        rule_of(&with_host("NetworkMode", json!("flowd-egress"))),
        "foreign-network"
    );
    assert_eq!(
        rule_of(&with_host("NetworkMode", json!("own-net"))),
        "accepted"
    );
    let mut b = cli_body();
    b["NetworkingConfig"]["EndpointsConfig"] = json!({"flowd-egress": {}});
    assert_eq!(rule_of(&b), "foreign-network");
}

#[test]
fn refuses_security_opt() {
    for opt in [
        "seccomp=unconfined",
        "apparmor=unconfined",
        "label=disable",
        "no-new-privileges=false",
        "no-new-privileges:false",
        "systempaths=unconfined",
    ] {
        assert_eq!(
            rule_of(&with_host("SecurityOpt", json!([opt]))),
            "security-opt",
            "{opt}"
        );
    }
    assert_eq!(
        rule_of(&with_host("SecurityOpt", json!(["no-new-privileges"]))),
        "accepted"
    );
}

#[test]
fn refuses_masked_paths() {
    assert_eq!(rule_of(&with_host("MaskedPaths", json!([]))), "accepted");
    assert_eq!(
        rule_of(&with_host("MaskedPaths", json!(["/x"]))),
        "masked-paths"
    );
    assert_eq!(
        rule_of(&with_host("ReadonlyPaths", json!(["/x"]))),
        "masked-paths"
    );
}

#[test]
fn refuses_volumes_from() {
    assert_eq!(
        rule_of(&with_host("VolumesFrom", json!(["other:ro"]))),
        "volumes-from"
    );
    assert_eq!(
        rule_of(&with_host("VolumesFrom", json!(["own-c:ro"]))),
        "accepted"
    );
}

#[test]
fn refuses_foreign_volume() {
    let m = json!([{"Type": "volume", "Source": "their-v", "Target": "/v"}]);
    assert_eq!(rule_of(&with_host("Mounts", m)), "foreign-volume");
    assert_eq!(
        rule_of(&with_host("Binds", json!(["their-v:/v"]))),
        "foreign-volume"
    );
    let own = json!([{"Type": "volume", "Source": "own-v", "Target": "/v"}]);
    assert_eq!(rule_of(&with_host("Mounts", own)), "accepted");
    let anon = json!([{"Type": "volume", "Target": "/v"}]);
    assert_eq!(rule_of(&with_host("Mounts", anon)), "accepted");
}

#[test]
fn refuses_volume_driver() {
    let m = json!([{"Type": "volume", "Target": "/v",
        "VolumeOptions": {"DriverConfig": {"Name": "local", "Options": {"type": "none", "o": "bind", "device": "/"}}}}]);
    assert_eq!(rule_of(&with_host("Mounts", m)), "volume-driver");
    assert_eq!(
        rule_of(&with_host("VolumeDriver", json!("rexray"))),
        "volume-driver"
    );
    let r = check_volume_create(
        &json!({"Name": "v", "DriverOpts": {"type": "none", "o": "bind", "device": "/"}}),
        &scope(),
    );
    assert_eq!(r.unwrap_err().rule, "volume-driver");
}

#[test]
fn refuses_mount_type() {
    let m = json!([{"Type": "npipe", "Source": "x", "Target": "/x"}]);
    assert_eq!(rule_of(&with_host("Mounts", m)), "mount-type");
}

#[test]
fn refuses_cgroup_parent() {
    assert_eq!(
        rule_of(&with_host("CgroupParent", json!("/system.slice"))),
        "cgroup-parent"
    );
}

#[test]
fn refuses_sysctls() {
    let s = json!({"net.ipv4.ip_forward": "1"});
    assert_eq!(rule_of(&with_host("Sysctls", s)), "sysctls");
}

#[test]
fn refuses_runtime() {
    assert_eq!(
        rule_of(&with_host("Runtime", json!("runc-unsafe"))),
        "runtime"
    );
}

#[test]
fn refuses_oom_kill_disable() {
    assert_eq!(
        rule_of(&with_host("OomKillDisable", json!(true))),
        "oom-kill-disable"
    );
}

#[test]
fn refuses_links() {
    assert_eq!(
        rule_of(&with_host("Links", json!(["other:alias"]))),
        "links"
    );
}

#[test]
fn refuses_group_add() {
    assert_eq!(rule_of(&with_host("GroupAdd", json!(["999"]))), "group-add");
}

#[test]
fn refuses_port_bindings() {
    let p = json!({"80/tcp": [{"HostIp": "", "HostPort": "8080"}]});
    assert_eq!(rule_of(&with_host("PortBindings", p)), "port-bindings");
}

#[test]
fn refuses_log_config() {
    let l = json!({"Type": "syslog", "Config": {}});
    assert_eq!(rule_of(&with_host("LogConfig", l)), "log-config");
}

#[test]
fn refuses_restart_policy() {
    let r = json!({"Name": "always", "MaximumRetryCount": 0});
    assert_eq!(rule_of(&with_host("RestartPolicy", r)), "restart-policy");
}

#[test]
fn refuses_pids_over_cap() {
    assert_eq!(
        rule_of(&with_host("PidsLimit", json!(513))),
        "pids-over-cap"
    );
    assert_eq!(rule_of(&with_host("PidsLimit", json!(-1))), "pids-over-cap");
    assert_eq!(rule_of(&with_host("PidsLimit", json!(100))), "accepted");
}

#[test]
fn refuses_memory_over_cap() {
    assert_eq!(
        rule_of(&with_host("Memory", json!((1i64 << 30) + 1))),
        "memory-over-cap"
    );
    assert_eq!(
        rule_of(&with_host("MemorySwap", json!(-1))),
        "memory-over-cap"
    );
}

#[test]
fn refuses_cpu_over_cap() {
    assert_eq!(
        rule_of(&with_host("NanoCpus", json!(3_000_000_000i64))),
        "cpu-over-cap"
    );
    assert_eq!(
        rule_of(&with_host("CpuQuota", json!(400000))),
        "cpu-over-cap"
    );
}

#[test]
fn refuses_foreign_bind() {
    for src in [
        "/etc",
        "/srv/run-1/tmp/../../etc",
        "/srv/run-1/tmpx/a",
        "/srv/run-1/tmp",
        "relative/../x",
    ] {
        let r = check_bind_source(Path::new(src), &scope());
        assert_eq!(r.unwrap_err().rule, "foreign-bind", "{src}");
    }
    let b = with_host("Binds", json!(["/home/user:/h"]));
    assert_eq!(rule_of(&b), "foreign-bind");
    let m = json!([{"Type": "bind", "Source": "/home/user", "Target": "/h"}]);
    assert_eq!(rule_of(&with_host("Mounts", m)), "foreign-bind");
    let ok = check_container_create(
        &with_host("Binds", json!(["/srv/run-1/tmp/wt:/w:ro"])),
        &scope(),
    )
    .unwrap();
    assert_eq!(ok.binds.len(), 1);
    assert!(ok.binds[0].read_only);
}

#[test]
fn refuses_docker_sock_bind() {
    let b = with_host(
        "Binds",
        json!(["/srv/run-1/tmp/docker.sock:/var/run/docker.sock"]),
    );
    assert_eq!(rule_of(&b), "docker-sock-bind");
}

#[test]
fn refuses_bind_option() {
    let b = with_host("Binds", json!(["/srv/run-1/tmp/wt:/w:z"]));
    assert_eq!(rule_of(&b), "bind-option");
    let m = json!([{"Type": "bind", "Source": "/srv/run-1/tmp/wt", "Target": "/w",
        "BindOptions": {"Propagation": "rshared"}}]);
    assert_eq!(rule_of(&with_host("Mounts", m)), "bind-option");
}

#[test]
fn refuses_user_name() {
    for user in ["root", "app", "nobody", "65534:nogroup", "app:65534"] {
        let mut b = cli_body();
        b["User"] = json!(user);
        assert_eq!(rule_of(&b), "user-name", "{user}");
    }
}

#[test]
fn refuses_uid_0() {
    for user in ["0", "0:0", "65534:0", "00"] {
        let mut b = cli_body();
        b["User"] = json!(user);
        assert_eq!(rule_of(&b), "uid-0", "{user}");
    }
}

#[test]
fn refuses_unpinned_image() {
    let mut b = cli_body();
    b["Image"] = json!("busybox:latest");
    assert_eq!(rule_of(&b), "unpinned-image");
}

#[test]
fn refuses_unlisted_image() {
    let mut b = cli_body();
    b["Image"] =
        json!("busybox@sha256:0000000000000000000000000000000000000000000000000000000000000000");
    assert_eq!(rule_of(&b), "unlisted-image");
    b["Image"] = json!(PINNED);
    assert_eq!(rule_of(&b), "accepted");
}

#[test]
fn refuses_reserved_label() {
    let mut b = cli_body();
    b["Labels"] = json!({"forge.ci.run": "someone-else"});
    assert_eq!(rule_of(&b), "reserved-label");
}

#[test]
fn refuses_network_option() {
    let r = check_network_create(
        &json!({"Name": "n", "Options": {"com.docker.network.bridge.name": "docker0"}}),
        &scope(),
        false,
    );
    assert_eq!(r.unwrap_err().rule, "network-option");
    let r = check_network_create(
        &json!({"Name": "n", "IPAM": {"Driver": "default", "Config": [{"Subnet": "172.17.0.0/16"}]}}),
        &scope(),
        false,
    );
    assert_eq!(r.unwrap_err().rule, "network-option");
}

#[test]
fn refuses_network_driver() {
    let r = check_network_create(&json!({"Name": "n", "Driver": "macvlan"}), &scope(), false);
    assert_eq!(r.unwrap_err().rule, "network-driver");
}

#[test]
fn a_network_is_internal_without_an_egress_grant() {
    let n =
        check_network_create(&json!({"Name": "n", "Internal": false}), &scope(), false).unwrap();
    assert_eq!(n["Internal"], true);
    assert_eq!(n["Labels"][LABEL_RUN], "run-1");
    let n = check_network_create(&json!({"Name": "n"}), &scope(), true).unwrap();
    assert_eq!(n["Internal"], false);
}

#[test]
fn refuses_cgroup() {
    assert_eq!(
        rule_of(&with_host("Cgroup", json!("container:other"))),
        "cgroup"
    );
}

#[test]
fn refuses_storage_opt() {
    assert_eq!(
        rule_of(&with_host("StorageOpt", json!({"size": "1T"}))),
        "storage-opt"
    );
}

#[test]
fn refuses_isolation() {
    assert_eq!(
        rule_of(&with_host("Isolation", json!("hyperv"))),
        "isolation"
    );
}

#[test]
fn refuses_ulimits() {
    let u = json!([{"Name": "nofile", "Soft": 1048576, "Hard": 1048576}]);
    assert_eq!(rule_of(&with_host("Ulimits", u)), "ulimits");
}

#[test]
fn refuses_annotations() {
    assert_eq!(
        rule_of(&with_host("Annotations", json!({"a": "b"}))),
        "annotations"
    );
}

#[test]
fn refuses_oom_score() {
    assert_eq!(
        rule_of(&with_host("OomScoreAdj", json!(-1000))),
        "oom-score"
    );
}

#[test]
fn refuses_unknown_namespace_mode() {
    assert_eq!(
        rule_of(&with_host("IpcMode", json!("ns:/proc/1/ns/ipc"))),
        "unknown-namespace-mode"
    );
}

#[test]
fn refuses_uid_other() {
    for user in ["1000", "1003:1003", "65534:1000", "1000:65534", "65533"] {
        let mut b = cli_body();
        b["User"] = json!(user);
        assert_eq!(rule_of(&b), "uid-other", "{user}");
    }
    for user in ["", "65534", "65534:65534"] {
        let mut b = cli_body();
        b["User"] = json!(user);
        let plan = check_container_create(&b, &scope()).expect(user);
        assert_eq!(plan.body["User"], "65534:65534", "{user}");
    }
}

#[test]
fn refuses_egress_not_allowed() {
    let mut s = scope();
    s.project = "elsewhere".into();
    let r = check_network_create(&json!({"Name": "n"}), &s, true);
    assert_eq!(r.unwrap_err().rule, "egress-not-allowed");
    // An internal network is always allowed; a listed project gets egress.
    assert!(check_network_create(&json!({"Name": "n"}), &s, false).is_ok());
    let n = check_network_create(&json!({"Name": "n"}), &scope(), true).unwrap();
    assert_eq!(n["Internal"], false);
}

#[test]
fn the_granted_network_warning_appears_only_when_one_was_created() {
    use super::RunReport;
    assert!(RunReport::default().summary_lines().is_empty());
    let r = RunReport {
        granted_networks: vec!["egress-1".into()],
        ..RunReport::default()
    };
    let lines = r.summary_lines();
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("egress-1") && lines[0].contains("reach host ports"),
        "{lines:?}"
    );
}
