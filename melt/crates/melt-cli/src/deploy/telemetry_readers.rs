//! An operator's read-only telemetry role and its CCSD broker (feature `melt-deploy-telemetry-reader-role-and-broker`,
//! `docs/design/deploy.md`, "An operator's telemetry reader", ccsd ADR 0013 and ADR 0035).
//!
//! A broker admits only its session's principal (ccsd ADR 0013, item 3), so an operator cannot read through the
//! application's broker, and the application's role may write the whole database. A spec's `telemetry_readers:` list
//! declares, for each operator account, a login that may only read schema `episodes`. For each entry `melt deploy`:
//!
//! 1. Through the administrator's CCSD broker on the database, creates the role once: `LOGIN`, `NOSUPERUSER`,
//!    `NOCREATEDB`, `NOCREATEROLE`, `NOINHERIT`, no membership. Its password is random and goes only to CCSD and, as a
//!    SCRAM-SHA-256 verifier, to Postgres. On every deploy it grants `CONNECT` on the database, makes schema
//!    `episodes` if it is missing, grants `USAGE` on it and `SELECT` on every table in it, and sets the default
//!    privileges so a table the administrator makes there later is readable too. A deploy that finds the role
//!    changes no password.
//! 2. Stores the password in CCSD at the entry's `path`, Tier 1, owned by `owner_uid`.
//! 3. Starts `ccsd-pg-broker` in plain mode on the entry's endpoint, as `broker_uid`, under a session bound for
//!    `owner_uid`, and starts the session supervisor that keeps it. Those steps, `status`, `resume` and `stop` are
//!    the ones a `pg_rotation:` entry uses (`super::pg_rotation`, `super::pg_session`): an entry is a
//!    [`PgRotationSpec`] whose `rotation` is false.
//!
//! The CCSD policy rule that lets `owner_uid` read the entry stays the operator's step, as for `pg_rotation:`.

use std::path::PathBuf;

use melt_cred::ccsd::CcsdClient;
use melt_cred::policy::random_password;
use melt_pg::escape::{quote_ident, quote_literal};
use melt_pg::Connection;
use serde_json::Value;
use zeroize::Zeroizing;

use super::pg_rotation::{
    admin_connection, ccsd_failure, endpoint_of, is_host_port, listening, me, valid_role,
    valid_vault_path, PgRotationSpec, CCSD_TIMEOUT, TIER,
};
use super::{Fields, Spec, Workload};

/// The one schema a reader may read: the `episodes` telemetry store (`anomaly::store::EPISODES_DDL`).
pub const SCHEMA: &str = "episodes";

fn parse_entry(i: usize, v: &Value) -> Result<PgRotationSpec, String> {
    let what = format!("telemetry_readers[{i}]");
    let mut f = Fields::new(&what, v)?;
    let role = f.required("role")?;
    if !valid_role(&role) {
        return Err(format!(
            "{what}: role {role:?} must be 1 to 63 of a-z, 0-9 and _, and not start with a digit"
        ));
    }
    let database = f.required("database")?;
    if !super::valid_db_name(&database) {
        return Err(format!("{what}: database {database:?} is not a valid name"));
    }
    let bv = f.get("broker").ok_or_else(|| {
        format!(
            "{what}: broker is required: the endpoint and socket the reader's broker listens on"
        )
    })?;
    let mut bf = Fields::new(&format!("{what}.broker"), bv)?;
    let broker = endpoint_of(&format!("{what}.broker"), &mut bf)?;
    bf.done()?;
    let av = f.get("admin").ok_or_else(|| {
        format!(
            "{what}: admin is required: the Postgres administrator's CCSD broker on the database"
        )
    })?;
    let mut af = Fields::new(&format!("{what}.admin"), av)?;
    let admin_role = af.required("role")?;
    let admin_broker = endpoint_of(&format!("{what}.admin"), &mut af)?;
    af.done()?;
    if !valid_role(&admin_role) {
        return Err(format!(
            "{what}.admin: role {admin_role:?} is not a valid role name"
        ));
    }
    if admin_role == role {
        return Err(format!(
            "{what}: role {role} is the administrator's role (admin.role). A reader is a role of its own"
        ));
    }
    if admin_broker.path() == broker.path() {
        return Err(format!(
            "{what}: broker names the administrator's socket (admin). The reader's broker never logs in as the administrator"
        ));
    }
    let ccsd_socket = PathBuf::from(f.required("ccsd_socket")?);
    if !ccsd_socket.is_absolute() {
        return Err(format!(
            "{what}: ccsd_socket must be the absolute path of the CCSD daemon's socket"
        ));
    }
    let upstream = f.required("upstream")?;
    if !is_host_port(&upstream) {
        return Err(format!(
            "{what}: upstream must be HOST:PORT, not {upstream:?}"
        ));
    }
    let path = f
        .string("path")?
        .unwrap_or_else(|| format!("/melt/db/{role}"));
    if !valid_vault_path(&path) {
        return Err(format!(
            "{what}: path {path:?} must be an absolute CCSD path of letters, digits, '/', '-', '_' and '.'"
        ));
    }
    let provider = f
        .string("provider")?
        .unwrap_or_else(|| crate::init_host::DEFAULT_PROVIDER.to_string());
    let scope = f.string("scope")?.unwrap_or_else(|| "connect".to_string());
    let uid = |f: &mut Fields<'_>, key: &'static str| -> Result<u32, String> {
        match f.number(key)? {
            None => Ok(me()),
            Some(u) => u32::try_from(u).map_err(|_| format!("{what}: {key} is not a UID")),
        }
    };
    let owner_uid = uid(&mut f, "owner_uid")?;
    let broker_uid = uid(&mut f, "broker_uid")?;
    let broker_bin = f.string("broker_bin")?.map(PathBuf::from);
    if broker_bin.as_ref().is_some_and(|p| !p.is_absolute()) {
        return Err(format!("{what}: broker_bin must be an absolute path"));
    }
    f.done()?;
    Ok(PgRotationSpec {
        role,
        database,
        broker,
        admin_role,
        admin_broker,
        ccsd_socket,
        upstream,
        path,
        admin_path: String::new(),
        provider,
        scope,
        owner_uid,
        broker_uid,
        group: String::new(),
        blue: String::new(),
        green: String::new(),
        rotation_admin: String::new(),
        member_of: Vec::new(),
        grant_tables: None,
        broker_bin,
        rotation: false,
    })
}

/// The `telemetry_readers:` list.
pub(super) fn parse_list(v: &Value) -> Result<Vec<PgRotationSpec>, String> {
    let Value::Array(a) = v else {
        return Err("telemetry_readers must be a list".into());
    };
    if a.is_empty() {
        return Err("telemetry_readers is empty: name an entry or drop the key".into());
    }
    a.iter()
        .enumerate()
        .map(|(i, e)| parse_entry(i, e))
        .collect()
}

/// A reader's role is no workload's database role and no role a `pg_rotation:` entry makes or names. Its broker socket
/// is no workload's, no `pg_rotation:` entry's and no other reader's. No two readers share a role or a CCSD path.
pub(super) fn check(
    list: &[PgRotationSpec],
    jobs: &[Workload],
    services: &[Workload],
    rotation: &[PgRotationSpec],
) -> Result<(), String> {
    let workloads = jobs
        .iter()
        .map(|w| ("job", w))
        .chain(services.iter().map(|w| ("service", w)));
    for (i, d) in list.iter().enumerate() {
        let what = format!("telemetry_readers[{i}]");
        let sock = d.broker.path();
        for (kind, w) in workloads.clone() {
            for e in &w.databases {
                if e.role == d.role {
                    return Err(format!(
                        "{what}: role {} is the database role of {kind} {}. A reader is a role of its own, never the application's",
                        d.role, w.name
                    ));
                }
                if e.credentials.socket_path().as_ref() == Some(&sock) {
                    return Err(format!(
                        "{what}: broker socket {} is the database broker of {kind} {}. A reader's broker is its own",
                        sock.display(),
                        w.name
                    ));
                }
            }
        }
        for (j, r) in rotation.iter().enumerate() {
            let made = [
                &r.role,
                &r.group,
                &r.blue,
                &r.green,
                &r.rotation_admin,
                &r.admin_role,
            ];
            if made.contains(&&d.role) || r.member_of.contains(&d.role) {
                return Err(format!(
                    "{what}: role {} is a role pg_rotation[{j}] makes or names. A reader is a role of its own",
                    d.role
                ));
            }
            if r.broker.path() == sock || r.admin_broker.path() == sock {
                return Err(format!(
                    "{what}: broker socket {} is a socket pg_rotation[{j}] names. A reader's broker is its own",
                    sock.display()
                ));
            }
            if r.path == d.path || r.admin_path == d.path {
                return Err(format!(
                    "{what}: path {} is a CCSD entry pg_rotation[{j}] names",
                    d.path
                ));
            }
        }
        for (j, o) in list.iter().enumerate().skip(i + 1) {
            if o.broker.path() == sock {
                return Err(format!(
                    "{what} and telemetry_readers[{j}] name the same broker socket {}",
                    sock.display()
                ));
            }
            if o.role == d.role {
                return Err(format!(
                    "{what} and telemetry_readers[{j}] name the same role {}",
                    d.role
                ));
            }
            if o.path == d.path {
                return Err(format!(
                    "{what} and telemetry_readers[{j}] name the same CCSD path {}",
                    d.path
                ));
            }
        }
    }
    Ok(())
}

/// What `melt deploy plan` prints for each reader. Reads only.
pub(crate) fn plan_lines(spec: &Spec) -> Vec<String> {
    spec.telemetry_readers
        .iter()
        .map(|d| {
            let have = if listening(&d.broker.path()) {
                "a broker already listens, it is kept"
            } else {
                "starts ccsd-pg-broker"
            };
            format!(
                "telemetry reader {}: database {}, schema {SCHEMA} read-only, broker {} for uid {} ({have}; the role is provisioned once through the admin broker at {})",
                d.role,
                d.database,
                d.broker.path().display(),
                d.owner_uid,
                d.admin_broker.path().display()
            )
        })
        .collect()
}

/// Provisions every reader, then starts its broker and its session supervisor. `Ok` lines say what happened. An
/// `Err` names the reader and the refusal. A spec with no `telemetry_readers:` returns at once and touches nothing.
pub(crate) fn ensure(spec: &Spec) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    // Taken once, before the first change under the state directory, and held for every reader after it.
    let mut lock = None;
    for d in &spec.telemetry_readers {
        lines.extend(provision(d)?);
        if lock.is_none() {
            lock = Some(super::pg_rotation::lock_state(spec)?);
        }
        // A supervisor that runs would start the broker again behind this call, so it ends first.
        super::pg_session::stop_supervisor(spec, d);
        lines.push(super::pg_rotation::start_broker(spec, d)?);
        lines.extend(super::pg_session::ensure_supervisor(spec, d, false)?);
    }
    Ok(lines)
}

fn q(d: &PgRotationSpec, name: &str) -> Result<String, String> {
    quote_ident(name).map_err(|_| format!("{}: {name} holds a NUL", d.label()))
}

/// The statement that makes the role. The password arrives as a verifier.
fn create_sql(d: &PgRotationSpec, verifier: &str) -> Result<String, String> {
    let lit =
        quote_literal(verifier).map_err(|_| format!("{}: the verifier holds a NUL", d.label()))?;
    Ok(format!(
        "create role {} login nosuperuser nocreatedb nocreaterole noinherit noreplication nobypassrls password {lit};",
        q(d, &d.role)?
    ))
}

/// The grants every deploy applies: read schema `episodes` and nothing else, now and for every table the
/// administrator makes there later.
fn grants_sql(d: &PgRotationSpec) -> Result<String, String> {
    let (r, db, adm, s) = (
        q(d, &d.role)?,
        q(d, &d.database)?,
        q(d, &d.admin_role)?,
        q(d, SCHEMA)?,
    );
    Ok(format!(
        "grant connect on database {db} to {r};\
         create schema if not exists {s};\
         grant usage on schema {s} to {r};\
         grant select on all tables in schema {s} to {r};\
         alter default privileges for role {adm} in schema {s} grant select on tables to {r};"
    ))
}

/// What the database holds for the role: `None` when it has none, else whether it holds more than a reader may.
fn role_state(admin: &mut Connection, d: &PgRotationSpec) -> Result<Option<Vec<String>>, String> {
    let rows = admin
        .query(
            "select rolsuper::text, rolcreatedb::text, rolcreaterole::text, rolbypassrls::text, rolreplication::text, \
             rolcanlogin::text, \
             (select count(*) from pg_auth_members m where m.member = r.oid)::text \
             from pg_roles r where rolname = $1",
            &[Some(d.role.as_str())],
        )
        .map_err(|e| format!("{}: cannot read pg_roles: {e}", d.label()))?;
    let Some(row) = rows.rows.first() else {
        return Ok(None);
    };
    let col = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
    let mut wrong = Vec::new();
    for (i, name) in [
        (0, "superuser"),
        (1, "createdb"),
        (2, "createrole"),
        (3, "bypassrls"),
        (4, "replication"),
    ] {
        if col(i) == "true" {
            wrong.push(name.to_string());
        }
    }
    if col(5) != "true" {
        wrong.push("no login".into());
    }
    if col(6) != "0" {
        wrong.push(format!("membership in {} role(s)", col(6)));
    }
    Ok(Some(wrong))
}

/// Make the role once and store its password in CCSD, then apply the grants. A deploy that finds the role changes no
/// password. A role that holds more than a reader may is refused, not narrowed: the deploy does not guess who gave it.
fn provision(d: &PgRotationSpec) -> Result<Vec<String>, String> {
    let mut admin = admin_connection(d)?;
    let grants = grants_sql(d)?;
    let mut lines = Vec::new();
    match role_state(&mut admin, d)? {
        Some(wrong) if !wrong.is_empty() => {
            return Err(format!(
                "{}: role {} exists and holds more than a reader may ({}). Drop it or take those rights away by hand",
                d.label(),
                d.role,
                wrong.join(", ")
            ));
        }
        Some(_) => {
            admin.batch_execute(&grants).map_err(|e| {
                format!(
                    "{}: granting read on schema {SCHEMA} failed: {e}",
                    d.label()
                )
            })?;
            lines.push(format!(
                "{}: role {} exists, so no password changed; read on schema {SCHEMA} granted",
                d.label(),
                d.role
            ));
        }
        None => {
            let pw = random_password()
                .map(Zeroizing::new)
                .map_err(|e| format!("no randomness: {e}"))?;
            // CCSD first. A failure after this leaves an unused version of the entry, and a rerun imports the next.
            let connect = || {
                CcsdClient::connect(&d.ccsd_socket, CCSD_TIMEOUT).map_err(|e| {
                    format!(
                        "{}: cannot reach the CCSD daemon at {}: {e}",
                        d.label(),
                        d.ccsd_socket.display()
                    )
                })
            };
            let mut ccsd = connect()?;
            match ccsd.vault_init() {
                Ok(()) => {}
                // The client drops its connection after a refusal, so the import goes on a new one.
                Err(e) if e.is_vault_exists() => ccsd = connect()?,
                Err(e) => return Err(ccsd_failure(d, "the vault init", e)),
            }
            ccsd.vault_import(d.owner_uid, &d.path, TIER, &d.provider, pw.as_bytes())
                .map_err(|e| ccsd_failure(d, &format!("the import of {}", d.path), e))?;
            let sql = Zeroizing::new(format!(
                "{}{grants}",
                create_sql(d, &melt_pg::scram_verifier(&pw))?
            ));
            admin
                .batch_execute(&sql)
                .map_err(|e| format!("{}: provisioning the role failed: {e}", d.label()))?;
            lines.push(format!(
                "{}: provisioned role {} with read on schema {SCHEMA} only, and stored {} in CCSD for UID {}",
                d.label(),
                d.role,
                d.path,
                d.owner_uid
            ));
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::super::pg_rotation::{account_refusals, state_dir};
    use super::*;
    use std::fs;

    const D: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    /// A spec with one job whose database entry is `app_rw` on `appdb`, one service, and `extra`. No path exists.
    fn spec_text(extra: &str) -> String {
        format!(
            "release: r1\nruntime: {{root: /nonexistent/tro-unit, cgroup: /sys/fs/cgroup/x}}\njobs:\n  - name: j\n    image: a@sha256:{D}\n    database: {{role: app_rw, name: appdb, endpoint: /nonexistent/tro-app, socket: 6571}}\nservices:\n  - name: s\n    image: b@sha256:{D}\n    health: {{kind: tcp, port: 8080, deadline_secs: 5}}\n{extra}"
        )
    }

    const READER: &str = "telemetry_readers:\n  - role: telemetry_ro\n    database: appdb\n    broker: {endpoint: /nonexistent/tro-ro, socket: 6571}\n    admin: {role: postgres, endpoint: /nonexistent/tro-adm, socket: 6571}\n    ccsd_socket: /nonexistent/tro-ccsd.sock\n    upstream: '127.0.0.1:6570'\n";

    const ROTATION: &str = "pg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {endpoint: /nonexistent/tro-app, socket: 6571}\n    admin: {role: postgres, endpoint: /nonexistent/tro-adm, socket: 6571}\n    ccsd_socket: /nonexistent/tro-ccsd.sock\n    upstream: '127.0.0.1:6570'\n";

    fn refused(extra: &str) -> String {
        Spec::parse(&spec_text(extra)).unwrap_err()
    }

    #[test]
    fn a_reader_parses_with_defaults_and_is_a_plain_broker() {
        let spec = Spec::parse(&spec_text(READER)).unwrap();
        let [d] = spec.telemetry_readers.as_slice() else {
            panic!("one reader")
        };
        assert!(!d.rotation);
        assert_eq!(d.label(), "telemetry reader telemetry_ro");
        assert_eq!(d.path, "/melt/db/telemetry_ro");
        assert_eq!(d.provider, "melt-pg");
        assert_eq!(d.scope, "connect");
        assert_eq!((d.owner_uid, d.broker_uid), (me(), me()));
        assert!(spec.pg_rotation.is_empty());
        assert_eq!(spec.brokers().count(), 1);
        // The reader's broker is one the plan does not call missing.
        assert_eq!(
            super::super::pg_rotation::declared_sockets(&spec),
            vec![PathBuf::from("/nonexistent/tro-ro/.s.PGSQL.6571")]
        );
        // Beside a rotation entry, each keeps its own kind.
        let both = Spec::parse(&spec_text(&format!("{ROTATION}{READER}"))).unwrap();
        let kinds: Vec<bool> = both.brokers().map(|d| d.rotation).collect();
        assert_eq!(kinds, vec![true, false]);
    }

    #[test]
    fn a_spec_without_readers_has_none_and_ensure_touches_nothing() {
        let spec = Spec::parse(&spec_text("")).unwrap();
        assert!(spec.telemetry_readers.is_empty());
        assert_eq!(ensure(&spec), Ok(Vec::new()));
        assert!(plan_lines(&spec).is_empty());
        assert!(!state_dir(&spec).exists());
    }

    /// Each refusal names `telemetry_readers[0]` and the field.
    #[test]
    fn parse_refusals_name_the_entry_and_the_field() {
        let cases: Vec<(String, &str)> = vec![
            (
                READER.replace("role: telemetry_ro", "role: 'Bad;Role'"),
                "telemetry_readers[0]: role \"Bad;Role\"",
            ),
            (
                READER.replace("role: telemetry_ro", "role: app_rw"),
                "telemetry_readers[0]: role app_rw is the database role of job j",
            ),
            (
                READER.replace("role: telemetry_ro", "role: postgres"),
                "telemetry_readers[0]: role postgres is the administrator's role (admin.role)",
            ),
            (
                READER.replace("endpoint: /nonexistent/tro-ro", "endpoint: /nonexistent/tro-app"),
                "telemetry_readers[0]: broker socket /nonexistent/tro-app/.s.PGSQL.6571 is the database broker of job j",
            ),
            (
                READER.replace("endpoint: /nonexistent/tro-ro", "endpoint: /nonexistent/tro-adm"),
                "telemetry_readers[0]: broker names the administrator's socket (admin)",
            ),
            (
                READER.replace("ccsd_socket: /nonexistent/tro-ccsd.sock", "ccsd_socket: tro.sock"),
                "telemetry_readers[0]: ccsd_socket must be the absolute path",
            ),
            (
                format!("{READER}    broker_bin: bin/ccsd-pg-broker\n"),
                "telemetry_readers[0]: broker_bin must be an absolute path",
            ),
            (
                format!("{READER}    password: hunter2\n"),
                "telemetry_readers[0]: unknown field password",
            ),
            (
                READER.replace("    upstream: '127.0.0.1:6570'\n", ""),
                "telemetry_readers[0]: upstream is required",
            ),
            (
                READER.replace("endpoint: /nonexistent/tro-ro", "endpoint: tro-ro"),
                "telemetry_readers[0].broker: endpoint must be an absolute path",
            ),
            ("telemetry_readers: []\n".to_string(), "telemetry_readers is empty"),
        ];
        for (extra, want) in cases {
            let e = refused(&extra);
            assert!(e.contains(want), "want {want:?}, got {e:?}");
        }
        // Beside a rotation entry: the rotation's own roles and sockets are not the reader's.
        let e = refused(&format!(
            "{ROTATION}{}",
            READER.replace("role: telemetry_ro", "role: app_rw_blue")
        ));
        assert!(
            e.contains(
                "telemetry_readers[0]: role app_rw_blue is a role pg_rotation[0] makes or names"
            ),
            "{e}"
        );
        // Two readers on one socket.
        let second = READER
            .replace("telemetry_readers:\n", "")
            .replace("role: telemetry_ro", "role: telemetry_ro2");
        let e = refused(&format!("{READER}{second}"));
        assert!(
            e.contains("telemetry_readers[0] and telemetry_readers[1] name the same broker socket"),
            "{e}"
        );
    }

    /// A parse refusal leaves `melt deploy` with an error, which `main` turns into exit 2, before anything is read
    /// from the host or changed.
    #[test]
    fn the_command_refuses_a_bad_reader_before_it_changes_anything() {
        let dir = std::env::temp_dir().join(format!("tro-cli-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("deploy.yaml");
        let root = dir.join("root");
        let text = spec_text(&READER.replace("role: telemetry_ro", "role: app_rw"))
            .replace("/nonexistent/tro-unit", &root.display().to_string());
        fs::write(&file, text).unwrap();
        for sub in [None, Some("plan")] {
            let mut args: Vec<String> = sub.into_iter().map(String::from).collect();
            args.push(file.display().to_string());
            let e = super::super::cli(&args).unwrap_err();
            assert!(e.contains("telemetry_readers[0]: role app_rw"), "{e}");
        }
        assert!(!root.exists(), "nothing was written under the runtime root");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A spec with `accounts: separate`, a job and a service under their own UIDs, and one reader.
    fn separate(owner: u32, broker: u32) -> Spec {
        let text = format!(
            "release: r1\naccounts: separate\nruntime: {{root: /nonexistent/tro-unit, cgroup: /sys/fs/cgroup/x}}\njobs:\n  - name: j\n    image: a@sha256:{D}\n    user: '5001:5001'\n    database: {{role: app_rw, name: appdb, endpoint: /nonexistent/tro-app, socket: 6571}}\nservices:\n  - name: s\n    image: b@sha256:{D}\n    user: '5002:5002'\n    health: {{kind: tcp, port: 8080, deadline_secs: 5}}\n{READER}    owner_uid: {owner}\n    broker_uid: {broker}\n"
        );
        Spec::parse(&text).unwrap()
    }

    #[test]
    fn account_refusals_cover_readers_under_separate_accounts() {
        let admin = me();
        assert_eq!(
            account_refusals(&separate(5004, 5003)),
            Vec::<String>::new()
        );
        let refused = |spec: &Spec, want: &str| {
            let got = account_refusals(spec);
            assert!(got.iter().any(|l| l.contains(want)), "{want}: {got:?}");
        };
        refused(
            &separate(admin, 5003),
            "accounts: separate: telemetry_readers[0] (telemetry_ro): owner_uid is the deploying UID",
        );
        refused(
            &separate(5004, admin),
            "accounts: separate: telemetry_readers[0] (telemetry_ro): broker_uid is the deploying UID",
        );
        refused(
            &separate(5004, 5004),
            "accounts: separate: telemetry_readers[0] (telemetry_ro): broker_uid and owner_uid are both 5004",
        );
        refused(
            &separate(5004, 5002),
            "telemetry_readers[0] (telemetry_ro): broker_uid 5002 is the account of service s",
        );
        // Root, in either model.
        refused(
            &separate(0, 5003),
            "telemetry_readers[0] (telemetry_ro): owner_uid is root",
        );
        let one = Spec::parse(&spec_text(&format!("{READER}    broker_uid: 0\n"))).unwrap();
        refused(
            &one,
            "telemetry_readers[0] (telemetry_ro): broker_uid is root",
        );
        // The one-account model leaves both to the deploying UID, and is not refused.
        let one = Spec::parse(&spec_text(READER)).unwrap();
        assert_eq!(account_refusals(&one), Vec::<String>::new());

        // Deploy and plan both refuse with exit code 2 and change nothing.
        let root = std::env::temp_dir().join(format!("tro-refused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (owner, broker, want) in [
            (admin, 5003, "owner_uid is the deploying UID"),
            (5004, 5004, "broker_uid and owner_uid are both 5004"),
        ] {
            let mut spec = separate(owner, broker);
            spec.root = root.clone();
            let deployed = super::super::deploy(&spec).unwrap();
            let planned = super::super::plan::plan(&spec).unwrap();
            for report in [deployed, planned] {
                assert_eq!(report.code, 2, "{:?}", report.lines);
                assert!(
                    report.lines.iter().any(|l| l.starts_with(
                        "refused: accounts: separate: telemetry_readers[0] (telemetry_ro)"
                    ) && l.contains(want)),
                    "{:?}",
                    report.lines
                );
                assert_eq!(report.lines.last().unwrap(), "nothing was changed");
            }
            assert!(!state_dir(&spec).exists());
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// `melt deploy plan` prints the reader line and starts no broker.
    #[test]
    fn the_plan_prints_the_reader_line_and_starts_no_broker() {
        let spec = Spec::parse(&spec_text(READER)).unwrap();
        assert_eq!(
            plan_lines(&spec),
            vec![format!(
                "telemetry reader telemetry_ro: database appdb, schema episodes read-only, broker /nonexistent/tro-ro/.s.PGSQL.6571 for uid {} (starts ccsd-pg-broker; the role is provisioned once through the admin broker at /nonexistent/tro-adm/.s.PGSQL.6571)",
                me()
            )]
        );
        let root = std::env::temp_dir().join(format!("tro-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut spec = spec;
        spec.root = root.clone();
        let report = super::super::plan::plan(&spec).unwrap();
        assert!(
            report.lines.iter().any(|l| l.starts_with(
                "telemetry reader telemetry_ro: database appdb, schema episodes read-only"
            )),
            "{:?}",
            report.lines
        );
        // The admin broker is down, so the plan names it as a step it cannot plan.
        assert!(
            report
                .lines
                .iter()
                .any(|l| l.contains("telemetry reader telemetry_ro: admin broker unreachable")),
            "{:?}",
            report.lines
        );
        assert!(!state_dir(&spec).exists(), "the plan started nothing");
        assert!(!PathBuf::from("/nonexistent/tro-ro/.s.PGSQL.6571").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_admin_broker_is_refused_by_name_before_anything_is_provisioned() {
        let spec = Spec::parse(&spec_text(READER)).unwrap();
        let e = ensure(&spec).unwrap_err();
        assert!(
            e.contains("telemetry reader telemetry_ro: no CCSD Postgres broker listens at /nonexistent/tro-adm/.s.PGSQL.6571"),
            "{e}"
        );
        assert!(!state_dir(&spec).exists());
    }

    #[test]
    fn the_role_carries_a_verifier_and_the_grants_read_episodes_only() {
        let spec = Spec::parse(&spec_text(READER)).unwrap();
        let d = &spec.telemetry_readers[0];
        assert_eq!(
            create_sql(d, "SCRAM-SHA-256$v").unwrap(),
            "create role \"telemetry_ro\" login nosuperuser nocreatedb nocreaterole noinherit noreplication nobypassrls password 'SCRAM-SHA-256$v';"
        );
        let g = grants_sql(d).unwrap();
        for part in [
            "grant connect on database \"appdb\" to \"telemetry_ro\";",
            "create schema if not exists \"episodes\";",
            "grant usage on schema \"episodes\" to \"telemetry_ro\";",
            "grant select on all tables in schema \"episodes\" to \"telemetry_ro\";",
            "alter default privileges for role \"postgres\" in schema \"episodes\" grant select on tables to \"telemetry_ro\";",
        ] {
            assert!(g.contains(part), "{part} is not in {g}");
        }
        for never in [
            "public",
            "insert",
            "update",
            "delete",
            "create on",
            "all privileges",
        ] {
            assert!(!g.contains(never), "{never} is in {g}");
        }
    }
}
