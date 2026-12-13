//! `melt deploy plan <spec>`: parse and preflight a spec for its provider, and print what `melt deploy` would do to
//! each workload, without touching the host (docs/design/deploy.md, "Commands").
//!
//! The plan runs the checks the deploy itself runs before its first change, and no second validator. On the legacy
//! launcher that is the spec's own checks, the bridge-needs-root refusal on the tier `Runtime::open` would choose,
//! the record of the last release, and each secret, read for its hash and never copied. On the native provider it
//! is the mapping to version 1 specs and the `Deployer`'s preflight (`native_deploy::plan`). Neither path opens the
//! runtime, takes its lock, fetches an image, copies a secret or writes a record, so the runtime root is
//! byte-identical before and after.
//!
//! A database broker the deploy reaches and does not start, and that does not answer, leaves the plan incomplete:
//! it exits 2 with one `unplanned:` line for each step that needs that broker, and prints no workload line. Exit 0
//! therefore means every workload has its line.
//!
//! Each workload gets one line, `<name>: <action> (<why>)`, a job's prefixed with `job `. The action is `create`,
//! `replace`, `keep` or `remove`. A service the spec no longer names keeps running ("Limits"), so `melt deploy`
//! removes nothing today, and the plan says `keep` for it.
//!
//! The legacy plan works from the record. It does not open the runtime, so it cannot see whether a service whose
//! configuration is unchanged still runs healthy. Its `keep` line says that `melt deploy` restarts such a service
//! when it does not.

use std::path::PathBuf;

use melt_runtime::{Runtime, Tier};

use super::{
    needs_deploy, read_recorded, refuse_bridge_off_root, refuse_database_credentials, Probe,
    Report, Spec, Step, Workload,
};

/// How far the plan reaches. `ReadOnly` is the command. `Apply` is the defeat run's switch: it makes the plan
/// call the deploy's own preparation (copying secrets and making volumes), so the root test can show it would
/// catch a plan that reaches the apply path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    ReadOnly,
    #[cfg_attr(not(test), allow(dead_code))]
    Apply,
}

/// `melt deploy plan <spec>`. Exit code 0 with a line for every workload when the spec would deploy, 2 naming every
/// refusal and unplanned step when it would not or a database broker is down.
pub fn plan(spec: &Spec) -> Result<Report, String> {
    let owners = super::pg_rotation::account_refusals(spec);
    if !owners.is_empty() {
        return Ok(refused(owners));
    }
    let report = if spec.provider.is_some() {
        crate::native_deploy::plan(spec, Reach::ReadOnly)?
    } else {
        let tier =
            Runtime::probe_tier().map_err(|e| format!("cannot choose a launcher tier: {e}"))?;
        legacy(spec, tier, Reach::ReadOnly)?
    };
    Ok(with_pg_rotation(spec, report))
}

/// Names each declaration's actions ahead of the rest of the report. Nothing is provisioned or started.
fn with_pg_rotation(spec: &Spec, mut report: Report) -> Report {
    let mut lines = super::pg_rotation::plan_lines(spec);
    lines.extend(super::telemetry_readers::plan_lines(spec));
    lines.append(&mut report.lines);
    report.lines = lines;
    report
}

/// Every database broker the deploy reaches: the step that needs it, its socket and what to start there. A
/// `pg_rotation:` entry's administrator broker comes first, because the deploy provisions through it first.
fn needed_brokers(spec: &Spec) -> Vec<(String, PathBuf, String)> {
    let mut out = Vec::new();
    for d in spec.brokers() {
        out.push((
            format!("{}: admin broker unreachable", d.label()),
            d.admin_broker.path(),
            format!(
                "the administrator {} on database {}",
                d.admin_role, d.database
            ),
        ));
    }
    if let Some(s) = &spec.snapshot {
        if let Some(b) = &s.brokers {
            for (k, e) in [
                ("dump", b.dump.as_ref()),
                ("maintenance", Some(&b.maintenance)),
                ("staging", Some(&b.staging)),
                ("scratch", b.scratch.as_ref()),
            ] {
                let Some(e) = e else { continue };
                out.push((
                    format!("snapshot: brokers {k}"),
                    e.path(),
                    "the admin role".into(),
                ));
            }
        }
        if let Some(n) = &s.native {
            for (k, socket) in n.brokers.sockets() {
                out.push((
                    format!("snapshot: broker_volume {k}"),
                    n.brokers.volume_dir.join(format!(".s.PGSQL.{socket}")),
                    "the admin role".into(),
                ));
            }
        }
        // Each other database the snapshot covers has the admin role's broker of its own.
        for d in &s.databases {
            let path = match (&d.broker, &s.native) {
                (super::SnapshotDatabaseBroker::Endpoint(e), _) => e.path(),
                (super::SnapshotDatabaseBroker::Socket(socket), Some(n)) => {
                    n.brokers.volume_dir.join(format!(".s.PGSQL.{socket}"))
                }
                (super::SnapshotDatabaseBroker::Socket(_), None) => continue,
            };
            out.push((
                format!("snapshot: databases {}", d.name),
                path,
                format!("the admin role on database {}", d.name),
            ));
        }
    }
    for (kind, w) in spec
        .jobs
        .iter()
        .map(|w| ("job", w))
        .chain(spec.services.iter().map(|w| ("service", w)))
    {
        // The step is named as the provider's own refusals name the workload.
        let step = match (spec.provider.is_some(), kind) {
            (false, _) => format!("{kind} {}", w.name),
            (true, "job") => format!("job {}", w.name),
            (true, _) => w.name.clone(),
        };
        if let Some(Probe::PostgresBroker {
            endpoint,
            socket,
            user,
            ..
        }) = w.health.as_ref().map(|h| &h.probe)
        {
            out.push((
                format!("{step}: health broker"),
                endpoint.join(format!(".s.PGSQL.{socket}")),
                format!("role {user}"),
            ));
        }
        for d in &w.databases {
            if let Some(path) = d.credentials.socket_path() {
                out.push((step.clone(), path, format!("role {}", d.role)));
            }
        }
    }
    out
}

/// Splits what the deploy's broker checks refuse into the refusals that stand and the steps the plan cannot plan.
/// A broker a `pg_rotation:` entry declares is started by the deploy, so it is neither. Every other broker must
/// answer now: a socket a dead broker left behind does not. Connects and closes. Sends and writes nothing.
pub(crate) fn broker_checks(spec: &Spec, refusals: Vec<String>) -> (Vec<String>, Vec<String>) {
    let started = super::pg_rotation::declared_sockets(spec);
    let needed = needed_brokers(spec);
    let missing: Vec<String> = needed
        .iter()
        .map(|(_, path, _)| path)
        .chain(&started)
        .map(|p| format!("no CCSD Postgres broker listens at {}. ", p.display()))
        .collect();
    let refusals = refusals
        .into_iter()
        .filter(|r| !missing.iter().any(|m| r.contains(m.as_str())))
        .collect();
    let unplanned = needed
        .into_iter()
        .filter(|(_, path, _)| !started.contains(path) && !super::pg_rotation::listening(path))
        .map(|(step, path, whose)| {
            format!(
                "{step}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for {whose} on that endpoint first",
                path.display()
            )
        })
        .collect();
    (refusals, unplanned)
}

/// The refusal report: one `refused:` line each, then the promise that nothing changed.
pub(crate) fn refused(refusals: Vec<String>) -> Report {
    not_planned(refusals, Vec::new())
}

/// The report of a plan that stops: one `refused:` line each, one `unplanned:` line each, then the same promise.
pub(crate) fn not_planned(refusals: Vec<String>, unplanned: Vec<String>) -> Report {
    let mut lines: Vec<String> = refusals
        .into_iter()
        .map(|r| format!("refused: {r}"))
        .chain(unplanned.into_iter().map(|u| format!("unplanned: {u}")))
        .collect();
    lines.push("nothing was changed".into());
    Report { code: 2, lines }
}

/// The legacy plan on `tier`, the tier the runtime would open on.
pub(crate) fn legacy(spec: &Spec, tier: Tier, reach: Reach) -> Result<Report, String> {
    let mut refusals = Vec::new();
    if let Err(e) = refuse_bridge_off_root(spec, tier) {
        refusals.push(e);
    }
    let (broker_refusals, unplanned) = broker_checks(spec, refuse_database_credentials(spec));
    refusals.extend(broker_refusals);
    let order = spec.order()?;
    let recorded = match read_recorded(spec) {
        Ok(r) => r,
        Err(e) => {
            refusals.push(e);
            None
        }
    };
    let hashes = |w: &Workload| match reach {
        Reach::ReadOnly => w.secret_hashes(),
        Reach::Apply => w.prepare(&spec.root).map_err(|e| vec![e]),
    };
    // What each service needs, in the deploy's order.
    let mut services: Vec<Option<(&'static str, &'static str)>> = vec![None; spec.services.len()];
    for (i, w) in spec.services.iter().enumerate() {
        let fp = match hashes(w) {
            Ok(h) => w.fingerprint(&h),
            Err(mut e) => {
                refusals.append(&mut e);
                continue;
            }
        };
        let before = recorded
            .as_ref()
            .and_then(|r| r.services.get(&w.name))
            .map(|(f, _)| f.as_str());
        // A service that has a record counts as running healthy on its digest: the plan does not open the runtime
        // to look. `needs_deploy` then decides on the record alone, as the deploy decides on it first.
        let observed = before.map(|_| super::Observed {
            current: Some(w.digest()),
            health: melt_runtime::Health::Healthy,
        });
        services[i] = Some(match needs_deploy(&fp, &w.digest(), before, observed.as_ref()) {
            Some(why) if before.is_none() => ("create", why),
            Some(why) => ("replace", why),
            None => (
                "keep",
                "its configuration is the recorded one; melt deploy restarts it if it does not run healthy on its digest",
            ),
        });
    }
    for w in &spec.jobs {
        if let Err(mut e) = w.secret_hashes() {
            refusals.append(&mut e);
        }
    }
    if !refusals.is_empty() || !unplanned.is_empty() {
        return Ok(not_planned(refusals, unplanned));
    }
    let any_change = services
        .iter()
        .flatten()
        .any(|(action, _)| *action != "keep");
    let mut lines = vec![format!(
        "plan for release {} on the legacy launcher, tier {tier}. Nothing was changed.",
        spec.release
    )];
    for step in order {
        match step {
            Step::Job(j) => {
                let job = &spec.jobs[j];
                let skip = job.skip_file(&spec.root).filter(|f| f.exists());
                lines.push(match (any_change, skip) {
                    (false, _) => format!("job {}: keep (not run, no service changed)", job.name),
                    (true, Some(f)) => {
                        format!("job {}: keep (skipped, {} exists)", job.name, f.display())
                    }
                    (true, None) => {
                        format!("job {}: create (runs once, a service changes)", job.name)
                    }
                });
            }
            Step::Service(i) => {
                let (action, why) = services[i].expect("every service was planned or refused");
                lines.push(format!("{}: {action} ({why})", spec.services[i].name));
            }
        }
    }
    if let Some(r) = &recorded {
        for name in r.services.keys() {
            if !spec.services.iter().any(|w| &w.name == name) {
                lines.push(format!(
                    "{name}: keep (the spec no longer names it; melt deploy leaves it running)"
                ));
            }
        }
    }
    Ok(Report { code: 0, lines })
}

/// A digest of a whole tree: every path, its type, mode, size, modification time, and the bytes of every file and
/// link. Two equal digests mean the tree is byte-identical. Test support for the root tests.
#[cfg(test)]
pub(crate) fn tree_digest(root: &std::path::Path) -> String {
    use sha2::{Digest as _, Sha256};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    fn walk(p: &Path, rel: &str, h: &mut Sha256) {
        let Ok(m) = std::fs::symlink_metadata(p) else {
            h.update(format!("{rel}: absent\n"));
            return;
        };
        h.update(format!(
            "{rel}: mode {:o} size {} mtime {}.{}\n",
            m.mode(),
            m.size(),
            m.mtime(),
            m.mtime_nsec()
        ));
        if m.file_type().is_symlink() {
            h.update(
                std::fs::read_link(p)
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if m.is_file() {
            h.update(std::fs::read(p).unwrap());
        } else if m.is_dir() {
            let mut names: Vec<_> = std::fs::read_dir(p)
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect();
            names.sort();
            for n in names {
                walk(&p.join(&n), &format!("{rel}/{}", n.to_string_lossy()), h);
            }
        }
    }
    let mut h = Sha256::new();
    walk(root, ".", &mut h);
    super::hex(&h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

    /// A fresh directory with a runtime root, a secret, and a spec with one job and two services.
    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let dir = std::env::temp_dir().join(format!("melt-plan-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("root")).unwrap();
            fs::write(dir.join("token"), "s3cret").unwrap();
            Fixture { dir }
        }

        fn root(&self) -> PathBuf {
            self.dir.join("root")
        }

        fn spec(&self, web_extra: &str) -> Spec {
            let d = self.dir.display();
            Spec::parse(&format!(
                "release: r1\nruntime:\n  root: {d}/root\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    secrets: {{token: {d}/token}}\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    volumes: {{data: /data}}\n    health: {{kind: tcp, port: 5432}}\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    secrets: {{token: {d}/token}}\n    health: {{kind: http, port: 8080, path: /healthz}}\n{web_extra}"
            ))
            .unwrap()
        }

        /// Record `spec` as the last good release, as a successful deploy does.
        fn record(&self, spec: &Spec) {
            let mut rec = super::super::Recorded {
                release: spec.release.clone(),
                ..Default::default()
            };
            for w in &spec.services {
                let fp = w.fingerprint(&w.secret_hashes().unwrap());
                rec.services.insert(w.name.clone(), (fp, w.raw.clone()));
            }
            super::super::write_recorded(spec, &rec).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn lines(r: &Report) -> Vec<&str> {
        r.lines.iter().map(String::as_str).collect()
    }

    #[test]
    fn a_first_release_plans_create_for_every_workload_in_the_deploy_order() {
        let f = Fixture::new("first");
        let r = legacy(&f.spec(""), Tier::Unprivileged, Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        assert_eq!(
            lines(&r)[1..],
            [
                "job seed: create (runs once, a service changes)",
                "db: create (new in this release)",
                "web: create (new in this release)",
            ]
        );
        assert!(r.lines[0].contains("tier unprivileged"), "{}", r.lines[0]);
        assert!(r.lines[0].contains("Nothing was changed"), "{}", r.lines[0]);
    }

    #[test]
    fn a_recorded_release_plans_keep_replace_and_names_a_service_the_spec_dropped() {
        let f = Fixture::new("recorded");
        let first = f.spec("");
        f.record(&first);
        // The same release: every service keeps, so the job does not run.
        let same = legacy(&first, Tier::Unprivileged, Reach::ReadOnly).unwrap();
        assert_eq!(same.code, 0);
        assert_eq!(
            same.lines[1],
            "job seed: keep (not run, no service changed)"
        );
        assert!(same.lines[2].starts_with("db: keep ("), "{}", same.lines[2]);
        assert!(
            same.lines[3].starts_with("web: keep ("),
            "{}",
            same.lines[3]
        );
        // A changed setting replaces web alone, and the job runs again.
        let changed = legacy(
            &f.spec("    env: {MODE: two}\n"),
            Tier::Unprivileged,
            Reach::ReadOnly,
        )
        .unwrap();
        assert_eq!(
            lines(&changed)[1..],
            [
                "job seed: create (runs once, a service changes)",
                "db: keep (its configuration is the recorded one; melt deploy restarts it if it does not run healthy on its digest)",
                "web: replace (its configuration changed)",
            ]
        );
        // A rotated secret changes the fingerprint too.
        fs::write(f.dir.join("token"), "rotated").unwrap();
        let rotated = legacy(&first, Tier::Unprivileged, Reach::ReadOnly).unwrap();
        assert_eq!(rotated.lines[3], "web: replace (its configuration changed)");
        // A recorded service the spec no longer names keeps running.
        let mut fewer = first.clone();
        fewer.services.retain(|w| w.name != "db");
        let r = legacy(&fewer, Tier::Unprivileged, Reach::ReadOnly).unwrap();
        assert_eq!(
            r.lines.last().unwrap(),
            "db: keep (the spec no longer names it; melt deploy leaves it running)"
        );
    }

    #[test]
    fn an_invalid_spec_exits_nonzero_naming_each_refusal() {
        let f = Fixture::new("invalid");
        // Two unreadable secrets and a bridge off the root tier: three refusals at once.
        let d = f.dir.display();
        let spec = Spec::parse(&format!(
            "release: r1\nruntime:\n  root: {d}/root\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    secrets: {{token: {d}/missing-a}}\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    network: bridge\n    secrets: {{token: {d}/missing-b}}\n    health: {{kind: tcp, port: 8080}}\n"
        ))
        .unwrap();
        let r = legacy(&spec, Tier::Unprivileged, Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        let refused: Vec<&String> = r
            .lines
            .iter()
            .filter(|l| l.starts_with("refused: "))
            .collect();
        assert_eq!(refused.len(), 3, "{:?}", r.lines);
        assert!(refused
            .iter()
            .any(|l| l.contains("network: bridge needs the root tier")));
        assert!(refused
            .iter()
            .any(|l| l.contains("web: secret token") && l.contains("missing-b")));
        assert!(refused
            .iter()
            .any(|l| l.contains("seed: secret token") && l.contains("missing-a")));
        assert_eq!(r.lines.last().unwrap(), "nothing was changed");
        // The same spec on the root tier has only the secrets to refuse.
        let root = legacy(&spec, Tier::Root, Reach::ReadOnly).unwrap();
        assert_eq!(
            root.lines
                .iter()
                .filter(|l| l.starts_with("refused: "))
                .count(),
            2
        );
    }

    #[test]
    fn plan_leaves_the_runtime_root_byte_identical() {
        let f = Fixture::new("root");
        let spec = f.spec("");
        f.record(&spec);
        let changed = f.spec("    env: {MODE: two}\n");
        let before = tree_digest(&f.root());
        for s in [&spec, &changed] {
            let r = legacy(s, Tier::Unprivileged, Reach::ReadOnly).unwrap();
            assert_eq!(r.code, 0, "{:?}", r.lines);
        }
        assert_eq!(
            tree_digest(&f.root()),
            before,
            "plan wrote under the runtime root"
        );
    }

    #[test]
    fn a_legacy_plan_with_a_database_broker_down_exits_2_and_with_it_up_plans_every_workload() {
        use std::os::unix::net::UnixListener;
        let f = Fixture::new("brokers");
        let d = f.dir.display().to_string();
        for e in ["app", "adm", "h"] {
            fs::create_dir_all(f.dir.join(e)).unwrap();
        }
        let spec = f.spec(&format!(
            "    database: {{role: app_rw, name: appdb, endpoint: {d}/app, socket: 6571}}\n  - name: pg\n    image: registry.example/db:1@{DIGEST}\n    health: {{kind: pg, port: 6550, user: postgres, database: postgres, broker: {{endpoint: {d}/h, socket: 6552}}}}\npg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {{endpoint: {d}/app, socket: 6571}}\n    admin: {{role: postgres, endpoint: {d}/adm, socket: 6572}}\n    ccsd_socket: {d}/ccsd.sock\n    upstream: '127.0.0.1:6570'\n"
        ));
        let health = f.dir.join("h/.s.PGSQL.6552");
        let admin = f.dir.join("adm/.s.PGSQL.6572");

        // Both brokers the deploy does not start are down: one left its socket, one never ran.
        drop(UnixListener::bind(&health).unwrap());
        let r = plan(&spec).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        for want in [
            format!("unplanned: pg_rotation app_rw: admin broker unreachable: no CCSD Postgres broker listens at {}", admin.display()),
            format!("unplanned: service pg: health broker: no CCSD Postgres broker listens at {}", health.display()),
        ] {
            assert!(r.lines.iter().any(|l| l.starts_with(&want)), "{want}: {:?}", r.lines);
        }
        assert!(
            !r.lines.iter().any(|l| l.contains(": create (")),
            "{:?}",
            r.lines
        );

        fs::remove_file(&health).unwrap();
        let _health = UnixListener::bind(&health).unwrap();
        let _admin = UnixListener::bind(&admin).unwrap();
        let r = plan(&spec).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        for name in ["job seed", "db", "web", "pg"] {
            let n = r
                .lines
                .iter()
                .filter(|l| l.starts_with(&format!("{name}: create (")))
                .count();
            assert_eq!(n, 1, "{name}: {:?}", r.lines);
        }
    }

    /// The defeat run: a plan that reaches the apply path (the deploy's own preparation) changes the root, and the
    /// root test sees it.
    #[test]
    fn defeat_a_plan_that_calls_the_apply_path_fails_the_root_test() {
        let f = Fixture::new("defeat");
        let spec = f.spec("");
        f.record(&spec);
        let before = tree_digest(&f.root());
        legacy(&spec, Tier::Unprivileged, Reach::Apply).unwrap();
        assert_ne!(
            tree_digest(&f.root()),
            before,
            "the root test did not catch a plan that called the apply path"
        );
    }
}
