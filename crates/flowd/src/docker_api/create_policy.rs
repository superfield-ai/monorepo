//! `POST /containers/create`: what a job may ask for
//! (`docs/technical/ci-docker-proxy.md`, "Create checks").
//!
//! The body is walked as JSON. Every field the proxy knows is either
//! checked, forced or passed. A field the proxy does not know is refused
//! unless its value is empty (`null`, `false`, `0`, `""`, `[]`, `{}`, or an
//! object of empties), which is how the docker CLI fills fields nobody set.
//! The forwarded body is rebuilt from known fields only, so an empty unknown
//! field is dropped rather than forwarded.
//!
//! Each refusal goes through [`deny`] with its own rule tag. The tag names
//! the test that proves the refusal, and the defeat runs flip one tag at a
//! time.

use super::{
    Refusal, RunScope, CHILD_GID, CHILD_UID, LABEL_FLOWD, LABEL_OWNED, LABEL_PROJECT, LABEL_RUN,
    RESERVED_LABEL_PREFIX,
};
use serde_json::{Map, Value};
use std::path::{Component, Path, PathBuf};

/// A bind the create asks for, after the textual checks. The leaf-per-bind
/// move (`binds` module) turns `source` into a flowd-owned leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindRequest {
    pub source: PathBuf,
    pub target: String,
    pub read_only: bool,
}

/// The checked, rewritten create.
#[derive(Debug, Clone)]
pub struct CreatePlan {
    pub body: Value,
    pub binds: Vec<BindRequest>,
}

/// Refuse when `bad`. The one place a create refusal is raised.
pub(crate) fn deny(
    rule: &'static str,
    bad: bool,
    what: impl FnOnce() -> String,
    why: &str,
) -> Result<(), Refusal> {
    if bad {
        Err(Refusal {
            rule,
            what: what(),
            why: why.to_string(),
        })
    } else {
        Ok(())
    }
}

/// True for the values the docker CLI sends for a field nobody set.
pub fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.values().all(is_empty),
    }
}

/// Config fields passed as they are.
const CONFIG_PASS: &[&str] = &[
    "Hostname",
    "Domainname",
    "AttachStdin",
    "AttachStdout",
    "AttachStderr",
    "ExposedPorts",
    "Tty",
    "OpenStdin",
    "StdinOnce",
    "Env",
    "Cmd",
    "Healthcheck",
    "ArgsEscaped",
    "Volumes",
    "WorkingDir",
    "Entrypoint",
    "NetworkDisabled",
    "StopSignal",
    "StopTimeout",
    "Shell",
];

/// HostConfig fields passed as they are.
const HOST_PASS: &[&str] = &[
    "ContainerIDFile",
    "AutoRemove",
    "ConsoleSize",
    "Dns",
    "DnsOptions",
    "DnsSearch",
    "ExtraHosts",
    "ReadonlyRootfs",
    "Tmpfs",
    "ShmSize",
    "Init",
    "CapDrop",
    "CpusetCpus",
    "CpusetMems",
    "MemoryReservation",
    "MemorySwappiness",
    "BlkioWeight",
];

/// HostConfig fields that must be empty: each is a way out of the box.
const HOST_MUST_BE_EMPTY: &[(&str, &str, &str)] = &[
    (
        "privileged",
        "Privileged",
        "a privileged container is root on the host",
    ),
    (
        "cap-add",
        "CapAdd",
        "an added capability is a known container escape",
    ),
    ("devices", "Devices", "a device is raw host hardware"),
    ("devices", "DeviceRequests", "a device is raw host hardware"),
    (
        "devices",
        "DeviceCgroupRules",
        "a device rule opens host hardware",
    ),
    (
        "cgroup-parent",
        "CgroupParent",
        "a cgroup parent leaves the job's own share",
    ),
    (
        "sysctls",
        "Sysctls",
        "a sysctl changes the kernel the host shares",
    ),
    (
        "runtime",
        "Runtime",
        "another runtime is another isolation boundary",
    ),
    (
        "oom-kill-disable",
        "OomKillDisable",
        "a child must stay killable",
    ),
    (
        "links",
        "Links",
        "a link names a container outside this run",
    ),
    (
        "cgroup",
        "Cgroup",
        "joining another cgroup namespace leaves the box",
    ),
    (
        "group-add",
        "GroupAdd",
        "a supplementary group can be the docker or root group",
    ),
    (
        "port-bindings",
        "PortBindings",
        "a published port listens on the host",
    ),
    (
        "port-bindings",
        "PublishAllPorts",
        "a published port listens on the host",
    ),
    (
        "volume-driver",
        "VolumeDriver",
        "a volume driver can mount host paths",
    ),
    (
        "storage-opt",
        "StorageOpt",
        "storage options reach the host's storage driver",
    ),
    (
        "isolation",
        "Isolation",
        "isolation modes are not this proxy's to choose",
    ),
    (
        "masked-paths",
        "MaskedPaths",
        "unmasking a path exposes host kernel files",
    ),
    (
        "masked-paths",
        "ReadonlyPaths",
        "unmasking a path exposes host kernel files",
    ),
    (
        "ulimits",
        "Ulimits",
        "ulimits are set by the run, not the job",
    ),
    (
        "annotations",
        "Annotations",
        "annotations configure the runtime",
    ),
    (
        "log-config",
        "LogConfig",
        "a log driver can write to the host",
    ),
    (
        "oom-score",
        "OomScoreAdj",
        "a child must not be protected from the OOM killer",
    ),
];

/// Namespace modes: `host` is refused, `container:<id>` only for an owned
/// container, `private`/`shareable`/empty pass.
const NAMESPACE_MODES: &[(&str, &str)] = &[
    ("host-pid", "PidMode"),
    ("host-ipc", "IpcMode"),
    ("host-uts", "UTSMode"),
    ("host-userns", "UsernsMode"),
    ("host-cgroupns", "CgroupnsMode"),
];

/// Check and rewrite a `POST /containers/create` body.
pub fn check_container_create(body: &Value, scope: &RunScope) -> Result<CreatePlan, Refusal> {
    let top = body.as_object().ok_or_else(|| Refusal {
        rule: "body",
        what: "the create body".into(),
        why: "it is not a JSON object".into(),
    })?;
    let mut out = Map::new();
    let mut binds = Vec::new();

    for (key, value) in top {
        match key.as_str() {
            k if CONFIG_PASS.contains(&k) => {
                out.insert(key.clone(), value.clone());
            }
            "Image" => {
                out.insert(key.clone(), Value::String(check_image(value, scope)?));
            }
            "User" => {
                check_user(value)?;
            }
            "Labels" => {
                check_labels(value)?;
                out.insert(key.clone(), value.clone());
            }
            "HostConfig" => {
                let host = check_host_config(value, scope, &mut binds)?;
                out.insert(key.clone(), host);
            }
            "NetworkingConfig" => {
                check_networking_config(value, scope)?;
                out.insert(key.clone(), value.clone());
            }
            _ => unknown_field("", key, value)?,
        }
    }
    if !out.contains_key("Image") {
        return Err(Refusal {
            rule: "unlisted-image",
            what: "a create with no image".into(),
            why: "every child names an allowlisted image".into(),
        });
    }
    out.insert(
        "User".into(),
        Value::String(format!("{CHILD_UID}:{CHILD_GID}")),
    );
    stamp_labels(&mut out, scope);
    if !out.contains_key("HostConfig") {
        let host = check_host_config(&Value::Object(Map::new()), scope, &mut binds)?;
        out.insert("HostConfig".into(), host);
    }
    Ok(CreatePlan {
        body: Value::Object(out),
        binds,
    })
}

fn unknown_field(prefix: &str, key: &str, value: &Value) -> Result<(), Refusal> {
    deny(
        "unknown-field",
        !is_empty(value),
        || format!("the field {prefix}{key}"),
        "the proxy does not know it, so it is refused until someone reviews what it does",
    )
}

fn check_image(value: &Value, scope: &RunScope) -> Result<String, Refusal> {
    let image = value.as_str().unwrap_or_default();
    if let Some(pinned) = scope.images.get(image) {
        return Ok(pinned.clone());
    }
    if scope.images.values().any(|p| p == image) {
        return Ok(image.to_string());
    }
    let pinned = image.contains("@sha256:");
    deny(
        "unpinned-image",
        !pinned,
        || format!("image '{image}'"),
        "it is not pinned by digest and the node allowlist has no entry for it",
    )?;
    deny(
        "unlisted-image",
        true,
        || format!("image '{image}'"),
        "that digest is not on the node's docker_api image allowlist",
    )?;
    Ok(image.to_string())
}

/// Only `65534` or `65534:65534`, or unset. Every other uid is refused by
/// number, every name by name, because an image's `/etc/passwd` can map any
/// name to uid 0.
pub fn check_user(value: &Value) -> Result<(), Refusal> {
    let user = match value {
        Value::Null => return Ok(()),
        Value::String(s) if s.is_empty() => return Ok(()),
        Value::String(s) => s.as_str(),
        other => {
            return Err(Refusal {
                rule: "user-name",
                what: format!("user {other}"),
                why: "a user is a string".into(),
            })
        }
    };
    let (uid, gid) = match user.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (user, None),
    };
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    deny(
        "user-name",
        !numeric(uid) || gid.is_some_and(|g| !numeric(g)),
        || format!("user '{user}'"),
        "a user or group name can map to uid 0 in the image's /etc/passwd; children run as 65534",
    )?;
    let uid_n: u64 = uid.parse().unwrap_or(u64::MAX);
    deny(
        "uid-0",
        uid_n == 0 || gid.is_some_and(|g| g.parse::<u64>() == Ok(0)),
        || format!("user '{user}'"),
        "a child never runs as root",
    )?;
    deny(
        "uid-other",
        uid_n != u64::from(CHILD_UID)
            || gid.is_some_and(|g| g.parse::<u64>() != Ok(u64::from(CHILD_GID))),
        || format!("user '{user}'"),
        "every child runs as 65534:65534, an isolated uid that owns nothing on the host",
    )
}

fn check_labels(value: &Value) -> Result<(), Refusal> {
    if let Some(labels) = value.as_object() {
        for key in labels.keys() {
            deny(
                "reserved-label",
                key.starts_with(RESERVED_LABEL_PREFIX),
                || format!("label '{key}'"),
                "forge.* labels are stamped by the proxy alone",
            )?;
        }
    }
    Ok(())
}

/// Adds the run's stamp. Used for containers, volumes and networks.
pub fn stamp_labels(obj: &mut Map<String, Value>, scope: &RunScope) {
    let labels = obj
        .entry("Labels")
        .or_insert_with(|| Value::Object(Map::new()));
    if !labels.is_object() {
        *labels = Value::Object(Map::new());
    }
    let map = labels.as_object_mut().expect("labels is an object");
    map.insert(LABEL_OWNED.into(), "1".into());
    map.insert(LABEL_RUN.into(), scope.run_id.clone().into());
    map.insert(LABEL_PROJECT.into(), scope.project.clone().into());
    map.insert(LABEL_FLOWD.into(), scope.flowd_instance.clone().into());
}

fn owned_container_ref(mode: &str, scope: &RunScope) -> Option<bool> {
    mode.strip_prefix("container:")
        .map(|id| scope.containers.contains(id))
}

fn check_host_config(
    value: &Value,
    scope: &RunScope,
    binds: &mut Vec<BindRequest>,
) -> Result<Value, Refusal> {
    let empty = Map::new();
    let host = match value {
        Value::Null => &empty,
        Value::Object(o) => o,
        _ => {
            return Err(Refusal {
                rule: "body",
                what: "HostConfig".into(),
                why: "it is not an object".into(),
            })
        }
    };
    let mut out = Map::new();
    for (key, v) in host {
        let k = key.as_str();
        if HOST_PASS.contains(&k) {
            out.insert(key.clone(), v.clone());
            continue;
        }
        if let Some((rule, _, why)) = HOST_MUST_BE_EMPTY.iter().find(|(_, f, _)| *f == k) {
            deny(rule, !is_empty(v), || format!("HostConfig.{k}"), why)?;
            continue;
        }
        if let Some((rule, _)) = NAMESPACE_MODES.iter().find(|(_, f)| *f == k) {
            let mode = v.as_str().unwrap_or_default();
            deny(
                rule,
                mode == "host",
                || format!("HostConfig.{k}=host"),
                "a host namespace shares the host's processes, memory or identity",
            )?;
            deny(
                "foreign-container-ns",
                owned_container_ref(mode, scope) == Some(false),
                || format!("HostConfig.{k}={mode}"),
                "it joins a container this run did not create",
            )?;
            deny(
                "unknown-namespace-mode",
                !matches!(mode, "" | "private" | "shareable")
                    && owned_container_ref(mode, scope).is_none(),
                || format!("HostConfig.{k}={mode}"),
                "only private, shareable or a run-owned container:<id> is allowed",
            )?;
            out.insert(key.clone(), v.clone());
            continue;
        }
        match k {
            "NetworkMode" => {
                check_network_mode(v.as_str().unwrap_or_default(), scope)?;
                out.insert(key.clone(), v.clone());
            }
            "SecurityOpt" => {
                for opt in v.as_array().into_iter().flatten() {
                    let opt = opt.as_str().unwrap_or_default();
                    deny(
                        "security-opt",
                        !matches!(opt, "no-new-privileges" | "no-new-privileges:true"),
                        || format!("security option '{opt}'"),
                        "only no-new-privileges is allowed; every other option loosens a kernel filter",
                    )?;
                }
            }
            "RestartPolicy" => {
                let name = v.get("Name").and_then(Value::as_str).unwrap_or_default();
                deny(
                    "restart-policy",
                    !matches!(name, "" | "no"),
                    || format!("restart policy '{name}'"),
                    "a restarting child outlives teardown's view of it",
                )?;
            }
            "VolumesFrom" => {
                for from in v.as_array().into_iter().flatten() {
                    let from = from.as_str().unwrap_or_default();
                    let name = from.split(':').next().unwrap_or_default();
                    deny(
                        "volumes-from",
                        !scope.containers.contains(name),
                        || format!("VolumesFrom '{from}'"),
                        "it names a container this run did not create",
                    )?;
                }
                out.insert(key.clone(), v.clone());
            }
            "Binds" => {
                for b in v.as_array().into_iter().flatten() {
                    check_bind_string(b.as_str().unwrap_or_default(), scope, binds)?;
                }
                out.insert(key.clone(), v.clone());
            }
            "Mounts" => {
                for m in v.as_array().into_iter().flatten() {
                    check_mount(m, scope, binds)?;
                }
                out.insert(key.clone(), v.clone());
            }
            "Memory" | "MemorySwap" | "NanoCpus" | "PidsLimit" | "CpuQuota" | "CpuPeriod"
            | "CpuShares" => {}
            _ => unknown_field("HostConfig.", k, v)?,
        }
    }
    apply_limits(host, &mut out, scope)?;
    out.insert(
        "SecurityOpt".into(),
        Value::Array(vec!["no-new-privileges".into()]),
    );
    Ok(Value::Object(out))
}

fn check_network_mode(mode: &str, scope: &RunScope) -> Result<(), Refusal> {
    deny(
        "host-network",
        mode == "host",
        || "HostConfig.NetworkMode=host".into(),
        "the host network reaches every host-local service",
    )?;
    deny(
        "foreign-container-ns",
        owned_container_ref(mode, scope) == Some(false),
        || format!("HostConfig.NetworkMode={mode}"),
        "it joins a container this run did not create",
    )?;
    deny(
        "foreign-network",
        !matches!(mode, "" | "none" | "default" | "bridge")
            && owned_container_ref(mode, scope).is_none()
            && !scope.networks.contains(mode),
        || format!("network '{mode}'"),
        "it is not a network this run owns",
    )
}

fn check_networking_config(value: &Value, scope: &RunScope) -> Result<(), Refusal> {
    let Some(obj) = value.as_object() else {
        return Ok(());
    };
    for (key, v) in obj {
        if key != "EndpointsConfig" {
            unknown_field("NetworkingConfig.", key, v)?;
            continue;
        }
        for (net, endpoint) in v.as_object().into_iter().flatten() {
            check_network_mode(net, scope)?;
            for (field, fv) in endpoint.as_object().into_iter().flatten() {
                if field != "Aliases" {
                    unknown_field("EndpointsConfig.", field, fv)?;
                }
            }
        }
    }
    Ok(())
}

/// Limits: absent or zero is forced to the job's share; above it is refused.
fn apply_limits(
    host: &Map<String, Value>,
    out: &mut Map<String, Value>,
    scope: &RunScope,
) -> Result<(), Refusal> {
    let l = &scope.limits;
    let get = |k: &str| host.get(k).and_then(Value::as_i64).unwrap_or(0);
    for (rule, key, cap) in [
        ("memory-over-cap", "Memory", l.memory),
        ("cpu-over-cap", "NanoCpus", l.nano_cpus),
        ("pids-over-cap", "PidsLimit", l.pids),
    ] {
        let asked = get(key);
        deny(
            rule,
            asked > cap || (key == "PidsLimit" && asked < 0),
            || format!("HostConfig.{key}={asked}"),
            "a child never exceeds the job's own share",
        )?;
        out.insert(key.into(), Value::from(if asked > 0 { asked } else { cap }));
    }
    let swap = get("MemorySwap");
    deny(
        "memory-over-cap",
        swap < 0 || swap > l.memory,
        || format!("HostConfig.MemorySwap={swap}"),
        "a child never exceeds the job's own share",
    )?;
    let memory = out["Memory"].as_i64().unwrap_or(l.memory);
    out.insert("MemorySwap".into(), Value::from(memory));
    for key in ["CpuQuota", "CpuPeriod", "CpuShares"] {
        deny(
            "cpu-over-cap",
            get(key) != 0,
            || format!("HostConfig.{key}"),
            "CPU is capped with NanoCpus only",
        )?;
    }
    Ok(())
}

/// `src:dst[:opts]`. A source without a leading `/` is a named volume.
fn check_bind_string(
    spec: &str,
    scope: &RunScope,
    binds: &mut Vec<BindRequest>,
) -> Result<(), Refusal> {
    let mut parts = spec.splitn(3, ':');
    let src = parts.next().unwrap_or_default();
    let dst = parts.next().unwrap_or_default();
    let opts = parts.next().unwrap_or_default();
    let mut read_only = false;
    for opt in opts.split(',').filter(|o| !o.is_empty()) {
        match opt {
            "ro" => read_only = true,
            "rw" | "nocopy" | "private" | "rprivate" => {}
            _ => deny(
                "bind-option",
                true,
                || format!("bind option '{opt}' on '{spec}'"),
                "relabelling and shared propagation reach back into the host",
            )?,
        }
    }
    if !src.starts_with('/') {
        return deny(
            "foreign-volume",
            !scope.volumes.contains(src),
            || format!("volume '{src}'"),
            "it is not a volume this run created",
        );
    }
    check_bind_source(Path::new(src), scope)?;
    binds.push(BindRequest {
        source: PathBuf::from(src),
        target: dst.to_string(),
        read_only,
    });
    Ok(())
}

fn check_mount(m: &Value, scope: &RunScope, binds: &mut Vec<BindRequest>) -> Result<(), Refusal> {
    let kind = m.get("Type").and_then(Value::as_str).unwrap_or_default();
    let source = m.get("Source").and_then(Value::as_str).unwrap_or_default();
    let target = m.get("Target").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "bind" => {
            let propagation = m
                .pointer("/BindOptions/Propagation")
                .and_then(Value::as_str)
                .unwrap_or_default();
            deny(
                "bind-option",
                !matches!(propagation, "" | "private" | "rprivate"),
                || format!("bind propagation '{propagation}'"),
                "shared propagation reaches back into the host",
            )?;
            check_bind_source(Path::new(source), scope)?;
            binds.push(BindRequest {
                source: PathBuf::from(source),
                target: target.to_string(),
                read_only: m.get("ReadOnly").and_then(Value::as_bool).unwrap_or(false),
            });
            Ok(())
        }
        "volume" => {
            deny(
                "foreign-volume",
                !source.is_empty() && !scope.volumes.contains(source),
                || format!("volume '{source}'"),
                "it is not a volume this run created",
            )?;
            deny(
                "volume-driver",
                m.pointer("/VolumeOptions/DriverConfig")
                    .is_some_and(|d| !is_empty(d)),
                || format!("driver options on volume mount '{target}'"),
                "the local driver's bind options are a host bind by another name",
            )
        }
        "tmpfs" => Ok(()),
        other => deny(
            "mount-type",
            true,
            || format!("mount type '{other}'"),
            "only bind, volume and tmpfs mounts are allowed",
        ),
    }
}

/// The textual half of the bind check: absolute, no `..`, no `docker.sock`,
/// under the job's `TMPDIR`. The leaf-per-bind move does the rest.
pub fn check_bind_source(src: &Path, scope: &RunScope) -> Result<(), Refusal> {
    let text = src.to_string_lossy();
    deny(
        "docker-sock-bind",
        text.contains("docker.sock"),
        || format!("bind of '{text}'"),
        "the docker socket is root on the host",
    )?;
    let clean = src.is_absolute()
        && src
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    deny(
        "foreign-bind",
        !clean || !src.starts_with(&scope.bind_root) || src == scope.bind_root,
        || format!("bind of '{text}'"),
        "a bind source must be a directory under the job's TMPDIR",
    )
}

/// `POST /volumes/create`.
pub fn check_volume_create(body: &Value, scope: &RunScope) -> Result<Value, Refusal> {
    let mut out = Map::new();
    for (key, v) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "Name" => {
                out.insert(key.clone(), v.clone());
            }
            "Driver" => {
                let d = v.as_str().unwrap_or_default();
                deny(
                    "volume-driver",
                    !matches!(d, "" | "local"),
                    || format!("volume driver '{d}'"),
                    "only the local driver is allowed",
                )?;
            }
            "DriverOpts" => deny(
                "volume-driver",
                !is_empty(v),
                || "volume DriverOpts".into(),
                "the local driver's bind options are a host bind by another name",
            )?,
            "Labels" => {
                check_labels(v)?;
                out.insert(key.clone(), v.clone());
            }
            k => unknown_field("volume.", k, v)?,
        }
    }
    stamp_labels(&mut out, scope);
    Ok(Value::Object(out))
}

/// The bridge driver option that keeps an internal network's gateway off
/// the host (docker 28 and later).
pub const ISOLATED_GATEWAY_OPTION: &str = "com.docker.network.bridge.gateway_mode_ipv4";

/// `POST /networks/create`. `internal` is forced unless the run holds a
/// `network` grant.
pub fn check_network_create(
    body: &Value,
    scope: &RunScope,
    egress_granted: bool,
) -> Result<Value, Refusal> {
    let mut out = Map::new();
    for (key, v) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "EnableIPv6" => deny(
                "network-option",
                !is_empty(v),
                || "network EnableIPv6".into(),
                "an IPv6 gateway is one more address on the host",
            )?,
            "Name" | "CheckDuplicate" | "EnableIPv4" => {
                out.insert(key.clone(), v.clone());
            }
            "Internal" => {}
            "Driver" => {
                let d = v.as_str().unwrap_or_default();
                deny(
                    "network-driver",
                    !matches!(d, "" | "bridge"),
                    || format!("network driver '{d}'"),
                    "only a bridge network is allowed",
                )?;
            }
            "Scope" => {
                let s = v.as_str().unwrap_or_default();
                deny(
                    "network-option",
                    !matches!(s, "" | "local"),
                    || format!("network scope '{s}'"),
                    "only local networks are allowed",
                )?;
            }
            "Labels" => {
                check_labels(v)?;
                out.insert(key.clone(), v.clone());
            }
            "Options" | "IPAM" | "ConfigFrom" | "ConfigOnly" | "Ingress" | "Attachable" => deny(
                "network-option",
                !is_empty(v) && !(key == "IPAM" && ipam_is_default(v)),
                || format!("network {key}"),
                "network options and custom addressing are not allowed",
            )?,
            k => unknown_field("network.", k, v)?,
        }
    }
    let internal = !egress_granted || body.get("Internal").and_then(Value::as_bool) == Some(true);
    deny(
        "egress-not-allowed",
        !internal && !scope.egress_projects.contains(&scope.project),
        || format!("a non-internal network for project '{}'", scope.project),
        "its children could reach host ports through the gateway; only projects listed in the \
         node's docker_api.egress_projects may create one",
    )?;
    out.insert("Internal".into(), Value::Bool(internal));
    out.insert("Driver".into(), "bridge".into());
    out.insert("EnableIPv6".into(), Value::Bool(false));
    if internal {
        // `--internal` alone still gives the bridge a gateway address on the
        // host, and a child reaches every host service listening on it
        // (measured on docker 29.1.3). Isolated gateway mode puts no address
        // on the host side at all.
        out.insert(
            "Options".into(),
            serde_json::json!({ ISOLATED_GATEWAY_OPTION: "isolated" }),
        );
    }
    stamp_labels(&mut out, scope);
    Ok(Value::Object(out))
}

fn ipam_is_default(v: &Value) -> bool {
    let driver = v.get("Driver").and_then(Value::as_str).unwrap_or_default();
    matches!(driver, "" | "default")
        && v.get("Config").is_none_or(is_empty)
        && v.get("Options").is_none_or(is_empty)
}
