//! Kubernetes manifests for the three workloads, and the checker that holds any manifest set to the same rules
//! (blueprint DEPLOY-C-003, C-016, C-030, WORKER-C-006, ENV-C-007, ENV-C-021).
//!
//! The rules are about what a manifest says, not what a cluster does. A live cluster is checked again by the deploy
//! step. Here the checker refuses a manifest that:
//!
//! - names an image by tag instead of an immutable digest;
//! - has a workload without a liveness probe and a readiness probe, or a liveness probe that asks about dependencies;
//! - runs as root, keeps privilege escalation or a writable root filesystem, or keeps any Linux capability;
//! - has no CPU and memory limits;
//! - shares a Secret between workloads, mounts a Secret that is not its own, or holds a secret value in a plain env entry;
//! - lets the worker see a database setting or leaves it free to open the database port;
//! - has no default-deny network policy, or lets anything but the frontend reach the database, or exposes the
//!   database through a NodePort or LoadBalancer;
//! - runs fewer than two frontend replicas, or lets them share a node;
//! - mounts a service account token that nothing needs.

use serde_json::{json, Value};

pub const DB_PORT: u16 = 5432;
pub const COMPONENTS: [&str; 3] = ["frontend", "worker", "db"];
/// Scheduled jobs the app runs from its own image. Each is a CronJob with its own service account and Secret.
pub const JOBS: [(&str, &str); 2] = [("flags-flip", "0 * * * *"), ("queue-sweep", "* * * * *")];
const COMPONENT_LABEL: &str = "app.kubernetes.io/component";

pub struct Spec {
    pub app: String,
    pub frontend_image: String,
    pub worker_image: String,
    pub db_image: String,
    pub frontend_replicas: u32,
    pub api_port: u16,
}

/// `name@sha256:<64 hex digits>`, with a name that has no tag.
pub fn is_digest_ref(image: &str) -> bool {
    let Some((name, digest)) = image.split_once("@sha256:") else {
        return false;
    };
    !name.is_empty()
        && name
            .rsplit('/')
            .next()
            .is_some_and(|last| !last.is_empty() && !last.contains(':'))
        && !name.contains(char::is_whitespace)
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_app(app: &str) -> bool {
    !app.is_empty()
        && app.len() <= 40
        && app.starts_with(|c: char| c.is_ascii_lowercase())
        && app
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !app.ends_with('-')
}

fn labels(app: &str, component: &str) -> Value {
    json!({"app.kubernetes.io/name": app, COMPONENT_LABEL: component})
}

fn container(app: &str, component: &str, image: &str, port: u16) -> Value {
    json!({
        "name": component,
        "image": image,
        "ports": [{"containerPort": port}],
        "livenessProbe": {"httpGet": {"path": "/live", "port": port}, "periodSeconds": 10, "failureThreshold": 3},
        "readinessProbe": {"httpGet": {"path": "/ready", "port": port}, "periodSeconds": 5, "failureThreshold": 3},
        "securityContext": {
            "allowPrivilegeEscalation": false,
            "readOnlyRootFilesystem": true,
            "capabilities": {"drop": ["ALL"]},
        },
        "resources": {
            "requests": {"cpu": "100m", "memory": "128Mi"},
            "limits": {"cpu": "500m", "memory": "512Mi"},
        },
        "volumeMounts": [{"name": "secrets", "mountPath": "/run/secrets", "readOnly": true}],
        "env": [{"name": "MELT_SECRETS_DIR", "value": "/run/secrets"}],
        "__secret": format!("{app}-{component}-secrets"),
    })
}

fn pod_template(app: &str, component: &str, image: &str, port: u16, spread: bool) -> Value {
    let mut c = container(app, component, image, port);
    let secret = c
        .as_object_mut()
        .and_then(|m| m.remove("__secret"))
        .unwrap_or_default();
    let mut pod = json!({
        "metadata": {"labels": labels(app, component)},
        "spec": {
            "automountServiceAccountToken": false,
            "serviceAccountName": format!("{app}-{component}"),
            "securityContext": {"runAsNonRoot": true, "runAsUser": 10001, "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [c],
            "volumes": [{"name": "secrets", "secret": {"secretName": secret, "defaultMode": 0o400}}],
        },
    });
    if spread {
        pod["spec"]["topologySpreadConstraints"] = json!([{
            "maxSkew": 1,
            "topologyKey": "kubernetes.io/hostname",
            "whenUnsatisfiable": "DoNotSchedule",
            "labelSelector": {"matchLabels": labels(app, component)},
        }]);
    }
    pod
}

fn workload(
    kind: &str,
    app: &str,
    component: &str,
    image: &str,
    replicas: u32,
    port: u16,
    spread: bool,
) -> Value {
    let mut w = json!({
        "apiVersion": "apps/v1",
        "kind": kind,
        "metadata": {"name": format!("{app}-{component}"), "namespace": app, "labels": labels(app, component)},
        "spec": {
            "replicas": replicas,
            "selector": {"matchLabels": labels(app, component)},
            "template": pod_template(app, component, image, port, spread),
        },
    });
    if kind == "StatefulSet" {
        w["spec"]["serviceName"] = json!(format!("{app}-{component}"));
    }
    w
}

fn cronjob(app: &str, job: &str, schedule: &str, image: &str) -> Value {
    let mut c = container(app, "job", image, 0);
    let obj = c.as_object_mut().expect("container is an object");
    for k in ["ports", "livenessProbe", "readinessProbe", "__secret"] {
        obj.remove(k);
    }
    obj.insert("name".into(), json!(job));
    obj.insert("args".into(), json!(["job", job]));
    json!({
        "apiVersion": "batch/v1",
        "kind": "CronJob",
        "metadata": {"name": format!("{app}-job-{job}"), "namespace": app, "labels": labels(app, "job")},
        "spec": {
            "schedule": schedule,
            "concurrencyPolicy": "Forbid",
            "successfulJobsHistoryLimit": 1,
            "failedJobsHistoryLimit": 3,
            "jobTemplate": {"spec": {"backoffLimit": 2, "template": {
                "metadata": {"labels": labels(app, "job")},
                "spec": {
                    "restartPolicy": "OnFailure",
                    "automountServiceAccountToken": false,
                    "serviceAccountName": format!("{app}-job-{job}"),
                    "securityContext": {"runAsNonRoot": true, "runAsUser": 10001, "seccompProfile": {"type": "RuntimeDefault"}},
                    "containers": [c],
                    "volumes": [{"name": "secrets", "secret": {"secretName": format!("{app}-job-{job}-secrets"), "defaultMode": 0o400}}],
                },
            }}},
        },
    })
}

/// The scheduled jobs: a service account and a CronJob each, database access for the job pods only through the
/// same policy that admits the frontend, and no other door.
fn add_jobs(app: &str, image: &str, docs: &mut Vec<Value>) {
    for (job, schedule) in JOBS {
        docs.push(json!({
            "apiVersion": "v1", "kind": "ServiceAccount",
            "metadata": {"name": format!("{app}-job-{job}"), "namespace": app},
            "automountServiceAccountToken": false,
        }));
        docs.push(cronjob(app, job, schedule, image));
    }
    for d in docs.iter_mut() {
        if kind(d) == "NetworkPolicy" && name(d) == "db-ingress-from-app-only" {
            if let Some(from) = d
                .pointer_mut("/spec/ingress/0/from")
                .and_then(Value::as_array_mut)
            {
                from.push(json!({"podSelector": selector(app, "job")}));
            }
        }
    }
    docs.push(policy(app, "job-to-db-and-dns", json!({
        "podSelector": selector(app, "job"),
        "policyTypes": ["Egress"],
        "egress": [{"to": [{"podSelector": selector(app, "db")}], "ports": [{"protocol": "TCP", "port": DB_PORT}]}, dns()],
    })));
}

fn policy(app: &str, name: &str, spec: Value) -> Value {
    json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": name, "namespace": app}, "spec": spec})
}

fn selector(app: &str, component: &str) -> Value {
    json!({"matchLabels": labels(app, component)})
}

fn dns() -> Value {
    json!({
        "to": [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}}}],
        "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}],
    })
}

/// The manifests for an app, or the reason they cannot be made.
pub fn generate(spec: &Spec) -> Result<Vec<Value>, String> {
    if !valid_app(&spec.app) {
        return Err(
            "the app name is lowercase letters, digits, and dashes, starting with a letter".into(),
        );
    }
    for (what, image) in [
        ("frontend", &spec.frontend_image),
        ("worker", &spec.worker_image),
        ("db", &spec.db_image),
    ] {
        if !is_digest_ref(image) {
            return Err(format!(
                "the {what} image must be named by digest (name@sha256:<64 hex>), not by tag"
            ));
        }
    }
    if spec.frontend_replicas < 2 {
        return Err("the frontend needs at least two replicas".into());
    }
    let app = spec.app.as_str();
    let mut docs =
        vec![json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": app}})];
    for c in COMPONENTS {
        docs.push(json!({
            "apiVersion": "v1", "kind": "ServiceAccount",
            "metadata": {"name": format!("{app}-{c}"), "namespace": app},
            "automountServiceAccountToken": false,
        }));
    }
    docs.push(workload(
        "Deployment",
        app,
        "frontend",
        &spec.frontend_image,
        spec.frontend_replicas,
        spec.api_port,
        true,
    ));
    docs.push(workload(
        "Deployment",
        app,
        "worker",
        &spec.worker_image,
        2,
        spec.api_port,
        false,
    ));
    docs.push(workload(
        "StatefulSet",
        app,
        "db",
        &spec.db_image,
        1,
        DB_PORT,
        false,
    ));
    docs.push(json!({
        "apiVersion": "v1", "kind": "Service",
        "metadata": {"name": format!("{app}-frontend"), "namespace": app},
        "spec": {"type": "ClusterIP", "selector": labels(app, "frontend"), "ports": [{"port": spec.api_port}]},
    }));
    docs.push(json!({
        "apiVersion": "v1", "kind": "Service",
        "metadata": {"name": format!("{app}-db"), "namespace": app},
        "spec": {"type": "ClusterIP", "clusterIP": "None", "selector": labels(app, "db"), "ports": [{"port": DB_PORT}]},
    }));
    docs.push(policy(
        app,
        "default-deny",
        json!({"podSelector": {}, "policyTypes": ["Ingress", "Egress"]}),
    ));
    docs.push(policy(app, "db-ingress-from-app-only", json!({
        "podSelector": selector(app, "db"),
        "policyTypes": ["Ingress"],
        "ingress": [{"from": [{"podSelector": selector(app, "frontend")}], "ports": [{"protocol": "TCP", "port": DB_PORT}]}],
    })));
    docs.push(policy(app, "frontend-to-db-and-dns", json!({
        "podSelector": selector(app, "frontend"),
        "policyTypes": ["Egress"],
        "egress": [{"to": [{"podSelector": selector(app, "db")}], "ports": [{"protocol": "TCP", "port": DB_PORT}]}, dns()],
    })));
    docs.push(policy(
        app,
        "frontend-ingress",
        json!({
            "podSelector": selector(app, "frontend"),
            "policyTypes": ["Ingress"],
            "ingress": [{"ports": [{"protocol": "TCP", "port": spec.api_port}]}],
        }),
    ));
    docs.push(policy(app, "worker-to-api-only", json!({
        "podSelector": selector(app, "worker"),
        "policyTypes": ["Egress"],
        "egress": [{"to": [{"podSelector": selector(app, "frontend")}], "ports": [{"protocol": "TCP", "port": spec.api_port}]}, dns()],
    })));
    add_jobs(app, &spec.frontend_image, &mut docs);
    Ok(docs)
}

/// One document per `---`.
pub fn to_yaml(docs: &[Value]) -> Result<String, String> {
    serde_saphyr::to_string_multiple(docs).map_err(|e| e.to_string())
}

pub fn parse(text: &str) -> Result<Vec<Value>, String> {
    serde_saphyr::from_multiple::<Value>(text).map_err(|e| e.to_string())
}

// ---- the checker ------------------------------------------------------------------------------------------------

fn kind(d: &Value) -> &str {
    d.get("kind").and_then(Value::as_str).unwrap_or("")
}

fn name(d: &Value) -> String {
    d.pointer("/metadata/name")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string()
}

fn namespace(d: &Value) -> &str {
    d.pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .unwrap_or("default")
}

fn component(d: &Value) -> Option<String> {
    d.pointer(&format!(
        "/metadata/labels/{}",
        COMPONENT_LABEL.replace('/', "~1")
    ))
    .and_then(Value::as_str)
    .map(String::from)
}

fn is_workload(d: &Value) -> bool {
    matches!(
        kind(d),
        "Pod" | "Deployment" | "StatefulSet" | "DaemonSet" | "Job" | "CronJob"
    )
}

/// Where the pod template lives: directly under a Deployment or StatefulSet, and under the job template of a CronJob.
fn tpl(d: &Value) -> &'static str {
    match kind(d) {
        "Pod" => "",
        "CronJob" => "/spec/jobTemplate/spec/template",
        _ => "/spec/template",
    }
}

fn containers(d: &Value) -> Vec<&Value> {
    ["containers", "initContainers"]
        .into_iter()
        .flat_map(|field| {
            d.pointer(&format!("{}/spec/{field}", tpl(d)))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .collect()
}

fn secret_names(d: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(vols) = d
        .pointer(&format!("{}/spec/volumes", tpl(d)))
        .and_then(Value::as_array)
    {
        for v in vols {
            if let Some(n) = v.pointer("/secret/secretName").and_then(Value::as_str) {
                out.push(n.to_string());
            }
            if let Some(projected) = v.pointer("/projected/sources").and_then(Value::as_array) {
                out.extend(
                    projected
                        .iter()
                        .filter_map(|s| s.pointer("/secret/name").and_then(Value::as_str))
                        .map(String::from),
                );
            }
        }
    }
    for c in containers(d) {
        for e in c.get("env").and_then(Value::as_array).into_iter().flatten() {
            if let Some(n) = e
                .pointer("/valueFrom/secretKeyRef/name")
                .and_then(Value::as_str)
            {
                out.push(n.to_string());
            }
        }
        for f in c
            .get("envFrom")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(n) = f.pointer("/secretRef/name").and_then(Value::as_str) {
                out.push(n.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn probe_path(c: &Value, which: &str) -> Option<String> {
    c.pointer(&format!("/{which}/httpGet/path"))
        .and_then(Value::as_str)
        .map(String::from)
}

fn allows_port(rule: &Value, port: u64) -> bool {
    match rule.get("ports").and_then(Value::as_array) {
        None => true, // no ports listed means every port
        Some(ports) if ports.is_empty() => true,
        Some(ports) => ports
            .iter()
            .any(|p| match p.get("port").and_then(Value::as_u64) {
                None => true,
                Some(start) => (start..=p.get("endPort").and_then(Value::as_u64).unwrap_or(start))
                    .contains(&port),
            }),
    }
}

fn matches_component(sel: &Value, comp: &str) -> bool {
    sel.pointer(&format!(
        "/matchLabels/{}",
        COMPONENT_LABEL.replace('/', "~1")
    ))
    .and_then(Value::as_str)
        == Some(comp)
}

fn selects(policy: &Value, comp: &str) -> bool {
    policy.pointer("/spec/podSelector").is_some_and(|s| {
        s.as_object().is_some_and(|o| o.is_empty())
            || s.pointer("/matchLabels")
                .and_then(Value::as_object)
                .is_some_and(|o| o.is_empty())
            || matches_component(s, comp)
    })
}

/// A name that suggests its value is a secret. `_DIR`, `_FILE`, and `_PATH` names point at where a secret is mounted,
/// which is the safe way to pass one, so they do not count.
fn secret_like(name: &str) -> bool {
    let upper = name.to_ascii_uppercase().replace('-', "_");
    if ["_DIR", "_FILE", "_PATH"]
        .iter()
        .any(|s| upper.ends_with(s))
    {
        return false;
    }
    let n: String = name
        .chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .collect::<String>()
        .to_ascii_lowercase();
    [
        "password",
        "secret",
        "token",
        "apikey",
        "privatekey",
        "credential",
    ]
    .iter()
    .any(|w| n.contains(w))
}

fn database_setting(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    [
        "DATABASE",
        "POSTGRES",
        "PGHOST",
        "PGPORT",
        "PGUSER",
        "PGPASSWORD",
        "PGSSLMODE",
        "DBURL",
        "DBHOST",
        "DSN",
        "DB_",
        "_DB",
    ]
    .iter()
    .any(|w| n.contains(w))
}

/// Every rule that a manifest set breaks, each naming the resource.
pub fn check(docs: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    let workloads: Vec<&Value> = docs.iter().filter(|d| is_workload(d)).collect();
    if workloads.is_empty() {
        out.push("manifest set has no supported workloads".into());
    }
    if docs.iter().any(|d| kind(d) == "List") {
        out.push("kind: List must be expanded into individual resources before checking".into());
    }
    let policies: Vec<&Value> = docs.iter().filter(|d| kind(d) == "NetworkPolicy").collect();
    let mut secrets_by_workload: Vec<(String, Vec<String>)> = Vec::new();

    for w in &workloads {
        let id = format!("{} {}", kind(w), name(w));
        if component(w).is_none() {
            out.push(format!("{id}: missing {COMPONENT_LABEL} component label"));
        }
        let cs = containers(w);
        if cs.is_empty() {
            out.push(format!("{id} has no containers"));
        }
        for c in &cs {
            let cn = c.get("name").and_then(Value::as_str).unwrap_or("?");
            let at = format!("{id}, container {cn}");
            let image = c.get("image").and_then(Value::as_str).unwrap_or("");
            if !is_digest_ref(image) {
                out.push(format!("{at}: image {image:?} is not an immutable digest"));
            }
            let (live, ready) = (
                probe_path(c, "livenessProbe"),
                probe_path(c, "readinessProbe"),
            );
            let is_job = matches!(kind(w), "Job" | "CronJob");
            if !is_job && c.get("livenessProbe").is_none() {
                out.push(format!("{at}: no liveness probe"));
            }
            if !is_job && c.get("readinessProbe").is_none() {
                out.push(format!("{at}: no readiness probe"));
            }
            if let (Some(l), Some(r)) = (&live, &ready) {
                if l == r || ["ready", "deep", "health"].iter().any(|w| l.contains(w)) {
                    out.push(format!("{at}: the liveness probe ({l}) must not ask about readiness or dependencies"));
                }
            }
            let sc = c.get("securityContext");
            let flag = |k: &str, want: bool| {
                sc.and_then(|s| s.get(k)).and_then(Value::as_bool) == Some(want)
            };
            if sc
                .and_then(|s| s.get("privileged"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                out.push(format!("{at}: privileged"));
            }
            if !flag("allowPrivilegeEscalation", false) {
                out.push(format!("{at}: allowPrivilegeEscalation must be false"));
            }
            if !flag("readOnlyRootFilesystem", true) {
                out.push(format!("{at}: readOnlyRootFilesystem must be true"));
            }
            let drops_all = sc
                .and_then(|s| s.pointer("/capabilities/drop"))
                .and_then(Value::as_array)
                .is_some_and(|d| d.iter().any(|x| x.as_str() == Some("ALL")));
            let adds = sc
                .and_then(|s| s.pointer("/capabilities/add"))
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if !drops_all || adds {
                out.push(format!("{at}: capabilities must drop ALL and add none"));
            }
            let non_root = sc
                .and_then(|s| s.get("runAsNonRoot"))
                .and_then(Value::as_bool)
                .or_else(|| {
                    w.pointer(&format!("{}/spec/securityContext/runAsNonRoot", tpl(w)))
                        .and_then(Value::as_bool)
                })
                == Some(true);
            let root_user = sc.and_then(|s| s.get("runAsUser")).and_then(Value::as_u64) == Some(0)
                || w.pointer(&format!("{}/spec/securityContext/runAsUser", tpl(w)))
                    .and_then(Value::as_u64)
                    == Some(0);
            if !non_root || root_user {
                out.push(format!("{at}: must run as non-root"));
            }
            for res in ["cpu", "memory"] {
                if c.pointer(&format!("/resources/limits/{res}")).is_none() {
                    out.push(format!("{at}: no {res} limit"));
                }
            }
            for e in c.get("env").and_then(Value::as_array).into_iter().flatten() {
                let en = e.get("name").and_then(Value::as_str).unwrap_or("");
                if e.get("value").is_some() && secret_like(en) {
                    out.push(format!(
                        "{at}: env {en} holds a secret value in the manifest"
                    ));
                }
                if component(w).as_deref() == Some("worker") && database_setting(en) {
                    out.push(format!(
                        "{at}: the worker may not see the database setting {en}"
                    ));
                }
            }
            if component(w).as_deref() == Some("worker")
                && c.get("envFrom")
                    .and_then(Value::as_array)
                    .is_some_and(|entries| !entries.is_empty())
            {
                out.push(format!(
                    "{at}: the worker may not import unknown settings through envFrom"
                ));
            }
        }
        if w.pointer(&format!("{}/spec/automountServiceAccountToken", tpl(w)))
            .and_then(Value::as_bool)
            != Some(false)
        {
            out.push(format!("{id}: automountServiceAccountToken must be false"));
        }
        if kind(w) == "CronJob" {
            if w.pointer("/spec/concurrencyPolicy").and_then(Value::as_str) != Some("Forbid") {
                out.push(format!(
                    "{id}: concurrencyPolicy must be Forbid, so two runs never overlap"
                ));
            }
            let restart = w
                .pointer(&format!("{}/spec/restartPolicy", tpl(w)))
                .and_then(Value::as_str);
            if !matches!(restart, Some("OnFailure" | "Never")) {
                out.push(format!("{id}: restartPolicy must be OnFailure or Never"));
            }
            let fields = w
                .pointer("/spec/schedule")
                .and_then(Value::as_str)
                .map(|t| t.split_whitespace().count());
            if fields != Some(5) {
                out.push(format!("{id}: the schedule must have five fields"));
            }
        }
        let secrets = secret_names(w);
        if secrets.len() > 1 {
            out.push(format!(
                "{id}: mounts more than one Secret ({}), and a workload gets only its own",
                secrets.join(", ")
            ));
        }
        secrets_by_workload.push((id.clone(), secrets));
    }
    for (i, (a, sa)) in secrets_by_workload.iter().enumerate() {
        for (b, sb) in &secrets_by_workload[i + 1..] {
            for s in sa.iter().filter(|s| sb.contains(s)) {
                out.push(format!("{a} and {b} share the Secret {s}"));
            }
        }
    }

    // The worker and the database.
    let worker_policies: Vec<&&Value> = policies.iter().filter(|p| selects(p, "worker")).collect();
    let worker_egress_ok = worker_policies.iter().any(|p| {
        p.pointer("/spec/policyTypes")
            .and_then(Value::as_array)
            .is_some_and(|t| t.iter().any(|x| x == "Egress"))
            && p.pointer("/spec/egress").is_some()
    });
    if workloads
        .iter()
        .any(|w| component(w).as_deref() == Some("worker"))
    {
        if !worker_egress_ok {
            out.push("no network policy limits the worker's egress".into());
        }
        for p in &worker_policies {
            for rule in p
                .pointer("/spec/egress")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if allows_port(rule, u64::from(DB_PORT)) {
                    out.push(format!(
                        "NetworkPolicy {} lets the worker open the database port",
                        name(p)
                    ));
                }
            }
        }
    }
    let default_deny = |namespace_name: &str| {
        policies.iter().any(|p| {
            namespace(p) == namespace_name
                && p.pointer("/spec/podSelector")
                    .and_then(Value::as_object)
                    .is_some_and(|o| o.is_empty())
                && p.pointer("/spec/policyTypes")
                    .and_then(Value::as_array)
                    .is_some_and(|t| {
                        t.iter().any(|x| x == "Ingress") && t.iter().any(|x| x == "Egress")
                    })
                && p.pointer("/spec/ingress").is_none()
                && p.pointer("/spec/egress").is_none()
        })
    };
    for namespace_name in workloads
        .iter()
        .map(|w| namespace(w))
        .collect::<std::collections::BTreeSet<_>>()
    {
        if !default_deny(namespace_name) {
            out.push(format!("there is no default-deny network policy for ingress and egress in namespace {namespace_name}"));
        }
    }
    if workloads
        .iter()
        .any(|w| component(w).as_deref() == Some("db"))
    {
        let db_in: Vec<&&Value> = policies
            .iter()
            .filter(|p| {
                selects(p, "db")
                    && p.pointer("/spec/policyTypes")
                        .and_then(Value::as_array)
                        .is_some_and(|t| t.iter().any(|x| x == "Ingress"))
                    && p.pointer("/spec/ingress")
                        .and_then(Value::as_array)
                        .is_some_and(|rules| !rules.is_empty())
            })
            .collect();
        if db_in.is_empty() {
            out.push("no network policy limits who may reach the database".into());
        }
        for p in db_in {
            for rule in p
                .pointer("/spec/ingress")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let from = rule.get("from").and_then(Value::as_array);
                let only_frontend = from.is_some_and(|f| {
                    !f.is_empty()
                        && f.iter().all(|s| {
                            s.get("podSelector").is_some_and(|ps| {
                                matches_component(ps, "frontend") || matches_component(ps, "job")
                            }) && s.get("namespaceSelector").is_none()
                                && s.get("ipBlock").is_none()
                        })
                });
                if !only_frontend {
                    out.push(format!("NetworkPolicy {} lets something other than the frontend and its own jobs reach the database", name(p)));
                }
            }
        }
    }
    for d in docs.iter().filter(|d| kind(d) == "Service") {
        let is_db = d
            .pointer("/spec/selector")
            .is_some_and(|s| s.get(COMPONENT_LABEL).and_then(Value::as_str) == Some("db"));
        let ty = d
            .pointer("/spec/type")
            .and_then(Value::as_str)
            .unwrap_or("ClusterIP");
        if is_db && ty != "ClusterIP" {
            out.push(format!("Service {} exposes the database as {ty}", name(d)));
        }
    }
    let database_services: Vec<&str> = docs
        .iter()
        .filter(|d| kind(d) == "Service")
        .filter(|d| {
            d.pointer("/spec/selector")
                .and_then(|s| s.get(COMPONENT_LABEL))
                .and_then(Value::as_str)
                == Some("db")
        })
        .filter_map(|d| d.pointer("/metadata/name").and_then(Value::as_str))
        .collect();
    if docs.iter().any(|d| {
        kind(d) == "Ingress"
            && d.pointer("/spec/rules")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .flat_map(|rule| {
                    rule.pointer("/http/paths")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                })
                .chain(d.pointer("/spec/defaultBackend").into_iter())
                .any(|path| {
                    path.pointer("/backend/service/name")
                        .or_else(|| path.pointer("/service/name"))
                        .and_then(Value::as_str)
                        .is_some_and(|n| database_services.contains(&n))
                })
    }) {
        out.push("an Ingress points at the database".into());
    }

    // The frontend is replicated and spread.
    for w in workloads
        .iter()
        .filter(|w| component(w).as_deref() == Some("frontend"))
    {
        let replicas = w
            .pointer("/spec/replicas")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        if replicas < 2 {
            out.push(format!(
                "{} runs {replicas} replica(s), and the frontend needs at least two",
                name(w)
            ));
        }
        let spread = w
            .pointer("/spec/template/spec/topologySpreadConstraints")
            .and_then(Value::as_array)
            .is_some_and(|c| {
                c.iter().any(|x| {
                    x.get("topologyKey").and_then(Value::as_str) == Some("kubernetes.io/hostname")
                        && x.get("whenUnsatisfiable").and_then(Value::as_str)
                            == Some("DoNotSchedule")
                        && x.get("maxSkew").and_then(Value::as_u64) == Some(1)
                        && x.get("labelSelector")
                            .is_some_and(|s| matches_component(s, "frontend"))
                })
            });
        let anti = w
            .pointer("/spec/template/spec/affinity/podAntiAffinity/requiredDuringSchedulingIgnoredDuringExecution")
            .and_then(Value::as_array)
            .is_some_and(|terms| terms.iter().any(|term| {
                term.get("topologyKey").and_then(Value::as_str) == Some("kubernetes.io/hostname")
                    && term.get("labelSelector").is_some_and(|s| matches_component(s, "frontend"))
            }));
        if !spread && !anti {
            out.push(format!("{} lets its replicas share a node", name(w)));
        }
    }
    out
}

pub fn cli(
    args: &[String],
    read_file: &dyn Fn(&str) -> Result<String, String>,
) -> Result<String, (i32, String)> {
    match args.first().map(String::as_str) {
        Some("emit") => {
            let mut spec = Spec {
                app: String::new(),
                frontend_image: String::new(),
                worker_image: String::new(),
                db_image: String::new(),
                frontend_replicas: 2,
                api_port: 8080,
            };
            let mut it = args[1..].iter();
            while let Some(flag) = it.next() {
                let mut value = |n: &str| it.next().cloned().ok_or_else(|| (2, format!("{n} needs a value")));
                match flag.as_str() {
                    "--app" => spec.app = value("--app")?,
                    "--frontend-image" => spec.frontend_image = value("--frontend-image")?,
                    "--worker-image" => spec.worker_image = value("--worker-image")?,
                    "--db-image" => spec.db_image = value("--db-image")?,
                    "--replicas" => spec.frontend_replicas = value("--replicas")?.parse().map_err(|_| (2, "--replicas must be a whole number".to_string()))?,
                    "--port" => spec.api_port = value("--port")?.parse().map_err(|_| (2, "--port must be a number".to_string()))?,
                    other => return Err((2, format!("unknown option {other}"))),
                }
            }
            let docs = generate(&spec).map_err(|e| (2, e))?;
            let findings = check(&docs);
            if !findings.is_empty() {
                return Err((2, format!("internal error: the generated manifests break their own rules: {}", findings[0])));
            }
            to_yaml(&docs).map_err(|e| (2, e))
        }
        Some("check") => {
            let path = args.get(1).ok_or((2, "usage: melt manifests check <file>".to_string()))?;
            let text = read_file(path).map_err(|e| (2, e))?;
            let docs = parse(&text).map_err(|e| (2, format!("{path}: {e}")))?;
            let findings = check(&docs);
            if findings.is_empty() {
                Ok(format!("{path}: {} resources, no findings\n", docs.len()))
            } else {
                Err((1, findings.iter().map(|f| format!("error: {f}")).collect::<Vec<_>>().join("\n")))
            }
        }
        _ => Err((2, "usage: melt manifests emit --app NAME --frontend-image REF --worker-image REF --db-image REF | melt manifests check FILE".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D1: &str = "registry.example.com/app/frontend@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const D2: &str = "registry.example.com/app/worker@sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const D3: &str = "registry.example.com/app/db@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn spec() -> Spec {
        Spec {
            app: "acme".into(),
            frontend_image: D1.into(),
            worker_image: D2.into(),
            db_image: D3.into(),
            frontend_replicas: 2,
            api_port: 8080,
        }
    }

    fn docs() -> Vec<Value> {
        generate(&spec()).unwrap()
    }

    fn cont(d: &mut [Value]) -> &mut Value {
        &mut find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]["containers"][0]
    }

    fn wpod(d: &mut [Value]) -> &mut Value {
        &mut find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]
    }

    fn pod_named<'a>(d: &'a mut [Value], n: &str) -> &'a mut Value {
        &mut find(d, "Deployment", n)["spec"]["template"]["spec"]
    }

    fn find<'a>(d: &'a mut [Value], k: &str, n: &str) -> &'a mut Value {
        d.iter_mut()
            .find(|x| kind(x) == k && name(x) == n)
            .unwrap_or_else(|| panic!("{k} {n}"))
    }

    /// Break one thing in the generated set and require exactly the expected finding.
    fn breaks(label: &str, edit: impl Fn(&mut Vec<Value>), want: &str) {
        let mut d = docs();
        edit(&mut d);
        let f = check(&d);
        assert!(
            f.iter().any(|m| m.contains(want)),
            "{label}: wanted {want:?} in {f:?}"
        );
        assert_eq!(f.len(), 1, "{label}: one defect gives one finding: {f:?}");
    }

    #[test]
    fn the_generated_set_passes_and_survives_a_yaml_round_trip() {
        let d = docs();
        assert_eq!(check(&d), Vec::<String>::new());
        let text = to_yaml(&d).unwrap();
        assert_eq!(
            text.matches("\n---\n").count() + usize::from(text.starts_with("---")),
            d.len() - 1 + usize::from(text.starts_with("---"))
        );
        let back = parse(&text).unwrap();
        assert_eq!(back.len(), d.len());
        assert_eq!(check(&back), Vec::<String>::new());
        assert_eq!(back, d, "nothing is lost or changed in YAML");
    }

    #[test]
    fn digests_are_the_only_image_form_accepted() {
        let hex = "a".repeat(64);
        assert!(is_digest_ref(&format!("reg.io/a/b@sha256:{hex}")));
        assert!(is_digest_ref(&format!("reg.io:5000/a/b@sha256:{hex}")));
        for bad in [
            "reg.io/a/b:latest".to_string(),
            "reg.io/a/b".to_string(),
            format!("reg.io/a/b:1.2@sha256:{hex}"),
            format!("@sha256:{hex}"),
            format!("reg.io/a/b@sha256:{}", "a".repeat(63)),
            format!("reg.io/a/b@sha256:{}", "A".repeat(64)),
            format!("reg.io/a/b@sha256:{}", "g".repeat(64)),
            format!("reg.io/a b@sha256:{hex}"),
            format!("reg.io/a/b@sha512:{hex}"),
            format!("reg.io/a/@sha256:{hex}"),
        ] {
            assert!(!is_digest_ref(&bad), "{bad}");
        }
    }

    #[test]
    fn generation_refuses_bad_input() {
        let mut s = spec();
        s.frontend_image = "reg.io/a:latest".into();
        assert!(generate(&s).unwrap_err().contains("frontend image"));
        let mut s = spec();
        s.db_image = "x".into();
        assert!(generate(&s).unwrap_err().contains("db image"));
        let mut s = spec();
        s.worker_image = "x".into();
        assert!(generate(&s).unwrap_err().contains("worker image"));
        let mut s = spec();
        s.frontend_replicas = 1;
        assert!(generate(&s).unwrap_err().contains("two replicas"));
        for bad in ["", "Acme", "1acme", "acme-", "a b", "a/b", &"x".repeat(41)] {
            let mut s = spec();
            s.app = bad.into();
            assert!(generate(&s).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_workload_has_its_own_service_account_secret_and_identity() {
        let d = docs();
        let names: Vec<String> = d
            .iter()
            .filter(|x| is_workload(x))
            .map(|w| secret_names(w).join(","))
            .collect();
        assert_eq!(
            names,
            [
                "acme-frontend-secrets",
                "acme-worker-secrets",
                "acme-db-secrets",
                "acme-job-flags-flip-secrets",
                "acme-job-queue-sweep-secrets"
            ]
        );
    }

    #[test]
    fn each_image_rule_finds_its_defect() {
        breaks(
            "tag",
            |d| {
                d.iter_mut()
                    .filter(|x| name(x) == "acme-frontend" && kind(x) == "Deployment")
                    .for_each(|w| {
                        w["spec"]["template"]["spec"]["containers"][0]["image"] =
                            json!("reg.io/a:latest")
                    })
            },
            "not an immutable digest",
        );
    }

    #[test]
    fn each_probe_rule_finds_its_defect() {
        breaks(
            "no liveness",
            |d| {
                find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]["containers"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("livenessProbe");
            },
            "no liveness probe",
        );
        breaks(
            "no readiness",
            |d| {
                find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]["containers"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("readinessProbe");
            },
            "no readiness probe",
        );
        breaks(
            "same path",
            |d| {
                find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]["containers"][0]
                    ["livenessProbe"]["httpGet"]["path"] = json!("/ready");
            },
            "liveness probe",
        );
        breaks(
            "deep liveness",
            |d| {
                find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]["containers"][0]
                    ["livenessProbe"]["httpGet"]["path"] = json!("/health/deep");
            },
            "liveness probe",
        );
        breaks(
            "same path elsewhere",
            |d| {
                let c = &mut find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]
                    ["containers"][0];
                c["livenessProbe"]["httpGet"]["path"] = json!("/ping");
                c["readinessProbe"]["httpGet"]["path"] = json!("/ping");
            },
            "liveness probe",
        );
    }

    #[test]
    fn each_container_hardening_rule_finds_its_defect() {
        breaks(
            "escalation",
            |d| cont(d)["securityContext"]["allowPrivilegeEscalation"] = json!(true),
            "allowPrivilegeEscalation",
        );
        breaks(
            "writable fs",
            |d| cont(d)["securityContext"]["readOnlyRootFilesystem"] = json!(false),
            "readOnlyRootFilesystem",
        );
        breaks(
            "caps kept",
            |d| cont(d)["securityContext"]["capabilities"]["drop"] = json!([]),
            "capabilities",
        );
        breaks(
            "caps added",
            |d| cont(d)["securityContext"]["capabilities"]["add"] = json!(["NET_ADMIN"]),
            "capabilities",
        );
        breaks(
            "privileged",
            |d| cont(d)["securityContext"]["privileged"] = json!(true),
            "privileged",
        );
        // With no security context at all, each of the three container rules speaks.
        let mut d = docs();
        cont(&mut d)
            .as_object_mut()
            .unwrap()
            .remove("securityContext");
        let f = check(&d);
        for want in [
            "allowPrivilegeEscalation",
            "readOnlyRootFilesystem",
            "capabilities",
        ] {
            assert!(f.iter().any(|m| m.contains(want)), "{want}: {f:?}");
        }
        assert_eq!(f.len(), 3, "{f:?}");
    }

    #[test]
    fn root_and_missing_limits_and_tokens_are_found() {
        breaks(
            "not non-root",
            |d| wpod(d)["securityContext"]["runAsNonRoot"] = json!(false),
            "non-root",
        );
        breaks(
            "uid zero",
            |d| wpod(d)["securityContext"]["runAsUser"] = json!(0),
            "non-root",
        );
        breaks(
            "no cpu limit",
            |d| {
                wpod(d)["containers"][0]["resources"]["limits"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cpu");
            },
            "no cpu limit",
        );
        breaks(
            "no memory limit",
            |d| {
                wpod(d)["containers"][0]["resources"]["limits"]
                    .as_object_mut()
                    .unwrap()
                    .remove("memory");
            },
            "no memory limit",
        );
        breaks(
            "token mounted",
            |d| wpod(d)["automountServiceAccountToken"] = json!(true),
            "automountServiceAccountToken",
        );
        breaks(
            "token unset",
            |d| {
                wpod(d)
                    .as_object_mut()
                    .unwrap()
                    .remove("automountServiceAccountToken");
            },
            "automountServiceAccountToken",
        );
    }

    #[test]
    fn each_secret_rule_finds_its_defect() {
        breaks(
            "shared secret",
            |d| {
                pod_named(d, "acme-worker")["volumes"][0]["secret"]["secretName"] =
                    json!("acme-frontend-secrets")
            },
            "share the Secret acme-frontend-secrets",
        );
        breaks(
            "two secrets",
            |d| {
                pod_named(d, "acme-worker")["volumes"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "x", "secret": {"secretName": "acme-extra-secrets"}}))
            },
            "mounts more than one Secret",
        );
        breaks(
            "inline secret",
            |d| {
                pod_named(d, "acme-worker")["containers"][0]["env"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "API_TOKEN", "value": "abc"}))
            },
            "holds a secret value",
        );
        breaks(
            "inline password",
            |d| {
                pod_named(d, "acme-frontend")["containers"][0]["env"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "db-password", "value": "abc"}))
            },
            "holds a secret value",
        );
        // A value from a Secret reference is fine when it is the workload's own.
        let mut d = docs();
        pod_named(&mut d, "acme-worker")["containers"][0]["env"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "API_TOKEN", "valueFrom": {"secretKeyRef": {"name": "acme-worker-secrets", "key": "token"}}}));
        assert_eq!(check(&d), Vec::<String>::new());
        // An envFrom of another workload's Secret is caught.
        let mut d = docs();
        pod_named(&mut d, "acme-worker")["containers"][0]["envFrom"] =
            json!([{"secretRef": {"name": "acme-frontend-secrets"}}]);
        let f = check(&d);
        assert!(
            f.iter().any(|m| m.contains("more than one Secret"))
                && f.iter().any(|m| m.contains("share")),
            "{f:?}"
        );
        let mut d = docs();
        pod_named(&mut d, "acme-worker")["containers"][0]["envFrom"] =
            json!([{"secretRef": {"name": "acme-worker-secrets"}}]);
        assert!(check(&d)
            .iter()
            .any(|m| m.contains("unknown settings through envFrom")));
    }

    #[test]
    fn the_worker_cannot_see_a_database_setting_or_open_the_database_port() {
        for setting in [
            "DATABASE_URL",
            "PGHOST",
            "POSTGRES_PASSWORD_FILE",
            "DB_HOST",
            "APP_DB",
            "DBURL",
            "DBHOST",
            "DSN",
            "PGSSLMODE",
        ] {
            let mut d = docs();
            wpod(&mut d)["containers"][0]["env"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": setting, "valueFrom": {"secretKeyRef": {"name": "acme-worker-secrets", "key": "x"}}}));
            let f = check(&d);
            assert!(
                f.iter()
                    .any(|m| m.contains("may not see the database setting")),
                "{setting}: {f:?}"
            );
        }
        breaks(
            "worker egress open",
            |d| {
                find(d, "NetworkPolicy", "worker-to-api-only")["spec"]["egress"][0]["ports"] =
                    json!([{"port": 5432}])
            },
            "lets the worker open the database port",
        );
        breaks(
            "worker egress all ports",
            |d| {
                find(d, "NetworkPolicy", "worker-to-api-only")["spec"]["egress"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("ports");
            },
            "lets the worker open the database port",
        );
        breaks(
            "worker unlimited",
            |d| d.retain(|x| name(x) != "worker-to-api-only"),
            "limits the worker's egress",
        );
        breaks(
            "worker ingress-only policy",
            |d| {
                find(d, "NetworkPolicy", "worker-to-api-only")["spec"]["policyTypes"] =
                    json!(["Ingress"])
            },
            "limits the worker's egress",
        );
    }

    #[test]
    fn the_database_is_reachable_from_the_frontend_only_and_never_exposed() {
        breaks(
            "no default deny",
            |d| d.retain(|x| name(x) != "default-deny"),
            "default-deny",
        );
        breaks(
            "default deny in another namespace",
            |d| find(d, "NetworkPolicy", "default-deny")["metadata"]["namespace"] = json!("other"),
            "default-deny",
        );
        breaks(
            "deny without egress",
            |d| {
                find(d, "NetworkPolicy", "default-deny")["spec"]["policyTypes"] =
                    json!(["Ingress"]);
            },
            "default-deny",
        );
        let mut d = docs();
        find(&mut d, "NetworkPolicy", "default-deny")["spec"]["ingress"] = json!([{}]);
        let findings = check(&d);
        assert!(findings.iter().any(|f| f.contains("default-deny")));
        assert!(findings
            .iter()
            .any(|f| f.contains("other than the frontend")));
        let mut d = docs();
        find(&mut d, "NetworkPolicy", "default-deny")["spec"]["egress"] = json!([{}]);
        let findings = check(&d);
        assert!(findings.iter().any(|f| f.contains("default-deny")));
        assert!(findings
            .iter()
            .any(|f| f.contains("worker open the database port")));
        breaks(
            "db from frontend in any namespace",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]
                    ["from"][0]["namespaceSelector"] = json!({});
            },
            "other than the frontend",
        );
        breaks(
            "db from frontend pods and an ip block",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]
                    ["from"][0]["ipBlock"] = json!({"cidr": "10.0.0.0/8"});
            },
            "other than the frontend",
        );
        breaks(
            "db policy gone",
            |d| d.retain(|x| name(x) != "db-ingress-from-app-only"),
            "who may reach the database",
        );
        breaks(
            "db from worker",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]
                    ["from"][0]["podSelector"]["matchLabels"][COMPONENT_LABEL] = json!("worker");
            },
            "other than the frontend",
        );
        breaks(
            "db from anywhere",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("from");
            },
            "other than the frontend",
        );
        breaks(
            "db from a namespace",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]
                    ["from"] = json!([{"namespaceSelector": {}}]);
            },
            "other than the frontend",
        );
        breaks(
            "db from a cidr",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]
                    ["from"] = json!([{"ipBlock": {"cidr": "0.0.0.0/0"}}]);
            },
            "other than the frontend",
        );
        breaks(
            "db from frontend and worker",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]["from"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"podSelector": {"matchLabels": {COMPONENT_LABEL: "worker"}}}));
            },
            "other than the frontend",
        );
        breaks(
            "db node port",
            |d| {
                find(d, "Service", "acme-db")["spec"]["type"] = json!("NodePort");
            },
            "exposes the database as NodePort",
        );
        breaks(
            "db load balancer",
            |d| {
                find(d, "Service", "acme-db")["spec"]["type"] = json!("LoadBalancer");
            },
            "exposes the database as LoadBalancer",
        );
        breaks(
            "db ingress",
            |d| {
                d.push(json!({"apiVersion": "networking.k8s.io/v1", "kind": "Ingress", "metadata": {"name": "x"}, "spec": {"rules": [{"http": {"paths": [{"backend": {"service": {"name": "acme-db"}}}]}}]}}))
            },
            "Ingress points at the database",
        );
        let mut d = docs();
        find(&mut d, "Service", "acme-db")["metadata"]["name"] = json!("postgres");
        d.push(json!({"kind": "Ingress", "spec": {"rules": [{"http": {"paths": [{"backend": {"service": {"name": "postgres"}}}]}}]}}));
        assert!(check(&d)
            .iter()
            .any(|f| f.contains("Ingress points at the database")));
        let mut d = docs();
        d.push(json!({"kind": "Ingress", "spec": {"rules": [{"host": "shop-db.example.com", "http": {"paths": [{"backend": {"service": {"name": "acme-frontend"}}}]}}]}}));
        assert!(check(&d).is_empty());
    }

    #[test]
    fn the_frontend_is_replicated_and_spread_across_nodes() {
        breaks(
            "one replica",
            |d| find(d, "Deployment", "acme-frontend")["spec"]["replicas"] = json!(1),
            "at least two",
        );
        breaks(
            "no spread",
            |d| {
                find(d, "Deployment", "acme-frontend")["spec"]["template"]["spec"]
                    .as_object_mut()
                    .unwrap()
                    .remove("topologySpreadConstraints");
            },
            "share a node",
        );
        breaks(
            "spread by zone only",
            |d| {
                find(d, "Deployment", "acme-frontend")["spec"]["template"]["spec"]
                    ["topologySpreadConstraints"][0]["topologyKey"] =
                    json!("topology.kubernetes.io/zone")
            },
            "share a node",
        );
        // Anti-affinity is an accepted alternative.
        let mut d = docs();
        let pod = &mut find(&mut d, "Deployment", "acme-frontend")["spec"]["template"]["spec"];
        pod.as_object_mut()
            .unwrap()
            .remove("topologySpreadConstraints");
        pod["affinity"] = json!({"podAntiAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": [{"topologyKey": "kubernetes.io/hostname", "labelSelector": {"matchLabels": {COMPONENT_LABEL: "frontend"}}}]}});
        assert_eq!(check(&d), Vec::<String>::new());
        let mut d = docs();
        let pod = &mut find(&mut d, "Deployment", "acme-frontend")["spec"]["template"]["spec"];
        pod.as_object_mut()
            .unwrap()
            .remove("topologySpreadConstraints");
        pod["affinity"] =
            json!({"podAntiAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": []}});
        assert!(check(&d).iter().any(|f| f.contains("share a node")));
        let mut d = docs();
        find(&mut d, "Deployment", "acme-frontend")["spec"]["template"]["spec"]
            ["topologySpreadConstraints"][0]["whenUnsatisfiable"] = json!("ScheduleAnyway");
        assert!(check(&d).iter().any(|f| f.contains("share a node")));
    }

    #[test]
    fn a_name_that_points_at_a_mounted_secret_is_not_a_secret_value() {
        for ok in [
            "MELT_SECRETS_DIR",
            "DB_PASSWORD_FILE",
            "TOKEN_PATH",
            "api-key-file",
        ] {
            assert!(!secret_like(ok), "{ok}");
        }
        for bad in [
            "API_TOKEN",
            "DB_PASSWORD",
            "client-secret",
            "PRIVATE_KEY",
            "APIKEY",
            "CREDENTIALS",
            "password_dirty",
        ] {
            assert!(secret_like(bad), "{bad}");
        }
        assert!(!secret_like("LOG_LEVEL") && !secret_like("PORT"));
    }

    fn job<'a>(d: &'a mut [Value], n: &str) -> &'a mut Value {
        find(d, "CronJob", &format!("acme-job-{n}"))
    }

    #[test]
    fn the_scheduled_jobs_are_generated_with_their_own_identity_and_no_probes() {
        let mut d = docs();
        for (name, schedule) in JOBS {
            let j = job(&mut d, name);
            assert_eq!(j["spec"]["schedule"], schedule);
            assert_eq!(j["spec"]["concurrencyPolicy"], "Forbid");
            let c = &j["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"][0];
            assert_eq!(c["args"], json!(["job", name]));
            assert!(
                c.get("livenessProbe").is_none() && c.get("readinessProbe").is_none(),
                "a job has no probes"
            );
            assert_eq!(c["image"], D1, "jobs run the app image, pinned by digest");
        }
        let sa: Vec<String> = d
            .iter()
            .filter(|x| kind(x) == "ServiceAccount")
            .map(name)
            .collect();
        assert!(
            sa.contains(&"acme-job-flags-flip".to_string())
                && sa.contains(&"acme-job-queue-sweep".to_string())
        );
    }

    #[test]
    fn a_job_is_held_to_the_same_hardening_secret_and_digest_rules() {
        fn tpl_of(d: &mut [Value]) -> &mut Value {
            &mut job(d, "flags-flip")["spec"]["jobTemplate"]["spec"]["template"]["spec"]
        }
        breaks(
            "job tag",
            |d| tpl_of(d)["containers"][0]["image"] = json!("reg.io/a:latest"),
            "not an immutable digest",
        );
        breaks(
            "job privileged",
            |d| tpl_of(d)["containers"][0]["securityContext"]["privileged"] = json!(true),
            "privileged",
        );
        breaks(
            "job writable fs",
            |d| {
                tpl_of(d)["containers"][0]["securityContext"]["readOnlyRootFilesystem"] =
                    json!(false)
            },
            "readOnlyRootFilesystem",
        );
        breaks(
            "job root",
            |d| tpl_of(d)["securityContext"]["runAsUser"] = json!(0),
            "non-root",
        );
        breaks(
            "job no cpu limit",
            |d| {
                tpl_of(d)["containers"][0]["resources"]["limits"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cpu");
            },
            "no cpu limit",
        );
        breaks(
            "job token",
            |d| tpl_of(d)["automountServiceAccountToken"] = json!(true),
            "automountServiceAccountToken",
        );
        breaks(
            "job shares a secret",
            |d| tpl_of(d)["volumes"][0]["secret"]["secretName"] = json!("acme-frontend-secrets"),
            "share the Secret acme-frontend-secrets",
        );
        breaks(
            "job inline secret",
            |d| {
                tpl_of(d)["containers"][0]["env"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "API_TOKEN", "value": "x"}))
            },
            "holds a secret value",
        );
    }

    #[test]
    fn a_job_may_not_overlap_itself_restart_forever_or_run_on_a_broken_schedule() {
        breaks(
            "allow overlap",
            |d| job(d, "flags-flip")["spec"]["concurrencyPolicy"] = json!("Allow"),
            "concurrencyPolicy",
        );
        breaks(
            "replace overlap",
            |d| job(d, "flags-flip")["spec"]["concurrencyPolicy"] = json!("Replace"),
            "concurrencyPolicy",
        );
        breaks(
            "no policy",
            |d| {
                job(d, "flags-flip")["spec"]
                    .as_object_mut()
                    .unwrap()
                    .remove("concurrencyPolicy");
            },
            "concurrencyPolicy",
        );
        breaks(
            "always restart",
            |d| {
                job(d, "flags-flip")["spec"]["jobTemplate"]["spec"]["template"]["spec"]
                    ["restartPolicy"] = json!("Always")
            },
            "restartPolicy",
        );
        breaks(
            "no restart policy",
            |d| {
                job(d, "flags-flip")["spec"]["jobTemplate"]["spec"]["template"]["spec"]
                    .as_object_mut()
                    .unwrap()
                    .remove("restartPolicy");
            },
            "restartPolicy",
        );
        breaks(
            "bad schedule",
            |d| job(d, "flags-flip")["spec"]["schedule"] = json!("every hour"),
            "five fields",
        );
        breaks(
            "six fields",
            |d| job(d, "flags-flip")["spec"]["schedule"] = json!("0 0 * * * *"),
            "five fields",
        );
        breaks(
            "no schedule",
            |d| {
                job(d, "flags-flip")["spec"]
                    .as_object_mut()
                    .unwrap()
                    .remove("schedule");
            },
            "five fields",
        );
        // Never is accepted as well as OnFailure.
        let mut d = docs();
        job(&mut d, "flags-flip")["spec"]["jobTemplate"]["spec"]["template"]["spec"]
            ["restartPolicy"] = json!("Never");
        assert_eq!(check(&d), Vec::<String>::new());
    }

    #[test]
    fn job_pods_reach_the_database_and_nothing_routes_traffic_to_them() {
        let d = docs();
        let policy = d
            .iter()
            .find(|x| name(x) == "db-ingress-from-app-only")
            .unwrap();
        let from = policy["spec"]["ingress"][0]["from"].as_array().unwrap();
        assert_eq!(from.len(), 2, "the frontend and the jobs, and nobody else");
        assert!(d.iter().any(|x| name(x) == "job-to-db-and-dns"));
        // No Service selects job pods, so a request can never land on one.
        for svc in d.iter().filter(|x| kind(x) == "Service") {
            assert_ne!(
                svc["spec"]["selector"][COMPONENT_LABEL],
                "job",
                "{}",
                name(svc)
            );
        }
        // A worker entry next to the jobs is still refused.
        breaks(
            "worker joins the db policy",
            |d| {
                find(d, "NetworkPolicy", "db-ingress-from-app-only")["spec"]["ingress"][0]["from"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"podSelector": {"matchLabels": {COMPONENT_LABEL: "worker"}}}));
            },
            "other than the frontend and its own jobs",
        );
    }

    #[test]
    fn a_workload_with_no_containers_and_an_empty_set_are_findings() {
        breaks(
            "no containers",
            |d| {
                find(d, "Deployment", "acme-worker")["spec"]["template"]["spec"]["containers"] =
                    json!([])
            },
            "no containers",
        );
        assert!(check(&[])
            .iter()
            .any(|finding| finding.contains("no supported workloads")));
    }

    #[test]
    fn pods_jobs_daemonsets_and_init_containers_are_checked() {
        for workload_kind in ["Pod", "Job", "DaemonSet"] {
            let bad = if workload_kind == "Pod" {
                json!({"kind": workload_kind, "metadata": {"name": "bad"}, "spec": {"containers": [{"name": "x", "image": D1, "securityContext": {"privileged": true, "runAsUser": 0}}]}})
            } else {
                json!({"kind": workload_kind, "metadata": {"name": "bad"}, "spec": {"template": {"spec": {"containers": [{"name": "x", "image": D1, "securityContext": {"privileged": true, "runAsUser": 0}}]}}}})
            };
            assert!(
                check(&[bad])
                    .iter()
                    .any(|finding| finding.contains("privileged")),
                "{workload_kind}"
            );
        }
        let mut set = docs();
        let init = cont(&mut set).clone();
        let pod = wpod(&mut set);
        pod["initContainers"] = json!([init]);
        pod["initContainers"][0]["securityContext"]["privileged"] = json!(true);
        assert!(check(&set)
            .iter()
            .any(|finding| finding.contains("privileged")));
    }

    #[test]
    fn broad_policy_selectors_and_ports_are_findings() {
        let mut set = docs();
        let policy = find(&mut set, "NetworkPolicy", "worker-to-api-only");
        policy["spec"]["podSelector"] = json!({});
        policy["spec"]["egress"] = json!([{}]);
        assert!(check(&set)
            .iter()
            .any(|finding| finding.contains("worker open the database port")));
        for ports in [
            json!([]),
            json!([{"protocol": "TCP"}]),
            json!([{"port": 5000, "endPort": 6000}]),
        ] {
            let mut set = docs();
            find(&mut set, "NetworkPolicy", "worker-to-api-only")["spec"]["egress"][0]["ports"] =
                ports;
            assert!(check(&set)
                .iter()
                .any(|finding| finding.contains("worker open the database port")));
        }
    }

    #[test]
    fn missing_component_labels_and_list_wrappers_fail_closed() {
        let mut set = docs();
        find(&mut set, "Deployment", "acme-worker")["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove(COMPONENT_LABEL);
        assert!(check(&set)
            .iter()
            .any(|finding| finding.contains("missing") && finding.contains(COMPONENT_LABEL)));
        assert!(
            check(&[json!({"kind": "ConfigMap", "metadata": {"name": "only-config"}})])
                .iter()
                .any(|finding| finding.contains("no supported workloads"))
        );
        assert!(check(&[json!({"kind": "List", "items": docs()})])
            .iter()
            .any(|finding| finding.contains("kind: List")));
    }

    #[test]
    fn the_command_line_emits_valid_manifests_and_checks_files() {
        let args: Vec<String> = [
            "emit",
            "--app",
            "acme",
            "--frontend-image",
            D1,
            "--worker-image",
            D2,
            "--db-image",
            D3,
            "--replicas",
            "3",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let text = cli(&args, &|_| Err("no files".into())).unwrap();
        let docs = parse(&text).unwrap();
        assert_eq!(
            find(&mut docs.clone(), "Deployment", "acme-frontend")["spec"]["replicas"],
            3
        );
        let ok = cli(&["check".into(), "m.yaml".into()], &|_| Ok(text.clone())).unwrap();
        assert!(ok.contains("no findings"), "{ok}");
        let broken = text.replace(
            "readOnlyRootFilesystem: true",
            "readOnlyRootFilesystem: false",
        );
        let (code, msg) =
            cli(&["check".into(), "m.yaml".into()], &|_| Ok(broken.clone())).unwrap_err();
        assert_eq!(code, 1);
        assert!(msg.contains("readOnlyRootFilesystem"), "{msg}");
        for (bad, want) in [
            (vec!["emit", "--app", "acme"], "by digest"),
            (vec!["emit", "--bogus"], "unknown option"),
            (vec!["emit", "--app"], "needs a value"),
            (vec!["check"], "usage"),
            (vec!["nope"], "usage"),
            (vec!["emit", "--replicas", "x"], "--replicas must"),
        ] {
            let args: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
            let (code, msg) = cli(&args, &|_| Err("x".into())).unwrap_err();
            assert_eq!(code, 2);
            assert!(msg.contains(want), "{bad:?}: {msg}");
        }
        let (code, msg) = cli(&["check".into(), "gone.yaml".into()], &|_| {
            Err("cannot read gone.yaml".into())
        })
        .unwrap_err();
        assert_eq!((code, msg.as_str()), (2, "cannot read gone.yaml"));
        let (code, _) = cli(&["check".into(), "bad.yaml".into()], &|_| {
            Ok("a: [unclosed".into())
        })
        .unwrap_err();
        assert_eq!(code, 2);
    }
}
