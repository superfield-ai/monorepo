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
//! Each workload gets one line, `<name>: <action> (<why>)`, a job's prefixed with `job `. The action is `create`,
//! `replace`, `keep` or `remove`. A service the spec no longer names keeps running ("Limits"), so `melt deploy`
//! removes nothing today, and the plan says `keep` for it.
//!
//! The legacy plan works from the record. It does not open the runtime, so it cannot see whether a service whose
//! configuration is unchanged still runs healthy. Its `keep` line says that `melt deploy` restarts such a service
//! when it does not.

use melt_runtime::{Runtime, Tier};

use super::{
    needs_deploy, read_recorded, refuse_bridge_off_root, refuse_database_credentials, Report, Spec,
    Step, Workload,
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

/// `melt deploy plan <spec>`. Exit code 0 when the spec would deploy, 2 with every refusal when it would not.
pub fn plan(spec: &Spec) -> Result<Report, String> {
    let report = if spec.provider.is_some() {
        crate::native_deploy::plan(spec, Reach::ReadOnly)?
    } else {
        let tier =
            Runtime::probe_tier().map_err(|e| format!("cannot choose a launcher tier: {e}"))?;
        legacy(spec, tier, Reach::ReadOnly)?
    };
    Ok(with_pg_rotation(spec, report))
}

/// A declared rotation broker is started by the deploy, so a plan must not refuse it for not listening yet. It names
/// each declaration's actions first. Nothing is provisioned or started.
fn with_pg_rotation(spec: &Spec, mut report: Report) -> Report {
    if spec.pg_rotation.is_empty() {
        return report;
    }
    let declared: Vec<String> = super::pg_rotation::declared_sockets(spec)
        .iter()
        .map(|p| format!("no CCSD Postgres broker listens at {}", p.display()))
        .collect();
    report
        .lines
        .retain(|l| !declared.iter().any(|d| l.contains(d.as_str())));
    if report.code == 2 && !report.lines.iter().any(|l| l.starts_with("refused:")) {
        report.lines.retain(|l| l != "nothing was changed");
        report.code = 0;
    }
    let mut lines = super::pg_rotation::plan_lines(spec);
    lines.append(&mut report.lines);
    report.lines = lines;
    report
}

/// The refusal report: one `refused:` line each, then the promise that nothing changed.
pub(crate) fn refused(refusals: Vec<String>) -> Report {
    let mut lines: Vec<String> = refusals
        .into_iter()
        .map(|r| format!("refused: {r}"))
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
    refusals.extend(refuse_database_credentials(spec));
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
    if !refusals.is_empty() {
        return Ok(refused(refusals));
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
    use std::path::PathBuf;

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
