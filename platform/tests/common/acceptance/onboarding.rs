//! The M1 onboarding scenario: claim, pairing, install, claim replay, and recovery, against any Platform Target.
//!
//! The steps are in the order a person and an agent live them (`platform/docs/onboarding.md`, sections 1, 2,
//! and 5). [`build_release`] is step 1: an operator cuts a signed `sf` release from a tagged throwaway
//! repository. The test that owns the Platform process runs step 2. [`m1_onboarding`] runs steps 3 to 8 against
//! a running Platform, which serves the release from its release directory.
//!
//! The evidence is advisory: this test runs under the developer's own UID, with a release key the test
//! made, not under a protected runner.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::Value;

use super::{sf_command, Target};
use crate::common::ccsd::Ccsd;
use crate::common::release::{
    openssl_key, openssl_sha256, openssl_verifies, release_tool, tagged_source_repo,
};

/// The version the release is cut at. The release tool names its tag `platform/v{VERSION}`.
pub const VERSION: &str = "0.0.1";

/// A temporary directory, removed when it drops.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-m1-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    pub fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---- Step 1: a signed release from a tagged throwaway repository ----

/// Cut the signed release under `work`, from a tagged throwaway repository. Returns the release directory,
/// which holds the manifest, its signature, and the `sf` artifact. The release tool builds `sf` from a clean
/// clone of the tag, and the manifest records the commit and the toolchain.
pub fn build_release(work: &Path) -> PathBuf {
    let repo = work.join("repo");
    let head = tagged_source_repo(&repo, &format!("platform/v{VERSION}"));
    let key = openssl_key(&work.join("release.pem"));
    let release_dir = work.join("release");
    let made = release_tool(&repo, VERSION, &key, &release_dir);
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(release_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["tag"], format!("platform/v{VERSION}"));
    assert_eq!(manifest["commit"], head);
    assert_eq!(manifest["build"]["commit"], head);
    assert!(manifest["build"]["rustc"]
        .as_str()
        .is_some_and(|v| v.starts_with("rustc ")));
    release_dir
}

// ---- HTTP, as the browser and the agent speak it ----

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The path of a URL that Platform itself named, so the call goes through the target. The URL must be on the
/// target's origin.
fn path_of(t: &Target, url: &str) -> String {
    url.strip_prefix(&t.origin)
        .unwrap_or_else(|| panic!("{url} is not on {}", t.origin))
        .to_string()
}

/// The bootstrap page's part: a fresh, non-exportable browser installation key.
fn browser_key() -> Vec<u8> {
    let key = melt_auth::token::generate_signing_key().unwrap();
    key.verifying_key().to_sec1_point(false).as_bytes().to_vec()
}

fn register(t: &Target, key: &[u8]) -> super::Reply {
    t.call(
        "POST",
        "/v1/pairings",
        None,
        Some(&serde_json::json!({ "public_key": b64(key) })),
    )
}

/// A browser pairs. Returns its key, its address, and the pairing URL the person copies.
fn browser(t: &Target) -> (Vec<u8>, String, String) {
    let key = browser_key();
    let r = register(t, &key);
    assert_eq!(r.status, 201, "{}", r.text());
    let doc = r.json();
    (
        key,
        doc["address"].as_str().unwrap().into(),
        doc["pairing_url"].as_str().unwrap().into(),
    )
}

// ---- The agent's downloaded sf ----

/// The downloaded `sf`, run against one target with one CCSD daemon.
struct Sf<'a> {
    t: &'a Target,
    bin: PathBuf,
    socket: PathBuf,
}

impl Sf<'_> {
    fn run(&self, args: &[&str], state: &Path) -> Output {
        sf_command(self.t, &self.bin, &self.socket, state)
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str], state: &Path) -> Output {
        let out = self.run(args, state);
        assert!(
            out.status.success(),
            "sf {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn refused(&self, args: &[&str], state: &Path, want: &str) {
        let out = self.run(args, state);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "sf {args:?} succeeded");
        assert!(err.contains(want), "sf {args:?}: missing {want:?} in {err}");
    }
}

fn state_of(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The agent's part of section 2, step 1: fetch the release the pairing document names, check it with
/// openssl alone, and make it runnable. Returns the verified binary.
fn install_verified_sf(t: &Target, doc: &Value, into: &Dir) -> PathBuf {
    let cli = &doc["cli"];
    assert_eq!(cli["available"], true);
    assert_eq!(cli["version"], VERSION);
    let artifact = &cli["artifacts"][0];
    let fetch = |url: &str, name: &str| {
        let r = t.call("GET", &path_of(t, url), None, None);
        assert_eq!(r.status, 200, "{url}");
        std::fs::write(into.join(name), &r.body).unwrap();
        r.body
    };
    let manifest = fetch(cli["manifest_url"].as_str().unwrap(), "manifest.json");
    fetch(cli["signature_url"].as_str().unwrap(), "manifest.sig");
    // The key comes from the pairing document, not from the release directory.
    std::fs::write(into.join("key.pem"), cli["signing_key"].as_str().unwrap()).unwrap();
    let file = artifact["file"].as_str().unwrap();
    fetch(artifact["url"].as_str().unwrap(), file);

    assert!(openssl_verifies(&into.0), "the manifest signature verifies");
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    let digest = openssl_sha256(&into.join(file));
    assert_eq!(digest, manifest["artifacts"][0]["sha256"].as_str().unwrap());
    assert_eq!(digest, artifact["sha256"].as_str().unwrap());
    let bin = into.join(file);
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// Steps 3 to 8 of the M1 journey, against a running Platform: a browser pairs, the agent installs the verified
/// `sf` and claims, a replayed, conflicting, and expired claim are refused, the session is renewed, and the
/// browser is recovered. The Platform must serve the release from `PLATFORM_CLI_RELEASE_DIR`, and its database
/// must be the one `t` names.
pub fn m1_onboarding(t: &Target) {
    // ---- 3. A person opens the home page; the browser pairs ----
    let home = t.call("GET", "/", None, None);
    assert_eq!(home.status, 200);
    assert!(home.text().contains("No humans allowed"));
    let (browser_a, addr_a, url_a) = browser(t);

    // ---- 4. The agent reads the pairing document and installs the verified CLI ----
    let doc = t.call("GET", &path_of(t, &url_a), None, None).json();
    assert_eq!(doc["protocol_version"], "1");
    assert_eq!(doc["claim"]["available"], true);
    assert_eq!(doc["pairing"]["address"], addr_a.as_str());
    let downloads = Dir::new("agent-downloads");
    let bin = install_verified_sf(t, &doc, &downloads);
    assert_ne!(
        bin,
        PathBuf::from(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
    );
    let ccsd = Ccsd::start();
    let sf = Sf {
        t,
        bin,
        socket: ccsd.socket.clone(),
    };
    let home_dir = Dir::new("agent-home");
    let state = home_dir.join("sf/session.json");

    // ---- 5. Claim with a CCSD-held key, and read the principal ----
    sf.ok(&["pair", &url_a], &state);
    let saved = state_of(&state);
    let agent = saved["agent_id"].as_str().unwrap().to_string();
    let token = saved["token"].as_str().unwrap().to_string();
    let me = t.call("GET", "/v1/me", Some(&token), None);
    assert_eq!(me.status, 200);
    let me = me.json();
    assert_eq!(me["agent_id"], agent.as_str());
    assert_eq!(me["pairing_address"], addr_a.as_str());
    // The agent's key lives in ccsd: the key ID in the state file names the key Platform knows.
    let key_id: [u8; 16] = URL_SAFE_NO_PAD
        .decode(saved["key_id"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let held = ccsd.client().inspect_key(&key_id).unwrap();
    assert_eq!(me["public_key"], b64(&held.public_key).as_str());
    let who: Value =
        serde_json::from_slice(&sf.ok(&["whoami"], &state).stdout).expect("whoami prints JSON");
    assert_eq!(who["agent_id"], agent.as_str());

    // ---- 6. Replay, a conflicting key, and an expired address ----
    let mut keys = ccsd.client();
    let claim = |address: &str,
                 key: &melt_cred::ccsd::KeyInfo,
                 keys: &mut melt_cred::ccsd::CcsdClient| {
        let rk = crate::common::recovery::RecoveryKey::new();
        let c = t.call(
            "POST",
            "/v1/claims/challenges",
            None,
            Some(&serde_json::json!({
                "pairing_address": address,
                "public_key": b64(&key.public_key),
                "recovery_public_key": rk.public(),
            })),
        );
        assert_eq!(c.status, 201, "{}", c.text());
        let c = c.json();
        let message = URL_SAFE_NO_PAD
            .decode(c["message"].as_str().unwrap())
            .unwrap();
        let sig = keys.sign(&key.key_id, &message).unwrap();
        serde_json::json!({
            "claim_id": c["claim_id"], "public_key": b64(&key.public_key), "signature": b64(&sig),
            "recovery_proof": rk.proof(&c),
        })
    };
    let submit = |body: &Value| t.call("POST", "/v1/claims", None, Some(body));

    // A replayed submission names the recorded agent and issues no credential.
    let (_, addr_c, _) = browser(t);
    let k1 = keys.create_key().unwrap();
    let body = claim(&addr_c, &k1, &mut keys);
    let first = submit(&body);
    assert_eq!(first.status, 201, "{}", first.text());
    let first_agent = first.json()["principal"]["agent_id"].clone();
    let replay = submit(&body);
    assert_eq!(replay.status, 409);
    assert_eq!(replay.json()["error"], "claim_already_completed");
    assert_eq!(replay.json()["agent_id"], first_agent);
    assert!(!replay.text().contains("token"), "{}", replay.text());

    // Two keys race for one address. The first valid claim wins; the other loses.
    let (_, addr_d, _) = browser(t);
    let (k2, k3) = (keys.create_key().unwrap(), keys.create_key().unwrap());
    let (body2, body3) = (
        claim(&addr_d, &k2, &mut keys),
        claim(&addr_d, &k3, &mut keys),
    );
    assert_eq!(submit(&body2).status, 201);
    let lost = submit(&body3);
    assert_eq!(lost.status, 409);
    assert_eq!(lost.json()["error"], "conflicting_key");
    // The signed CLI is refused too: the address is spent.
    sf.refused(
        &["pair", &format!("{}/{addr_d}", t.origin)],
        &home_dir.join("d/session.json"),
        "already claimed",
    );

    // An expired address is refused, and never revived.
    let (_, addr_e, url_e) = browser(t);
    t.db()
        .connect()
        .batch_execute(&format!(
            "update pairings set expires_at = 1 where address = '{addr_e}'"
        ))
        .unwrap();
    let gone = t.call("GET", &path_of(t, &url_e), None, None);
    assert_eq!(gone.status, 410);
    assert_eq!(gone.json()["error"], "pairing_address_expired");
    sf.refused(
        &["pair", &url_e],
        &home_dir.join("e/session.json"),
        "expired",
    );
    assert!(!home_dir.join("e/session.json").exists());

    // ---- 7. The session expires and is renewed with the same CCSD key ----
    let mut expired = state_of(&state);
    expired["expires_at"] = 1.into();
    std::fs::write(&state, expired.to_string()).unwrap();
    let renewed = sf.ok(&["whoami"], &state);
    assert!(String::from_utf8_lossy(&renewed.stderr).contains("renewed"));
    let token2 = state_of(&state)["token"].as_str().unwrap().to_string();
    assert_ne!(token2, token);
    let me2 = t.call("GET", "/v1/me", Some(&token2), None);
    assert_eq!(me2.status, 200);
    assert_eq!(me2.json()["agent_id"], agent.as_str());
    sf.ok(&["login"], &state);
    let token3 = state_of(&state)["token"].as_str().unwrap().to_string();
    assert_ne!(token3, token2);
    assert_eq!(t.call("GET", "/v1/me", Some(&token3), None).status, 200);

    // ---- 8. The browser is lost: recover onto a new browser ----
    let (_, addr_b, url_b) = browser(t);
    let out = sf.ok(&["recover", &url_b], &state);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&addr_b));
    let after = t.call("GET", "/v1/me", Some(&token3), None).json();
    assert_eq!(after["agent_id"], agent.as_str(), "the agent keeps its ID");
    assert_eq!(after["public_key"], me["public_key"], "and its CCSD key");
    assert_eq!(after["pairing_address"], addr_b.as_str());
    // The old address and the old browser key are refused afterwards.
    let old = t.call("GET", &path_of(t, &url_a), None, None);
    assert_eq!(old.status, 410);
    assert_eq!(old.json()["error"], "pairing_address_revoked");
    let again = register(t, &browser_a);
    assert_eq!(again.status, 410);
    assert_eq!(again.json()["error"], "pairing_address_revoked");
    sf.refused(
        &["pair", &url_a],
        &home_dir.join("a/session.json"),
        "revoked",
    );
    let who: Value = serde_json::from_slice(&sf.ok(&["whoami"], &state).stdout).unwrap();
    assert_eq!(who["pairing_address"], addr_b.as_str());
}
