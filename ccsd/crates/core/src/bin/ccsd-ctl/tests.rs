use super::*;

const ID: &str = "000102030405060708090a0b0c0d0e0f";

fn file(rule_extra: &str) -> String {
    format!(
        r#"{{"store_id":"{ID}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"r","kind":"allow","actions":["authorize"],"uids":[65532],"paths":["/melt/db/app_rw"],"tiers":[1]{rule_extra}}}]}}"#
    )
}

#[test]
fn a_file_compiles_to_the_typed_policy() {
    let p = compile(&file(
        r#","max_local_lifetime_secs":60,"scopes":["connect"],"destinations":["127.0.0.1:5432"],"delivery_modes":["ccsd-proxy"]"#,
    ))
    .unwrap();
    assert_eq!(p.store_id, hex16("x", ID).unwrap());
    assert_eq!(p.mode, Mode::Development);
    let r = &p.rules[0];
    assert_eq!(r.kind, RuleKind::Allow);
    assert_eq!(r.selectors.uids, BTreeSet::from([65532]));
    assert_eq!(
        r.constraints.delivery_modes,
        Some(BTreeSet::from([DeliveryMode::CcsdProxy]))
    );
    assert_eq!(Policy::decode(&p.encode()).unwrap(), p);
}

#[test]
fn the_argon2id_hash_delivery_mode_compiles_by_its_name() {
    let p = compile(&file(r#","delivery_modes":["argon2id-hash"]"#)).unwrap();
    assert_eq!(
        p.rules[0].constraints.delivery_modes,
        Some(BTreeSet::from([DeliveryMode::Argon2idHash]))
    );
    assert_eq!(Policy::decode(&p.encode()).unwrap(), p);
}

#[test]
fn the_scram_verifier_delivery_mode_compiles_by_its_name() {
    let p = compile(&file(r#","delivery_modes":["scram-verifier"]"#)).unwrap();
    assert_eq!(
        p.rules[0].constraints.delivery_modes,
        Some(BTreeSet::from([DeliveryMode::ScramVerifier]))
    );
    assert_eq!(Policy::decode(&p.encode()).unwrap(), p);
}

#[test]
fn a_bad_file_is_refused_by_name() {
    let err = |extra: &str| compile(&file(extra)).unwrap_err();
    assert!(err(r#","colour":"red""#).contains("unknown field"));
    assert!(err(r#","tiers":[2]"#).contains("duplicate field"));
    assert!(err(r#","scopes":["a","a"]"#).contains("scopes repeats"));
    assert!(err(r#","delivery_modes":["carrier-pigeon"]"#).contains("unknown variant"));
    assert!(
        compile(&file("").replace(r#""uids":[65532]"#, r#""uids":[]"#))
            .unwrap_err()
            .contains("EmptySelector")
    );
    assert!(compile(&file("").replace(ID, "zz"))
        .unwrap_err()
        .contains("store_id"));
    assert!(
        compile(&file("").replace(r#""policy_epoch":1"#, r#""policy_epoch":0"#))
            .unwrap_err()
            .contains("policy_epoch")
    );
}

fn bind(a: &[&str]) -> Result<BindArgs, String> {
    parse_bind(a.iter().map(|s| s.to_string()))
}

const DIGEST: &str = "sha256:0101010101010101010101010101010101010101010101010101010101010101";

#[test]
fn a_bind_names_its_workload_uid_path_destination_and_digest() {
    let base = [
        "--workload",
        "server",
        "--uid",
        "65532",
        "--path",
        "/melt/db/app_rw",
        "--destination",
        "127.0.0.1:5432",
        "--digest",
        DIGEST,
    ];
    let b = bind(&base).unwrap();
    assert_eq!((b.uid, b.tier, b.lifetime_secs), (65532, 1, 60));
    assert_eq!(service_id("server"), service_id("server"));
    assert_ne!(service_id("server"), service_id("seed"));
    for (i, flag) in ["--workload", "--uid", "--path", "--destination", "--digest"]
        .iter()
        .enumerate()
    {
        let mut v = base.to_vec();
        v.drain(2 * i..2 * i + 2);
        assert!(bind(&v).unwrap_err().contains(flag), "{flag}");
    }
    let with = |flag: &str, val: &str| {
        let mut v = base.to_vec();
        v.extend([flag, val]);
        bind(&v)
    };
    assert!(with("--uid", "0").unwrap_err().contains("root"));
    assert!(with("--digest", &format!("sha256:{}", "0".repeat(64)))
        .unwrap_err()
        .contains("placeholder"));
    assert!(with("--lifetime-secs", "61")
        .unwrap_err()
        .contains("1 to 60"));
    assert!(with("--destination", "nowhere")
        .unwrap_err()
        .contains("HOST:PORT"));
    assert!(with("--workload", "a b")
        .unwrap_err()
        .contains("invalid name"));
}

#[test]
fn a_created_receipt_key_is_private_reads_back_and_is_never_overwritten() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("receipt.key");
    let public = match receipt_key_create(&f) {
        Ok(p) => p,
        Err(_) => panic!("created"),
    };
    let m = std::fs::metadata(&f).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    let text = std::fs::read_to_string(&f).unwrap();
    let signer = ccsd_core::binding::ReceiptSigner::from_key_text(&text).unwrap();
    assert_eq!(signer.public_key(), public);
    assert!(matches!(receipt_key_create(&f), Err(Failure::Usage(_))));
    assert_eq!(std::fs::read_to_string(&f).unwrap(), text);
}

/// Criterion 1: `verifier-key create` writes a 0600 seed, never over a
/// file that exists, and its `KEYID:PUBKEY` is taken by `ccsd
/// --receipt-issuer-key` and verifies a receipt the verifier signs with
/// that seed, read as `ccsd-audit-verifier --seed-file` reads it.
#[test]
fn a_created_verifier_key_is_private_never_overwritten_and_pins_the_verifiers_receipts() {
    use ccsd_core::receipt::{Receipt, ReceiptConfig, ReceiptIssuer, ReceiptTracker, RecordLog};
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("verifier.seed");
    let (id, public) = match verifier_key_create(&f) {
        Ok(p) => p,
        Err(_) => panic!("created"),
    };
    let m = std::fs::metadata(&f).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(matches!(verifier_key_create(&f), Err(Failure::Usage(_))));
    assert_eq!(std::fs::read_to_string(&f).unwrap(), text);
    let printed = format!("{}:{}", hex(&id), hex(&public));

    // `ccsd` takes the printed value.
    let spec = d.path().join("shipper.json");
    let sink = d.path().join("sink.sock");
    std::fs::write(
        &spec,
        serde_json::json!({"uid": 1000, "sink_socket": sink}).to_string(),
    )
    .unwrap();
    let mut args = ccsd_core::shipper::AuditShipArgs::default();
    for (flag, v) in [
        ("--audit-shipper", spec.display().to_string()),
        ("--receipt-issuer-key", printed.clone()),
    ] {
        let mut v = Some(v);
        args.take(flag, &mut || Ok(v.take().unwrap())).unwrap();
    }
    let setup = args.receipt_setup().unwrap();
    assert_eq!(setup.trust, ccsd_core::receipt::Trust::Receipts);
    assert_eq!(setup.pinned.len(), 1);

    // The verifier reads the seed file and signs with the key id before
    // the colon, as `ccsd-audit-verifier --seed-file F --key-id ID` does.
    let seed_text = ccsd_core::artifacts::read_secret_file(&f).unwrap();
    let seed: [u8; 32] = ccsd_audit::sink::unhex(seed_text.trim())
        .unwrap()
        .try_into()
        .unwrap();
    let key_id: [u8; 16] = ccsd_audit::sink::unhex(printed.split(':').next().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let verifier = ReceiptIssuer::from_seed(&seed, key_id).unwrap();
    struct Log;
    impl RecordLog for Log {
        fn record_hash(&self, _: u64) -> Option<[u8; 32]> {
            Some([7; 32])
        }
    }
    let receipt = |issuer: &ReceiptIssuer| {
        issuer.sign(Receipt {
            store_id: [9; 16],
            store_incarnation: 1,
            stream_epoch: 1,
            sequence: 5,
            record_hash: [7; 32],
            retained_at: 1_000,
            receipt_key_id: [0; 16],
        })
    };
    let tracker = || {
        let cfg = ReceiptConfig::new(
            [9; 16],
            1,
            1,
            setup.pinned.clone(),
            ccsd_core::platform::Profile::Development,
        );
        ReceiptTracker::new(cfg, 1_000).unwrap()
    };
    assert_eq!(tracker().accept(&receipt(&verifier), &Log, 1_000), Ok(5));
    // Another seed under the same key id is refused.
    let other = ReceiptIssuer::from_seed(&[3; 32], key_id).unwrap();
    assert!(tracker().accept(&receipt(&other), &Log, 1_000).is_err());
}
