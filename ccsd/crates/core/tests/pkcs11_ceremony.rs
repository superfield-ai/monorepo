//! The M3 approval ceremony through the PKCS#11 approver adapter against a real
//! software token (feature `ccsd-m3-hardware-approver-ceremony-optional`, owner
//! decision of 11 December 2026). Evidence tier: `pkcs11-software-token`,
//! advisory, local, ONE UID.
//!
//! REAL: the PKCS#11 interface of SoftHSM2 loaded at run time, one token per
//! approver (each its own slot), P-256 keys generated inside the token
//! (`C_GenerateKeyPair`), every approval signed by `C_Sign`, and the library
//! runtime's roster, Tier 2 vault entry and approval executor on a store on
//! disk. NOT REAL: a hardware token. SoftHSM2 keeps its keys in files of this
//! UID, so hardware tamper resistance is NOT proven here.
//!
//! The test is `#[ignore]` and declared in `ci/not-run-in-ci.tsv`: neither the
//! CI lane nor the CI image carries a PKCS#11 module. It runs on a host where
//! SoftHSM2 is built user-local (never as root):
//!
//! ```text
//! CCSD_PKCS11_MODULE=$HOME/.local/lib/softhsm/libsofthsm2.so \
//! CCSD_PKCS11_RECORD=$HOME/tmp/pkcs11-ceremony-record.txt \
//! cargo test -p ccsd-core --test pkcs11_ceremony -- --ignored --nocapture
//! ```
//!
//! A missing `CCSD_PKCS11_MODULE`, or a module that does not load, fails the
//! test by name. It never skips and never falls back to the software approver.
//! The token directory is a new directory under `$HOME/tmp`.
//!
//! Defeat runs inside the test: one share missing (`BelowQuorum`), a token key
//! not on the roster (`UnknownApprover`, and `RevokedOrWrongKey` under an
//! enrolled name), an approval bound to an old target version and one bound to
//! an old expected state (`StalePrecondition`). The defeat run of the library
//! path is the same command with `CCSD_PKCS11_MODULE` naming a file that does
//! not exist: the test fails with `pkcs11 module ... did not load`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use ccsd_core::approval::{
    ApprovalAction, ApprovalFault, ApprovalRequest, Approver, ApproverTier, Bundle, Roster,
    RosterEntry,
};
use ccsd_core::pkcs11_approver::{
    Pkcs11Approver, Pkcs11Module, TokenRecord, PKCS11_SOFTWARE_TOKEN_TIER,
};
use ccsd_core::policy::{Mode, Policy};
use ccsd_core::runtime::{Config, Refusal, Runtime, TeamRequestSpec};
use ccsd_core::vault::QuorumKey;
use cryptoki::object::{Attribute, AttributeType, ObjectClass};
use cryptoki::session::UserType;
use cryptoki::types::AuthPin;
use zeroize::Zeroizing;

const STORE: [u8; 16] = [0x7b; 16];
const SO_PIN: &str = "so-pin-ceremony";
const USER_PIN: &str = "user-pin-ceremony";
const KEY_LABEL: &str = "ccsd-approver";
const T2: &str = "/team/t2";
const T1: &str = "/team/t1";
/// On the roster, 2 of 3.
const ROSTER: [&str; 3] = ["alice", "bob", "carol"];
/// A token key that is never enrolled.
const OUTSIDER: &str = "mallory";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn token_label(who: &str) -> String {
    format!("ccsd-{who}")
}

/// The module the caller names. Missing or unloadable is a failure by name.
fn module() -> Pkcs11Module {
    let path = std::env::var_os("CCSD_PKCS11_MODULE").unwrap_or_else(|| {
        panic!(
            "pkcs11_ceremony: CCSD_PKCS11_MODULE is not set: it must name the PKCS#11 module \
             (e.g. $HOME/.local/lib/softhsm/libsofthsm2.so). The test never skips."
        )
    });
    Pkcs11Module::load(Path::new(&path))
        .unwrap_or_else(|e| panic!("pkcs11_ceremony: {e}. The test never skips."))
}

/// The variable that tells the re-executed test process where its site is.
const SITE_VAR: &str = "CCSD_PKCS11_CEREMONY_SITE";

/// A SoftHSM2 configuration whose token directory is new, under `$HOME/tmp`.
/// Returns the site and the configuration file, which the module reads from
/// `SOFTHSM2_CONF` when it initializes.
fn softhsm_site() -> (tempfile::TempDir, PathBuf) {
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let root = home.join("tmp");
    std::fs::create_dir_all(&root).unwrap();
    let site = tempfile::Builder::new()
        .prefix("ccsd-pkcs11-ceremony-")
        .tempdir_in(&root)
        .unwrap();
    let tokens = site.path().join("tokens");
    std::fs::create_dir(&tokens).unwrap();
    let conf = site.path().join("softhsm2.conf");
    std::fs::write(
        &conf,
        format!(
            "directories.tokendir = {}\nobjectstore.backend = file\nobjectstore.umask = 0077\nlog.level = ERROR\nslots.removable = false\n",
            tokens.display()
        ),
    )
    .unwrap();
    (site, conf)
}

/// Initializes a token labelled for `who` in a free slot, sets its user PIN,
/// and generates its signing key inside it. Returns the enrolled public key.
fn new_token(m: &Pkcs11Module, who: &str) -> [u8; 65] {
    let ctx = m.context();
    let free = ctx
        .get_all_slots()
        .unwrap()
        .into_iter()
        .find(|s| ctx.get_token_info(*s).is_ok_and(|t| !t.token_initialized()))
        .expect("the software token offers a free slot");
    let label = token_label(who);
    ctx.init_token(free, &AuthPin::new(SO_PIN.into()), &label)
        .unwrap();
    let slot = m.slot_of(&label).unwrap();
    let s = ctx.open_rw_session(slot).unwrap();
    s.login(UserType::So, Some(&AuthPin::new(SO_PIN.into())))
        .unwrap();
    s.init_pin(&AuthPin::new(USER_PIN.into())).unwrap();
    s.logout().unwrap();
    drop(s);
    m.generate_key(&label, KEY_LABEL, USER_PIN).unwrap()
}

fn open(m: &Pkcs11Module, approver_id: &str, token_of: &str) -> Pkcs11Approver {
    Pkcs11Approver::open(m, approver_id, &token_label(token_of), KEY_LABEL, USER_PIN).unwrap()
}

/// The private key's value cannot be read from the token.
fn assert_key_stays_in_token(m: &Pkcs11Module, who: &str) {
    let slot = m.slot_of(&token_label(who)).unwrap();
    let s = m.context().open_ro_session(slot).unwrap();
    s.login(UserType::User, Some(&AuthPin::new(USER_PIN.into())))
        .unwrap();
    let keys = s
        .find_objects(&[Attribute::Class(ObjectClass::PRIVATE_KEY)])
        .unwrap();
    assert_eq!(keys.len(), 1, "{who}: one private key on the token");
    let got = s
        .get_attributes(
            keys[0],
            &[
                AttributeType::Value,
                AttributeType::Extractable,
                AttributeType::NeverExtractable,
                AttributeType::Local,
            ],
        )
        .unwrap();
    assert!(
        !got.iter().any(|a| matches!(a, Attribute::Value(_))),
        "{who}: the private value must not leave the token"
    );
    assert!(got.contains(&Attribute::Extractable(false)));
    assert!(got.contains(&Attribute::NeverExtractable(true)));
    assert!(got.contains(&Attribute::Local(true)));
}

fn spec(action: ApprovalAction, target: &str, payload: Vec<u8>) -> TeamRequestSpec {
    TeamRequestSpec {
        action,
        target: target.into(),
        payload,
        recipient_key_hash: None,
        validity_secs: 300,
    }
}

fn export(target: &str, recipient: [u8; 32]) -> TeamRequestSpec {
    TeamRequestSpec {
        recipient_key_hash: Some(recipient),
        ..spec(ApprovalAction::Export, target, vec![])
    }
}

/// Every approver in `by` signs `request` through `C_Sign`.
fn bundle(request: &[u8], payload: &[u8], by: &[&Pkcs11Approver]) -> Vec<u8> {
    let parsed = ApprovalRequest::decode(request).unwrap();
    Bundle {
        request: request.to_vec(),
        payload: payload.to_vec(),
        sigs: by.iter().map(|a| a.approve(&parsed).unwrap()).collect(),
    }
    .encode()
}

fn policy(epoch: u64, roster_epoch: u64, mode: Mode) -> Policy {
    Policy {
        store_id: STORE,
        policy_epoch: epoch,
        roster_epoch,
        mode,
        rules: vec![],
        sources: BTreeMap::new(),
    }
}

fn quorum_key() -> QuorumKey {
    use p256::elliptic_curve::sec1::ToSec1Point;
    let secret = loop {
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).unwrap();
        if let Ok(k) = p256::SecretKey::from_slice(&b) {
            break k;
        }
    };
    let mut public = [0u8; 65];
    public.copy_from_slice(secret.public_key().to_sec1_point(false).as_bytes());
    QuorumKey::new(public, ApproverTier::Software as u8).unwrap()
}

fn commit() -> String {
    let dir = &*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak();
    let head = Command::new("git")
        .args(["-C", dir, "rev-parse", "HEAD"])
        .output()
        .expect("git runs");
    assert!(head.status.success(), "the run record names the commit");
    let dirty = Command::new("git")
        .args(["-C", dir, "status", "--porcelain", "--untracked-files=no"])
        .output()
        .expect("git runs");
    let sha = String::from_utf8(head.stdout).unwrap().trim().to_string();
    if dirty.stdout.is_empty() {
        sha
    } else {
        format!("{sha} (working tree has uncommitted changes)")
    }
}

#[test]
#[ignore = "needs a PKCS#11 software token (SoftHSM2) named by CCSD_PKCS11_MODULE; hand run"]
fn pkcs11_m_of_n_tier2_ceremony_and_its_refusals_through_a_software_token() {
    // The module reads SOFTHSM2_CONF once, when it initializes. This process
    // never changes its own environment: it runs the ceremony in a child
    // process of this same test binary with the variable set.
    let Some(site) = std::env::var_os(SITE_VAR) else {
        let (site, conf) = softhsm_site();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pkcs11_m_of_n_tier2_ceremony_and_its_refusals_through_a_software_token",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("SOFTHSM2_CONF", &conf)
            .env(SITE_VAR, site.path())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "pkcs11_ceremony: the ceremony process failed: {status}"
        );
        return;
    };
    ceremony(Path::new(&site));
}

fn ceremony(site: &Path) {
    let m = module();
    let info = m.info().unwrap();

    // One token, one slot, one key per approver, all generated inside.
    let mut enrolled = BTreeMap::new();
    for who in ROSTER.iter().chain([&OUTSIDER]) {
        enrolled.insert(*who, new_token(&m, who));
        assert_key_stays_in_token(&m, who);
    }
    let team: Vec<Pkcs11Approver> = ROSTER.iter().map(|w| open(&m, w, w)).collect();
    for a in &team {
        assert_eq!(a.public_key(), enrolled[a.approver_id()]);
        assert_eq!(a.tier(), ApproverTier::Software, "never claims hardware");
        assert_eq!(a.tier_label(), PKCS11_SOFTWARE_TOKEN_TIER);
    }
    let slots: BTreeSet<u64> = team.iter().map(|a| a.token().slot).collect();
    assert_eq!(slots.len(), ROSTER.len(), "each approver has its own slot");
    let (alice, bob, carol) = (&team[0], &team[1], &team[2]);

    // The store: a Tier 2 quorum key, a roster of the three token keys.
    let store = site.join("store");
    std::fs::create_dir(&store).unwrap();
    let mut cfg = Config::new(&store, STORE);
    cfg.admins = BTreeSet::from([me()]);
    cfg.tier2_quorum_key = Some(quorum_key());
    let rt = Runtime::bootstrap(cfg).unwrap();
    rt.apply_policy(me(), &policy(1, 0, Mode::Development).encode())
        .unwrap();
    rt.init_vault(me()).unwrap();
    let roster = Roster {
        store_id: STORE,
        epoch: 1,
        threshold: 2,
        entries: team
            .iter()
            .map(|a| RosterEntry {
                id: a.approver_id().to_string(),
                public_key: a.public_key(),
                tier: ApproverTier::Software,
                revoked: false,
            })
            .collect(),
    };
    let payload = roster.encode();
    let req = rt
        .approval_request(
            me(),
            &spec(ApprovalAction::RosterChange, "", payload.clone()),
        )
        .unwrap();
    // Bootstrap: every token proves possession of its enrolled key.
    let out = rt
        .approval_execute(me(), &bundle(&req, &payload, &[alice, bob, carol]))
        .unwrap();
    assert_eq!(out.roster_epoch, 1);
    let v = || Zeroizing::new(b"tier-two-root".to_vec());
    rt.import_new_secret(me(), me(), T2, 2, "prov-a", v())
        .unwrap();
    rt.import_new_secret(me(), me(), T1, 1, "prov-a", v())
        .unwrap();

    let mut lines: Vec<String> = Vec::new();

    // 1. The Tier 2 export ceremony, 2 of 3, signed in the tokens.
    let recipient = ccsd_core::approval::hash(b"ceremony-recipient-key");
    let req = rt.approval_request(me(), &export(T2, recipient)).unwrap();
    let ok = rt
        .approval_execute(me(), &bundle(&req, &[], &[alice, bob]))
        .unwrap();
    let grant = ok.export.clone().expect("an export grant");
    assert_eq!((grant.path.as_str(), grant.version), (T2, 1));
    assert_eq!(grant.recipient_key_hash, recipient);
    assert_eq!(ok.signer_count, 2);
    assert_eq!(
        ok.tier,
        ApproverTier::Software,
        "the runtime never records hardware"
    );
    lines.push(format!(
        "ceremony tier2_export {T2} version {} signers alice,bob threshold 2 of 3: approved (runtime tier software)",
        grant.version
    ));

    // 2. Defeat: one share missing.
    let req = rt.approval_request(me(), &export(T2, recipient)).unwrap();
    let missing = rt.approval_execute(me(), &bundle(&req, &[], &[carol]));
    assert_eq!(
        missing.unwrap_err(),
        Refusal::Approval(ApprovalFault::BelowQuorum)
    );
    // The same approver twice is still one share.
    let twice = rt.approval_execute(me(), &bundle(&req, &[], &[carol, carol]));
    assert_eq!(
        twice.unwrap_err(),
        Refusal::Approval(ApprovalFault::BelowQuorum)
    );
    lines.push("defeat one_share_missing signers carol: refused BelowQuorum".into());
    lines.push("defeat same_share_twice signers carol,carol: refused BelowQuorum".into());

    // 3. Defeat: a token key that is not on the roster.
    let outsider = open(&m, OUTSIDER, OUTSIDER);
    let as_carol = open(&m, "carol", OUTSIDER);
    let unknown = rt.approval_execute(me(), &bundle(&req, &[], &[alice, &outsider]));
    assert_eq!(
        unknown.unwrap_err(),
        Refusal::Approval(ApprovalFault::UnknownApprover)
    );
    let wrong = rt.approval_execute(me(), &bundle(&req, &[], &[alice, &as_carol]));
    assert_eq!(
        wrong.unwrap_err(),
        Refusal::Approval(ApprovalFault::RevokedOrWrongKey)
    );
    lines.push("defeat key_not_on_roster signers alice,mallory: refused UnknownApprover".into());
    lines.push("defeat key_not_on_roster signers alice,carol(mallory's token key): refused RevokedOrWrongKey".into());
    // The refused bundles consumed nothing: a full quorum still executes it.
    let later = rt
        .approval_execute(me(), &bundle(&req, &[], &[bob, carol]))
        .unwrap();
    assert_eq!(later.export.unwrap().version, 1);

    // 4. Defeat: bound to another target version.
    let req = rt.approval_request(me(), &export(T1, recipient)).unwrap();
    let b = bundle(&req, &[], &[alice, bob]);
    rt.import_secret(me(), me(), T1, 1, "prov-a", Zeroizing::new(b"v2".to_vec()))
        .unwrap();
    let stale = rt.approval_execute(me(), &b);
    assert_eq!(
        stale.unwrap_err(),
        Refusal::Approval(ApprovalFault::StalePrecondition)
    );
    lines.push(format!("defeat other_target_version export {T1} approved at version 1, executed at version 2: refused StalePrecondition"));

    // 5. Defeat: bound to another expected state. Two policy changes of one
    // base are both approved. The first applies; the second is stale.
    let first = policy(2, 1, Mode::Team).encode();
    let mut second_policy = policy(2, 1, Mode::Team);
    second_policy
        .sources
        .insert("other".into(), ccsd_core::policy::SourceMode::Optional);
    let second = second_policy.encode();
    let r1 = rt
        .approval_request(me(), &spec(ApprovalAction::PolicyApply, "", first.clone()))
        .unwrap();
    let r2 = rt
        .approval_request(me(), &spec(ApprovalAction::PolicyApply, "", second.clone()))
        .unwrap();
    let b1 = bundle(&r1, &first, &[alice, carol]);
    let b2 = bundle(&r2, &second, &[bob, carol]);
    assert_eq!(rt.approval_execute(me(), &b1).unwrap().policy_epoch, 2);
    let stale = rt.approval_execute(me(), &b2);
    assert_eq!(
        stale.unwrap_err(),
        Refusal::Approval(ApprovalFault::StalePrecondition)
    );
    lines.push("defeat other_expected_state policy apply approved on the epoch 1 base, executed after another change: refused StalePrecondition".into());
    rt.shutdown_clean().unwrap();

    // The run record.
    let tokens: Vec<&TokenRecord> = team
        .iter()
        .map(|a| a.token())
        .chain([outsider.token()])
        .collect();
    let mut record = vec![
        "ccsd pkcs11 approval ceremony run record".to_string(),
        format!("tier {PKCS11_SOFTWARE_TOKEN_TIER}"),
        format!("commit {}", commit()),
        format!("library_path {}", info.path.display()),
        format!(
            "library {} / {} version {} (cryptoki {})",
            info.manufacturer, info.description, info.library_version, info.cryptoki_version
        ),
    ];
    for (who, t) in ROSTER.iter().chain([&OUTSIDER]).zip(&tokens) {
        record.push(format!(
            "slot {} token {:?} manufacturer {:?} model {:?} serial {} approver {who}{}",
            t.slot,
            t.label,
            t.manufacturer,
            t.model,
            t.serial,
            if *who == OUTSIDER {
                " (not on the roster)"
            } else {
                ""
            }
        ));
    }
    record.push("keys generated inside each token: CKA_LOCAL true, CKA_NEVER_EXTRACTABLE true, CKA_VALUE unreadable".into());
    record.extend(lines);
    record.push(
        "not proven: hardware tamper resistance. SoftHSM2 is a software token that keeps its keys in files of this UID; \
         hardware approver resistance is unproven until a hardware token runs this suite"
            .into(),
    );
    let text = record.join("\n") + "\n";
    println!("{text}");
    if let Some(path) = std::env::var_os("CCSD_PKCS11_RECORD") {
        std::fs::write(&path, &text).unwrap();
    }
    drop(team);
    drop(outsider);
    drop(as_carol);
}
