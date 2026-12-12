//! The PKCS#11 seal backend against a real software token (feature
//! `ccsd-m5-two-host-evidence-optional`, owner decision of 11 December 2026,
//! tier `pkcs11-software-token`). A hand run: it needs SoftHSM2 (or another
//! PKCS#11 module) named by `CCSD_PKCS11_MODULE`, which the CI image does not
//! carry. `ci/not-run-in-ci.tsv` names it.
//!
//! ```sh
//! CCSD_PKCS11_MODULE=$HOME/.local/lib/softhsm/libsofthsm2.so \
//!   cargo test -p ccsd-core --test pkcs11_seal_qualification -- --ignored --nocapture
//! ```
//!
//! REAL: the module is loaded through `cryptoki`, two tokens are initialized
//! in a new token directory under `$HOME/tmp`, each `Pkcs11Seal` generates its
//! AES wrapping key inside its token, and every seal and unseal has the token
//! unwrap the KEK. The run prints the library, its version and both tokens.
//!
//! THE RUN, one child process of this test binary per phase, because a module
//! reads its configuration once, when it initializes:
//! 1. `qualify`: both seals are created, the token key is shown sensitive and
//!    never extractable with an unreadable value, the qualification suite
//!    (`ccsd_core::seal_qualification`) passes, and one blob is sealed.
//! 2. DEFEAT, `absent`: the token directory is moved away (the token is
//!    removed). A new open fails closed (`Unavailable`), nothing is unsealed.
//!    A seal opened while the token was present fails its next unseal, its
//!    next seal and its health check once the token is gone.
//! 3. `back`: the token directory returns and the same blob opens, so the
//!    absence alone made the refusal.
//!
//! NOT PROVEN: a hardware token (SoftHSM2 keeps its keys in files of this
//! UID, so it does not resist host root), a token on another host, the seal
//! inside the running daemon (the daemon's seal choices are the software KEK
//! and the operator seal service).

use std::path::{Path, PathBuf};
use std::process::Command;

use ccsd_core::pkcs11_seal::{Pkcs11Seal, Pkcs11SealConfig, PKCS11_SEAL_TIER, WRAPPED_KEK_FILE};
use ccsd_core::seal::{Binding, Health, SealBackend, SealError};
use ccsd_core::seal_qualification::{opens_to, qualify};
use cryptoki::context::{CInitializeArgs, CInitializeFlags, Pkcs11};
use cryptoki::object::{Attribute, AttributeType, ObjectClass};
use cryptoki::session::UserType;
use cryptoki::types::AuthPin;
use zeroize::Zeroizing;

const SITE_VAR: &str = "CCSD_PKCS11_SEAL_SITE";
const PHASE_VAR: &str = "CCSD_PKCS11_SEAL_PHASE";
const NAME: &str = "pkcs11_seal_qualifies_against_a_software_token_and_fails_closed_without_it";
const SO_PIN: &str = "ccsd-so-0000";
const USER_PIN: &str = "ccsd-user-1111";
const TOKENS: [(&str, &str); 2] = [("ccsd-seal-a", "kek-wrap-a"), ("ccsd-seal-b", "kek-wrap-b")];
const KEY: &[u8] = b"SYNTHETIC-DATA-KEY-pkcs11-seal-0123";

fn module_path() -> PathBuf {
    PathBuf::from(
        std::env::var_os("CCSD_PKCS11_MODULE")
            .expect("CCSD_PKCS11_MODULE names the PKCS#11 module (hand run)"),
    )
}

fn cfg(site: &Path, i: usize) -> Pkcs11SealConfig {
    Pkcs11SealConfig {
        module: module_path(),
        token_label: TOKENS[i].0.into(),
        pin: Zeroizing::new(USER_PIN.into()),
        key_label: TOKENS[i].1.into(),
        dir: site.join(format!("seal-{i}")),
    }
}

fn binding(s: &Pkcs11Seal) -> Binding {
    Binding {
        store_id: [0x2a; 16],
        store_incarnation: 1,
        key_id: [0x2b; 16],
        epoch: s.epoch(),
        config_digest: s.config_digest(),
    }
}

fn opens(s: &Pkcs11Seal, blob: &[u8]) -> Result<(), SealError> {
    opens_to(s, blob, &binding(s), KEY)
}

fn init_tokens() {
    let ctx = Pkcs11::new(module_path()).unwrap();
    ctx.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK))
        .unwrap();
    for (label, _) in TOKENS {
        let free = ctx
            .get_all_slots()
            .unwrap()
            .into_iter()
            .find(|s| ctx.get_token_info(*s).is_ok_and(|t| !t.token_initialized()))
            .expect("a free slot");
        ctx.init_token(free, &AuthPin::new(SO_PIN.into()), label)
            .unwrap();
        let slot = ctx
            .get_slots_with_initialized_token()
            .unwrap()
            .into_iter()
            .find(|s| ctx.get_token_info(*s).unwrap().label().trim_end() == label)
            .unwrap();
        let s = ctx.open_rw_session(slot).unwrap();
        s.login(UserType::So, Some(&AuthPin::new(SO_PIN.into())))
            .unwrap();
        s.init_pin(&AuthPin::new(USER_PIN.into())).unwrap();
        s.logout().unwrap();
    }
}

/// The wrapping key on token `i`, read through a session of its own: its
/// policy attributes, and whether its value can be read at all.
fn key_policy(i: usize) -> String {
    let ctx = Pkcs11::new(module_path()).unwrap();
    let _ = ctx.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK));
    let slot = ctx
        .get_slots_with_initialized_token()
        .unwrap()
        .into_iter()
        .find(|s| ctx.get_token_info(*s).unwrap().label().trim_end() == TOKENS[i].0)
        .unwrap();
    let s = ctx.open_ro_session(slot).unwrap();
    let _ = s.login(UserType::User, Some(&AuthPin::new(USER_PIN.into())));
    let keys = s
        .find_objects(&[
            Attribute::Class(ObjectClass::SECRET_KEY),
            Attribute::Label(TOKENS[i].1.as_bytes().to_vec()),
        ])
        .unwrap();
    assert_eq!(keys.len(), 1, "one wrapping key on {}", TOKENS[i].0);
    let attrs = s
        .get_attributes(
            keys[0],
            &[
                AttributeType::Sensitive,
                AttributeType::Extractable,
                AttributeType::NeverExtractable,
                AttributeType::Local,
            ],
        )
        .unwrap();
    let mut flags = [None; 4];
    for a in attrs {
        match a {
            Attribute::Sensitive(b) => flags[0] = Some(b),
            Attribute::Extractable(b) => flags[1] = Some(b),
            Attribute::NeverExtractable(b) => flags[2] = Some(b),
            Attribute::Local(b) => flags[3] = Some(b),
            _ => {}
        }
    }
    assert_eq!(
        flags,
        [Some(true), Some(false), Some(true), Some(true)],
        "the wrapping key must be sensitive, not extractable, never extractable and generated on the token"
    );
    let value = s.get_attributes(keys[0], &[AttributeType::Value]);
    let readable = matches!(&value, Ok(v) if v.iter().any(|a| matches!(a, Attribute::Value(_))));
    assert!(!readable, "the wrapping key's value was readable");
    format!(
        "token {} key {}: CKA_SENSITIVE true, CKA_EXTRACTABLE false, CKA_NEVER_EXTRACTABLE true, CKA_LOCAL true, CKA_VALUE unreadable",
        TOKENS[i].0, TOKENS[i].1
    )
}

fn phase_qualify(site: &Path) {
    init_tokens();
    let a = Pkcs11Seal::create(cfg(site, 0)).expect("create seal a");
    let b = Pkcs11Seal::create(cfg(site, 1)).expect("create seal b");
    let f = a.facts().unwrap();
    println!("tier {PKCS11_SEAL_TIER}");
    println!("library_path {}", f.module.display());
    println!(
        "library {} version {} (cryptoki {})",
        f.library, f.library_version, f.cryptoki_version
    );
    for s in [&a, &b] {
        let f = s.facts().unwrap();
        println!(
            "slot {} token {:?} model {:?} serial {}",
            f.slot, f.token_label, f.token_model, f.token_serial
        );
    }
    println!("{}", key_policy(0));
    println!("{}", key_policy(1));
    let caps = a.capabilities();
    println!("capabilities {caps:?}");
    assert!(!caps.hardened && !caps.resists_host_root);
    // The wrapped KEK on disk is the token's AES-GCM ciphertext: 92 bytes.
    let wrapped = std::fs::read(site.join("seal-0").join(WRAPPED_KEK_FILE)).unwrap();
    println!("wrapped kek file {} bytes", wrapped.len());
    for line in qualify(&a, &b).unwrap_or_else(|e| panic!("qualification failed: {e}")) {
        println!("qualification {line}");
    }
    let blob = a.seal(KEY, &binding(&a)).unwrap();
    opens(&a, &blob).unwrap();
    std::fs::write(site.join("blob"), &blob).unwrap();
    println!("qualify: PASS, one blob sealed for the absent and back phases");
}

fn phase_absent(site: &Path) {
    let blob = std::fs::read(site.join("blob")).unwrap();
    let e = Pkcs11Seal::open(cfg(site, 0)).expect_err("a seal opened with its token removed");
    assert_eq!(e, SealError::Unavailable);
    println!("absent: open with the token removed refused {e:?}, no fallback, nothing unsealed");
    assert!(!blob.is_empty());
}

fn phase_live_removal(site: &Path, tokens: &Path, aside: &Path) {
    // Opened while the token is present, then the token is removed under it.
    let a = Pkcs11Seal::open(cfg(site, 0)).unwrap();
    let blob = std::fs::read(site.join("blob")).unwrap();
    opens(&a, &blob).unwrap();
    std::fs::rename(tokens, aside).unwrap();
    let after = opens(&a, &blob);
    let sealed = a.seal(KEY, &binding(&a));
    let health = a.health();
    std::fs::rename(aside, tokens).unwrap();
    println!(
        "live removal: unseal {:?}, seal {:?}, health {health:?}",
        after.as_ref().map(|_| "opened"),
        sealed.as_ref().map(|_| "blob")
    );
    assert!(
        after.is_err(),
        "a seal opened before the token was removed still unsealed"
    );
    assert!(sealed.is_err(), "a seal was made with the token removed");
    assert_eq!(health, Health::Unavailable);
}

fn phase_back(site: &Path) {
    let a = Pkcs11Seal::open(cfg(site, 0)).expect("the token is back");
    let blob = std::fs::read(site.join("blob")).unwrap();
    opens(&a, &blob).unwrap();
    println!("back: the token returned and the same blob opened under the same KEK");
}

fn child(site: &Path, conf: &Path, phase: &str) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            NAME,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("SOFTHSM2_CONF", conf)
        .env(SITE_VAR, site)
        .env(PHASE_VAR, phase)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    for l in text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("running ") && !l.starts_with("test result"))
    {
        println!("{l}");
    }
    assert!(
        out.status.success(),
        "phase {phase} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("SYNTHETIC-DATA-KEY"),
        "the synthetic key leaked into output"
    );
}

#[test]
#[ignore = "needs a PKCS#11 software token (SoftHSM2) named by CCSD_PKCS11_MODULE; hand run"]
fn pkcs11_seal_qualifies_against_a_software_token_and_fails_closed_without_it() {
    if let (Some(site), Some(phase)) = (std::env::var_os(SITE_VAR), std::env::var_os(PHASE_VAR)) {
        let site = PathBuf::from(site);
        let (tokens, aside) = (site.join("tokens"), site.join("tokens-removed"));
        match phase.to_str().unwrap() {
            "qualify" => phase_qualify(&site),
            "absent" => phase_absent(&site),
            "live" => phase_live_removal(&site, &tokens, &aside),
            "back" => phase_back(&site),
            p => panic!("unknown phase {p}"),
        }
        return;
    }
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    std::fs::create_dir_all(home.join("tmp")).unwrap();
    let site = tempfile::Builder::new()
        .prefix("ccsd-pkcs11-seal-")
        .tempdir_in(home.join("tmp"))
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
    println!("ccsd pkcs11 seal qualification run record");
    child(site.path(), &conf, "qualify");
    // DEFEAT: the token is removed.
    let aside = site.path().join("tokens-removed");
    std::fs::rename(&tokens, &aside).unwrap();
    child(site.path(), &conf, "absent");
    std::fs::rename(&aside, &tokens).unwrap();
    child(site.path(), &conf, "live");
    child(site.path(), &conf, "back");
    println!("not proven: a hardware token. SoftHSM2 keeps its keys in files of this UID, so the seal does not resist host root");
}
