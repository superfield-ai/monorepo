//! Compose on-ramp and off-ramp: `melt deploy import-compose` and `melt deploy export-compose`.
//!
//! Plan: melt-deploy-compose-ramp. Contract: `melt/docs/design/deploy.md`, "Compose ramp, as implemented".
//!
//! Intent: a user moves a supported workload into Melt from Compose, or out of Melt to Compose, and sees every
//! semantic loss before anything runnable exists.
//! Approach: both directions map a closed set of fields. Every other field is refused by name with a reason.
//! Nothing is dropped silently. An import is published only when it has no refusal and the result passes the
//! normal admission (`Spec::parse`). An export is published only when re-importing it gives back the same
//! workloads, so a field lost on the way out is caught before the file exists.
//! Status: implemented. Evidence is this file's unit tests and `crates/melt-cli/tests/compose.rs`. No Docker
//! engine ran (`melt-runtime/tests/compose_ramp.rs` uses the in-memory engine and is advisory).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use melt_runtime::{ImageRef, Network, Probe};
use serde_json::{json, Map, Value};

use crate::deploy::{looks_secret, scalar_text, valid_file_name, HealthSpec, Spec, Workload};

// ---------------------------------------------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// The field maps and keeps its meaning.
    Mapped,
    /// The field maps and something a person must know changes or stays open.
    Note,
    /// The field has no equivalent. No runnable result is published.
    Refused,
}

impl Level {
    fn word(self) -> &'static str {
        match self {
            Level::Mapped => "mapped",
            Level::Note => "note",
            Level::Refused => "refused",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub level: Level,
    pub text: String,
}

/// The mapping report. It is sorted by path, so the same input gives the same text on any run.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub entries: Vec<Entry>,
}

impl Report {
    fn add(&mut self, level: Level, path: &str, text: &str) {
        self.entries.push(Entry {
            path: path.to_string(),
            level,
            text: text.to_string(),
        });
    }
    fn mapped(&mut self, path: &str, text: &str) {
        self.add(Level::Mapped, path, text);
    }
    fn note(&mut self, path: &str, text: &str) {
        self.add(Level::Note, path, text);
    }
    fn refuse(&mut self, path: &str, text: &str) {
        self.add(Level::Refused, path, text);
    }
    pub fn refusals(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| e.level == Level::Refused)
            .collect()
    }
    pub fn is_refused(&self) -> bool {
        self.entries.iter().any(|e| e.level == Level::Refused)
    }

    pub fn render(&self, title: &str) -> String {
        let mut e = self.entries.clone();
        e.sort_by(|a, b| (&a.path, a.level, &a.text).cmp(&(&b.path, b.level, &b.text)));
        e.dedup();
        let mut out = format!("{title}\n");
        for x in &e {
            out.push_str(&format!("{:<7} {}: {}\n", x.level.word(), x.path, x.text));
        }
        let refused = e.iter().filter(|x| x.level == Level::Refused).count();
        if refused == 0 {
            out.push_str("result: mapped, no refusals\n");
        } else {
            out.push_str(&format!(
                "result: refused, {refused} unsupported. Nothing runnable was published\n"
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------------------------

/// Compose interpolates `$VAR` and `${VAR}` and reads `$$` as one `$`. An interpolated value depends on the host
/// environment at load time, so it is refused. `$$` is the only form kept.
fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '$' {
            if it.peek() == Some(&'$') {
                it.next();
                out.push('$');
            } else {
                return Err(format!(
                    "{s:?} interpolates a variable. The value would depend on the host environment, so write the value itself"
                ));
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn escape(s: &str) -> String {
    s.replace('$', "$$")
}

/// Lexical normalisation: no symlink is read.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn text_list(what: &str, v: &Value) -> Result<Vec<String>, String> {
    let a = v.as_array().ok_or_else(|| {
        format!("{what} is not a list. The string form is split by a shell, so write the list form")
    })?;
    if a.is_empty() {
        return Err(format!(
            "{what} is an empty list. Compose treats it as unset, Melt as an empty command"
        ));
    }
    a.iter()
        .map(|x| {
            let t = scalar_text(x).ok_or_else(|| format!("{what} must hold only text"))?;
            unescape(&t)
        })
        .collect()
}

fn memory_mb(v: &Value) -> Result<u64, String> {
    let bytes: u64 = match v {
        Value::Number(n) => n.as_u64().ok_or("not a whole number of bytes")?,
        Value::String(s) => {
            let s = s.to_ascii_lowercase();
            let units: [(&str, u32); 7] = [
                ("gb", 30),
                ("mb", 20),
                ("kb", 10),
                ("g", 30),
                ("m", 20),
                ("k", 10),
                ("b", 0),
            ];
            let (digits, shift) = units
                .iter()
                .find_map(|(u, sh)| s.strip_suffix(u).map(|d| (d, *sh)))
                .unwrap_or((s.as_str(), 0));
            let n: u64 = digits
                .parse()
                .map_err(|_| format!("{s:?} is not a whole number with a unit"))?;
            n.checked_mul(1u64 << shift).ok_or("too large")?
        }
        _ => return Err("must be a number or text".into()),
    };
    if bytes == 0 || !bytes.is_multiple_of(1 << 20) {
        return Err(format!(
            "{bytes} bytes is not a whole, non-zero number of MiB, the unit Melt records"
        ));
    }
    Ok(bytes >> 20)
}

fn cpu_millis(v: &Value) -> Result<u64, String> {
    let x: f64 = match v {
        Value::Number(n) => n.as_f64().ok_or("not a number")?,
        Value::String(s) => s.parse().map_err(|_| format!("{s:?} is not a number"))?,
        _ => return Err("must be a number".into()),
    };
    let m = (x * 1000.0).round();
    if m < 1.0 || (x * 1000.0 - m).abs() > 1e-6 {
        return Err(format!(
            "{x} is not a whole number of thousandths of a CPU, the unit Melt records"
        ));
    }
    Ok(m as u64)
}

/// `10s`, `1m`, `1m30s`, `2h`. Whole seconds only, the unit Melt records.
fn grace_secs(v: &Value) -> Result<u64, String> {
    let s = v.as_str().ok_or("must be text such as 10s")?;
    let (mut total, mut digits) = (0u64, String::new());
    if s.is_empty() {
        return Err("is empty".into());
    }
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let n: u64 = digits
            .parse()
            .map_err(|_| format!("{s:?} is not a duration"))?;
        digits.clear();
        total += n * match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => {
                return Err(format!(
                    "{s:?} uses a unit Melt does not record (whole s, m, h only)"
                ))
            }
        };
    }
    if !digits.is_empty() {
        return Err(format!("{s:?} has no unit"));
    }
    Ok(total)
}

// ---------------------------------------------------------------------------------------------------------------
// Import: Compose to a Melt spec
// ---------------------------------------------------------------------------------------------------------------

/// Why a field has no Melt equivalent. A field with no entry here gets the general reason.
fn refusal_reason(key: &str) -> &'static str {
    match key {
        "build" => "builds an image from source. Melt deploys only digest-pinned images, so build and pin the digest first",
        "privileged" | "cap_add" | "cap_drop" | "security_opt" | "sysctls" | "ulimits" | "group_add"
        | "cgroup_parent" | "cgroup" | "oom_kill_disable" | "oom_score_adj" => {
            "a privilege or kernel setting. Melt grants none and reads none, and a silent drop would change what the service may do"
        }
        "devices" | "device_cgroup_rules" | "gpus" => "device access. Melt grants no device",
        "pid" | "ipc" | "uts" | "userns_mode" | "isolation" => {
            "shares or changes a host namespace. Melt never shares one with a service"
        }
        "post_start" | "pre_stop" | "develop" => "a lifecycle hook. Melt runs none",
        "healthcheck" => "runs a command inside the container. Melt probes http, tcp or pg from outside, so state the probe in x-melt-health",
        "env_file" => "reads host files when Compose loads. List each variable in environment",
        "ports" | "expose" => "publishes or documents ports. Melt has no port publishing. Local ports a service may use go in x-melt-ports",
        "networks" | "links" | "extra_hosts" | "dns" | "dns_search" | "dns_opt" | "hostname" | "domainname"
        | "mac_address" => "networking Melt does not model. State network_mode as host or none",
        "configs" => "a Compose config. Melt mounts only secrets, as files",
        "tmpfs" => "a tmpfs mount. Melt has retained volumes and read-only roots, no tmpfs",
        "volumes_from" => "shares another service's mounts. A retained volume has one writer",
        "restart" => "a restart policy. Melt repairs a service by running its release again",
        "deploy" => "swarm and resource settings. Use mem_limit, pids_limit and cpus",
        "profiles" | "extends" | "scale" | "annotations" | "labels" | "container_name" | "logging"
        | "working_dir" | "init" | "platform" | "pull_policy" | "shm_size" | "stdin_open" | "tty"
        | "runtime" | "mem_reservation" | "memswap_limit" | "cpu_shares" | "cpuset" | "stop_signal"
        | "attach" | "pull_refresh_after" => "no Melt equivalent, and dropping it would change behaviour",
        _ => "no Melt equivalent",
    }
}

const SERVICE_KEYS: &[&str] = &[
    "image",
    "command",
    "entrypoint",
    "environment",
    "user",
    "network_mode",
    "read_only",
    "stop_grace_period",
    "mem_limit",
    "pids_limit",
    "cpus",
    "volumes",
    "secrets",
    "depends_on",
    "x-melt-health",
    "x-melt-ports",
];

/// What a call of `import` needs besides the Compose text.
#[derive(Clone, Debug, Default)]
pub struct ImportOpts {
    pub release: Option<String>,
    pub root: Option<PathBuf>,
    pub cgroup: Option<PathBuf>,
    /// The directory of the Compose file, for relative secret files.
    pub base_dir: PathBuf,
}

pub struct Imported {
    pub report: Report,
    /// The spec text, only when the report has no refusal and the spec passed `Spec::parse`.
    pub spec_text: Option<String>,
    pub spec: Option<Spec>,
}

pub fn import(text: &str, o: &ImportOpts) -> Imported {
    let mut rep = Report::default();
    let spec_value = import_value(text, o, &mut rep);
    let mut out = Imported {
        report: rep,
        spec_text: None,
        spec: None,
    };
    let Some(v) = spec_value else { return out };
    if out.report.is_refused() {
        return out;
    }
    // Normal admission. The conversion has no shortcut around it.
    let yaml = match serde_saphyr::to_string(&v) {
        Ok(y) => y,
        Err(e) => {
            out.report
                .refuse("admission", &format!("cannot write the spec: {e}"));
            return out;
        }
    };
    match Spec::parse(&yaml) {
        Ok(spec) => {
            out.report.mapped(
                "admission",
                "the result passes Spec::parse, the same check `melt deploy` runs",
            );
            out.spec_text = Some(yaml);
            out.spec = Some(spec);
        }
        Err(e) => out.report.refuse("admission", &e),
    }
    out
}

fn import_value(text: &str, o: &ImportOpts, rep: &mut Report) -> Option<Value> {
    let doc: Value = match serde_saphyr::from_str(text) {
        Ok(d) => d,
        Err(e) => {
            rep.refuse("compose", &format!("not valid YAML: {e}"));
            return None;
        }
    };
    let top = match doc.as_object() {
        Some(t) => t,
        None => {
            rep.refuse("compose", "the file must be a mapping");
            return None;
        }
    };
    let mut x_runtime: Option<(String, String)> = None;
    let mut compose_name: Option<String> = None;
    for (k, v) in top {
        match k.as_str() {
            "services" | "volumes" | "secrets" => {}
            "name" => match v.as_str() {
                Some(n) => compose_name = Some(n.to_string()),
                None => rep.refuse("name", "must be text"),
            },
            "version" => rep.note("version", "obsolete in Compose and ignored. It carries no meaning to lose"),
            "x-melt-runtime" => match v.as_object() {
                Some(m)
                    if m.len() == 2
                        && m.get("root").is_some_and(Value::is_string)
                        && m.get("cgroup").is_some_and(Value::is_string) =>
                {
                    x_runtime = Some((
                        m["root"].as_str().unwrap().into(),
                        m["cgroup"].as_str().unwrap().into(),
                    ));
                }
                _ => rep.refuse("x-melt-runtime", "must be a mapping of exactly root and cgroup"),
            },
            "networks" => rep.refuse("networks", "top-level networks. Melt has no Compose network model. State network_mode per service"),
            "configs" => rep.refuse("configs", refusal_reason("configs")),
            other => rep.refuse(other, "a top-level field Melt does not map. No extension is dropped silently"),
        }
    }
    let release = o.release.clone().or(compose_name);
    if release.is_none() {
        rep.refuse("release", "give --release, or set name in the Compose file");
    }
    let (root, cgroup) = match (&o.root, &o.cgroup, &x_runtime) {
        (Some(r), Some(c), _) => (Some(r.display().to_string()), Some(c.display().to_string())),
        (r, c, Some((xr, xc))) => (
            r.as_ref()
                .map(|p| p.display().to_string())
                .or(Some(xr.clone())),
            c.as_ref()
                .map(|p| p.display().to_string())
                .or(Some(xc.clone())),
        ),
        _ => (None, None),
    };
    if root.is_none() || cgroup.is_none() {
        rep.refuse(
            "runtime",
            "give --root and --cgroup, or an x-melt-runtime section. Melt needs a host root and a cgroup",
        );
    }

    // Top-level volumes and secrets.
    let mut declared_volumes = BTreeSet::new();
    if let Some(v) = top.get("volumes") {
        match v.as_object() {
            Some(m) => {
                for (name, body) in m {
                    let empty = body.is_null() || body.as_object().is_some_and(|b| b.is_empty());
                    if !empty {
                        rep.refuse(
                            &format!("volumes.{name}"),
                            "a volume driver, external volume, name or label. Melt volumes are plain host directories",
                        );
                    } else if !valid_file_name(name) {
                        rep.refuse(&format!("volumes.{name}"), "not a plain file name");
                    } else {
                        declared_volumes.insert(name.clone());
                    }
                }
            }
            None => rep.refuse("volumes", "must be a mapping"),
        }
    }
    let mut declared_secrets: BTreeMap<String, String> = BTreeMap::new();
    if let Some(v) = top.get("secrets") {
        match v.as_object() {
            Some(m) => {
                for (name, body) in m {
                    let p = format!("secrets.{name}");
                    let Some(b) = body.as_object() else {
                        rep.refuse(&p, "must be a mapping with a file");
                        continue;
                    };
                    let mut ok = true;
                    for k in b.keys().filter(|k| *k != "file") {
                        rep.refuse(
                            &format!("{p}.{k}"),
                            "a secret mode other than a host file (environment, external, content, name, labels). Melt mounts only files, and never puts a secret in an environment variable",
                        );
                        ok = false;
                    }
                    match b.get("file").and_then(Value::as_str) {
                        Some(f) if ok => match unescape(f) {
                            Ok(f) => {
                                let path = normalize(&o.base_dir.join(&f));
                                declared_secrets.insert(name.clone(), path.display().to_string());
                            }
                            Err(e) => rep.refuse(&format!("{p}.file"), &e),
                        },
                        None if ok => rep.refuse(&p, "has no file"),
                        _ => {}
                    }
                }
            }
            None => rep.refuse("secrets", "must be a mapping"),
        }
    }

    let services = match top.get("services").and_then(Value::as_object) {
        Some(s) if !s.is_empty() => s,
        _ => {
            rep.refuse("services", "at least one service is required");
            return None;
        }
    };
    let sorted: BTreeMap<&String, &Value> = services.iter().collect();
    let mut volume_users: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut secrets_used: BTreeSet<String> = BTreeSet::new();
    let mut entries = Vec::new();
    for (name, v) in sorted {
        if let Some(e) = import_service(
            name,
            v,
            &declared_volumes,
            &declared_secrets,
            &mut volume_users,
            &mut secrets_used,
            rep,
        ) {
            entries.push(Value::Object(e));
        }
    }
    for (vol, users) in &volume_users {
        if users.len() > 1 {
            rep.refuse(
                &format!("volumes.{vol}"),
                &format!(
                    "used by {}. A retained volume has one writer, and Melt volumes belong to one service",
                    users.join(", ")
                ),
            );
        }
    }
    for v in declared_volumes
        .iter()
        .filter(|v| !volume_users.contains_key(*v))
    {
        rep.note(
            &format!("volumes.{v}"),
            "declared and used by no service. Nothing is created for it",
        );
    }
    for s in declared_secrets
        .keys()
        .filter(|s| !secrets_used.contains(*s))
    {
        rep.note(
            &format!("secrets.{s}"),
            "declared and used by no service. Nothing is mounted for it",
        );
    }
    rep.note(
        "volumes",
        "only the declaration moves. The data in a Docker volume is not copied into <root>/volumes",
    );

    let mut spec = Map::new();
    spec.insert("release".into(), json!(release?));
    spec.insert("runtime".into(), json!({"root": root?, "cgroup": cgroup?}));
    spec.insert("services".into(), Value::Array(entries));
    Some(Value::Object(spec))
}

#[allow(clippy::too_many_arguments)]
fn import_service(
    name: &str,
    v: &Value,
    declared_volumes: &BTreeSet<String>,
    declared_secrets: &BTreeMap<String, String>,
    volume_users: &mut BTreeMap<String, Vec<String>>,
    secrets_used: &mut BTreeSet<String>,
    rep: &mut Report,
) -> Option<Map<String, Value>> {
    let p = |f: &str| format!("services.{name}.{f}");
    let Some(obj) = v.as_object() else {
        rep.refuse(&format!("services.{name}"), "must be a mapping");
        return None;
    };
    let mut out = Map::new();
    out.insert("name".into(), json!(name));

    for k in obj.keys() {
        if !SERVICE_KEYS.contains(&k.as_str()) {
            let reason = if k.starts_with("x-") {
                "an extension Melt does not read. No extension is dropped silently"
            } else {
                refusal_reason(k)
            };
            rep.refuse(&p(k), reason);
        }
    }

    match obj.get("image").and_then(Value::as_str) {
        None if obj.contains_key("build") => {}
        None => rep.refuse(&p("image"), "an image is required"),
        Some(i) => match unescape(i) {
            Err(e) => rep.refuse(&p("image"), &e),
            Ok(i) => match ImageRef::parse(&i) {
                Ok(_) => {
                    out.insert("image".into(), json!(i));
                    rep.mapped(&p("image"), "digest pinned");
                }
                Err(e) => rep.refuse(
                    &p("image"),
                    &format!("{e}. A tag can move, so pin the digest as name@sha256:<64 hex>"),
                ),
            },
        },
    }

    for (key, to) in [("command", "args"), ("entrypoint", "entrypoint")] {
        if let Some(c) = obj.get(key) {
            match text_list(&p(key), c) {
                Ok(l) => {
                    out.insert(to.into(), json!(l));
                    rep.mapped(&p(key), &format!("-> {to}"));
                }
                Err(e) => rep.refuse(&p(key), &e),
            }
        }
    }

    if let Some(e) = obj.get("environment") {
        let mut env = Map::new();
        let mut pairs: Vec<(String, Option<String>)> = Vec::new();
        match e {
            Value::Object(m) => {
                for (k, v) in m {
                    pairs.push((k.clone(), if v.is_null() { None } else { scalar_text(v) }));
                    if !v.is_null() && scalar_text(v).is_none() {
                        rep.refuse(&p(&format!("environment.{k}")), "the value must be text");
                    }
                }
            }
            Value::Array(a) => {
                for item in a {
                    match item.as_str() {
                        Some(s) => match s.split_once('=') {
                            Some((k, v)) => pairs.push((k.to_string(), Some(v.to_string()))),
                            None => pairs.push((s.to_string(), None)),
                        },
                        None => {
                            rep.refuse(&p("environment"), "list entries must be KEY=value text")
                        }
                    }
                }
            }
            _ => rep.refuse(&p("environment"), "must be a mapping or a list"),
        }
        for (k, val) in pairs {
            let ep = p(&format!("environment.{k}"));
            if k.is_empty() || k.contains('=') {
                rep.refuse(&ep, "not a valid variable name");
            } else if looks_secret(&k) {
                rep.refuse(
                    &ep,
                    "looks like a secret. Melt never carries a secret in an environment variable. Use a secrets file and a _FILE variable",
                );
            } else {
                match val {
                    None => rep.refuse(&ep, "takes its value from the host environment when Compose loads. Write the value"),
                    Some(val) => match unescape(&val) {
                        Ok(val) => {
                            env.insert(k, json!(val));
                        }
                        Err(e) => rep.refuse(&ep, &e),
                    },
                }
            }
        }
        if !env.is_empty() {
            rep.mapped(
                &p("environment"),
                &format!("{} variable(s) -> env", env.len()),
            );
            let sorted: BTreeMap<String, Value> = env.into_iter().collect();
            out.insert("env".into(), json!(sorted));
        }
    }

    if let Some(u) = obj.get("user") {
        match scalar_text(u) {
            Some(u) => {
                out.insert("user".into(), json!(u));
                rep.mapped(&p("user"), "-> user");
            }
            None => rep.refuse(&p("user"), "must be text or a number"),
        }
    }

    match obj.get("network_mode").and_then(Value::as_str) {
        Some("host") => {
            out.insert("network".into(), json!("host"));
            rep.note(
                &p("network_mode"),
                "host -> network: host. The service shares the host's network namespace. Melt makes no network confinement claim for it",
            );
        }
        Some("none") => {
            out.insert("network".into(), json!("private"));
            rep.mapped(&p("network_mode"), "none -> network: private (loopback only)");
        }
        Some(other) => rep.refuse(
            &p("network_mode"),
            &format!("{other:?} is not host or none. Melt's bridge network is not selectable from a spec yet"),
        ),
        None if obj.contains_key("network_mode") => rep.refuse(&p("network_mode"), "must be text"),
        None => rep.refuse(
            &p("network_mode"),
            "not stated. Compose would attach the service to its default network, where services reach each other by name. State host or none",
        ),
    }

    match obj.get("read_only") {
        Some(Value::Bool(b)) => {
            out.insert("read_only_root".into(), json!(b));
            rep.mapped(&p("read_only"), "-> read_only_root");
        }
        Some(_) => rep.refuse(&p("read_only"), "must be true or false"),
        None => {
            out.insert("read_only_root".into(), json!(false));
            rep.note(
                &p("read_only"),
                "absent means a writable root in Compose. Melt's own default is read-only, so false is written to keep the Compose meaning",
            );
        }
    }

    match obj.get("stop_grace_period") {
        Some(g) => match grace_secs(g) {
            Ok(s) => {
                out.insert("stop_grace_secs".into(), json!(s));
                rep.mapped(&p("stop_grace_period"), "-> stop_grace_secs");
            }
            Err(e) => rep.refuse(&p("stop_grace_period"), &e),
        },
        None => {
            out.insert("stop_grace_secs".into(), json!(10));
            rep.mapped(
                &p("stop_grace_period"),
                "absent. Compose and Melt both default to 10 seconds",
            );
        }
    }

    let mut limits = Map::new();
    if let Some(m) = obj.get("mem_limit") {
        match memory_mb(m) {
            Ok(n) => {
                limits.insert("memory_mb".into(), json!(n));
                rep.mapped(&p("mem_limit"), "-> limits.memory_mb");
            }
            Err(e) => rep.refuse(&p("mem_limit"), &e),
        }
    }
    if let Some(n) = obj.get("pids_limit") {
        match n.as_u64().filter(|n| *n > 0) {
            Some(n) => {
                limits.insert("pids".into(), json!(n));
                rep.mapped(&p("pids_limit"), "-> limits.pids");
            }
            None => rep.refuse(
                &p("pids_limit"),
                "must be a positive whole number. Unlimited has no Melt value",
            ),
        }
    }
    if let Some(c) = obj.get("cpus") {
        match cpu_millis(c) {
            Ok(n) => {
                limits.insert("cpu_millis".into(), json!(n));
                rep.mapped(&p("cpus"), "-> limits.cpu_millis");
            }
            Err(e) => rep.refuse(&p("cpus"), &e),
        }
    }
    if !limits.is_empty() {
        out.insert("limits".into(), Value::Object(limits));
    }

    if let Some(vs) = obj.get("volumes") {
        let mut map = Map::new();
        match vs.as_array() {
            None => rep.refuse(&p("volumes"), "must be a list"),
            Some(list) => {
                for item in list {
                    match volume_entry(item) {
                        Err(e) => rep.refuse(&p("volumes"), &e),
                        Ok((src, target)) => {
                            let vp = p(&format!("volumes.{src}"));
                            if !declared_volumes.contains(&src) {
                                rep.refuse(
                                    &vp,
                                    "not declared in the top-level volumes, or not a plain name",
                                );
                            } else if map.contains_key(&src) {
                                rep.refuse(&vp, "mounted twice");
                            } else {
                                volume_users
                                    .entry(src.clone())
                                    .or_default()
                                    .push(name.to_string());
                                map.insert(src, json!(target));
                                rep.mapped(&vp, "retained single-writer volume");
                            }
                        }
                    }
                }
            }
        }
        if !map.is_empty() {
            out.insert("volumes".into(), Value::Object(map));
        }
    }

    if let Some(ss) = obj.get("secrets") {
        let mut map = Map::new();
        match ss.as_array() {
            None => rep.refuse(&p("secrets"), "must be a list"),
            Some(list) => {
                for item in list {
                    let (source, target) = match item {
                        Value::String(s) => (s.clone(), s.clone()),
                        Value::Object(m) => {
                            for k in m
                                .keys()
                                .filter(|k| !["source", "target"].contains(&k.as_str()))
                            {
                                rep.refuse(
                                    &p(&format!("secrets.{k}")),
                                    "a secret mode (uid, gid, mode). Melt mounts every secret read-only, mode 0400, owned by the service's user",
                                );
                            }
                            let Some(src) = m.get("source").and_then(Value::as_str) else {
                                rep.refuse(&p("secrets"), "an entry needs a source");
                                continue;
                            };
                            let t = match m.get("target") {
                                None => src.to_string(),
                                Some(t) => match t.as_str() {
                                    Some(t) => {
                                        t.strip_prefix("/run/secrets/").unwrap_or(t).to_string()
                                    }
                                    None => {
                                        rep.refuse(&p("secrets"), "target must be text");
                                        continue;
                                    }
                                },
                            };
                            (src.to_string(), t)
                        }
                        _ => {
                            rep.refuse(&p("secrets"), "an entry must be a name or a mapping");
                            continue;
                        }
                    };
                    let sp = p(&format!("secrets.{source}"));
                    match declared_secrets.get(&source) {
                        None => {
                            rep.refuse(&sp, "not declared as a host file in the top-level secrets")
                        }
                        Some(path) => {
                            if !valid_file_name(&target) {
                                rep.refuse(
                                    &sp,
                                    "the target is not a plain file name under /run/secrets",
                                );
                            } else {
                                secrets_used.insert(source.clone());
                                map.insert(target, json!(path));
                                rep.mapped(&sp, "host file -> /run/secrets, read-only");
                            }
                        }
                    }
                }
            }
        }
        if !map.is_empty() {
            out.insert("secrets".into(), Value::Object(map));
        }
    }

    if let Some(d) = obj.get("depends_on") {
        let mut after = Vec::new();
        match d.as_object() {
            None => rep.refuse(
                &p("depends_on"),
                "the list form means service_started. Melt's after means healthy. Use the mapping form with condition: service_healthy",
            ),
            Some(m) => {
                for (dep, body) in m {
                    let cond_ok = body.as_object().is_some_and(|b| {
                        b.len() == 1 && b.get("condition").and_then(Value::as_str) == Some("service_healthy")
                    });
                    if cond_ok {
                        after.push(dep.clone());
                        rep.mapped(&p(&format!("depends_on.{dep}")), "service_healthy -> after");
                    } else {
                        rep.refuse(
                            &p(&format!("depends_on.{dep}")),
                            "only condition: service_healthy maps. started, completed and the other keys have no Melt meaning",
                        );
                    }
                }
            }
        }
        if !after.is_empty() {
            out.insert("after".into(), json!(after));
        }
    }

    match obj.get("x-melt-health") {
        Some(h) => {
            // Melt's timing defaults are written out, so the published spec states what it runs.
            let mut h = h.clone();
            if let Some(m) = h.as_object_mut() {
                for (k, d) in [("timeout_ms", 2000), ("interval_ms", 200), ("deadline_secs", 30)] {
                    m.entry(k).or_insert(json!(d));
                }
            }
            if let Value::Object(m) = h {
                let sorted: BTreeMap<String, Value> = m.into_iter().collect();
                h = json!(sorted);
            }
            out.insert("health".into(), h);
            rep.mapped(&p("x-melt-health"), "-> health (checked by the admission)");
        }
        None => rep.refuse(
            &p("x-melt-health"),
            "a service needs a health probe. Compose's healthcheck cannot be mapped, so state http, tcp or pg here",
        ),
    }
    if let Some(ports) = obj.get("x-melt-ports") {
        out.insert("ports".into(), ports.clone());
        rep.mapped(
            &p("x-melt-ports"),
            "-> ports (local ports the service may bind)",
        );
    }
    Some(out)
}

/// One Compose volume entry as (named volume, container path). Bind mounts and options are refused.
fn volume_entry(item: &Value) -> Result<(String, String), String> {
    let (src, target) = match item {
        Value::String(s) => {
            let parts: Vec<&str> = s.split(':').collect();
            match parts.as_slice() {
                [_] => return Err(format!("{s:?} is an anonymous volume. It keeps no name to retain")),
                [src, target] => (src.to_string(), target.to_string()),
                [_, _, "rw"] => (parts[0].to_string(), parts[1].to_string()),
                _ => {
                    return Err(format!(
                        "{s:?} carries a mount option (ro, z, nocopy). Melt volumes are read-write host directories"
                    ))
                }
            }
        }
        Value::Object(m) => {
            if let Some(k) = m
                .keys()
                .find(|k| !["type", "source", "target"].contains(&k.as_str()))
            {
                return Err(format!("the volume field {k} has no Melt meaning"));
            }
            if m.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t != "volume")
            {
                return Err(
                    "only type: volume maps. A bind or tmpfs mount reaches a host path".into(),
                );
            }
            let f = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
            (
                f("source").ok_or("a volume needs a source")?,
                f("target").ok_or("a volume needs a target")?,
            )
        }
        _ => return Err("a volume entry must be text or a mapping".into()),
    };
    if src.starts_with(['.', '/', '~']) {
        return Err(format!(
            "{src:?} is a host path (a bind mount). Melt mounts only retained named volumes"
        ));
    }
    if !target.starts_with('/') {
        return Err(format!("{target:?} must be an absolute container path"));
    }
    Ok((src, target))
}

// ---------------------------------------------------------------------------------------------------------------
// Export: a Melt spec to Compose
// ---------------------------------------------------------------------------------------------------------------

/// The comparable meaning of a workload. The round-trip check and the tests use it.
pub fn semantic(w: &Workload) -> Value {
    let mut after = w.after.clone();
    after.sort();
    json!({
        "name": w.name,
        "image": w.image,
        "args": w.args,
        "entrypoint": w.entrypoint,
        "after": after,
        "env": w.env,
        "user": w.user,
        "network": format!("{:?}", w.network),
        "read_only_root": w.read_only_root,
        "memory_mb": w.memory_mb,
        "pids": w.pids,
        "cpu_millis": w.cpu_millis,
        "health": format!("{:?}", w.health),
        "stop_grace_secs": w.stop_grace_secs,
        // A host file by its path. A CCSD secret by its path and socket, never a value.
        "secrets": w.secrets.iter().map(|(k, v)| (k.clone(), v.host_file().map_or_else(|| format!("{v:?}"), |p| p.display().to_string()))).collect::<BTreeMap<_, _>>(),
        "volumes": w.volumes,
        "ports": w.ports,
    })
}

fn health_value(h: &HealthSpec) -> Value {
    let mut m = Map::new();
    match &h.probe {
        Probe::Http { port, path } => {
            m.insert("kind".into(), json!("http"));
            m.insert("port".into(), json!(port));
            m.insert("path".into(), json!(path));
        }
        Probe::Tcp { port } => {
            m.insert("kind".into(), json!("tcp"));
            m.insert("port".into(), json!(port));
        }
        Probe::Postgres {
            port,
            user,
            database,
            password_file,
            ..
        } => {
            m.insert("kind".into(), json!("pg"));
            m.insert("port".into(), json!(port));
            m.insert("user".into(), json!(user));
            m.insert("database".into(), json!(database));
            m.insert("password_secret".into(), json!(password_file));
        }
        Probe::PostgresBroker {
            endpoint,
            socket,
            user,
            database,
        } => {
            m.insert("kind".into(), json!("pg"));
            m.insert("port".into(), json!(h.port));
            m.insert("user".into(), json!(user));
            m.insert("database".into(), json!(database));
            m.insert(
                "broker".into(),
                json!({"endpoint": endpoint.display().to_string(), "socket": socket}),
            );
        }
    }
    m.insert("timeout_ms".into(), json!(h.timeout_ms));
    m.insert("interval_ms".into(), json!(h.interval_ms));
    m.insert("deadline_secs".into(), json!(h.deadline_secs));
    Value::Object(m)
}

pub struct Exported {
    pub report: Report,
    pub compose_text: Option<String>,
}

pub fn export(spec: &Spec) -> Exported {
    export_with(spec, |_| {})
}

/// `tamper` edits the Compose document before the round-trip check. Production passes nothing. The defeat run
/// passes a function that silently drops or adds a field, and the check must refuse the result.
pub fn export_with(spec: &Spec, tamper: impl Fn(&mut Value)) -> Exported {
    let mut rep = Report::default();
    let none = |rep: Report| Exported {
        report: rep,
        compose_text: None,
    };
    for j in &spec.jobs {
        rep.refuse(
            &format!("jobs.{}", j.name),
            "a one-shot job. Compose has no ordered run-to-exit step that gates a service",
        );
    }
    if spec.provider.is_some() || spec.tier.is_some() || spec.fastenv.is_some() {
        rep.refuse(
            "provider",
            "a native provider selection. Compose has no provider, tier or fastenv section, so exporting would drop the confinement it names",
        );
    }
    if spec.telemetry.is_some() {
        rep.refuse(
            "telemetry",
            "a telemetry export. Compose has no runtime that emits deploy spans, so exporting would drop it",
        );
    }
    if spec.snapshot.is_some() {
        rep.refuse(
            "snapshot",
            "a database snapshot before a guarded job. Compose has no step that runs before a job, so exporting would drop it",
        );
    }
    let name_ok = !spec.release.is_empty()
        && spec
            .release
            .starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && spec
            .release
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !name_ok {
        rep.refuse(
            "release",
            "is not a valid Compose project name (lower-case letters, digits, '_' and '-')",
        );
    }

    let mut services = Map::new();
    let mut top_secrets: BTreeMap<String, String> = BTreeMap::new();
    let mut top_volumes: BTreeMap<String, String> = BTreeMap::new();
    let service_names: BTreeSet<&str> = spec.services.iter().map(|s| s.name.as_str()).collect();
    let mut sorted: Vec<&Workload> = spec.services.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for w in sorted {
        let p = |f: &str| format!("services.{}.{f}", w.name);
        let mut m = Map::new();
        m.insert("image".into(), json!(w.image));
        if w.layout.is_some() {
            rep.refuse(
                &p("layout"),
                "a local image layout. Compose pulls from a registry, so the image would have to be pushed first",
            );
        }
        if w.native.profile.is_some()
            || w.native.credentials.is_some()
            || !w.native.egress.is_empty()
            || !w.native.ingress.is_empty()
            || w.native.rollback.is_some()
        {
            rep.refuse(
                &p("profile"),
                "native provider fields (profile, credentials, egress, ingress, rollback). Compose cannot enforce them",
            );
        }
        for (field, list, key) in [
            ("args", &w.args, "command"),
            ("entrypoint", &w.entrypoint, "entrypoint"),
        ] {
            if let Some(l) = list {
                if l.is_empty() {
                    rep.refuse(&p(field), "an empty list. Compose treats it as unset");
                } else {
                    m.insert(
                        key.into(),
                        json!(l.iter().map(|s| escape(s)).collect::<Vec<_>>()),
                    );
                    rep.mapped(&p(field), &format!("-> {key}"));
                }
            }
        }
        if !w.env.is_empty() {
            let env: BTreeMap<_, _> = w.env.iter().map(|(k, v)| (k.clone(), escape(v))).collect();
            m.insert("environment".into(), json!(env));
            rep.mapped(&p("env"), "-> environment");
        }
        if let Some(u) = &w.user {
            m.insert("user".into(), json!(u));
            rep.mapped(&p("user"), "-> user");
        }
        match w.network {
            Network::Host => {
                m.insert("network_mode".into(), json!("host"));
                rep.note(
                    &p("network"),
                    "host -> network_mode: host. Docker shares the host network namespace and makes no confinement claim",
                );
            }
            Network::Private => {
                m.insert("network_mode".into(), json!("none"));
                rep.mapped(
                    &p("network"),
                    "private -> network_mode: none (loopback only)",
                );
            }
            Network::Bridge => rep.refuse(
                &p("network"),
                "bridge has no spec spelling and no Compose equivalent here",
            ),
        }
        m.insert("read_only".into(), json!(w.read_only_root));
        m.insert(
            "stop_grace_period".into(),
            json!(format!("{}s", w.stop_grace_secs)),
        );
        if let Some(n) = w.memory_mb {
            m.insert("mem_limit".into(), json!(format!("{n}m")));
        }
        if let Some(n) = w.pids {
            m.insert("pids_limit".into(), json!(n));
        }
        if let Some(n) = w.cpu_millis {
            m.insert("cpus".into(), json!(n as f64 / 1000.0));
        }
        if w.memory_mb.is_some() || w.pids.is_some() || w.cpu_millis.is_some() {
            rep.mapped(&p("limits"), "-> mem_limit, pids_limit, cpus");
        }
        if !w.volumes.is_empty() {
            let mut list = Vec::new();
            for (vol, target) in &w.volumes {
                if let Some(other) = top_volumes.insert(vol.clone(), w.name.clone()) {
                    rep.refuse(
                        &p(&format!("volumes.{vol}")),
                        &format!(
                            "{other} has a volume of the same name. Compose volume names are project-wide, so they would share data. Rename one in the spec"
                        ),
                    );
                }
                list.push(format!("{vol}:{target}"));
                rep.mapped(
                    &p(&format!("volumes.{vol}")),
                    "retained single-writer volume",
                );
            }
            m.insert("volumes".into(), json!(list));
        }
        if !w.secrets.is_empty() {
            let mut list = Vec::new();
            for (s, source) in &w.secrets {
                let Some(path) = source.host_file() else {
                    rep.refuse(
                        &p(&format!("secrets.{s}")),
                        "a CCSD secret. Compose mounts a secret from a host file, and no host file holds this one",
                    );
                    continue;
                };
                let path = path.display().to_string();
                if let Some(prev) = top_secrets.insert(s.clone(), path.clone()) {
                    if prev != path {
                        rep.refuse(
                            &p(&format!("secrets.{s}")),
                            "another service gives this secret name a different file. Compose secret names are project-wide",
                        );
                    }
                }
                list.push(s.clone());
                rep.mapped(
                    &p(&format!("secrets.{s}")),
                    "host file -> top-level secret with file",
                );
            }
            m.insert("secrets".into(), json!(list));
        }
        if !w.after.is_empty() {
            let mut dep = Map::new();
            for a in &w.after {
                if service_names.contains(a.as_str()) {
                    dep.insert(a.clone(), json!({"condition": "service_healthy"}));
                } else {
                    rep.refuse(
                        &p(&format!("after.{a}")),
                        "names a job. Compose has no job step",
                    );
                }
            }
            m.insert("depends_on".into(), Value::Object(dep));
            rep.mapped(&p("after"), "-> depends_on with service_healthy");
        }
        if let Some(h) = &w.health {
            m.insert("x-melt-health".into(), health_value(h));
            rep.note(
                &p("health"),
                "carried in x-melt-health. Docker does not evaluate it, so Compose runs the service without a health gate unless a healthcheck is added by hand",
            );
        }
        if !w.ports.is_empty() {
            m.insert("x-melt-ports".into(), json!(w.ports));
            rep.note(
                &p("ports"),
                "carried in x-melt-ports. Docker does not enforce them, so Compose does not confine the service to these ports",
            );
        }
        services.insert(w.name.clone(), Value::Object(m));
    }
    rep.note(
        "volumes",
        "only the declaration moves. The data under <root>/volumes is not copied into a Docker volume",
    );
    if rep.is_refused() {
        return none(rep);
    }

    let mut doc = Map::new();
    doc.insert("name".into(), json!(spec.release));
    doc.insert(
        "x-melt-runtime".into(),
        json!({"root": spec.root.display().to_string(), "cgroup": spec.cgroup.display().to_string()}),
    );
    doc.insert("services".into(), Value::Object(services));
    if !top_volumes.is_empty() {
        let v: Map<String, Value> = top_volumes.keys().map(|k| (k.clone(), json!({}))).collect();
        doc.insert("volumes".into(), Value::Object(v));
    }
    if !top_secrets.is_empty() {
        let s: Map<String, Value> = top_secrets
            .iter()
            .map(|(k, p)| (k.clone(), json!({"file": escape(p)})))
            .collect();
        doc.insert("secrets".into(), Value::Object(s));
    }
    let mut doc = Value::Object(doc);
    tamper(&mut doc);
    let text = match serde_saphyr::to_string(&doc) {
        Ok(t) => t,
        Err(e) => {
            rep.refuse("compose", &format!("cannot write the file: {e}"));
            return none(rep);
        }
    };

    // The round-trip check: the file must mean what the spec means. It is imported again, and every workload
    // is compared field by field. A field lost or added on the way out is a false equivalent, so it is refused.
    let back = import(
        &text,
        &ImportOpts {
            release: None,
            root: None,
            cgroup: None,
            base_dir: PathBuf::from("/"),
        },
    );
    for e in back.report.refusals() {
        rep.refuse(
            &format!("round-trip.{}", e.path),
            &format!("the exported file would not import: {}", e.text),
        );
    }
    if let Some(b) = &back.spec {
        let mine: BTreeMap<&str, Value> = spec
            .services
            .iter()
            .map(|w| (w.name.as_str(), semantic(w)))
            .collect();
        let theirs: BTreeMap<&str, Value> = b
            .services
            .iter()
            .map(|w| (w.name.as_str(), semantic(w)))
            .collect();
        if mine.keys().ne(theirs.keys()) {
            rep.refuse(
                "round-trip.services",
                "the service set changed on the way out",
            );
        }
        for (n, a) in &mine {
            if let Some(c) = theirs.get(n) {
                let (a, c) = (a.as_object().unwrap(), c.as_object().unwrap());
                for (k, v) in a {
                    if c.get(k) != Some(v) {
                        rep.refuse(
                            &format!("round-trip.services.{n}.{k}"),
                            &format!(
                                "differs after the round trip: spec {v}, file {}",
                                c.get(k).unwrap_or(&Value::Null)
                            ),
                        );
                    }
                }
            }
        }
        if (b.release != spec.release) || (b.root != spec.root) || (b.cgroup != spec.cgroup) {
            rep.refuse(
                "round-trip.runtime",
                "the release, root or cgroup changed on the way out",
            );
        }
    }
    if rep.is_refused() {
        return none(rep);
    }
    rep.mapped(
        "round-trip",
        "the file imports again to the same workloads, field by field",
    );
    Exported {
        report: rep,
        compose_text: Some(text),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The command line
// ---------------------------------------------------------------------------------------------------------------

const USAGE: &str = "usage: melt deploy import-compose <compose.yaml> [--release NAME] [--root DIR] [--cgroup DIR] [--out spec.yaml] | melt deploy export-compose <spec.yaml> [--out compose.yaml]";

/// Writes the file by temp and rename, so a refused run never leaves one and a good run never leaves half of one.
fn publish(out: &Path, text: &str) -> Result<(), String> {
    let tmp = out.with_extension("tmp-compose-ramp");
    fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, out).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot write {}: {e}", out.display())
    })
}

/// `args` start at `import-compose` or `export-compose`. Returns the exit code (0 mapped, 2 refused) and the text.
pub fn cli(args: &[String]) -> Result<(i32, String), String> {
    let (sub, rest) = args.split_first().ok_or(USAGE)?;
    let mut file: Option<&String> = None;
    let (mut release, mut root, mut cgroup, mut out) = (None, None, None, None);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let mut val = |what: &str| {
            it.next()
                .cloned()
                .ok_or(format!("{what} needs a value. {USAGE}"))
        };
        match a.as_str() {
            "--release" if sub == "import-compose" => release = Some(val("--release")?),
            "--root" if sub == "import-compose" => root = Some(PathBuf::from(val("--root")?)),
            "--cgroup" if sub == "import-compose" => cgroup = Some(PathBuf::from(val("--cgroup")?)),
            "--out" => out = Some(PathBuf::from(val("--out")?)),
            f if !f.starts_with("--") && file.is_none() => file = Some(a),
            _ => return Err(USAGE.into()),
        }
    }
    let file = file.ok_or(USAGE)?;
    let text = fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    match sub.as_str() {
        "import-compose" => {
            let base = std::path::absolute(Path::new(file))
                .map_err(|e| e.to_string())?
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/"));
            let r = import(
                &text,
                &ImportOpts {
                    release,
                    root,
                    cgroup,
                    base_dir: base,
                },
            );
            let mut s = r.report.render(&format!("compose import report: {file}"));
            match (&r.spec_text, &out) {
                (Some(t), Some(o)) => {
                    publish(o, t)?;
                    s.push_str(&format!("wrote {}\n", o.display()));
                }
                (Some(_), None) => s.push_str("report only: no --out, so no spec was written\n"),
                (None, _) => s.push_str("no spec was written\n"),
            }
            Ok((if r.report.is_refused() { 2 } else { 0 }, s))
        }
        "export-compose" => {
            let spec = Spec::parse(&text)?;
            let r = export(&spec);
            let mut s = r.report.render(&format!("compose export report: {file}"));
            match (&r.compose_text, &out) {
                (Some(t), Some(o)) => {
                    publish(o, t)?;
                    s.push_str(&format!("wrote {}\n", o.display()));
                }
                (Some(_), None) => {
                    s.push_str("report only: no --out, so no Compose file was written\n")
                }
                (None, _) => s.push_str("no Compose file was written\n"),
            }
            Ok((if r.report.is_refused() { 2 } else { 0 }, s))
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUPPORTED: &str =
        include_str!("../../melt-runtime/tests/fixtures/compose/supported.yaml");

    fn opts() -> ImportOpts {
        ImportOpts {
            base_dir: PathBuf::from("/home/melt"),
            ..ImportOpts::default()
        }
    }

    /// The supported fixture with one line replaced or added after the `web` service's network mode.
    fn with_web_line(extra: &str) -> String {
        SUPPORTED.replace(
            "    network_mode: none\n",
            &format!("    network_mode: none\n{extra}\n"),
        )
    }

    fn refused_fields(text: &str) -> Vec<String> {
        import(text, &opts())
            .report
            .refusals()
            .iter()
            .map(|e| e.path.clone())
            .collect()
    }

    #[test]
    fn the_supported_fixture_maps_every_field_to_the_same_meaning() {
        let r = import(SUPPORTED, &opts());
        assert!(!r.report.is_refused(), "{}", r.report.render("x"));
        let spec = r.spec.unwrap();
        let db = spec.services.iter().find(|w| w.name == "db").unwrap();
        assert_eq!(
            db.image.split('@').next(),
            Some("registry.example/postgres:16")
        );
        assert_eq!(
            db.entrypoint.as_deref(),
            Some(&["/usr/lib/postgresql/16/bin/postgres".to_string()][..])
        );
        assert_eq!(db.args.as_ref().unwrap().len(), 4);
        assert_eq!(db.env["PGDATA_NOTE"], "cost is $5", "$$ is one dollar sign");
        assert_eq!(db.env["POSTGRES_DB"], "app");
        assert_eq!(db.user.as_deref(), Some("10001:10001"));
        assert_eq!(db.network, Network::Host);
        assert!(db.read_only_root);
        assert_eq!(db.stop_grace_secs, 30);
        assert_eq!(
            (db.memory_mb, db.pids, db.cpu_millis),
            (Some(512), Some(256), Some(1500))
        );
        assert_eq!(db.volumes["data"], "/home/data/pg");
        assert_eq!(
            db.secrets["pgpass"],
            crate::deploy::SecretSource::File(PathBuf::from("/home/melt/secrets/pgpass"))
        );
        assert!(matches!(
            db.health.as_ref().unwrap().probe,
            Probe::Tcp { port: 7000 }
        ));
        let web = spec.services.iter().find(|w| w.name == "web").unwrap();
        assert_eq!(web.network, Network::Private);
        assert_eq!(web.after, vec!["db".to_string()]);
        assert_eq!(web.ports, vec![8080]);
        assert!(
            !web.read_only_root,
            "absent read_only keeps the Compose meaning"
        );
        assert!(r
            .report
            .entries
            .iter()
            .any(|e| e.path == "services.web.read_only" && e.level == Level::Note));
        assert!(
            r.report
                .entries
                .iter()
                .any(|e| e.path == "volumes" && e.level == Level::Note),
            "volume data is not copied"
        );
    }

    #[test]
    fn the_report_is_the_same_text_for_the_same_input() {
        let a = import(SUPPORTED, &opts()).report.render("t");
        let b = import(SUPPORTED, &opts()).report.render("t");
        assert_eq!(a, b);
    }

    #[test]
    fn each_unsupported_field_is_refused_by_name_and_no_spec_exists() {
        // (the line added to web, the path the report must refuse)
        let cases: &[(&str, &str)] = &[
            ("    build: .", "services.web.build"),
            ("    privileged: true", "services.web.privileged"),
            ("    cap_add: [SYS_ADMIN]", "services.web.cap_add"),
            (
                "    security_opt: [seccomp=unconfined]",
                "services.web.security_opt",
            ),
            (
                "    devices: [\"/dev/kvm:/dev/kvm\"]",
                "services.web.devices",
            ),
            ("    pid: host", "services.web.pid"),
            ("    ipc: host", "services.web.ipc"),
            ("    userns_mode: host", "services.web.userns_mode"),
            (
                "    post_start: [{command: [\"/bin/true\"]}]",
                "services.web.post_start",
            ),
            (
                "    pre_stop: [{command: [\"/bin/true\"]}]",
                "services.web.pre_stop",
            ),
            ("    ports: [\"8080:8080\"]", "services.web.ports"),
            ("    restart: always", "services.web.restart"),
            ("    env_file: .env", "services.web.env_file"),
            (
                "    healthcheck: {test: [\"CMD\", \"true\"]}",
                "services.web.healthcheck",
            ),
            ("    tmpfs: [/run]", "services.web.tmpfs"),
            ("    x-other: 1", "services.web.x-other"),
        ];
        for (line, field) in cases {
            let text = with_web_line(line);
            let r = import(&text, &opts());
            assert!(
                r.report.refusals().iter().any(|e| &e.path == field),
                "{field}: {}",
                r.report.render("x")
            );
            assert!(
                r.spec_text.is_none() && r.spec.is_none(),
                "{field} published a result"
            );
        }
    }

    #[test]
    fn tags_secret_modes_binds_and_network_gaps_are_refused() {
        let tag = SUPPORTED.replace(
            "registry.example/web:1@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "registry.example/web:1",
        );
        assert!(refused_fields(&tag).contains(&"services.web.image".to_string()));
        let secret_env = SUPPORTED.replace(
            "    file: /home/melt/secrets/pgpass",
            "    environment: PGPASS",
        );
        assert!(
            refused_fields(&secret_env).contains(&"secrets.pgpass.environment".to_string()),
            "a secret taken from the environment"
        );
        let secret_mode =
            SUPPORTED.replace("      - pgpass\n", "      - {source: pgpass, mode: 0440}\n");
        assert!(refused_fields(&secret_mode).contains(&"services.db.secrets.mode".to_string()));
        let secret_var = with_web_line("    environment:\n      - API_TOKEN=abc")
            .replace("    environment:\n      - MODE=production\n", "");
        assert!(
            refused_fields(&secret_var)
                .iter()
                .any(|f| f.ends_with("API_TOKEN")),
            "{secret_var}"
        );
        let bind = SUPPORTED.replace("      - data:/home/data/pg", "      - ./data:/home/data/pg");
        assert!(refused_fields(&bind).contains(&"services.db.volumes".to_string()));
        let ro = SUPPORTED.replace(
            "      - data:/home/data/pg",
            "      - data:/home/data/pg:ro",
        );
        assert!(refused_fields(&ro).contains(&"services.db.volumes".to_string()));
        let default_net = SUPPORTED.replace("    network_mode: none\n", "");
        assert!(refused_fields(&default_net).contains(&"services.web.network_mode".to_string()));
        let bridge = SUPPORTED.replace("network_mode: none", "network_mode: bridge");
        assert!(refused_fields(&bridge).contains(&"services.web.network_mode".to_string()));
        let interp = SUPPORTED.replace("MODE=production", "MODE=${MODE}");
        assert!(refused_fields(&interp).contains(&"services.web.environment.MODE".to_string()));
        let shared = SUPPORTED.replace(
            "    command: [\"serve\", \"--port\", \"8080\"]\n",
            "    command: [\"serve\"]\n    volumes: [\"data:/x\"]\n",
        );
        assert!(
            refused_fields(&shared).contains(&"volumes.data".to_string()),
            "single writer"
        );
        let started = SUPPORTED.replace("condition: service_healthy", "condition: service_started");
        assert!(refused_fields(&started).contains(&"services.web.depends_on.db".to_string()));
        let no_health = SUPPORTED.replace(
            "    x-melt-health:\n      kind: http\n      port: 8080\n      path: /health\n",
            "",
        );
        assert!(refused_fields(&no_health).contains(&"services.web.x-melt-health".to_string()));
    }

    #[test]
    fn an_admission_failure_after_a_clean_mapping_still_refuses() {
        // Every field maps, but the pg probe names a secret the service does not mount: Spec::parse refuses.
        let text = SUPPORTED.replace(
            "      kind: tcp\n      port: 7000\n",
            "      kind: pg\n      port: 7000\n      password_secret: missing\n",
        );
        let r = import(&text, &opts());
        assert!(r.spec_text.is_none());
        assert!(
            r.report.refusals().iter().any(|e| e.path == "admission"),
            "{}",
            r.report.render("x")
        );
    }

    fn supported_spec() -> Spec {
        import(SUPPORTED, &opts()).spec.unwrap()
    }

    #[test]
    fn an_export_round_trips_health_volumes_environment_secrets_and_networking() {
        let spec = supported_spec();
        let e = export(&spec);
        assert!(!e.report.is_refused(), "{}", e.report.render("x"));
        let compose = e.compose_text.unwrap();
        let back = import(
            &compose,
            &ImportOpts {
                base_dir: PathBuf::from("/"),
                ..ImportOpts::default()
            },
        );
        let back = back.spec.expect("the export imports");
        for w in &spec.services {
            let b = back.services.iter().find(|b| b.name == w.name).unwrap();
            assert_eq!(semantic(w), semantic(b), "{}", w.name);
        }
        // Health stays a Melt probe and is reported as not evaluated by Docker.
        assert!(compose.contains("x-melt-health"));
        assert!(e
            .report
            .entries
            .iter()
            .any(|x| x.path == "services.db.health" && x.level == Level::Note));
        // The same spec exports to the same bytes.
        assert_eq!(compose, export(&spec).compose_text.unwrap());
    }

    #[test]
    fn an_export_refuses_what_compose_cannot_say() {
        let mut spec = supported_spec();
        spec.provider = Some("fastenv".into());
        assert!(export(&spec)
            .report
            .refusals()
            .iter()
            .any(|e| e.path == "provider"));
        let mut spec = supported_spec();
        spec.services[0].layout = Some(PathBuf::from("/srv/layout"));
        assert!(export(&spec)
            .report
            .refusals()
            .iter()
            .any(|e| e.path.ends_with(".layout")));
        let mut spec = supported_spec();
        spec.release = "Bad.Name".into();
        assert!(export(&spec)
            .report
            .refusals()
            .iter()
            .any(|e| e.path == "release"));
        let mut spec = supported_spec();
        let mut other = spec.services[0].clone();
        other.name = "other".into();
        other.after.clear();
        spec.services.push(other);
        assert!(
            export(&spec)
                .report
                .refusals()
                .iter()
                .any(|e| e.path.contains("volumes.data")),
            "two services, one volume name"
        );
    }

    // ---- the defeat run: a silent omission must be caught, never exported as a false equivalent ------------

    fn service_mut<'a>(doc: &'a mut Value, name: &str) -> &'a mut Map<String, Value> {
        doc["services"][name].as_object_mut().unwrap()
    }

    #[test]
    fn defeat_a_silently_dropped_secret_is_rejected_by_the_round_trip() {
        let spec = supported_spec();
        let e = export_with(&spec, |d| {
            service_mut(d, "db").remove("secrets");
        });
        assert!(e.compose_text.is_none(), "a false equivalent was published");
        assert!(
            e.report
                .refusals()
                .iter()
                .any(|x| x.path == "round-trip.services.db.secrets"),
            "{}",
            e.report.render("x")
        );
    }

    #[test]
    fn defeat_a_silently_dropped_network_field_is_rejected() {
        let spec = supported_spec();
        let e = export_with(&spec, |d| {
            service_mut(d, "web").remove("network_mode");
        });
        assert!(e.compose_text.is_none());
        assert!(
            e.report
                .refusals()
                .iter()
                .any(|x| x.path.starts_with("round-trip.") && x.path.ends_with("network_mode")),
            "{}",
            e.report.render("x")
        );
        // Quietly swapping host for none is caught as a difference, not as a refusal of the file.
        let e = export_with(&spec, |d| {
            service_mut(d, "db").insert("network_mode".into(), json!("none"));
        });
        assert!(e.compose_text.is_none());
        assert!(
            e.report
                .refusals()
                .iter()
                .any(|x| x.path == "round-trip.services.db.network"),
            "{}",
            e.report.render("x")
        );
    }

    #[test]
    fn defeat_a_silently_added_privilege_is_rejected() {
        let spec = supported_spec();
        let e = export_with(&spec, |d| {
            service_mut(d, "db").insert("privileged".into(), json!(true));
        });
        assert!(e.compose_text.is_none());
        assert!(
            e.report
                .refusals()
                .iter()
                .any(|x| x.path == "round-trip.services.db.privileged"),
            "{}",
            e.report.render("x")
        );
    }

    #[test]
    fn defeat_dropped_health_environment_and_volume_are_each_rejected() {
        let spec = supported_spec();
        for (svc, key, field) in [
            ("db", "x-melt-health", "x-melt-health"),
            ("db", "environment", "env"),
            ("db", "volumes", "volumes"),
            ("db", "mem_limit", "memory_mb"),
        ] {
            let e = export_with(&spec, |d| {
                service_mut(d, svc).remove(key);
            });
            assert!(
                e.compose_text.is_none(),
                "{key} was dropped and the file was published"
            );
            assert!(
                e.report
                    .refusals()
                    .iter()
                    .any(|x| x.path.starts_with("round-trip.")
                        && (x.path.ends_with(field) || x.path.contains(field))),
                "{key}: {}",
                e.report.render("x")
            );
        }
    }

    #[test]
    fn the_defeat_run_is_real_the_untampered_export_passes() {
        assert!(export(&supported_spec()).compose_text.is_some());
    }
}
