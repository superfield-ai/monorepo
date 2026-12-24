use super::*;
use std::path::Path;

fn parse(a: &[&str]) -> Result<Args, String> {
    parse_args(a.iter().map(|s| s.to_string()))
}

const BASE: [&str; 4] = ["--socket", "s", "--allow-uid", "1000"];
const ID: &str = "000102030405060708090a0b0c0d0e0f";

/// The flags of a store start, with `--seal-service seal.sock` added when the
/// test names no seal and no hardened profile: the one helper the parse tests
/// share. Parsing connects to nothing (feature `ccsd-software-seal-retired`).
fn with(extra: &[&str]) -> Result<Args, String> {
    let mut v: Vec<&str> = BASE.to_vec();
    v.extend_from_slice(extra);
    let names_seal = [
        "--seal-service",
        "--migrate-from-software-kek",
        "--test-software-seal",
        "hardened",
    ]
    .iter()
    .any(|f| extra.contains(f));
    if extra.contains(&"--store") && !names_seal {
        v.extend(["--seal-service", "seal.sock"]);
    }
    parse(&v)
}

/// The flags exactly as given, with no seal added.
fn bare(extra: &[&str]) -> Result<Args, String> {
    let mut v: Vec<&str> = BASE.to_vec();
    v.extend_from_slice(extra);
    parse(&v)
}

fn bare_err(extra: &[&str]) -> String {
    match bare(extra) {
        Err(e) => e,
        Ok(_) => panic!("{extra:?} was accepted"),
    }
}

fn err(extra: &[&str]) -> String {
    match with(extra) {
        Err(e) => e,
        Ok(_) => panic!("{extra:?} was accepted"),
    }
}

#[test]
fn an_mcp_peer_is_off_by_default_and_never_an_admin_a_responder_or_a_broker() {
    let s = with(&["--store", "d", "--create-store"])
        .unwrap()
        .store
        .unwrap();
    assert!(s.mcp_peers.is_empty());
    let s = with(&["--store", "d", "--create-store", "--mcp-peer", "1000"])
        .unwrap()
        .store
        .unwrap();
    assert_eq!(s.mcp_peers, BTreeSet::from([1000]));
    for other in [["--admin", "1000"], ["--responder", "1000"]] {
        let mut a = vec!["--store", "d", "--create-store", "--mcp-peer", "1000"];
        a.extend(other);
        assert!(err(&a).contains("--mcp-peer UID 1000 is also"), "{other:?}");
    }
    assert!(
        err(&["--store", "d", "--create-store", "--mcp-peer", "4242"])
            .contains("--mcp-peer UID 4242 is not an --allow-uid")
    );
    assert!(err(&["--mcp-peer", "1000"]).contains("--store"));
}

#[test]
fn the_hardened_profile_is_refused_on_a_macos_host_and_development_is_not() {
    let hardened = with(&["--profile", "hardened"]).unwrap();
    let e = check_host(Host::MacOs, &hardened).unwrap_err();
    assert!(e.contains("--profile hardened is refused on macOS"), "{e}");
    let dev = with(&[]).unwrap();
    assert_eq!(dev.profile, Profile::Development);
    assert!(check_host(Host::MacOs, &dev).is_ok());
    assert!(with(&["--profile", "secure"]).is_err());
}

#[test]
fn linux_isolation_flags_are_refused_on_macos_by_name() {
    let f = std::env::temp_dir().join("ccsd-mac-fastenv.json");
    let a = with(&[
        "--store",
        "d",
        "--create-store",
        "--fastenv",
        f.to_str().unwrap(),
    ])
    .unwrap();
    let e = check_host(Host::MacOs, &a).unwrap_err();
    assert!(e.starts_with("--fastenv is unsupported on macOS"), "{e}");
    assert!(check_host(Host::Linux, &a).is_ok());
}

#[test]
fn no_store_attaches_no_runtime() {
    assert!(with(&[]).unwrap().store.is_none());
}

#[test]
fn a_store_grants_nothing_by_default() {
    let s = with(&["--store", "d", "--store-id", ID])
        .unwrap()
        .store
        .unwrap();
    assert_eq!(s.mode, StoreMode::Open(hex16("x", ID).unwrap()));
    assert!(s.admins.is_empty() && s.responders.is_empty() && s.pg_brokers.is_empty());
    assert_eq!(s.kek_dir, None);
}

#[test]
fn every_missing_or_invalid_flag_is_refused_by_name() {
    assert!(err(&["--store", "d"]).contains("--store-id"));
    assert!(err(&["--store-id", ID]).contains("--store-id needs --store"));
    assert!(err(&["--pg-broker", "1000=pg"]).contains("--pg-broker needs --store"));
    assert!(err(&["--store", "d", "--store-id", "zz"]).contains("--store-id must be"));
    assert!(err(&["--store", "d", "--store-id", ID, "--create-store"]).contains("exclusive"));
    assert!(
        err(&["--store", "d", "--create-store", "--pg-broker", "1000"]).contains("UID=PROVIDER")
    );
    assert!(err(&["--store", "d", "--create-store", "--pg-broker", "0=pg"]).contains("root"));
    assert!(
        err(&["--store", "d", "--create-store", "--pg-broker", "1000=a b"])
            .contains("invalid provider")
    );
    assert!(err(&[
        "--store",
        "d",
        "--create-store",
        "--pg-broker",
        &format!("1000={STATIC_RELEASE_PROVIDER}")
    ])
    .contains("reserved"));
    assert!(err(&[
        "--store",
        "d",
        "--create-store",
        "--pg-broker",
        "1000=a",
        "--pg-broker",
        "1000=b"
    ])
    .contains("given twice"));
    assert!(
        err(&["--store", "d", "--create-store", "--pg-broker", "4242=pg"])
            .contains("--pg-broker UID 4242 is not an --allow-uid")
    );
    assert!(err(&["--store", "d", "--create-store", "--admin", "7"])
        .contains("--admin UID 7 is not an --allow-uid"));
    assert!(err(&["--store", "d", "--create-store", "--responder", "7"])
        .contains("--responder UID 7 is not an --allow-uid"));
    assert!(err(&["--store", "d", "--create-store", "--admin", "x"]).contains("--admin"));
}

#[test]
fn a_pg_broker_names_its_provider_as_a_postgres_provider() {
    let s = with(&[
        "--store",
        "d",
        "--create-store",
        "--pg-broker",
        "1000=pg-app",
    ])
    .unwrap()
    .store
    .unwrap();
    assert_eq!(s.mode, StoreMode::Create);
    assert_eq!(s.pg_brokers, BTreeMap::from([(1000, "pg-app".to_string())]));
}

fn workload_json(dir: &Path, name: &str, body: serde_json::Value) -> String {
    let f = dir.join(name);
    std::fs::write(&f, body.to_string()).unwrap();
    f.display().to_string()
}

fn app(broker_uid: u32) -> serde_json::Value {
    serde_json::json!({
        "workload": "app",
        "workload_uid": 4242,
        "broker_uid": broker_uid,
        "socket_dir": "/srv/app-db",
        "socket_number": 5433,
        "upstream": "127.0.0.1:6000",
        "path": "/app/db",
        "database": "appdb",
        "role": "app",
        "scopes": ["connect"],
    })
}

#[test]
fn a_pg_workload_names_a_configured_broker_and_is_checked_by_name() {
    let d = tempfile::tempdir().unwrap();
    let good = workload_json(d.path(), "good.json", app(1000));
    let s = with(&[
        "--store",
        "d",
        "--create-store",
        "--pg-broker",
        "1000=pg-app",
        "--pg-workload",
        &good,
    ])
    .unwrap()
    .store
    .unwrap();
    assert_eq!(s.workloads.len(), 1);
    let w = &s.workloads[0];
    assert_eq!(
        (w.workload.as_str(), w.workload_uid, w.broker_uid),
        ("app", 4242, 1000)
    );
    assert_eq!(w.broker_gid, None);
    assert!(w.scopes.contains("connect"));
    assert_eq!(
        w.service_id(),
        crate::broker_supervisor::workload_service_id("app")
    );

    assert!(err(&["--pg-workload", &good]).contains("--pg-workload needs --store"));
    assert!(
        err(&["--store", "d", "--create-store", "--pg-workload", &good])
            .contains("broker_uid 1000 is not a --pg-broker UID")
    );
    let base = [
        "--store",
        "d",
        "--create-store",
        "--pg-broker",
        "1000=pg-app",
    ];
    let refused = |file: &str, word: &str| {
        let mut a: Vec<&str> = base.to_vec();
        a.extend(["--pg-workload", file]);
        let e = err(&a);
        assert!(e.contains(word), "{file}: {e} does not name {word}");
    };
    let mut a: Vec<&str> = base.to_vec();
    a.extend(["--pg-workload", &good, "--pg-workload", &good]);
    assert!(err(&a).contains("given twice"));
    let mut other = app(1000);
    other["workload"] = "other".into();
    let other = workload_json(d.path(), "other.json", other);
    let mut a: Vec<&str> = base.to_vec();
    a.extend(["--pg-workload", &good, "--pg-workload", &other]);
    assert!(err(&a).contains("reuses another workload's endpoint"));
    let edit = |name: &str, k: &str, v: serde_json::Value| {
        let mut b = app(1000);
        b[k] = v;
        workload_json(d.path(), name, b)
    };
    refused(
        &edit("root.json", "workload_uid", 0.into()),
        "workload_uid is never root",
    );
    refused(
        &edit("gid.json", "broker_gid", 0.into()),
        "broker_gid is never root",
    );
    refused(
        &edit("name.json", "workload", "a b".into()),
        "invalid workload name",
    );
    refused(
        &edit("up.json", "upstream", "db:6000".into()),
        "upstream must be IP:PORT",
    );
    refused(
        &edit("rel.json", "socket_dir", "srv".into()),
        "socket_dir must be an absolute",
    );
    refused(
        &edit("cb.json", "channel_binding", "maybe".into()),
        "channel_binding",
    );
    refused(
        &edit("tls.json", "upstream_tls_name", "db".into()),
        "go together",
    );
    refused(
        &edit("unknown.json", "password", "x".into()),
        "unknown field",
    );
    refused(
        &edit("scopes.json", "scopes", serde_json::json!(["a", "a"])),
        "repeats",
    );
    refused("/nonexistent/workload.json", "--pg-workload");
    refused(
        &edit("fsvc.json", "fastenv_service", "a b".into()),
        "invalid fastenv_service",
    );
}

#[test]
fn fastenv_needs_a_store_and_a_fastenv_workload_needs_fastenv() {
    let d = tempfile::tempdir().unwrap();
    assert!(err(&["--fastenv", "f.json"]).contains("--fastenv needs --store"));
    assert!(err(&[
        "--store",
        "d",
        "--create-store",
        "--fastenv",
        "a",
        "--fastenv",
        "a"
    ])
    .contains("--fastenv \"a\" is given twice"));
    // One file per workload account (accounts: separate).
    let s = with(&[
        "--store",
        "d",
        "--create-store",
        "--fastenv",
        "a",
        "--fastenv",
        "b",
    ])
    .unwrap()
    .store
    .unwrap();
    assert_eq!(s.fastenv, [PathBuf::from("a"), PathBuf::from("b")]);
    let mut b = app(1000);
    b["fastenv_service"] = "render".into();
    let f = workload_json(d.path(), "fe.json", b);
    let base = [
        "--store",
        "d",
        "--create-store",
        "--pg-broker",
        "1000=pg-app",
        "--pg-workload",
        &f,
    ];
    assert!(err(&base).contains("fastenv_service needs --fastenv"));
    let mut a: Vec<&str> = base.to_vec();
    a.extend(["--fastenv", "fastenv.json"]);
    let s = with(&a).unwrap().store.unwrap();
    assert_eq!(s.fastenv, [PathBuf::from("fastenv.json")]);
    assert_eq!(
        s.workloads[0].service_id(),
        crate::broker_supervisor::fastenv_service_id("render")
    );
}

fn adapter_json() -> serde_json::Value {
    serde_json::json!({
        "broker_uid": 1000,
        "provider": "http-app",
        "name": "app-adapter",
        "methods": ["GET", "POST"],
        "auth_header": "authorization",
        "auth_prefix": "Bearer ",
        "max_body": 4096,
    })
}

fn adapter_file(d: &Path, name: &str, v: serde_json::Value) -> String {
    let f = d.join(name);
    std::fs::write(&f, v.to_string()).unwrap();
    f.display().to_string()
}

fn adapter_with(v: serde_json::Value, extra: &[&str]) -> Result<Args, String> {
    let d = tempfile::tempdir().unwrap();
    let f = adapter_file(d.path(), "a.json", v);
    let mut a = vec!["--store", "d", "--create-store", "--http-adapter", &f];
    a.extend_from_slice(extra);
    with(&a)
}

fn adapter_edit(key: &str, value: serde_json::Value) -> serde_json::Value {
    let mut v = adapter_json();
    v[key] = value;
    v
}

#[test]
fn an_http_adapter_fills_the_brokers_and_adapters_and_never_the_pg_providers() {
    let s = adapter_with(adapter_json(), &[]).unwrap().store.unwrap();
    assert_eq!(s.http_adapters.len(), 1);
    assert!(s.pg_brokers.is_empty());
    let rt = open_config_for_test(s);
    assert_eq!(rt.brokers.get(&1000).map(String::as_str), Some("http-app"));
    let spec = rt.adapters.get("http-app").expect("adapter registered");
    assert_eq!(spec.name, "app-adapter");
    assert_eq!(spec.auth_header, "authorization");
    assert_eq!(spec.auth_prefix, "Bearer ");
    assert_eq!(spec.max_body, 4096);
    assert_eq!(spec.methods, vec!["GET".to_string(), "POST".to_string()]);
    assert!(
        rt.pg_providers.is_empty(),
        "an HTTP provider is never a pg provider"
    );
}

#[test]
fn an_http_adapter_is_refused_by_flag_and_value() {
    let refused = |v: serde_json::Value, extra: &[&str], want: &[&str]| {
        let e = adapter_with(v, extra).err().expect("accepted");
        assert!(e.contains("--http-adapter"), "{e}");
        for w in want {
            assert!(e.contains(w), "{e} lacks {w}");
        }
    };
    refused(
        adapter_edit("broker_uid", 0.into()),
        &[],
        &["broker_uid 0", "root"],
    );
    refused(
        adapter_edit("broker_uid", 4242.into()),
        &[],
        &["broker_uid 4242 is not an --allow-uid"],
    );
    refused(
        adapter_edit("methods", serde_json::json!([])),
        &[],
        &["invalid adapter spec"],
    );
    refused(
        adapter_edit("methods", serde_json::json!(["get"])),
        &[],
        &["\"get\""],
    );
    refused(
        adapter_edit("auth_header", "Authorization".into()),
        &[],
        &["\"Authorization\""],
    );
    refused(
        adapter_edit("auth_header", "host".into()),
        &[],
        &["\"host\""],
    );
    refused(
        adapter_edit("name", "".into()),
        &[],
        &["invalid adapter spec"],
    );
    refused(
        adapter_edit("max_body", (1u64 << 40).into()),
        &[],
        &["max_body"],
    );
    refused(adapter_edit("provider", "a b".into()), &[], &["\"a b\""]);
    refused(
        adapter_edit("provider", STATIC_RELEASE_PROVIDER.into()),
        &[],
        &["reserved"],
    );
    refused(
        adapter_edit("password", "x".into()),
        &[],
        &["unknown field"],
    );
    // The provider is also a --pg-broker provider.
    refused(
        adapter_edit("broker_uid", 1000.into()),
        &["--allow-uid", "1001", "--pg-broker", "1001=http-app"],
        &["provider \"http-app\" is also a --pg-broker provider"],
    );
    // The UID is also a --pg-broker UID.
    refused(
        adapter_json(),
        &["--pg-broker", "1000=pg-app"],
        &["broker_uid 1000 is also a --pg-broker UID"],
    );
    // A duplicate UID.
    let d = tempfile::tempdir().unwrap();
    let one = adapter_file(d.path(), "one.json", adapter_json());
    let two = adapter_file(
        d.path(),
        "two.json",
        adapter_edit("provider", "other".into()),
    );
    let e = with(&[
        "--store",
        "d",
        "--create-store",
        "--http-adapter",
        &one,
        "--http-adapter",
        &two,
    ])
    .err()
    .unwrap();
    assert!(
        e.contains("--http-adapter") && e.contains("broker_uid 1000 is given twice"),
        "{e}"
    );
    // One provider, two different adapters.
    let mut other_uid = adapter_edit("name", "different".into());
    other_uid["broker_uid"] = 1001.into();
    let three = adapter_file(d.path(), "three.json", other_uid);
    let e = with(&[
        "--allow-uid",
        "1001",
        "--store",
        "d",
        "--create-store",
        "--http-adapter",
        &one,
        "--http-adapter",
        &three,
    ])
    .err()
    .unwrap();
    assert!(e.contains("declares a different adapter"), "{e}");
    refused(
        adapter_json(),
        &["--http-adapter", "/nonexistent/a.json"],
        &["/nonexistent/a.json"],
    );
    assert!(with(&["--http-adapter", &one])
        .err()
        .unwrap()
        .contains("--http-adapter needs --store"));
}

#[test]
fn a_proxy_workload_of_an_http_broker_must_name_the_adapters_name() {
    let d = tempfile::tempdir().unwrap();
    let a = adapter_file(d.path(), "a.json", adapter_json());
    let w = |adapter: &str| {
        let f = d.path().join("w.json");
        std::fs::write(
            &f,
            serde_json::json!({
                "workload": "web", "workload_uid": 1000, "broker_uid": 1000,
                "listen": "127.0.0.1:18080", "ca_out": "/c/ca.pem",
                "upstream_ca": "/c/up.pem", "path": "/app/key", "adapter": adapter,
                "auth_header": "authorization", "methods": ["GET"],
                "allowed_destinations": ["h:443"],
            })
            .to_string(),
        )
        .unwrap();
        f.display().to_string()
    };
    let base = |f: &str| {
        with(&[
            "--store",
            "d",
            "--create-store",
            "--http-adapter",
            &a,
            "--proxy-workload",
            f,
        ])
    };
    let e = base(&w("other-name")).err().unwrap();
    assert!(
        e.contains("adapter \"other-name\" is not the --http-adapter name"),
        "{e}"
    );
    assert!(base(&w("app-adapter")).is_ok());
    // With no --http-adapter, the same broker UID is not a broker at all.
    let e = with(&[
        "--store",
        "d",
        "--create-store",
        "--proxy-workload",
        &w("app-adapter"),
    ])
    .err()
    .unwrap();
    assert!(
        e.contains("is not a --pg-broker UID or an --http-adapter UID"),
        "{e}"
    );
}

/// The runtime configuration `open_store` builds, without opening a store.
fn open_config_for_test(s: StoreArgs) -> RuntimeConfig {
    let mut cfg = RuntimeConfig::new(&s.dir, [0; 16]);
    fill_brokers(&mut cfg, s.pg_brokers, s.http_adapters);
    cfg
}

/// ADR 0010: a start that cannot write its journal says so in words.
#[test]
fn a_start_stopped_by_a_journal_fault_names_the_files() {
    use crate::runtime::Refusal;
    let named = start::refusal_name(&Refusal::JournalFault);
    assert_eq!(named, start::refusal_name(&Refusal::Unavailable));
    assert!(named.contains("journal"), "{named}");
}

/// The hardened flags that pass the custody checks: the seal service with its
/// pinned key, and the external checkpoint store in its hardened profile.
const HARDENED_CUSTODY: [&str; 15] = [
    "--profile",
    "hardened",
    "--service-uid",
    "65534",
    "--seal-service",
    "seal.sock",
    "--seal-service-key",
    "3333333333333333333333333333333333333333333333333333333333333333",
    "--checkpoint-socket",
    "cp.sock",
    "--checkpoint-key",
    "4444444444444444444444444444444444444444444444444444444444444444",
    "--checkpoint-publisher-seed-file",
    "seed",
    "--checkpoint-hardened",
];

#[test]
fn hardened_needs_the_seal_service_whatever_else_is_given() {
    use crate::platform::Profile;
    let e = seal_peer_of(Profile::Hardened, Some(65534), false, None, None).unwrap_err();
    assert!(e.contains("needs --seal-service"), "{e}");
    let e = seal_peer_of(Profile::Hardened, Some(65534), false, None, Some([3; 32])).unwrap_err();
    assert!(e.contains("needs --seal-service"), "{e}");
    let e = seal_peer_of(Profile::Hardened, None, false, None, None).unwrap_err();
    assert!(e.contains("needs --service-uid"), "{e}");
    let p = seal_peer_of(Profile::Hardened, Some(65534), true, None, Some([3; 32])).unwrap();
    assert_eq!((p.uid, p.key), (65534, Some([3; 32])));
    // Development keeps the software KEK.
    assert!(seal_peer_of(Profile::Development, None, false, None, None).is_ok());
}

#[test]
fn hardened_needs_the_checkpoint_store_in_its_hardened_profile() {
    use crate::platform::Profile;
    let e = hardened_checkpoint_check(Profile::Hardened, None).unwrap_err();
    assert!(e.contains("needs --checkpoint-socket"), "{e}");
    let e = hardened_checkpoint_check(Profile::Hardened, Some(false)).unwrap_err();
    assert!(e.contains("--checkpoint-hardened"), "{e}");
    assert!(hardened_checkpoint_check(Profile::Hardened, Some(true)).is_ok());
    assert!(hardened_checkpoint_check(Profile::Development, None).is_ok());
}

#[test]
fn hardened_parse_refuses_a_kek_dir_and_a_missing_custody_flag() {
    // Each custody refusal comes before the audit shipper check, so no
    // shipper file is needed here.
    let mut a = vec!["--store", "d", "--create-store"];
    a.extend_from_slice(&HARDENED_CUSTODY[..4]);
    let e = err(&a);
    assert!(e.contains("needs --seal-service"), "{e}");
    let mut b = a.clone();
    b.extend(["--kek-dir", "k"]);
    assert!(
        err(&b).contains("unknown argument \"--kek-dir\""),
        "{}",
        err(&b)
    );
    let mut c = vec!["--store", "d", "--create-store"];
    c.extend_from_slice(&HARDENED_CUSTODY[..8]);
    // The seal service passes. Then the audit shipper check (ADR 0011) runs
    // before the checkpoint one, so give no shipper and see that refusal.
    assert!(err(&c).contains("--audit-shipper"), "{}", err(&c));
    // No profile takes a software KEK directory: the flag is retired.
    let e = err(&["--store", "d", "--create-store", "--kek-dir", "k"]);
    assert!(e.contains("unknown argument \"--kek-dir\""), "{e}");
}

/// The seal choice (feature `ccsd-software-seal-retired`): a store start
/// names `--seal-service`, or a software-sealed store leaves with
/// `--migrate-from-software-kek`. The retired flags are unknown, and each
/// mixed or partial choice is refused by name. `main` exits 2 on every parse
/// refusal.
#[test]
fn seal_choice_refuses_a_missing_or_mixed_seal_by_name() {
    let store = ["--store", "d", "--create-store"];
    let e = bare_err(&store);
    assert!(
        e.contains("needs --seal-service") && e.contains("ADR 0022"),
        "{e}"
    );
    for retired in [&["--dev-software-seal"][..], &["--kek-dir", "k"][..]] {
        let mut a = store.to_vec();
        a.extend(retired);
        let e = bare_err(&a);
        assert!(e.contains("unknown argument"), "{retired:?}: {e}");
    }
    let open = ["--store", "d", "--store-id", ID];
    let mut a = open.to_vec();
    a.extend([
        "--migrate-from-software-kek",
        "k",
        "--seal-service",
        "seal.sock",
    ]);
    assert!(bare_err(&a).contains("exclusive"), "{}", bare_err(&a));
    let mut a = store.to_vec();
    a.extend(["--migrate-from-software-kek", "k"]);
    assert!(
        bare_err(&a).contains("never --create-store"),
        "{}",
        bare_err(&a)
    );
    let mut a = open.to_vec();
    a.extend(["--migrate-from-software-kek", "k", "--pg-broker", "1000=pg"]);
    assert!(
        bare(&a).is_ok(),
        "a broker UID is only a role: {:?}",
        bare(&a).err()
    );
    // A start without --store is unchanged, and the way out needs one.
    assert!(bare(&[]).unwrap().store.is_none());
    assert!(bare_err(&["--migrate-from-software-kek", "k"]).contains("needs --store"));
    // Each named choice is taken.
    let mut a = open.to_vec();
    a.extend(["--migrate-from-software-kek", "k"]);
    let s = bare(&a).unwrap().store.unwrap();
    assert_eq!(s.seal, SealChoice::MigrateFromSoftwareKek);
    assert_eq!(s.kek_dir, Some(std::path::PathBuf::from("k")));
    let mut a = store.to_vec();
    a.extend(["--seal-service", "seal.sock"]);
    assert_eq!(bare(&a).unwrap().store.unwrap().seal, SealChoice::Service);
    #[cfg(feature = "test-software-seal")]
    {
        let mut a = store.to_vec();
        a.extend(["--test-software-seal"]);
        assert_eq!(
            bare(&a).unwrap().store.unwrap().seal,
            SealChoice::TestSoftware
        );
    }
}

#[test]
fn seal_choice_start_line_names_the_backend_profile() {
    assert_eq!(
        SealChoice::Service.start_line(),
        "seal: operator-seal-local"
    );
    let line = SealChoice::MigrateFromSoftwareKek.start_line();
    assert!(
        line.starts_with("seal: software-sealed-development (--migrate-from-software-kek"),
        "{line}"
    );
}

// ---- leading arguments of a child role's command ----------------------------
// (feature `ccsd-core-starts-child-roles-from-a-command`)

/// Each role's `-bin` flag and its leading argument flag.
const CHILD_FLAGS: [(&str, &str); 4] = [
    ("--pg-broker-bin", "--pg-broker-arg"),
    ("--proxy-bin", "--proxy-arg"),
    ("--monitor-bin", "--monitor-arg"),
    ("--audit-shipper-bin", "--audit-shipper-arg"),
];

/// A store start that configures one child of every role, plus `extra`.
fn with_children(extra: &[&str]) -> Result<Args, String> {
    with_roles(&CHILD_ROLES, extra)
}

/// The flag that configures a child of each role, in the order of `CHILD_FLAGS`.
pub(crate) const CHILD_ROLES: [&str; 4] = [
    "--pg-workload",
    "--proxy-workload",
    "--monitor",
    "--audit-shipper",
];

/// A store start that configures one child of each of `roles`, plus `extra`.
fn with_roles(roles: &[&str], extra: &[&str]) -> Result<Args, String> {
    let d = tempfile::tempdir().unwrap();
    let pg = workload_json(d.path(), "pg.json", app(1000));
    let proxy = workload_json(
        d.path(),
        "proxy.json",
        serde_json::json!({
            "workload": "web", "workload_uid": 1000, "broker_uid": 1000,
            "listen": "127.0.0.1:18080", "ca_out": "/c/ca.pem",
            "upstream_ca": "/c/up.pem", "path": "/app/key", "adapter": "a",
            "auth_header": "authorization", "methods": ["GET"],
            "allowed_destinations": ["h:443"],
        }),
    );
    let monitor = workload_json(
        d.path(),
        "monitor.json",
        serde_json::json!({
            "source": "agent-log", "uid": 1000, "kind": "file",
            "path": "/l/agent.log", "fingerprint_key_file": "/l/key",
        }),
    );
    let shipper = workload_json(
        d.path(),
        "shipper.json",
        serde_json::json!({ "uid": 1000, "sink_socket": "/s" }),
    );
    let mut a = vec![
        "--store",
        "d",
        "--create-store",
        "--pg-broker",
        "1000=pg-app",
    ];
    for (role, file) in CHILD_ROLES.iter().zip([&pg, &proxy, &monitor, &shipper]) {
        if roles.contains(role) {
            a.extend([*role, file]);
        }
    }
    a.extend_from_slice(extra);
    with(&a)
}

#[test]
fn leading_arguments_are_taken_in_order_and_as_written_for_each_role() {
    let mut a = Vec::new();
    for (bin, arg) in CHILD_FLAGS {
        // Before and after the `-bin` flag, one that looks like a flag and one
        // a shell would split.
        a.extend([arg, "cred", bin, "/opt/melt", arg, "--store", arg, "a b;$c"]);
    }
    let s = with_children(&a).unwrap().store.unwrap();
    let want = ChildCommand {
        program: "/opt/melt".into(),
        leading: ["cred", "--store", "a b;$c"].map(OsString::from).to_vec(),
    };
    assert_eq!(s.broker_bin.as_ref(), Some(&want));
    assert_eq!(s.proxy_bin.as_ref(), Some(&want));
    assert_eq!(s.monitor_bin.as_ref(), Some(&want));
    // The hardened install check gets exactly the program.
    assert_eq!(s.audit.program(), Some("/opt/melt".into()));
}

#[test]
fn a_program_alone_has_no_leading_argument_and_none_is_the_default() {
    let mut a = Vec::new();
    for (bin, _) in CHILD_FLAGS {
        a.extend([bin, "/opt/child"]);
    }
    let s = with_children(&a).unwrap().store.unwrap();
    let want = ChildCommand::from(PathBuf::from("/opt/child"));
    assert!(want.leading.is_empty());
    assert_eq!(s.broker_bin.as_ref(), Some(&want));
    assert_eq!(s.proxy_bin.as_ref(), Some(&want));
    assert_eq!(s.monitor_bin.as_ref(), Some(&want));
    assert_eq!(s.audit.program(), Some("/opt/child".into()));
    let s = with_children(&[]).unwrap().store.unwrap();
    assert_eq!(
        (s.broker_bin, s.proxy_bin, s.monitor_bin),
        (None, None, None)
    );
}

#[test]
fn a_leading_argument_without_its_program_flag_is_refused_naming_both() {
    for (bin, arg) in CHILD_FLAGS {
        // With every other role's program given, so only its own counts.
        let mut a = vec![arg, "cred"];
        for (other, _) in CHILD_FLAGS.iter().filter(|(b, _)| *b != bin) {
            a.extend([*other, "/opt/child"]);
        }
        let e = with_children(&a).err().expect(arg);
        assert!(e.contains(&format!("{arg} needs {bin}")), "{e}");
        // Without a store the flag is named, like every store flag.
        let e = err(&[arg, "cred"]);
        assert!(e.contains(&format!("{arg} needs --store")), "{e}");
    }
}

#[test]
fn an_empty_leading_argument_is_refused_by_name() {
    for (bin, arg) in CHILD_FLAGS {
        let e = with_children(&[bin, "/opt/melt", arg, ""])
            .err()
            .expect(arg);
        assert!(e.starts_with(arg) && e.contains("not empty"), "{e}");
        let e = bare_err(&["--store", "d", "--create-store", arg]);
        assert!(e.contains(&format!("{arg} needs a value")), "{e}");
    }
}

#[test]
fn leading_arguments_need_the_role_itself_like_their_program_flag() {
    let store = ["--store", "d", "--create-store"];
    for (bin, arg, needs) in [
        ("--proxy-bin", "--proxy-arg", "needs a --proxy-workload"),
        ("--monitor-bin", "--monitor-arg", "needs a --monitor"),
        (
            "--audit-shipper-bin",
            "--audit-shipper-arg",
            "need --audit-shipper",
        ),
    ] {
        let mut a = store.to_vec();
        a.extend([bin, "/opt/melt", arg, "cred"]);
        let e = err(&a);
        assert!(e.contains(bin) && e.contains(needs), "{e}");
    }
    // Neither the shipper nor its program: still refused.
    let mut a = store.to_vec();
    a.extend(["--audit-shipper-arg", "cred"]);
    let e = err(&a);
    assert!(
        e.contains("--audit-shipper-arg needs --audit-shipper-bin"),
        "{e}"
    );
}

#[test]
fn the_usage_names_every_leading_argument_flag() {
    for (bin, arg) in CHILD_FLAGS {
        assert!(
            USAGE.contains(&format!("[{bin} PATH [{arg} ARG ...]]")),
            "{arg}"
        );
    }
}

// ---- the programs the hardened start checks ---------------------------------
// (feature `ccsd-hardened-install-check-covers-the-melt-program`)

/// The programs a hardened start with these roles and flags puts in the check.
pub(crate) fn programs_checked(roles: &[&str], extra: &[&str]) -> Vec<PathBuf> {
    child_programs(&with_roles(roles, extra).unwrap().store.unwrap())
}

#[test]
fn the_check_gets_the_program_of_every_configured_child_role_and_no_other() {
    let me = std::env::current_exe().unwrap();
    let siblings = [
        "ccsd-pg-broker",
        "ccsd-proxy",
        "ccsd-monitor",
        "ccsd-audit-shipper",
    ];
    assert!(programs_checked(&[], &[]).is_empty());
    for ((role, (bin, _)), sibling) in CHILD_ROLES.iter().zip(CHILD_FLAGS).zip(siblings) {
        assert_eq!(
            programs_checked(&[*role], &[]),
            [me.with_file_name(sibling)],
            "{role} with no {bin}"
        );
        assert_eq!(
            programs_checked(&[*role], &[bin, "/opt/child"]),
            [PathBuf::from("/opt/child")],
            "{role} with {bin}"
        );
    }
    // All four, each with its own program, are all there.
    assert_eq!(
        programs_checked(&CHILD_ROLES, &[]),
        siblings.map(|s| me.with_file_name(s))
    );
    // A program named for a role that is not configured is not run, so it is
    // not checked. Only the Postgres broker's flag is accepted that way.
    assert!(programs_checked(&[], &["--pg-broker-bin", "/opt/child"]).is_empty());
}

#[test]
fn four_program_flags_that_name_the_running_program_add_that_one_path() {
    let me = std::env::current_exe().unwrap();
    let mut a = Vec::new();
    for (bin, arg) in CHILD_FLAGS {
        a.extend([bin, me.to_str().unwrap(), arg, "cred"]);
    }
    assert_eq!(
        programs_checked(&CHILD_ROLES, &a),
        std::slice::from_ref(&me)
    );
}
