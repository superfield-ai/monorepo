//! `melt init-host` against a CCSD on the operator seal, as the host guide `melt new` writes starts it (feature
//! `melt-host-guide-uses-remote-operator-seal`, ccsd ADR 0022, profile `operator-seal-remote-ssh`).
//!
//! REAL: Postgres from `melt_runtime::testpg`, the shipped `ccsd`, `ccsd-seal-service`, `ccsd-ctl` and
//! `ccsd-pg-broker` as processes (`tests/support_ccsd_proc`), and `melt init-host` as a process. Core starts with
//! `--seal-service`, `--seal-service-uid` and `--seal-service-key`. init-host reaches Postgres only through the
//! administrator's brokers and stores every role password in CCSD. Each stored password is then released through a
//! broker of its own role and logs in, so the vault holds it and the service unseals it. No file under the store
//! holds a KEK.
//!
//! NOT PROVEN (evidence tier: advisory): one host and one UID. The service's socket is its own, with no ssh forward
//! (ccsd's `remote_seal_ssh_process.rs` hand run covers the forward).
//!
//! Defeat run: start core through `support_ccsd_proc` without the seal service. The test then finds the software KEK
//! that core made in the store's `kek/` and fails.

mod support_ccsd;
// Shared with the deploy tests: not every item is used here.
#[allow(dead_code)]
mod support_ccsd_proc;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::USER;
use support_ccsd::{me, Dir};
use support_ccsd_proc::{
    ccsd_bin, ctl_cmd, hex, kek_paths_under, start_ccsd_sealed, text, unhex16, Proc,
};

const ADMIN_PATH: &str = "/melt/db/postgres";
const PROVIDER: &str = "melt-pg";
const SCOPE: &str = "connect";
/// The number in each broker's socket name. No TCP port is opened.
const SOCKET: u16 = 6583;
/// The databases `melt init-host` touches, each through an administrator's broker.
const DATABASES: [&str; 4] = [
    "postgres",
    "superfield_app",
    "superfield_analytics",
    "superfield_audit",
];
/// The roles `melt init-host` makes, and the database each logs in to.
const ROLES: [(&str, &str); 3] = [
    ("app_rw", "superfield_app"),
    ("analytics_w", "superfield_analytics"),
    ("audit_w", "superfield_audit"),
];

fn policy_json(id: &[u8; 16], destination: &str) -> String {
    format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{u}],"paths":["/melt/db/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["{SCOPE}"],"destinations":["{destination}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
        hex(id),
        u = me()
    )
}

/// `ccsd-ctl session keep` on `path`, with a broker for `role` on `database` in `endpoint`.
fn keep_broker(
    sock: &Path,
    upstream: &str,
    endpoint: &Path,
    path: &str,
    role: &str,
    db: &str,
) -> Proc {
    let mut cmd = Command::new(ccsd_bin("ccsd-ctl"));
    cmd.arg("--socket")
        .arg(sock)
        .args(["session", "keep", "--workload", &format!("w-{role}-{db}")])
        .args(["--uid", &me().to_string(), "--path", path])
        .args(["--destination", upstream])
        .args(["--digest", &format!("sha256:{}", hex(&[7u8; 32]))])
        .args(["--scope", SCOPE, "--"])
        .arg(ccsd_bin("ccsd-pg-broker"))
        .arg("--core-socket")
        .arg(sock)
        .args(["--broker-uid", &me().to_string()])
        .arg("--socket-dir")
        .arg(endpoint)
        .args(["--socket-number", &SOCKET.to_string()])
        .args(["--upstream", upstream])
        .args([
            "--path",
            path,
            "--database",
            db,
            "--role",
            role,
            "--scope",
            SCOPE,
        ]);
    Proc::spawn(cmd, "ccsd-pg-broker: listening on")
}

/// A passwordless login through the broker in `endpoint`: who Postgres says it is.
fn login_at(endpoint: &Path, user: &str, db: &str) -> Result<String, String> {
    let mut c = Connection::connect(&ConnectOptions {
        host: endpoint.display().to_string(),
        port: SOCKET,
        user: user.into(),
        password: Redacted::new(String::new()),
        database: db.into(),
        timeout: Some(Duration::from_secs(20)),
        statement_timeout: None,
    })
    .map_err(|e| e.to_string())?;
    let rows = c
        .query("select current_user", &[])
        .map_err(|e| e.to_string())?;
    Ok(rows.rows[0][0].clone().unwrap_or_default())
}

#[test]
fn init_host_stores_every_role_password_on_a_ccsd_with_the_seal_service_and_no_kek_is_in_the_store()
{
    let pg = melt_runtime::testpg::start();
    let upstream = format!("{}:{}", pg.host, pg.port);
    let (sock_dir, store, seal_dir, out_dir) = (
        Dir::new("irs-sock"),
        Dir::new("irs-store"),
        Dir::new("irs-seal"),
        Dir::new("irs-out"),
    );
    let sock = sock_dir.0.join("core.sock");
    let extra = [
        "--create-store".to_string(),
        "--admin".to_string(),
        me().to_string(),
        "--pg-broker".to_string(),
        format!("{}={PROVIDER}", me()),
    ];
    let (ccsd, seal) = start_ccsd_sealed(&sock, &store.0, &extra, &seal_dir.0);
    let log = ccsd.log();
    let created = log
        .lines()
        .find(|l| l.contains("created store"))
        .unwrap_or_else(|| panic!("no created store line: {log}"));
    let store_id = unhex16(created.rsplit(' ').next().unwrap());
    let s = sock.to_str().unwrap();
    let pf = sock_dir.0.join("policy.json");
    fs::write(&pf, policy_json(&store_id, &upstream)).unwrap();
    let applied = ctl_cmd(
        &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
        b"",
    );
    assert!(applied.status.success(), "{:?}", text(&applied));
    // The administrator imports the Postgres password, which makes the vault, on standard input.
    let uid = me().to_string();
    let imported = ctl_cmd(
        &[
            "--socket",
            s,
            "vault",
            "import",
            "--path",
            ADMIN_PATH,
            "--owner-uid",
            &uid,
            "--tier",
            "1",
            "--provider",
            PROVIDER,
        ],
        format!("{}\n", pg.password).as_bytes(),
    );
    assert!(imported.status.success(), "{:?}", text(&imported));

    // One administrator's broker for each database init-host touches, as the guide's step 6 starts them.
    let endpoints: Vec<Dir> = DATABASES.iter().map(|_| Dir::new("irs-adm")).collect();
    let admin: Vec<Proc> = DATABASES
        .iter()
        .zip(&endpoints)
        .map(|(db, ep)| keep_broker(&sock, &upstream, &ep.0, ADMIN_PATH, USER, db))
        .collect();
    let keys_out = out_dir.0.join("host");
    let mut init = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    init.arg("init-host")
        .arg("--out")
        .arg(&keys_out)
        .arg("--ccsd-socket")
        .arg(&sock)
        .args(["--owner-uid", &uid, "--generate"]);
    for (db, ep) in DATABASES.iter().zip(&endpoints) {
        init.arg("--admin-broker")
            .arg(format!("{db}={}:{SOCKET}", ep.0.display()));
    }
    let out = init
        .stdin(Stdio::null())
        .output()
        .expect("run melt init-host");
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "init-host: {stdout}{stderr}");
    drop(admin);
    for (role, _) in ROLES {
        assert!(
            stdout.contains(&format!("/melt/db/{role} version 1")),
            "{role}: {stdout}"
        );
    }

    // Every stored role password releases through the service: a broker of that role logs in with it.
    for (role, db) in ROLES {
        let ep = Dir::new("irs-role");
        let broker = keep_broker(
            &sock,
            &upstream,
            &ep.0,
            &format!("/melt/db/{role}"),
            role,
            db,
        );
        assert_eq!(
            login_at(&ep.0, role, db),
            Ok(role.to_string()),
            "{}",
            broker.log()
        );
    }

    // The store holds no software KEK, and no copy of the service's.
    let service_kek = seal.kek();
    assert_eq!(
        kek_paths_under(&store.0, &[&service_kek]),
        Vec::<std::path::PathBuf>::new(),
        "a KEK under the store"
    );
    drop(ccsd);
}
