//! `ccsd-ctl secret sync` of a Tier 1 `ccsd-password-hash` entry (ADR 0041,
//! amended 15 December 2026; feature
//! `ccsd-secret-sync-copies-hash-release-entries`). A child of
//! `secret_sync_process`, against the same shipped binaries.
//!
//! The entry is a first administrator's password, whose only release is its
//! Argon2id hash (ADR 0012). Each test checks that the target holds it at
//! Tier 1 under `ccsd-password-hash`, never releases it in the clear, and
//! that the ADR 0041 rules hold for it as for a static secret.

use argon2::{Argon2, PasswordHash, PasswordVerifier};

use super::*;

const HASH_PROVIDER: &str = "ccsd-password-hash";
const H: &str = "/x/staging/first-admin";

impl Node {
    /// `vault import --tier 1 --provider ccsd-password-hash` of `pw` for
    /// `owner`, as carbonext's first-admin step runs it.
    fn try_import_hash(&self, path: &str, pw: &[u8], owner: u32, replace: bool) -> Output {
        let owner = owner.to_string();
        let mut args = vec![
            "--socket",
            self.sock(),
            "vault",
            "import",
            "--path",
            path,
            "--owner-uid",
            &owner,
            "--tier",
            "1",
            "--provider",
            HASH_PROVIDER,
        ];
        if replace {
            args.push("--replace");
        }
        ctl(&args, pw)
    }

    fn import_hash(&self, path: &str, pw: &[u8], owner: u32, replace: bool) {
        let o = self.try_import_hash(path, pw, owner, replace);
        assert!(
            o.status.success(),
            "vault import {path}: {}",
            text(&o.stderr)
        );
    }

    /// `PasswordHashRelease` of `path` as this UID: the PHC string, or the
    /// refusal reason.
    fn hash(&self, path: &str) -> Result<String, String> {
        match call(
            &self.socket,
            Message::PasswordHashRelease { path: path.into() },
        ) {
            Message::PasswordHashReleased { phc, .. } => {
                Ok(String::from_utf8(phc.expose().to_vec()).unwrap())
            }
            Message::RuntimeRefused { reason, .. } => Err(reason),
            other => Err(format!("message type {}", other.message_type())),
        }
    }

    /// Whether the released hash of `path` verifies `pw`. Panics when no
    /// hash is released.
    fn hash_verifies(&self, path: &str, pw: &[u8]) -> bool {
        let phc = self
            .hash(path)
            .unwrap_or_else(|e| panic!("no hash of {path}: {e}"));
        assert!(!holds_marker(phc.as_bytes()), "the hash holds the password");
        assert!(
            phc.starts_with("$argon2id$v=19$"),
            "not an Argon2id PHC string"
        );
        let parsed = PasswordHash::new(&phc).unwrap();
        Argon2::default().verify_password(pw, &parsed).is_ok()
    }

    fn assert_no_hash(&self, path: &str) {
        match self.hash(path) {
            Ok(_) => panic!("{path}: a hash was released"),
            Err(e) => assert_eq!(e, "unknown secret", "{path}"),
        }
    }
}

/// The reproducible case of the finding: a first administrator's password
/// imported on A reaches B at Tier 1 under `ccsd-password-hash`. B never
/// releases it in the clear, and its hash verifies exactly what A's does.
#[test]
fn a_tier_1_password_hash_entry_syncs_and_releases_only_its_hash() {
    let (src, dst) = (Node::new(), Node::new());
    let pw = value("first-admin");
    src.import_hash(H, &pw, me(), false);
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("1 installed, 0 retired"), "{out}");
    assert_no_clear_release(&src, &dst, &pw);
    let m = dst.manifest();
    let rows = m.active(H);
    assert_eq!(rows.len(), 1, "B holds the entry");
    assert_eq!(
        (rows[0].tier, rows[0].provider.as_str(), rows[0].owner),
        (1, HASH_PROVIDER, u64::from(me())),
        "Tier 1 under ccsd-password-hash, owned by --owner-uid"
    );
    let prov = &m.provenance[H];
    assert_eq!(prov.source_store, unhex(&src.id));
    assert_eq!((prov.source_incarnation, prov.source_version), (1, 1));
    // Nothing on the target's disk or in its log holds the password.
    for f in files(dst.dir.path()) {
        let bytes = std::fs::read(&f).unwrap_or_default();
        assert!(!contains(&bytes, &pw), "{} holds the password", f.display());
    }
    assert!(!holds_marker(&dst.log()), "the target log holds a value");
}

/// No clear release at B, and the same verification result at A and B.
fn assert_no_clear_release(src: &Node, dst: &Node, pw: &[u8]) {
    // A static release request is refused at both ends.
    dst.assert_unknown(H);
    src.assert_unknown(H);
    // The hash release verifies the password at both ends, and only it.
    assert!(src.hash_verifies(H, pw), "A's hash verifies the password");
    assert!(dst.hash_verifies(H, pw), "B's hash verifies the password");
    let wrong = value("another-password");
    assert!(!src.hash_verifies(H, &wrong));
    assert!(!dst.hash_verifies(H, &wrong));
    let m = dst.manifest();
    let rows = m.active(H);
    assert!(
        !rows.is_empty()
            && rows
                .iter()
                .all(|r| r.tier == 1 && r.provider == HASH_PROVIDER),
        "the target holds the entry at Tier 1 under ccsd-password-hash: {rows:?}"
    );
}

/// `--check` lists a hash entry like any synced path: `behind` before the
/// sync, `same` after it.
#[test]
fn check_lists_a_hash_entry() {
    let (src, dst) = (Node::new(), Node::new());
    src.import_hash(H, &value("first-admin"), me(), false);
    src.store_secret("/x/staging/k", &value("k"), me());
    let (code, states) = check(&src, &dst);
    assert_eq!(code, 1);
    assert_eq!(
        states.get(H).map(String::as_str),
        Some("behind"),
        "{states:?}"
    );
    synced(&src, &dst, &[]);
    let (code, states) = check(&src, &dst);
    assert_eq!(code, 0, "{states:?}");
    assert_eq!(states.len(), 2, "{states:?}");
    assert_eq!(states[H], "same");
}

/// The version floor: a replaced password replaces B's version, an equal
/// pair writes nothing, and an older source backup at a higher incarnation
/// never replaces B's newer version.
#[test]
fn the_version_floor_holds_for_a_hash_entry() {
    let (src, dst) = (Node::new(), Node::new());
    let pw1 = value("pw1");
    src.import_hash(H, &pw1, me(), false);
    let backup = src.backup("source.vault");
    synced(&src, &dst, &[]);
    let pw2 = value("pw2");
    src.import_hash(H, &pw2, me(), true);
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("1 installed"), "{out}");
    assert!(dst.hash_verifies(H, &pw2));
    assert!(
        !dst.hash_verifies(H, &pw1),
        "the earlier password is retired"
    );
    assert_eq!(dst.manifest().provenance[H].source_version, 2);
    // An equal pair: no commit.
    let before = dst.manifest();
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("0 installed, 0 retired"), "{out}");
    assert_eq!(dst.manifest(), before);
    // An older backup of the source, restored at incarnation 2.
    let src2 = src.restored(&backup);
    synced(&src2, &dst, &["--accept-source-incarnation", "2"]);
    assert!(dst.hash_verifies(H, &pw2), "B keeps the newer password");
    assert_eq!(dst.manifest().provenance[H].source_version, 2);
    let (code, states) = check(&src2, &dst);
    assert_eq!((code, states[H].as_str()), (1, "ahead-of-source"));
}

/// Retire: a retire at the source reaches B as a retire row, a retired path
/// stays retired without `--revive`, a local import of a synced path is
/// refused by name, and `secret retire` at B retires a synced hash entry.
#[test]
fn a_retire_reaches_a_synced_hash_entry() {
    let (src, dst) = (Node::new(), Node::new());
    src.import_hash(H, &value("pw1"), me(), false);
    synced(&src, &dst, &[]);
    // A local write of the synced path is refused, and changes nothing.
    let before = dst.manifest();
    let o = dst.try_import_hash(H, &value("local"), me(), true);
    let e = text(&o.stderr);
    assert_ne!(o.status.code(), Some(0), "{e}");
    assert!(e.contains("synced path refused for local store"), "{e}");
    assert_eq!(dst.manifest(), before);
    // The source retires it.
    src.retire(H);
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("0 installed, 1 retired"), "{out}");
    dst.assert_no_hash(H);
    let m = dst.manifest();
    assert!(m.active(H).is_empty());
    assert!(m.provenance[H].retired);
    // A new password at the source does not bring the path back.
    let pw2 = value("pw2");
    src.import_hash(H, &pw2, me(), false);
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("0 installed"), "{out}");
    dst.assert_no_hash(H);
    let out = synced(&src, &dst, &["--revive", H]);
    assert!(out.contains("1 installed"), "{out}");
    assert!(dst.hash_verifies(H, &pw2));
    assert!(!dst.manifest().provenance[H].retired);
    // `secret retire` at the target.
    dst.retire(H);
    dst.assert_no_hash(H);
    assert!(dst.manifest().provenance[H].retired);
}

/// `--adopt`: a local hash entry with the same owner needs it, a local one of
/// another owner is refused with it, and a local static secret on the path
/// never becomes a hash entry.
#[test]
fn adopt_rules_hold_for_a_hash_entry() {
    let (src, dst) = (Node::new(), Node::new());
    let pw = value("first-admin");
    src.import_hash(H, &pw, me(), false);
    let local = value("placeholder");
    dst.import_hash(H, &local, me(), false);
    let before = dst.manifest();
    refused(&sync(&src, &dst, &[]), "local path needs --adopt");
    assert_eq!(dst.manifest(), before);
    assert!(dst.hash_verifies(H, &local));
    synced(&src, &dst, &["--adopt"]);
    assert!(dst.hash_verifies(H, &pw));
    let m = dst.manifest();
    assert_eq!(m.provenance[H].source_store, unhex(&src.id));
    assert_eq!(m.active(H).len(), 1);
    assert_eq!(m.active(H)[0].tier, 1);

    // Another owner's local entry.
    let dst = Node::new();
    dst.import_hash(H, &value("theirs"), OTHER, false);
    let before = dst.manifest();
    refused(&sync(&src, &dst, &["--adopt"]), "owner mismatch");
    assert_eq!(dst.manifest(), before);

    // A local static secret on the path.
    let dst = Node::new();
    let mine = value("static");
    dst.store_secret(H, &mine, me());
    let before = dst.manifest();
    refused(&sync(&src, &dst, &["--adopt"]), "Vault(BadName)");
    assert_eq!(dst.manifest(), before);
    dst.assert_released(H, &mine);
    dst.assert_no_hash(H);
}

/// The restore hold: a restored target releases no hash of a synced password
/// until one sync at its new incarnation confirms it.
#[test]
fn a_restored_target_holds_a_synced_hash_entry_until_one_sync() {
    let (src, dst) = (Node::new(), Node::new());
    let pw = value("first-admin");
    src.import_hash(H, &pw, me(), false);
    synced(&src, &dst, &[]);
    assert!(dst.hash_verifies(H, &pw));
    let backup = dst.backup("target.vault");
    let dst2 = dst.restored(&backup);
    dst2.assert_no_hash(H);
    synced(&src, &dst2, &[]);
    assert!(dst2.hash_verifies(H, &pw));
    dst2.assert_unknown(H);
}
