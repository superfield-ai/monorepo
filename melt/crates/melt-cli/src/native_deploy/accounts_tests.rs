//! `accounts: separate` with `provider: fastenv` (feature `melt-fastenv-separate-accounts`): the parse of
//! `fastenv.accounts` and `account`, and each refusal, by its line, its exit code and nothing changed. The routing of
//! each account's client to its own server is `tests/native_separate_accounts.rs`, which drives the binary.
//!
//! Evidence class: the parse and refusal code runs for real. The first test serves a fixture provider
//! (`native_job_fixture::FixtureProvider`) on a unix socket, so a spec the parse let through would reach it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use melt_runtime::native_job_fixture::{serve, FixtureProvider};

use crate::deploy::Spec;

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
const BOUNDS: &str = "    limits: {cpu_millis: 500, disk_mb: 256}\n";

/// A fresh directory for one test. The runtime root is `<dir>/melt`, which no refusal may create.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "melt-fastenv-accounts-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn root(&self) -> PathBuf {
        self.0.join("melt")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `melt deploy <spec>` as the binary runs it: the exit code and what it prints. A spec the parse refuses is exit 2,
/// as `main` maps an `Err` of `deploy::cli`.
fn deploy_cli(dir: &Path, text: &str) -> (i32, String) {
    let file = dir.join("spec.yaml");
    fs::write(&file, text).unwrap();
    match crate::deploy::cli(&[file.display().to_string()]) {
        Ok(r) => r,
        Err(e) => (2, format!("error: {e}")),
    }
}

/// A two-service spec under `accounts: separate` with one fastenv server per account: web on 5101, api on 5102.
fn accounts_text(dir: &Path) -> String {
    let d = dir.display();
    format!(
        "release: r1\nprovider: fastenv\ntier: grant\naccounts: separate\nfastenv:\n  accounts:\n    - {{uid: 5101, socket: {d}/a/fastenv.sock, token_file: {d}/a.token, deployment: web, wire_config: {d}/a/op.json, principal: melt-deploy}}\n    - {{uid: 5102, socket: {d}/b/fastenv.sock, token_file: {d}/b.token, deployment: api, wire_config: {d}/b/op.json, principal: melt-deploy}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/web]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    account: 5101\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/api]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    account: 5102\n"
    )
}

/// Exit 2, a line that contains `line`, and nothing under the runtime root.
fn assert_refused(dir: &Dir, text: &str, line: &str) {
    let (code, out) = deploy_cli(&dir.0, text);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains(line), "wanted {line:?} in:\n{out}");
    assert!(!dir.root().exists(), "the runtime root was written:\n{out}");
}

// ---- the image user never stands in for an account ------------------------------------------------------------

const IMAGE_PASSWD: &str =
    "root:x:0:0:root:/root:/bin/sh\napp:x:5101:5101::/srv:/bin/sh\nworker:x:5102:5102::/srv:/bin/sh\n";

/// An image whose `/etc/passwd` names the users 5101 and 5102, put in the image store `<root>/images`, where the
/// native mapping reads a workload's user. Returns the image's index digest.
fn passwd_image_in_store(root: &Path) -> String {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_ustar();
    h.set_mode(0o644);
    h.set_size(IMAGE_PASSWD.len() as u64);
    b.append_data(&mut h, "etc/passwd", IMAGE_PASSWD.as_bytes())
        .unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut gz, &b.into_inner().unwrap()).unwrap();
    let image = super::support_registry::two_platform_image(&[gz.finish().unwrap()]);
    let blobs = root.join("images/blobs/sha256");
    fs::create_dir_all(&blobs).unwrap();
    for (digest, bytes) in &image.blobs {
        fs::write(blobs.join(digest.trim_start_matches("sha256:")), bytes).unwrap();
    }
    image.index
}

/// Criterion 1. Before this feature, a spec whose numeric users each resolve in their image was accepted, and every
/// workload ran as the one fastenv server's UID. It is refused at parse time, naming `fastenv.accounts`, and the
/// served provider sees nothing.
#[test]
fn separate_accounts_on_one_fastenv_server_is_refused_at_parse_even_when_every_user_resolves() {
    let dir = Dir::new("one-server");
    let provider = FixtureProvider::new();
    provider.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
    serve(&dir.0.join("fastenv.sock"), Arc::new(provider.clone())).unwrap();
    fs::write(dir.0.join("fastenv.token"), "job-token\n").unwrap();
    let index = passwd_image_in_store(&dir.root());
    let d = dir.0.display();
    let workload = |name: &str, user: &str| {
        format!("  - name: {name}\n    image: registry.example/app:1@{index}\n    entrypoint: [/{name}]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    user: '{user}'\n")
    };
    let one_server = format!(
        "release: r1\nprovider: fastenv\ntier: grant\naccounts: separate\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: shop}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n{}{}",
        workload("web", "5101"),
        workload("api", "5102")
    );
    // Each user resolves in the image: the mapping alone would let the spec through.
    let plain = Spec::parse(&one_server.replace("accounts: separate\n", "")).unwrap();
    let want = super::desired(&plain).expect("both users resolve in the image");
    assert_eq!(want.services.len(), 2);

    let (code, out) = deploy_cli(&dir.0, &one_server);
    assert_eq!(code, 2, "{out}");
    assert!(
        out.contains("accounts: separate with provider: fastenv needs fastenv.accounts"),
        "{out}"
    );
    assert!(
        provider.effects().is_empty(),
        "the provider was sent {:?}",
        provider.effects()
    );
    let under_root: Vec<_> = fs::read_dir(dir.root())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(under_root, ["images"], "the deploy wrote under the root");
}

// ---- each refusal ----------------------------------------------------------------------------------------------

#[test]
fn a_native_workload_with_no_account_is_refused() {
    let dir = Dir::new("no-account");
    let text = accounts_text(&dir.0).replace("    account: 5102\n", "");
    assert_refused(
        &dir,
        &text,
        "refused: accounts: separate: services.api.account is missing",
    );
}

#[test]
fn an_account_of_root_is_refused() {
    let dir = Dir::new("root");
    let text = accounts_text(&dir.0).replace("account: 5102", "account: 0");
    assert_refused(&dir, &text, "services.api.account is root (0)");
}

#[test]
fn an_account_equal_to_the_deploying_uid_is_refused() {
    let dir = Dir::new("admin");
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    let text = accounts_text(&dir.0)
        .replace("uid: 5102", &format!("uid: {me}"))
        .replace("account: 5102", &format!("account: {me}"));
    assert_refused(
        &dir,
        &text,
        &format!(
            "refused: accounts: separate: services.api.account is UID {me}, the deploying UID"
        ),
    );
}

/// The api's database entry is rotated by a declaration whose broker runs as 5101, web's account.
fn with_rotation(dir: &Path, owner: u32, broker: u32) -> String {
    accounts_text(dir).replace(
        "    account: 5102\n",
        "    account: 5102\n    database: {role: app_rw, name: appdb, endpoint: /nonexistent/pg-api, socket: 6571, volume: pg-api}\n",
    ) + &format!(
        "pg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {{endpoint: /nonexistent/pg-api, socket: 6571}}\n    admin: {{role: postgres, endpoint: /nonexistent/pg-adm, socket: 6571}}\n    ccsd_socket: /nonexistent/ccsd.sock\n    upstream: '127.0.0.1:6570'\n    owner_uid: {owner}\n    broker_uid: {broker}\n"
    )
}

#[test]
fn an_account_equal_to_a_broker_uid_is_refused() {
    let dir = Dir::new("broker");
    assert_refused(
        &dir,
        &with_rotation(&dir.0, 5102, 5101),
        "refused: accounts: separate: pg_rotation app_rw: broker_uid 5101 is the account of service web",
    );
}

#[test]
fn a_rotation_owner_that_is_not_the_workload_account_is_refused() {
    let dir = Dir::new("owner");
    assert_refused(
        &dir,
        &with_rotation(&dir.0, 5103, 5201),
        "refused: accounts: separate: pg_rotation app_rw: owner_uid 5103 is not the account of api (5102)",
    );
}

#[test]
fn two_workloads_on_one_account_are_refused() {
    let dir = Dir::new("shared");
    let text = accounts_text(&dir.0).replace("account: 5102", "account: 5101");
    assert_refused(
        &dir,
        &text,
        "refused: accounts: separate: service api and service web both name account 5101",
    );
}

#[test]
fn two_fastenv_accounts_entries_sharing_a_socket_are_refused() {
    let dir = Dir::new("socket");
    let d = dir.0.display();
    let text = accounts_text(&dir.0).replace(
        &format!("{d}/b/fastenv.sock"),
        &format!("{d}/a/fastenv.sock"),
    );
    assert_refused(
        &dir,
        &text,
        &format!(
            "fastenv.accounts[1].socket: {d}/a/fastenv.sock is also fastenv.accounts[0].socket"
        ),
    );
}

#[test]
fn fastenv_accounts_without_accounts_separate_is_refused() {
    let dir = Dir::new("not-separate");
    let text = accounts_text(&dir.0).replace("accounts: separate\n", "");
    assert_refused(
        &dir,
        &text,
        "deploy spec: fastenv.accounts needs accounts: separate",
    );
}

/// `credentials: ccsd-proxy` under `accounts: separate` (feature `melt-separate-accounts-ccsd-proxy-credentials`):
/// CCSD's watcher is enrolled with each account's fastenv server, so a ccsd-proxy workload in each account parses,
/// and `melt deploy plan` refuses nothing about its credentials. Its only refusals are the account sockets this test
/// does not serve.
#[test]
fn ccsd_proxy_credentials_in_each_account_pass_the_parse_and_the_plan() {
    let dir = Dir::new("ccsd-proxy");
    let text = accounts_text(&dir.0)
        .replace(
            "    account: 5101\n",
            "    account: 5101\n    credentials: {mode: ccsd-proxy}\n",
        )
        .replace(
            "    account: 5102\n",
            "    account: 5102\n    credentials: {mode: ccsd-proxy}\n",
        );
    let spec = Spec::parse(&text).expect("ccsd-proxy under accounts: separate parses");
    for (w, uid) in spec.services.iter().zip([5101, 5102]) {
        assert_eq!(w.native.credentials.as_deref(), Some("ccsd-proxy"));
        assert_eq!(w.account, Some(uid));
    }
    let file = dir.0.join("spec.yaml");
    fs::write(&file, &text).unwrap();
    let (_, out) = crate::deploy::cli(&["plan".to_string(), file.display().to_string()]).unwrap();
    assert!(!out.contains("credentials"), "{out}");
    let refusals: Vec<&str> = out.lines().filter(|l| l.contains("refused")).collect();
    assert!(
        refusals
            .iter()
            .all(|l| l.contains("fastenv.accounts[") && l.contains(".socket")),
        "{out}"
    );
    assert!(!dir.root().exists(), "{out}");
}

/// A token is bound to the process enrolled for it, and each account's client is a process of its own, so melt
/// deploy enrolls each client through `fastenv run-enrolled` with the entry's operator file and principal. An entry
/// without them, or with a CCSD token a workload account could not store, is refused by name with nothing changed.
#[test]
fn an_account_entry_without_its_enrollment_or_with_a_ccsd_token_is_refused() {
    let dir = Dir::new("enroll");
    let d = dir.0.display();
    let entry_b = format!(", wire_config: {d}/b/op.json, principal: melt-deploy");
    let cases = [
        (
            accounts_text(&dir.0).replace(&format!(", wire_config: {d}/b/op.json"), ""),
            "fastenv.accounts[1].wire_config is required".to_string(),
        ),
        (
            accounts_text(&dir.0).replace(
                &format!("wire_config: {d}/b/op.json"),
                "wire_config: b/op.json",
            ),
            "fastenv.accounts[1].wire_config must be an absolute path".to_string(),
        ),
        (
            accounts_text(&dir.0).replace(&entry_b, &format!(", wire_config: {d}/b/op.json")),
            "fastenv.accounts[1].principal is required".to_string(),
        ),
        (
            accounts_text(&dir.0).replace(
                &format!("token_file: {d}/b.token"),
                &format!("token_ccsd: /melt/fastenv/api, ccsd_socket: {d}/ccsd.sock"),
            ),
            "fastenv.accounts[1].token_ccsd: under fastenv.accounts each account's client is enrolled by melt deploy through fastenv run-enrolled".to_string(),
        ),
    ];
    for (text, line) in cases {
        assert_refused(&dir, &text, &line);
    }
}

// ---- the parse ------------------------------------------------------------------------------------------------

#[test]
fn fastenv_accounts_parse_into_one_server_per_account_and_one_spec_per_account() {
    let dir = Dir::new("parse");
    let spec = Spec::parse(&accounts_text(&dir.0)).unwrap();
    assert!(spec.fastenv.is_none());
    let uids: Vec<(u32, u32, &str)> = spec
        .fastenv_accounts
        .iter()
        .map(|a| (a.uid, a.gid, a.conn.deployment.as_str()))
        .collect();
    assert_eq!(uids, [(5101, 5101, "web"), (5102, 5102, "api")]);
    // Each account's client is enrolled through the account's own operator file, as its principal.
    let a = &spec.fastenv_accounts[0];
    assert_eq!(a.wire_config, dir.0.join("a/op.json"));
    assert_eq!(a.principal, "melt-deploy");
    // `user` stays the image's user; `account` is the host UID.
    assert_eq!(spec.services[0].account, Some(5101));
    let web = spec.for_account(5101).unwrap();
    assert_eq!(
        web.services
            .iter()
            .map(|w| w.name.as_str())
            .collect::<Vec<_>>(),
        ["web"]
    );
    assert_eq!(web.fastenv.as_ref().unwrap().deployment, "web");
    assert_eq!(web.native_account, Some(5101));
    // Each account's record lives under its own directory. A one-account spec keeps its path.
    let id = fastenv::backend::DeploymentId::parse("web").unwrap();
    assert_eq!(
        super::record_path(&web, &id),
        dir.root().join("native/accounts/5101/web.json")
    );
    assert!(spec.for_account(4242).is_none());
}

#[test]
fn single_server_fields_beside_fastenv_accounts_are_refused_by_name() {
    let dir = Dir::new("both");
    let d = dir.0.display();
    let text = accounts_text(&dir.0).replace(
        "fastenv:\n  accounts:",
        &format!("fastenv:\n  socket: {d}/fastenv.sock\n  accounts:"),
    );
    assert_refused(&dir, &text, "fastenv: socket name one server");
}

#[test]
fn an_account_that_no_entry_serves_is_refused_by_name() {
    let dir = Dir::new("no-entry");
    let text = accounts_text(&dir.0).replace("account: 5102", "account: 5109");
    assert_refused(
        &dir,
        &text,
        "services.api.account: 5109 is no fastenv.accounts entry's uid",
    );
}

#[test]
fn an_account_on_a_one_server_spec_is_refused_by_name() {
    let dir = Dir::new("one-server-account");
    let d = dir.0.display();
    let text = format!(
        "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: shop}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/web]\n    profile: native-service\n{BOUNDS}    health: {{kind: tcp, port: 9100}}\n    account: 5101\n"
    );
    assert_refused(&dir, &text, "services.web.account needs fastenv.accounts");
}

#[test]
fn the_commands_not_built_for_fastenv_accounts_are_refused_by_name() {
    let dir = Dir::new("not-built");
    let file = dir.0.join("spec.yaml");
    fs::write(&file, accounts_text(&dir.0)).unwrap();
    let f = file.display().to_string();
    for args in [
        vec!["backup-worker".to_string(), f.clone()],
        vec!["forget-job".to_string(), f.clone(), "seed".to_string()],
    ] {
        let (code, out) = crate::deploy::cli(&args).unwrap();
        assert_eq!(code, 2, "{out}");
        assert!(out.contains("is not built for fastenv.accounts"), "{out}");
    }
    assert!(!dir.root().exists());
}

// ---- snapshot, restore, backup and volumes_of per account (feature melt-separate-accounts-snapshot-restore-backup)

/// Two accounts: the database service `db` on 5101 and the guarded job `migrate` on 5102, after it, with a native
/// `snapshot:` section whose volumes are volumes of 5101's server.
fn snapshot_text(dir: &Path) -> String {
    let d = dir.display();
    format!(
        "release: r1\nprovider: fastenv\ntier: grant\naccounts: separate\nfastenv:\n  accounts:\n    - {{uid: 5101, socket: {d}/a/fastenv.sock, token_file: {d}/a.token, deployment: db, wire_config: {d}/a/op.json, principal: melt-deploy}}\n    - {{uid: 5102, socket: {d}/b/fastenv.sock, token_file: {d}/b.token, deployment: mig, wire_config: {d}/b/op.json, principal: melt-deploy}}\nsnapshot: {{service: db, before: migrate, pg_bin: /usr/lib/postgresql/16/bin, timeout_secs: 5, volume: snaps, volume_dir: {d}/vols/snaps, user: app_admin, database: app, broker_volume: {{volume: pgb, volume_dir: {d}/vols/pgb, main: 6571, maintenance: 6572, staging: 6573, scratch: 6574}}}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: migrate\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/migrate]\n    profile: native-service\n{BOUNDS}    after: [db]\n    account: 5102\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    account: 5101\n"
    )
}

/// The snapshot parses under `fastenv.accounts`, and only the spec of the database's account keeps it, so only that
/// account's client runs its tool jobs.
#[test]
fn a_snapshot_under_fastenv_accounts_parses_and_belongs_to_the_database_account() {
    let dir = Dir::new("snapshot-parse");
    let spec =
        Spec::parse(&snapshot_text(&dir.0)).expect("a snapshot under fastenv.accounts parses");
    assert_eq!(super::accounts::snapshot_account(&spec), Some(5101));
    let db = spec.for_account(5101).unwrap();
    assert_eq!(db.snapshot.as_ref().map(|s| s.service.as_str()), Some("db"));
    let mig = spec.for_account(5102).unwrap();
    assert!(
        mig.snapshot.is_none(),
        "the job's account was given the snapshot"
    );
    assert_eq!(mig.jobs[0].name, "migrate");
}

#[test]
fn a_snapshot_whose_database_names_no_account_is_refused_by_name() {
    let dir = Dir::new("snapshot-no-account");
    let text = snapshot_text(&dir.0).replace(
        "    health: {kind: http, port: 9100, path: /healthz}\n    account: 5101\n",
        "    health: {kind: http, port: 9100, path: /healthz}\n",
    );
    assert_refused(&dir, &text, "snapshot: service db names no account");
}

/// `melt deploy restore` and `backup` are no longer refused as not built: they reach the per-account path, whose
/// first check here is the account sockets this test never made. Nothing is written under the runtime root.
#[test]
fn restore_and_backup_under_fastenv_accounts_reach_the_account_path() {
    let dir = Dir::new("snapshot-commands");
    let file = dir.0.join("spec.yaml");
    fs::write(&file, snapshot_text(&dir.0)).unwrap();
    let f = file.display().to_string();
    for args in [
        vec!["backup".to_string(), f.clone()],
        vec!["restore".to_string(), f.clone(), "l1".to_string()],
    ] {
        let (code, out) = crate::deploy::cli(&args).unwrap();
        assert_eq!(code, 2, "{args:?}: {out}");
        assert!(!out.contains("is not built"), "{args:?}: {out}");
        assert!(
            out.contains("refused: fastenv.accounts[0].socket: no socket at"),
            "{args:?}: {out}"
        );
    }
    assert!(!dir.root().join("native").exists());
}

/// A job with `volumes_of` and the service it names, on the accounts `job` and `service`.
fn volumes_of_text(dir: &Path, job: u32, service: u32) -> String {
    let d = dir.display();
    format!(
        "release: r1\nprovider: fastenv\ntier: grant\naccounts: separate\nfastenv:\n  accounts:\n    - {{uid: 5101, socket: {d}/a/fastenv.sock, token_file: {d}/a.token, deployment: db, wire_config: {d}/a/op.json, principal: melt-deploy}}\n    - {{uid: 5102, socket: {d}/b/fastenv.sock, token_file: {d}/b.token, deployment: init, wire_config: {d}/b/op.json, principal: melt-deploy}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: initdb\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/initdb]\n    profile: native-service\n{BOUNDS}    volumes_of: db\n    volumes: {{pgdata: /data}}\n    account: {job}\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n{BOUNDS}    after: [initdb]\n    volumes: {{pgdata: /data}}\n    health: {{kind: http, port: 9100, path: /healthz}}\n    account: {service}\n"
    )
}

/// `volumes_of` that names a service of the job's own account parses. One that names a service of another account
/// is still refused at parse, and the refusal names both accounts.
#[test]
fn volumes_of_is_accepted_within_one_account_and_refused_across_accounts_naming_both() {
    let dir = Dir::new("volumes-of");
    let same = Spec::parse(&volumes_of_text(&dir.0, 5101, 5101))
        .expect("volumes_of within one account parses");
    assert_eq!(same.jobs[0].volumes_of.as_deref(), Some("db"));
    let err = Spec::parse(&volumes_of_text(&dir.0, 5102, 5101)).unwrap_err();
    assert!(
        err.starts_with("jobs.initdb.volumes_of: db runs under account 5101, and initdb runs under account 5102."),
        "{err}"
    );
    assert_refused(
        &dir,
        &volumes_of_text(&dir.0, 5102, 5101),
        "jobs.initdb.volumes_of: db runs under account 5101, and initdb runs under account 5102",
    );
}

// ---- the canonical document --------------------------------------------------------------------------------------

/// deploy.md's Limits line for `provider: fastenv` under "Separate accounts" is replaced by the per-account server
/// model, and the old sentence is gone.
#[test]
fn deploy_md_describes_the_per_account_server_model_and_not_the_old_limit() {
    let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../docs/design/deploy.md");
    let doc = fs::read_to_string(&path).unwrap();
    for gone in [
        "so a spec with `accounts: separate` and that provider is refused at the mapping, as any `user` is",
        "Separate accounts run on melt's own launcher.",
        "A watcher across several servers is a follow-up.",
        "A `snapshot:`, `volumes_of`, `melt deploy restore`, `backup`, `backup-worker` and `forget-job` under `fastenv.accounts`. Each is refused by name",
    ] {
        assert!(!doc.contains(gone), "deploy.md still says: {gone}");
    }
    for kept in [
        "### Separate accounts on the fastenv provider",
        "one fastenv server per workload account",
        "`<root>/native/accounts/<uid>/`",
        "CCSD credentials under separate accounts.",
        "one `--fastenv FILE` per such account, and each FILE names `account_uid`",
        // Where `accounts: separate` is introduced, the per-account rule of snapshot, restore, backup and volumes_of.
        "The per-account rule for data.",
        "run their tool jobs under the fastenv server of the account that owns the snapshot's database service",
        "Snapshot, restore and backup per account.",
    ] {
        assert!(doc.contains(kept), "deploy.md lacks: {kept}");
    }
}

/// Owner decision of 15 December 2026: fastenv provides the main isolation between workloads, the one-account model
/// is the default and not "development only", and `accounts: separate` is an opt-in, never the target for every
/// named service. deploy.md and runtime-unprivileged.md say so, and the old framing is gone.
#[test]
fn deploy_md_frames_separate_accounts_as_an_opt_in_and_fastenv_as_the_main_isolation() {
    let docs =
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../docs/design");
    let deploy = fs::read_to_string(docs.join("deploy.md")).unwrap();
    for gone in [
        "now for development only",
        "for development only, with its risks",
        "and it is not for production (\"Operator order for a new host\"",
        "A production host must not use this model",
        "The one-account model stays for development",
        "stays for development and is the default",
        "Those are the one-account model, for development and staging only.",
    ] {
        assert!(!deploy.contains(gone), "deploy.md still says: {gone}");
    }
    for kept in [
        "**Isolation between workloads: fastenv provides the main isolation** (owner decision of 15 December 2026",
        "Unix account separation is an opt-in, not a default and not a target for every named service.",
        "**The one-account model**, the default (owner decision of 15 December 2026",
        "It is an opt-in, for a specific case that justifies it (owner decision of 15 December 2026",
    ] {
        assert!(deploy.contains(kept), "deploy.md lacks: {kept}");
    }
    let unpriv = fs::read_to_string(docs.join("runtime-unprivileged.md")).unwrap();
    for kept in [
        "Isolation between workloads comes mainly from fastenv, not from Unix accounts",
        "Unix account separation, `accounts: separate`, is an opt-in for a specific case that justifies it",
    ] {
        assert!(unpriv.contains(kept), "runtime-unprivileged.md lacks: {kept}");
    }
}
