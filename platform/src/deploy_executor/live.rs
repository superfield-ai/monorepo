//! Live traffic and health for customer deployments (feature `platform-deploy-live-traffic-and-health`; see
//! `platform/docs/architecture.md`, "Live traffic, telemetry and health of customer deployments").
//!
//! What this adds to the deployment executor:
//!
//! - **Telemetry enrollment.** Every service that declares the `collector` egress is enrolled as an incarnation of
//!   the application's telemetry deployment before it starts. Its ingest token is made here, kept in a 0600 file
//!   (so a repeated start sends the same body), stored only as a SHA-256 in Postgres by the enroller, and handed
//!   to the service in `OTEL_EXPORTER_OTLP_*` variables. The token names one tenant, project, deployment and
//!   incarnation, so the receiver in `telemetry.rs` attributes every row on the server side.
//! - **Health after promotion.** The worker's monitor observes the promoted generation. A service that is not
//!   running, or has a probe that is not healthy, counts as a failed check. The checks are written to a health
//!   document the public API reads.
//! - **Automatic rollback.** After `unhealthy_checks_before_rollback` failed checks in a row the route is
//!   suspended at once, so the failed version stops serving before anything else happens. The failed generation
//!   is stopped, the recorded rollback target is started as a restored copy, and the route moves to it when it is
//!   ready. With no target, or when the restore fails, the route stays suspended. A failed health check never
//!   leaves the new version serving.
//! - **Removal.** Removing an application, or finding that its project is gone, stops every generation, revokes
//!   the telemetry grants, deletes the route and releases the domain claim.
//! - **The edge's lookup.** [`resolve`] maps a Host to the upstream of the promoted route. It is the check the
//!   customer edge (`live_traffic.rs`) makes on every request.

use std::net::SocketAddr;
use std::time::Duration;

use super::*;

/// The most failed checks in a row a policy may ask for.
pub(super) const MAX_UNHEALTHY_CHECKS: u32 = 100;
/// What the health document says about its own evidence.
const EVIDENCE: &str =
    "advisory: fixture tier, developer uid. The provider's observation is the health check. \
No real container ran and no real network carried traffic.";

/// Where a deployed incarnation's ingest grant is made and revoked. Postgres holds the real one (`telemetry.rs`).
pub trait TelemetryEnroller: Send + Sync {
    /// Record `incarnation` of the project's telemetry deployment `deployment`, with the token whose SHA-256 is
    /// `token_sha256`. A repeat with the same arguments changes nothing.
    fn enroll(
        &self,
        tenant: &str,
        project: &str,
        deployment: &str,
        incarnation: &str,
        token_sha256: &str,
    ) -> Result<(), String>;
    /// Revoke the grant of one incarnation. A repeat, or an incarnation never enrolled, is harmless.
    fn revoke(
        &self,
        tenant: &str,
        project: &str,
        deployment: &str,
        incarnation: &str,
    ) -> Result<(), String>;
    /// Whether the project still exists in the tenant.
    fn project_exists(&self, tenant: &str, project: &str) -> Result<bool, String>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RollbackState {
    from_generation: u64,
    to_generation: u64,
    restore_n: u32,
    restore: Vec<Svc>,
    started_unix: u64,
    reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct HealthState {
    failures: u32,
    /// The last rollback, for the health document.
    rollback: Option<Value>,
}

/// Where the edge sends a request for a Host.
#[derive(Debug, Clone, PartialEq)]
pub struct Upstream {
    pub addr: SocketAddr,
    pub tenant_id: String,
    pub project_id: String,
    pub app: String,
    pub generation: u64,
}

/// A Host header as a domain name, or nothing.
fn domain_of(host: &str) -> Option<String> {
    let host = host.trim();
    // An IPv6 literal and a userinfo are never a customer domain.
    if host.starts_with('[') || host.contains('@') {
        return None;
    }
    let name = host.split(':').next()?.trim_end_matches('.').to_lowercase();
    let ok = !name.is_empty()
        && name.len() <= 253
        && name
            .split('.')
            .all(|l| !l.is_empty() && l.len() <= 63 && is_label(l));
    ok.then_some(name)
}

/// The upstream a request for `host` goes to, or the status and code the edge answers instead. Nothing is cached:
/// the route record, the domain claim and the upstream are read on every request, so a rollback, a suspension and a
/// released claim take effect at once.
pub fn resolve(root: &Path, upstreams: &Path, host: &str) -> Result<Upstream, (u16, &'static str)> {
    let Some(domain) = domain_of(host) else {
        return Err((400, "bad_host"));
    };
    let base = root.join("deployments");
    let route: RouteRecord = match fs::read(base.join("routes").join(format!("{domain}.json"))) {
        Ok(b) => serde_json::from_slice(&b).map_err(|_| (502, "route_unreadable"))?,
        Err(_) => return Err((404, "no_route")),
    };
    // One organisation owns a domain. The claim must still be held by the route's own application.
    let claim: Value = fs::read(base.join("domains").join(format!("{domain}.json")))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    if claim["tenant_id"] != route.tenant_id.as_str()
        || claim["project_id"] != route.project_id.as_str()
        || claim["app"] != route.app.as_str()
    {
        return Err((421, "domain_not_claimed"));
    }
    if route.suspended.is_some() {
        return Err((503, "deployment_unavailable"));
    }
    if !safe_id(&route.service) {
        return Err((502, "route_unreadable"));
    }
    let addr = fs::read_to_string(upstreams.join(&route.service))
        .ok()
        .and_then(|t| t.trim().parse::<SocketAddr>().ok())
        .ok_or((502, "no_upstream"))?;
    Ok(Upstream {
        addr,
        tenant_id: route.tenant_id,
        project_id: route.project_id,
        app: route.app,
        generation: route.generation,
    })
}

impl DeployExecutor {
    // ---- wiring ----

    /// Give the executor its telemetry enroller. It is set once, after the worker opens its database.
    pub fn set_enroller(&self, e: Arc<dyn TelemetryEnroller>) {
        let _ = self.enroller.set(e);
    }

    /// The origin that deployed services send OTLP to (`https://platform.example`), with no path.
    pub fn with_telemetry_endpoint(mut self, origin: String) -> DeployExecutor {
        self.telemetry_endpoint = Some(origin);
        self
    }

    /// Check the health of every promoted application every `every`, for as long as the worker lives.
    pub fn spawn_monitor(self: &Arc<Self>, every: Duration) {
        let me = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(every);
            me.monitor_once();
        });
    }

    // ---- telemetry enrollment ----

    fn telemetry_path(&self, provider_id: &str) -> PathBuf {
        self.base()
            .join("telemetry")
            .join(format!("{provider_id}.json"))
    }

    fn provider_id(appkey: &str, generation: u64, restore: u32, service: &str) -> String {
        if restore == 0 {
            format!("{appkey}-g{generation}-{service}")
        } else {
            format!("{appkey}-g{generation}r{restore}-{service}")
        }
    }

    /// Enroll every service of the plan that declares the `collector` egress, before it starts. A service that
    /// does not declare it gets nothing. With no enroller or no endpoint nothing is enrolled.
    pub(super) fn ensure_enrolled(
        &self,
        who: &Who,
        restore: u32,
        m: &Manifest,
    ) -> Result<(), String> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let (Some(enroller), Some(_)) = (self.enroller.get(), self.telemetry_endpoint.as_ref())
        else {
            return Ok(());
        };
        for s in m
            .services
            .iter()
            .filter(|s| s.egress.iter().any(|e| e == "collector"))
        {
            let id = Self::provider_id(who.appkey, who.generation, restore, &s.name);
            let path = self.telemetry_path(&id);
            let token = match fs::read(&path) {
                Ok(b) => serde_json::from_slice::<Value>(&b)
                    .ok()
                    .and_then(|v| v["token"].as_str().map(str::to_string))
                    .ok_or("deploy_telemetry_store_unreadable")?,
                Err(_) => {
                    let mut raw = [0u8; 32];
                    getrandom::fill(&mut raw).map_err(|_| "deploy_no_randomness".to_string())?;
                    let token = format!("pft_{}", hex::encode(raw));
                    fs::create_dir_all(path.parent().ok_or("no store")?)
                        .map_err(|e| format!("deploy_store: {e}"))?;
                    let mut f = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&path)
                        .map_err(|e| format!("deploy_store: {e}"))?;
                    f.write_all(
                        json!({"token": token, "incarnation": id})
                            .to_string()
                            .as_bytes(),
                    )
                    .and_then(|()| f.sync_all())
                    .map_err(|e| format!("deploy_store: {e}"))?;
                    token
                }
            };
            enroller.enroll(
                who.tenant,
                who.project,
                &m.name,
                &id,
                &hex::encode(Sha256::digest(token.as_bytes())),
            )?;
        }
        Ok(())
    }

    /// The variables an enrolled service gets. None for a service that was not enrolled.
    pub(super) fn telemetry_env(&self, provider_id: &str, env: &mut BTreeMap<String, String>) {
        let Some(origin) = &self.telemetry_endpoint else {
            return;
        };
        let Some(token) = fs::read(self.telemetry_path(provider_id))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["token"].as_str().map(str::to_string))
        else {
            return;
        };
        env.insert(
            "OTEL_EXPORTER_OTLP_ENDPOINT".into(),
            format!("{origin}{}", crate::telemetry::INGEST_BASE),
        );
        env.insert(
            "OTEL_EXPORTER_OTLP_HEADERS".into(),
            format!("Authorization=Bearer%20{token}"),
        );
    }

    /// Revoke the grants of `list`, for an application of `name`. A failure is logged: the grant is also revoked
    /// when its service is gone, and an unrevoked token only writes rows scoped to its own tenant.
    pub(super) fn revoke_services(&self, tenant: &str, project: &str, name: &str, list: &[Svc]) {
        let Some(enroller) = self.enroller.get() else {
            return;
        };
        for s in list {
            if !self.telemetry_path(&s.provider_id).exists() {
                continue;
            }
            if let Err(e) = enroller.revoke(tenant, project, name, &s.provider_id) {
                eprintln!("deploy: telemetry revoke {}: {e}", s.provider_id);
            }
        }
    }

    // ---- records the monitor keeps ----

    fn trail(&self, app: &App, generation: u64, event: &str, detail: &str) {
        use std::io::Write as _;
        let dir = self.base().join("audit");
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{}.jsonl", app.tenant_id)))
        {
            let line = json!({
                "at": self.now(), "project_id": app.project_id, "deployment": app.name,
                "generation": generation, "event": event, "detail": detail,
            });
            let _ = writeln!(f, "{line}");
        }
    }

    fn health_path(&self, tenant: &str, key: &str) -> PathBuf {
        self.base()
            .join("health")
            .join(tenant)
            .join(format!("{key}.json"))
    }

    fn write_health(&self, key: &str, app: &App, status: &str, rows: &[Value]) {
        let route: Option<RouteRecord> = self
            .read_json(&self.route_path(&app.domain))
            .ok()
            .flatten()
            .filter(|r: &RouteRecord| {
                r.tenant_id == app.tenant_id && r.project_id == app.project_id
            });
        let doc = json!({
            "application": app.name,
            "project_id": app.project_id,
            "domain": app.domain,
            "status": status,
            "serving": {
                "generation": app.route_generation,
                "service": route.as_ref().map(|r| r.service.clone()),
                "suspended": route.as_ref().and_then(|r| r.suspended.clone()),
            },
            "checked_unix": self.now(),
            "consecutive_failures": app.health.failures,
            "unhealthy_checks_before_rollback": self.policy.unhealthy_checks_before_rollback,
            "services": rows,
            "rollback": app.health.rollback,
            "evidence": EVIDENCE,
        });
        if let Err(e) = self.write_json(&self.health_path(&app.tenant_id, key), &doc) {
            eprintln!("deploy: health document: {e}");
        }
    }

    /// The health document of one application of the tenant's project, or what is known without one.
    pub fn health_doc(&self, tenant: &str, project: &str, name: &str) -> Option<Value> {
        let key = Self::appkey(tenant, project, name);
        let app = self.load_app(&key).ok().flatten()?;
        if app.tenant_id != tenant || app.project_id != project {
            return None;
        }
        if let Ok(Some(doc)) = self.read_json::<Value>(&self.health_path(tenant, &key)) {
            return Some(doc);
        }
        Some(json!({
            "application": app.name, "project_id": app.project_id, "domain": app.domain,
            "status": if app.removed { "removed" } else if app.route_generation.is_some() { "unobserved" } else { "not_promoted" },
            "serving": {"generation": app.route_generation},
            "services": [], "rollback": app.health.rollback, "evidence": EVIDENCE,
        }))
    }

    /// The applications of one project of the tenant.
    pub fn list_apps(&self, tenant: &str, project: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.base().join("apps")) else {
            return out;
        };
        for e in rd.flatten() {
            let Some(key) = e
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .map(str::to_string)
            else {
                continue;
            };
            let Ok(Some(app)) = self.load_app(&key) else {
                continue;
            };
            if app.tenant_id != tenant || app.project_id != project {
                continue;
            }
            if let Some(doc) = self.health_doc(tenant, project, &app.name) {
                out.push(doc);
            }
        }
        out.sort_by(|a, b| a["application"].as_str().cmp(&b["application"].as_str()));
        out
    }

    // ---- the monitor ----

    /// One pass over every application. A step that fails is logged and tried again on the next pass.
    pub fn monitor_once(&self) {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(rd) = fs::read_dir(self.base().join("apps")) else {
            return;
        };
        let keys: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_suffix(".json"))
                    .map(str::to_string)
            })
            .collect();
        for key in keys {
            if let Err(e) = self.monitor_app(&key) {
                eprintln!("deploy monitor: {key}: {e}");
            }
        }
    }

    fn monitor_app(&self, key: &str) -> Result<(), String> {
        let Some(mut app) = self.load_app(key)? else {
            return Ok(());
        };
        if app.removed {
            return Ok(());
        }
        if app.removing {
            return self.progress_removal(key, &mut app).map(|_| ());
        }
        if app.active_operation.is_some() {
            return Ok(());
        }
        // The project is gone: the application goes with it, and its domain is released.
        if let Some(enroller) = self.enroller.get() {
            if !enroller.project_exists(&app.tenant_id, &app.project_id)? {
                self.start_removal(&mut app, "project_removed");
                self.save_app(key, &app)?;
                return self.progress_removal(key, &mut app).map(|_| ());
            }
        }
        if app.rollback.is_some() {
            return self.progress_rollback(key, &mut app);
        }
        if app.route_generation.is_some() {
            return self.check_health(key, &mut app);
        }
        Ok(())
    }

    fn check_health(&self, key: &str, app: &mut App) -> Result<(), String> {
        let Some(g) = app.route_generation else {
            return Ok(());
        };
        let Some(gen) = app.generations.iter().find(|x| x.generation == g).cloned() else {
            return Ok(());
        };
        let mut bad = Vec::new();
        for s in gen.live() {
            let probe = gen
                .manifest
                .services
                .iter()
                .find(|d| d.name == s.name)
                .is_some_and(|d| d.health.is_some());
            // An observation the provider cannot give is not a failed check: the provider may be down, not the app.
            let obs = self.observe(&s.provider_id)?;
            let ok = obs.phase == JobPhase::Running
                && obs.health != AppHealth::Unhealthy
                && (!probe || obs.health == AppHealth::Healthy);
            if !ok {
                bad.push(format!("{} is {:?}/{:?}", s.name, obs.phase, obs.health));
            }
        }
        let rows = self.observed(gen.live());
        if bad.is_empty() {
            let changed = app.health.failures != 0;
            app.health.failures = 0;
            if changed {
                self.save_app(key, app)?;
            }
            self.write_health(key, app, "healthy", &rows);
            return Ok(());
        }
        app.health.failures += 1;
        self.save_app(key, app)?;
        if app.health.failures < self.policy.unhealthy_checks_before_rollback {
            self.write_health(key, app, "degraded", &rows);
            return Ok(());
        }
        // DEFEAT HOOK (test build only, `defeat.rs`): keep serving the failed version.
        if crate::defeat::on(crate::defeat::Hook::SkipPostPromotionRollback) {
            self.write_health(key, app, "unhealthy", &rows);
            return Ok(());
        }
        self.begin_rollback(key, app, &bad.join("; "))
    }

    /// Take the failed version off the route at once, then start the rollback to the recorded target.
    fn begin_rollback(&self, key: &str, app: &mut App, why: &str) -> Result<(), String> {
        let Some(from) = app.route_generation else {
            return Ok(());
        };
        let reason = format!("deploy_health_failed: {why}");
        self.set_suspended(&app.domain, Some(&reason))?;
        self.trail(app, from, "health_failed", &reason);
        let target = app
            .generations
            .iter()
            .filter(|g| g.status == "retired" && g.generation < from)
            .map(|g| g.generation)
            .max();
        let wants = app
            .generations
            .iter()
            .find(|g| g.generation == from)
            .is_some_and(|g| g.manifest.rollback.target == "previous");
        match target.filter(|_| wants) {
            Some(to) => {
                app.restores += 1;
                app.rollback = Some(RollbackState {
                    from_generation: from,
                    to_generation: to,
                    restore_n: 100 + app.restores,
                    restore: Vec::new(),
                    started_unix: self.now(),
                    reason,
                });
                self.save_app(key, app)?;
                self.trail(
                    app,
                    from,
                    "rollback_started",
                    &format!("to generation {to}"),
                );
                self.progress_rollback(key, app)
            }
            None => {
                self.trail(
                    app,
                    from,
                    "rollback_unavailable",
                    "no rollback target is recorded: the route stays suspended",
                );
                self.finish_failed_rollback(key, app, from, &reason, "no_rollback_target")
            }
        }
    }

    /// The route stays suspended and the failed generation is stopped. Nothing serves.
    fn finish_failed_rollback(
        &self,
        key: &str,
        app: &mut App,
        from: u64,
        reason: &str,
        outcome: &str,
    ) -> Result<(), String> {
        let list: Vec<Svc> = app
            .generations
            .iter()
            .find(|g| g.generation == from)
            .map(|g| g.live().to_vec())
            .unwrap_or_default();
        if !self.stop_all(&list)? {
            // Stopped on a later pass.
            app.rollback = Some(RollbackState {
                from_generation: from,
                to_generation: 0,
                restore_n: 0,
                restore: Vec::new(),
                started_unix: self.now(),
                reason: reason.into(),
            });
            self.save_app(key, app)?;
            return Ok(());
        }
        self.revoke_services(&app.tenant_id, &app.project_id, &app.name, &list);
        if let Some(g) = app.generations.iter_mut().find(|g| g.generation == from) {
            g.status = "failed".into();
        }
        app.route_generation = None;
        app.rollback = None;
        app.health.failures = 0;
        app.health.rollback = Some(json!({
            "performed": false, "from_generation": from, "reason": reason,
            "outcome": outcome, "at": self.now(),
        }));
        self.save_app(key, app)?;
        self.write_health(key, app, "suspended", &[]);
        Ok(())
    }

    /// The restore failed: its services stop, and the route stays suspended.
    fn abort_rollback(
        &self,
        key: &str,
        app: &mut App,
        from: u64,
        restore: &[Svc],
        why: String,
    ) -> Result<(), String> {
        let _ = self.stop_all(restore);
        self.trail(app, from, "rollback_failed", &why);
        app.rollback = None;
        self.finish_failed_rollback(key, app, from, &why, "restore_failed")
    }

    fn set_suspended(&self, domain: &str, reason: Option<&str>) -> Result<(), String> {
        let path = self.route_path(domain);
        if let Some(mut route) = self.read_json::<RouteRecord>(&path)? {
            route.suspended = reason.map(str::to_string);
            self.write_json(&path, &route)?;
        }
        Ok(())
    }

    fn progress_rollback(&self, key: &str, app: &mut App) -> Result<(), String> {
        let Some(mut rb) = app.rollback.clone() else {
            return Ok(());
        };
        let from = rb.from_generation;
        // A rollback that found nothing to restore only waits for the failed generation to stop.
        if rb.to_generation == 0 {
            let reason = rb.reason.clone();
            return self.finish_failed_rollback(key, app, from, &reason, "no_rollback_target");
        }
        let Some(failed) = app
            .generations
            .iter()
            .find(|g| g.generation == from)
            .cloned()
        else {
            app.rollback = None;
            return self.save_app(key, app);
        };
        let Some(prev) = app
            .generations
            .iter()
            .find(|g| g.generation == rb.to_generation)
            .cloned()
        else {
            app.rollback = None;
            return self.save_app(key, app);
        };
        // The failed generation stops first: it may hold the writable volume the target needs.
        if !self.stop_all(failed.live())? {
            return Ok(());
        }
        let (tenant, project) = (app.tenant_id.clone(), app.project_id.clone());
        let who = Who {
            tenant: &tenant,
            project: &project,
            appkey: key,
            generation: prev.generation,
        };
        if let Err(e) = self.ensure_enrolled(&who, rb.restore_n, &prev.manifest) {
            if self.now() > rb.started_unix + self.policy.health_deadline_secs {
                return self.abort_rollback(
                    key,
                    app,
                    from,
                    &rb.restore,
                    format!("deploy_telemetry_enroll_failed: {e}"),
                );
            }
            return Ok(());
        }
        let mut plan = self.specs(
            &who,
            rb.restore_n,
            &prev.manifest,
            &prev.artifact_digest,
            &prev.commit_sha,
        );
        for ((svc, _), have) in plan.iter_mut().zip(rb.restore.iter()) {
            svc.incarnation = have.incarnation.clone();
        }
        let outcome = self.start_all(&mut plan)?;
        rb.restore = plan.iter().map(|(s, _)| s.clone()).collect();
        app.rollback = Some(rb.clone());
        self.save_app(key, app)?;
        match outcome {
            Some(StartFailure::Wait) => {
                if self.now() > rb.started_unix + self.policy.health_deadline_secs {
                    return self.abort_rollback(
                        key,
                        app,
                        from,
                        &rb.restore,
                        "deploy_start_outcome_unknown".into(),
                    );
                }
                return Ok(());
            }
            Some(StartFailure::Fail(why)) => {
                return self.abort_rollback(key, app, from, &rb.restore, why)
            }
            None => {}
        }
        match self.gate(rb.started_unix, &rb.restore, &prev.manifest)? {
            Gate::Waiting => return Ok(()),
            Gate::Failed(why) => return self.abort_rollback(key, app, from, &rb.restore, why),
            Gate::Ready => {}
        }
        // The target is ready: the route moves to it, and the failed version is gone for good.
        let Some(serving) = rb
            .restore
            .iter()
            .find(|s| s.name == prev.manifest.route.service)
        else {
            return self.abort_rollback(
                key,
                app,
                from,
                &rb.restore,
                "deploy_route_service_missing".into(),
            );
        };
        let route = RouteRecord {
            domain: prev.manifest.route.domain.clone(),
            tenant_id: app.tenant_id.clone(),
            project_id: app.project_id.clone(),
            app: app.name.clone(),
            generation: prev.generation,
            service: serving.provider_id.clone(),
            endpoint: prev.manifest.route.endpoint.clone(),
            artifact_digest: prev.artifact_digest.clone(),
            promoted_unix: self.now(),
            suspended: None,
        };
        self.write_json(&self.route_path(&route.domain), &route)?;
        if let Some(g) = app
            .generations
            .iter_mut()
            .find(|g| g.generation == prev.generation)
        {
            g.restored_as = rb.restore.clone();
            g.status = "promoted".into();
        }
        if let Some(g) = app.generations.iter_mut().find(|g| g.generation == from) {
            g.status = "failed".into();
        }
        self.revoke_services(&app.tenant_id, &app.project_id, &app.name, failed.live());
        app.route_generation = Some(prev.generation);
        app.rollback = None;
        app.health.failures = 0;
        app.health.rollback = Some(json!({
            "performed": true, "from_generation": from, "to_generation": prev.generation,
            "reason": rb.reason, "at": self.now(),
        }));
        self.save_app(key, app)?;
        self.trail(
            app,
            prev.generation,
            "rolled_back",
            &format!(
                "generation {} serves again; {} failed",
                prev.generation, from
            ),
        );
        let rows = self.observed(&rb.restore);
        self.write_health(key, app, "rolled_back", &rows);
        Ok(())
    }

    // ---- removal ----

    fn start_removal(&self, app: &mut App, reason: &str) {
        app.removing = true;
        self.trail(
            app,
            app.route_generation.unwrap_or(0),
            "removal_started",
            reason,
        );
        // Traffic stops first.
        for g in &app.generations {
            let path = self.route_path(&g.manifest.route.domain);
            let mine = self
                .read_json::<RouteRecord>(&path)
                .ok()
                .flatten()
                .is_some_and(|r| r.tenant_id == app.tenant_id && r.project_id == app.project_id);
            if mine {
                let _ = fs::remove_file(&path);
            }
        }
        let path = self.route_path(&app.domain);
        if self
            .read_json::<RouteRecord>(&path)
            .ok()
            .flatten()
            .is_some_and(|r| r.tenant_id == app.tenant_id && r.project_id == app.project_id)
        {
            let _ = fs::remove_file(&path);
        }
        app.route_generation = None;
    }

    /// Stop every generation, revoke every grant, then release the domain claim. False while a service still runs.
    fn progress_removal(&self, key: &str, app: &mut App) -> Result<bool, String> {
        let mut all: Vec<Svc> = Vec::new();
        for g in &app.generations {
            all.extend(g.services.clone());
            all.extend(g.restored_as.clone());
        }
        if let Some(rb) = &app.rollback {
            all.extend(rb.restore.clone());
        }
        if !self.stop_all(&all)? {
            return Ok(false);
        }
        self.revoke_services(&app.tenant_id, &app.project_id, &app.name, &all);
        // DEFEAT HOOK (test build only, `defeat.rs`): keep the domain claim after the application is gone.
        if !crate::defeat::on(crate::defeat::Hook::KeepDomainClaim) {
            let mut domains: BTreeSet<String> = app
                .generations
                .iter()
                .map(|g| g.manifest.route.domain.clone())
                .collect();
            domains.insert(app.domain.clone());
            for d in domains {
                self.release_domain(&app.tenant_id, &app.project_id, &app.name, &d);
            }
        }
        for g in app.generations.iter_mut() {
            g.status = "removed".into();
        }
        app.rollback = None;
        app.removing = false;
        app.removed = true;
        app.route_generation = None;
        app.health.failures = 0;
        self.save_app(key, app)?;
        self.trail(
            app,
            0,
            "removed",
            "services stopped, grants revoked, domain released",
        );
        self.write_health(key, app, "removed", &[]);
        Ok(true)
    }

    /// Delete the claim on `domain` if this application holds it. Another organisation's claim is never touched.
    fn release_domain(&self, tenant: &str, project: &str, app: &str, domain: &str) {
        let path = self.base().join("domains").join(format!("{domain}.json"));
        let held: Value = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        if held["tenant_id"] == tenant && held["project_id"] == project && held["app"] == app {
            let _ = fs::remove_file(&path);
        }
    }

    /// Remove an application of the tenant's project. A deployment in progress is refused. A service that does not
    /// stop yet leaves the removal pending, and the monitor finishes it.
    pub fn remove_app(
        &self,
        tenant: &str,
        project: &str,
        name: &str,
    ) -> Result<Value, (u16, String)> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let key = Self::appkey(tenant, project, name);
        let store = |e: String| (503, e);
        let Some(mut app) = self.load_app(&key).map_err(store)? else {
            return Err((404, "not_found".into()));
        };
        if app.tenant_id != tenant || app.project_id != project {
            return Err((404, "not_found".into()));
        }
        if app.active_operation.is_some() {
            return Err((409, "deploy_in_progress".into()));
        }
        if !app.removed && !app.removing {
            self.start_removal(&mut app, "requested");
            self.save_app(&key, &app).map_err(store)?;
        }
        let done = if app.removed {
            true
        } else {
            self.progress_removal(&key, &mut app).map_err(store)?
        };
        Ok(json!({
            "application": name, "domain": app.domain,
            "removed": done, "pending": !done,
            "domain_released": done && !crate::defeat::on(crate::defeat::Hook::KeepDomainClaim),
        }))
    }
}
