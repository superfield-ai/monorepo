//! The native provider maps a broker `database` block and broker `databases` entries (feature
//! `melt-deploy-native-provider-broker-database-entry`, `docs/design/deploy.md`, "Database passwords").
//!
//! Each broker entry names `volume`, the provider volume the operator registered over its `endpoint` directory. The
//! workload mounts it read-only at the entry's in-job `path` (default `/run/melt-db/<volume>`), gets the `MELT_DB_*`
//! settings with that path as `MELT_DB_HOST`, and holds no password.
//!
//! Evidence class: ADVISORY. The mapping tests read the spec only. The plan and the brokered run use
//! `native_job_fixture::FixtureProvider`, the native provider double, served on a Unix socket, so the real wire client
//! and the real `Deployer` run. The brokered run puts a real CCSD Postgres broker (`melt_test::ccsd::BrokeredPg`) in
//! front of testpg, and the test plays the workload: it reads the spec the provider received, resolves the read-only
//! volume at `MELT_DB_HOST` to its host directory as the provider would mount it, and connects with the settings the
//! spec carries. No fastenv server mounted the volume.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use melt_runtime::native_job_fixture::{serve, FixtureProvider};
use melt_test::ccsd::BrokeredPg;

use super::*;
use crate::deploy::plan::Reach;

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000002";
const NATIVE_TOP: &str = "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}\n";
const API: &str = "    entrypoint: [/app, serve]\n    profile: native-service\n    limits: {cpu_millis: 500, disk_mb: 256}\n    health: {kind: http, port: 9100, path: /healthz}\n";

/// A one-service native spec whose api has `db` (a `database` block or a `databases` list) and `extra` fields.
fn spec_text(top: &str, root: &str, db: &str, extra: &str) -> String {
    format!(
        "release: r1\n{top}runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n{API}{extra}{db}"
    )
}

const TWO: &str = "    databases:\n      - {role: app_rw, name: superfield_app, endpoint: /srv/ccsd/pg/api, socket: 6543, volume: pg-api}\n      - {role: audit_w, name: superfield_audit, endpoint: /srv/ccsd/pg/api-audit, socket: 6544, volume: pg-api-audit, env_prefix: AUDIT_}\n";

/// What the mapping must hold for the api of [`TWO`]: each broker volume read-only at its in-job path, never the
/// host endpoint, the broker settings, and no password anywhere in the spec the provider and the record keep.
fn two_entries_mapped(spec: &WireSpec) -> Result<(), String> {
    let want = vec![
        VolumeMount {
            name: "pg-api".into(),
            path: "/run/melt-db/pg-api".into(),
            read_only: true,
            before_service: None,
        },
        VolumeMount {
            name: "pg-api-audit".into(),
            path: "/run/melt-db/pg-api-audit".into(),
            read_only: true,
            before_service: None,
        },
    ];
    if spec.volumes != want {
        return Err(format!("mounts {:?}, want {want:?}", spec.volumes));
    }
    for (prefix, host, port, user, db) in [
        (
            "",
            "/run/melt-db/pg-api",
            "6543",
            "app_rw",
            "superfield_app",
        ),
        (
            "AUDIT_",
            "/run/melt-db/pg-api-audit",
            "6544",
            "audit_w",
            "superfield_audit",
        ),
    ] {
        for (k, v) in [
            ("MELT_DB_CREDENTIALS", "ccsd-broker"),
            ("MELT_DB_HOST", host),
            ("MELT_DB_PORT", port),
            ("MELT_DB_USER", user),
            ("MELT_DB_NAME", db),
        ] {
            let key = format!("{prefix}{k}");
            if spec.env.get(&key).map(String::as_str) != Some(v) {
                return Err(format!("{key} is {:?}, want {v}", spec.env.get(&key)));
            }
        }
    }
    let json = serde_json::to_string(spec).map_err(|e| e.to_string())?;
    if json.contains("PASSWORD") || json.contains("PGPASS") {
        return Err(format!("the spec names a password: {json}"));
    }
    if !spec.files.is_empty() {
        return Err(format!("the spec carries files: {:?}", spec.files));
    }
    if spec.credentials.mode != "none" {
        return Err(format!("credentials mode {}", spec.credentials.mode));
    }
    Ok(())
}

#[test]
fn a_native_api_with_two_broker_entries_mounts_each_volume_read_only_with_the_broker_settings_and_no_password(
) {
    let spec = Spec::parse(&spec_text(NATIVE_TOP, "/srv/melt", TWO, "")).unwrap();
    let d = desired(&spec).unwrap();
    two_entries_mapped(&d.services[0].spec).unwrap();
    // A single `database` block is the one-entry case, and a job maps the same way.
    let one = spec_text(
        NATIVE_TOP,
        "/srv/melt",
        "    database: {role: app_rw, name: superfield_app, endpoint: /srv/ccsd/pg/api, socket: 6543, volume: pg-api}\n",
        "",
    );
    let one = format!(
        "{one}jobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/seed]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    database: {{role: postgres, name: superfield_app, endpoint: /srv/ccsd/pg/seed, socket: 6543, volume: pg-seed}}\n"
    );
    let d = desired(&Spec::parse(&one).unwrap()).unwrap();
    assert_eq!(
        d.services[0].spec.volumes,
        vec![VolumeMount {
            name: "pg-api".into(),
            path: "/run/melt-db/pg-api".into(),
            read_only: true,
            before_service: None,
        }]
    );
    assert_eq!(
        d.jobs[0].spec.volumes,
        vec![VolumeMount {
            name: "pg-seed".into(),
            path: "/run/melt-db/pg-seed".into(),
            read_only: true,
            before_service: None,
        }]
    );
    assert_eq!(d.jobs[0].spec.env["MELT_DB_USER"], "postgres");
    // Two entries whose sockets share one directory get one mount.
    let shared = TWO
        .replace("/srv/ccsd/pg/api-audit", "/srv/ccsd/pg/api")
        .replace("pg-api-audit", "pg-api");
    let d =
        desired(&Spec::parse(&spec_text(NATIVE_TOP, "/srv/melt", &shared, "")).unwrap()).unwrap();
    assert_eq!(d.services[0].spec.volumes.len(), 1);
}

/// The defeat run: the broker mount dropped from the mapping fails the same mapping check.
#[test]
fn defeat_run_dropping_the_broker_mount_fails_the_mapping_check() {
    let spec = Spec::parse(&spec_text(NATIVE_TOP, "/srv/melt", TWO, "")).unwrap();
    tests::DROP_BROKER_MOUNT.with(|d| d.set(true));
    let d = desired(&spec);
    tests::DROP_BROKER_MOUNT.with(|d| d.set(false));
    let e = two_entries_mapped(&d.unwrap().services[0].spec).unwrap_err();
    assert!(e.starts_with("mounts []"), "{e}");
}

#[test]
fn a_broker_entry_the_native_provider_cannot_mount_is_refused_by_name() {
    // No provider volume: refused by field, with the reason.
    let e = desired(
        &Spec::parse(&spec_text(
            NATIVE_TOP,
            "/srv/melt",
            &TWO.replace(", volume: pg-api}", "}"),
            "",
        ))
        .unwrap(),
    )
    .unwrap_err();
    assert!(
        e.iter()
            .any(|r| r.starts_with("services.api.database.volume:")
                && r.contains("registered over its endpoint directory /srv/ccsd/pg/api")),
        "{e:?}"
    );
    // An in-job path inside one of the workload's own writable volume paths.
    let e = desired(
        &Spec::parse(&spec_text(
            NATIVE_TOP,
            "/srv/melt",
            TWO,
            "    volumes: {data: /run/melt-db}\n",
        ))
        .unwrap(),
    )
    .unwrap_err();
    assert!(
        e.iter()
            .any(|r| r.starts_with("services.api.databases.0.path:")),
        "{e:?}"
    );
    // The parse-time refusals: a scaled service, a volume over two directories, a writable or snapshot volume.
    let parse = |text: String| Spec::parse(&text).unwrap_err();
    let e = parse(spec_text(
        NATIVE_TOP,
        "/srv/melt",
        TWO,
        "    egress: [queue-api]\n    scale: {max: 2}\n",
    ));
    assert!(
        e.contains("service api: scale with a database entry is refused")
            && e.contains("holds no database credential"),
        "{e}"
    );
    let e = parse(spec_text(
        NATIVE_TOP,
        "/srv/melt",
        &TWO.replace("pg-api-audit", "pg-api"),
        "",
    ));
    assert!(
        e.contains("database volume pg-api is named over two endpoint directories"),
        "{e}"
    );
    let e = parse(format!(
        "{}  - name: other\n    image: registry.example/app:1@{DIGEST}\n{API}    volumes: {{pg-api: /data}}\n",
        spec_text(NATIVE_TOP, "/srv/melt", TWO, "")
    ));
    assert!(
        e.contains("database volume pg-api is mounted writable by other"),
        "{e}"
    );
    // The legacy refusals still apply on the native provider: a relative endpoint, a socket path over 107 bytes, a
    // setting deploy owns named in env, and another workload's endpoint.
    let long = format!("/{}", "d".repeat(100));
    for (db, extra, want) in [
        (
            "    database: {role: app_rw, name: app, endpoint: srv/pg, socket: 6543, volume: pg-api}\n".to_string(),
            "",
            "absolute path".to_string(),
        ),
        (
            format!("    database: {{role: app_rw, name: app, endpoint: {long}, socket: 6543, volume: pg-api}}\n"),
            "",
            "longer than 107 bytes".to_string(),
        ),
        (
            TWO.to_string(),
            "    env: {MELT_DB_HOST: /x}\n",
            "MELT_DB_HOST is set by melt deploy".to_string(),
        ),
    ] {
        let e = parse(spec_text(NATIVE_TOP, "/srv/melt", &db, extra));
        assert!(e.contains(&want), "{want}: {e}");
    }
}

/// A private directory under `~/tmp`, never `/tmp`, with a short name, so a socket path inside fits in 107 bytes.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let mut rnd = [0u8; 4];
        getrandom::fill(&mut rnd).unwrap();
        let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let d = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join("tmp")
            .join(format!("nb-{tag}-{hex}"));
        fs::create_dir_all(d.join("melt")).unwrap();
        fs::create_dir_all(d.join("vols")).unwrap();
        fs::write(d.join("fastenv.token"), "job-token\n").unwrap();
        Dir(d)
    }

    fn top(&self) -> String {
        let d = self.0.display();
        format!("provider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: nb}}\n")
    }

    /// A fixture provider served on this directory's socket. A volume `v` is `<dir>/vols/v`.
    fn provider(&self) -> FixtureProvider {
        let p = FixtureProvider::new();
        p.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
        p.set_volume_root(&self.0.join("vols"));
        serve(&self.0.join("fastenv.sock"), Arc::new(p.clone())).unwrap();
        p
    }

    /// Register `name` with the provider double over the host directory `endpoint`, as the operator registers it.
    fn register(&self, name: &str, endpoint: &Path) {
        std::os::unix::fs::symlink(endpoint, self.0.join("vols").join(name)).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_native_plan_shows_the_broker_mapping_and_changes_nothing() {
    let dir = Dir::new("plan");
    let provider = dir.provider();
    let ep = dir.0.join("ep");
    fs::create_dir_all(&ep).unwrap();
    dir.register("pg-api", &ep);
    let db = format!(
        "    database: {{role: app_rw, name: superfield_app, endpoint: {}, socket: 6543, volume: pg-api}}\n",
        ep.display()
    );
    let spec = Spec::parse(&spec_text(
        &dir.top(),
        &dir.0.join("melt").display().to_string(),
        &db,
        "",
    ))
    .unwrap();
    // Nothing listens yet: refused by name before any change, as the legacy launcher refuses it.
    let r = plan(&spec, Reach::ReadOnly).unwrap();
    assert_eq!(r.code, 2, "{:?}", r.lines);
    assert!(
        r.lines.iter().any(|l| l.contains(&format!(
            "api: no CCSD Postgres broker listens at {}/.s.PGSQL.6543",
            ep.display()
        ))),
        "{:?}",
        r.lines
    );
    let _broker = UnixListener::bind(ep.join(".s.PGSQL.6543")).unwrap();
    let before = crate::deploy::plan::tree_digest(&dir.0.join("melt"));
    let r = plan(&spec, Reach::ReadOnly).unwrap();
    assert_eq!(r.code, 0, "{:?}", r.lines);
    assert!(
        r.lines.iter().any(|l| l
            == "api: database superfield_app as role app_rw through its CCSD broker: volume pg-api mounted read-only at /run/melt-db/pg-api, socket 6543, no password"),
        "{:?}",
        r.lines
    );
    assert!(
        provider.effects().is_empty(),
        "plan mutated: {:?}",
        provider.effects()
    );
    assert_eq!(
        crate::deploy::plan::tree_digest(&dir.0.join("melt")),
        before
    );
    // A file beside the broker's socket is refused: a broker volume holds only broker sockets.
    fs::write(ep.join("leak"), "x").unwrap();
    let r = plan(&spec, Reach::ReadOnly).unwrap();
    assert_eq!(r.code, 2, "{:?}", r.lines);
    assert!(
        r.lines
            .iter()
            .any(|l| l.contains("holds leak, which is not a socket")),
        "{:?}",
        r.lines
    );
}

/// The brokered run: a native api deployed against the provider double reaches a real Postgres through its real CCSD
/// broker, with the settings and the read-only mount its spec carries, and runs one query. Neither the spec the
/// provider received nor the deployment record holds the password.
#[test]
fn a_native_workload_connects_through_its_broker_volume_and_runs_one_query() {
    let bp = BrokeredPg::start("app_rw", "superfield_app");
    let dir = Dir::new("pg");
    let provider = dir.provider();
    dir.register("pg-api", bp.endpoint());
    let db = format!(
        "    database: {{role: app_rw, name: superfield_app, endpoint: {}, socket: {}, volume: pg-api}}\n",
        bp.endpoint().display(),
        melt_test::ccsd::BROKERED_PG_SOCKET
    );
    let spec = Spec::parse(&spec_text(
        &dir.top(),
        &dir.0.join("melt").display().to_string(),
        &db,
        "",
    ))
    .unwrap();
    let r = deploy(&spec).unwrap();
    assert_eq!(r.code, 0, "{:?}", r.lines);
    let sent = provider.spec_json("api").expect("the provider got the api");
    let env: BTreeMap<String, String> = serde_json::from_value(sent["env"].clone()).unwrap();
    let host = env["MELT_DB_HOST"].clone();
    assert_eq!(host, "/run/melt-db/pg-api");
    // The workload's view: the read-only volume mounted at MELT_DB_HOST, resolved to the directory behind it.
    let mount = sent["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["path"] == host.as_str())
        .unwrap_or_else(|| panic!("nothing is mounted at {host}: {sent}"));
    assert_eq!(mount["read_only"], true, "{mount}");
    let behind = dir.0.join("vols").join(mount["name"].as_str().unwrap());
    let mut settings = env.clone();
    settings.insert("MELT_DB_HOST".into(), behind.display().to_string());
    let config = melt_core::Config::from_pairs(settings);
    let mut opts = melt_pg::ConnectOptions::from_config(&config).unwrap();
    assert_eq!(opts.password.expose(), "", "the workload holds no password");
    opts.timeout = Some(Duration::from_secs(60));
    let mut c = melt_pg::Connection::connect(&opts).expect("connect through the broker");
    let rows = c
        .query("select current_user, current_database()", &[])
        .unwrap();
    assert_eq!(rows.rows[0][0].as_deref(), Some("app_rw"));
    assert_eq!(rows.rows[0][1].as_deref(), Some("superfield_app"));
    drop(c);
    // No password in what the provider keeps or in the deployment record.
    assert!(!bp.holds_password(sent.to_string().as_bytes()));
    assert_eq!(bp.files_holding_password(&dir.0), Vec::<PathBuf>::new());
    assert!(
        dir.0.join("melt").join("native").exists(),
        "the deployment record was written"
    );
}
