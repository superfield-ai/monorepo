//! `release-tag` (`product-release-tags`): flowd pushes the tag
//! `<group>/v<version>` for one exact, already-green commit, using the
//! protected push credential only flowd holds.
//!
//! The tag is created by pushing the full commit id straight to
//! `refs/tags/<group>/v<version>` from flowd's private clone: no local tag is
//! ever made, so what lands is exactly the commit the gate verified. The
//! push is not forced, and carries an empty-expected lease, so an existing
//! tag can never be moved. A tag that already exists at a different commit is
//! refused. A tag that already exists at the same commit is a no-op that
//! still returns a fresh signed receipt.
//!
//! The receipt is signed with the dedicated receipt key ([`crate::receipt`])
//! over a domain-separated message ([`TAG_RECEIPT_DOMAIN`]) so it can never
//! verify as an execution receipt.

use crate::config::PushConfig;
use crate::merge::{ensure_clone, git, safe_path_component};
use crate::receipt::{verify_strict, ReceiptKey};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Domain separator prepended to the signed bytes of a tag receipt.
pub const TAG_RECEIPT_DOMAIN: &[u8] = b"flowd-tag-receipt-v1\0";
pub const TAG_RECEIPT_SCHEMA: &str = "flowd.tag-receipt.v1";

/// What a tag receipt attests. Field order is the canonical order: the
/// signed bytes are `serde_json` of this struct, which is deterministic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagReceiptPayload {
    pub schema: String,
    pub issuer: String,
    pub key_id: String,
    pub project: String,
    pub group: String,
    pub version: String,
    pub tag: String,
    pub tag_ref: String,
    pub commit: String,
    pub workflow_hash: String,
    pub remote: String,
    /// `false` when the tag already existed at this same commit.
    pub pushed: bool,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagReceipt {
    pub payload: TagReceiptPayload,
    /// Hex Ed25519 signature over [`TAG_RECEIPT_DOMAIN`] + the payload JSON.
    pub signature: String,
}

fn signed_message(payload: &TagReceiptPayload) -> Result<Vec<u8>, String> {
    let mut msg = TAG_RECEIPT_DOMAIN.to_vec();
    msg.extend(serde_json::to_vec(payload).map_err(|e| format!("cannot encode tag receipt: {e}"))?);
    Ok(msg)
}

impl TagReceipt {
    pub fn sign(key: &ReceiptKey, payload: TagReceiptPayload) -> Result<Self, String> {
        let signature = key.sign_bytes(&signed_message(&payload)?);
        Ok(Self { payload, signature })
    }

    /// Verify the signature under the raw 32-byte `public_key`.
    pub fn verify(&self, public_key: &[u8]) -> Result<(), String> {
        let sig = crate::receipt::hex_decode(&self.signature)?;
        verify_strict(public_key, &signed_message(&self.payload)?, &sig)
    }
}

/// Append `receipt` to `<log_root>/tag-receipts.jsonl` (mode 0600).
pub fn append_tag_receipt(log_root: &Path, receipt: &TagReceipt) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(log_root)
        .map_err(|e| format!("cannot create {}: {e}", log_root.display()))?;
    let path = log_root.join("tag-receipts.jsonl");
    let json = serde_json::to_string(receipt).map_err(|e| format!("cannot encode receipt: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    writeln!(file, "{json}").map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// A group id is a single safe path/ref component: letters, digits, `.`, `_`,
/// `-`, not starting with `.` or `-`, no `..`.
pub fn valid_group(group: &str) -> bool {
    safe_path_component(group)
        && !group.starts_with(['.', '-'])
        && !group.contains("..")
        && group
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A version is dotted alphanumerics with optional `-`/`+` suffix parts
/// (`1.2.3`, `2.0.0-rc.1`), never starting with a separator.
pub fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && !version.contains("..")
        && !version.ends_with(['.', '-', '+'])
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// The tag name for a group release: the group id, a slash, a `v`, the version.
pub fn tag_name(group: &str, version: &str) -> String {
    format!("{group}/v{version}")
}

fn valid_commit(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.chars().all(|c| c.is_ascii_hexdigit())
}

pub struct TagArgs<'a> {
    pub project: &'a str,
    pub group: &'a str,
    pub version: &'a str,
    pub commit: &'a str,
    /// The trunk branch the tagged commit must already be on, checked against
    /// the tip of flowd's own private clone of the remote.
    pub trunk: &'a str,
    pub workflow_hash: &'a str,
    pub caller_repo: &'a Path,
    pub repos_root: &'a Path,
    pub push: &'a PushConfig,
    pub key: &'a ReceiptKey,
    pub now: u64,
    /// Re-checks the caller's authority right before the push.
    pub policy_check: Option<std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
}

#[derive(Debug)]
pub enum TagOutcome {
    Done {
        tag: String,
        receipt: Box<TagReceipt>,
    },
    Refused(String),
    Error(String),
}

/// The commit a remote tag points at (peeled for an annotated tag), `None`
/// when absent. `Err` when the remote cannot be read.
fn remote_tag_commit(
    repo: &Path,
    push: &PushConfig,
    tag_ref: &str,
) -> Result<Option<String>, String> {
    let peeled = format!("{tag_ref}^{{}}");
    let out = git(
        repo,
        &["ls-remote", &push.remote, tag_ref, &peeled],
        Some(push),
    )?;
    Ok(forge_git::parse_ls_remote(&out, &peeled)
        .or_else(|| forge_git::parse_ls_remote(&out, tag_ref)))
}

pub fn perform_tag(args: TagArgs) -> TagOutcome {
    if !safe_path_component(args.project) {
        return TagOutcome::Error(format!(
            "project {:?} is not a valid single path component",
            args.project
        ));
    }
    if !valid_group(args.group) {
        return TagOutcome::Refused(format!("group {:?} is not a valid group id", args.group));
    }
    if !valid_version(args.version) {
        return TagOutcome::Refused(format!("version {:?} is not a valid version", args.version));
    }
    if !valid_commit(args.commit) {
        return TagOutcome::Refused(format!(
            "release commit {:?} must be a full commit id",
            args.commit
        ));
    }
    let trunk_ref = format!("refs/heads/{}", args.trunk);
    if args.trunk.is_empty()
        || git(Path::new("."), &["check-ref-format", &trunk_ref], None).is_err()
    {
        return TagOutcome::Refused(format!(
            "release request must name a valid trunk branch, got {:?}",
            args.trunk
        ));
    }
    let tag = tag_name(args.group, args.version);
    let tag_ref = format!("refs/tags/{tag}");
    if git(Path::new("."), &["check-ref-format", &tag_ref], None).is_err() {
        return TagOutcome::Refused(format!("{tag} is not a valid tag name"));
    }

    let repo = args.repos_root.join(args.project);
    let remote_url = crate::merge::discover_remote_url(args.caller_repo, &args.push.remote);
    if let Err(e) = ensure_clone(&repo, &args.push.remote, &remote_url) {
        return TagOutcome::Error(e);
    }
    let _ = git(
        &repo,
        &["remote", "set-url", &args.push.remote, &remote_url],
        None,
    );

    // Whether the tag exists is decided from the destination itself.
    let existing = match remote_tag_commit(&repo, args.push, &tag_ref) {
        Ok(e) => e,
        Err(e) => {
            return TagOutcome::Error(format!(
                "could not read {tag_ref} on {}; nothing was pushed: {e}",
                args.push.remote
            ))
        }
    };
    let refuse_exists = |at: &str| {
        TagOutcome::Refused(format!(
            "tag {tag} already exists at {at}, not {}; a release tag is never moved",
            args.commit
        ))
    };
    let pushed = match existing {
        Some(at) if at != args.commit => return refuse_exists(&at),
        Some(_) => false,
        None => {
            // The exact commit must exist in flowd's clone; take it from the
            // caller's repo as a fetch source only.
            let scratch = format!("refs/flowd/release/{}-{}", args.group, args.version);
            if let Err(e) = git(
                &repo,
                &[
                    "fetch",
                    &args.caller_repo.display().to_string(),
                    &format!("+{}:{scratch}", args.commit),
                ],
                None,
            ) {
                return TagOutcome::Error(format!(
                    "fetch of release commit {} from the caller's repo failed: {e}",
                    args.commit
                ));
            }
            let resolved = git(
                &repo,
                &["rev-parse", &format!("{scratch}^{{commit}}")],
                None,
            );
            let _ = git(&repo, &["update-ref", "-d", &scratch], None);
            if resolved.ok().as_deref() != Some(args.commit) {
                return TagOutcome::Refused(format!(
                    "{} is not a commit flowd can resolve to itself",
                    args.commit
                ));
            }
            // The tagged commit must already be on trunk: a green commit on a
            // side branch is not a release. Judged against the tip flowd
            // itself just fetched, never against the caller's word.
            let trunk_tip_ref = format!("refs/remotes/{}/{}", args.push.remote, args.trunk);
            if let Err(e) = git(
                &repo,
                &[
                    "fetch",
                    &args.push.remote,
                    &format!("+{trunk_ref}:{trunk_tip_ref}"),
                ],
                Some(args.push),
            ) {
                return TagOutcome::Error(format!(
                    "could not read trunk {} on {}; nothing was pushed: {e}",
                    args.trunk, args.push.remote
                ));
            }
            let on_trunk = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["merge-base", "--is-ancestor", args.commit, &trunk_tip_ref])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !on_trunk {
                return TagOutcome::Refused(format!(
                    "commit {} is not reachable from trunk {} on {}; nothing was tagged",
                    args.commit, args.trunk, args.push.remote
                ));
            }
            if let Some(check) = &args.policy_check {
                if let Err(e) = check() {
                    return TagOutcome::Refused(format!("pre-push live policy check failed: {e}"));
                }
            }
            // Never forced; the empty expected value means "must not exist".
            let spec = format!("{}:{tag_ref}", args.commit);
            let lease = format!("--force-with-lease={tag_ref}:");
            let result = git(
                &repo,
                &["push", &lease, &args.push.remote, &spec],
                Some(args.push),
            );
            if let Err(push_err) = result {
                // Inspect the destination: it may have landed, or someone
                // raced a different commit in.
                match remote_tag_commit(&repo, args.push, &tag_ref) {
                    Ok(Some(at)) if at == args.commit => false,
                    Ok(Some(at)) => return refuse_exists(&at),
                    Ok(None) => {
                        return TagOutcome::Error(format!("push of {tag} was rejected: {push_err}"))
                    }
                    Err(e) => {
                        return TagOutcome::Error(format!(
                            "push of {tag} failed ({push_err}) and the destination cannot be \
                             read ({e}); inspect it before retrying"
                        ))
                    }
                }
            } else {
                true
            }
        }
    };

    let payload = TagReceiptPayload {
        schema: TAG_RECEIPT_SCHEMA.to_string(),
        issuer: args.key.issuer().to_string(),
        key_id: args.key.key_id().to_string(),
        project: args.project.to_string(),
        group: args.group.to_string(),
        version: args.version.to_string(),
        tag: tag.clone(),
        tag_ref,
        commit: args.commit.to_string(),
        workflow_hash: args.workflow_hash.to_string(),
        remote: args.push.remote.clone(),
        pushed,
        created_at: args.now,
    };
    match TagReceipt::sign(args.key, payload) {
        Ok(receipt) => TagOutcome::Done {
            tag,
            receipt: Box::new(receipt),
        },
        Err(e) => TagOutcome::Error(format!(
            "tag {tag} is on the remote but signing failed: {e}"
        )),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gate::{resolve_gate, GateContext};
    use crate::policy::PolicyEntry;
    use forge_core::bound::wire::{GateRequest, GateResponse};
    use std::path::PathBuf;

    pub(crate) struct Fleet {
        pub root: PathBuf,
        pub bare: PathBuf,
        pub caller: PathBuf,
        pub x: String,
        pub y: String,
    }

    pub(crate) fn sh(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A throwaway bare remote plus a caller repo holding two commits, X then Y.
    pub(crate) fn fleet(name: &str) -> Fleet {
        let root = std::env::temp_dir().join(format!(
            "flowd-release-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bare = root.join("origin.git");
        let caller = root.join("caller");
        std::fs::create_dir_all(&caller).unwrap();
        std::fs::create_dir_all(root.join("repos")).unwrap();
        std::fs::create_dir_all(root.join("logs")).unwrap();
        std::process::Command::new("git")
            .args(["init", "-q", "--bare", bare.to_str().unwrap()])
            .output()
            .unwrap();
        sh(&caller, &["init", "-q", "-b", "main"]);
        sh(&caller, &["config", "user.email", "c@example.com"]);
        sh(&caller, &["config", "user.name", "c"]);
        std::fs::write(caller.join("a"), "1\n").unwrap();
        sh(&caller, &["add", "a"]);
        sh(&caller, &["commit", "-q", "-m", "x"]);
        let x = sh(&caller, &["rev-parse", "HEAD"]);
        std::fs::write(caller.join("a"), "2\n").unwrap();
        sh(&caller, &["commit", "-q", "-am", "y"]);
        let y = sh(&caller, &["rev-parse", "HEAD"]);
        sh(
            &caller,
            &["remote", "add", "arbiter", bare.to_str().unwrap()],
        );
        sh(&caller, &["push", "-q", "arbiter", "main"]);
        Fleet {
            root,
            bare,
            caller,
            x,
            y,
        }
    }

    pub(crate) fn green(f: &Fleet, sha: &str, hash: &str) {
        green_for(f, "web", sha, hash)
    }

    pub(crate) fn green_for(f: &Fleet, group: &str, sha: &str, hash: &str) {
        crate::ledger::append(
            &f.root.join("logs"),
            &crate::ledger::RunLedgerLine {
                ts: "1".to_string(),
                run_id: "r".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: sha.to_string(),
                workflow_hash: hash.to_string(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: Some(group.to_string()),
                stopped_by: None,
            },
        )
        .unwrap();
    }

    pub(crate) fn key() -> std::sync::Arc<ReceiptKey> {
        std::sync::Arc::new(ReceiptKey::from_seed(&[7u8; 32], "k1", "test-flowd").unwrap())
    }

    pub(crate) fn ctx(f: &Fleet, uid: u32) -> GateContext {
        GateContext {
            policy: vec![PolicyEntry {
                uid,
                project: "*".to_string(),
                commands: vec!["release-tag".to_string()],
                expires_at: None,
                features: vec!["*".to_string()],
            }],
            push: Some(PushConfig {
                remote: "arbiter".to_string(),
                key: PathBuf::from("/nonexistent/unused"),
                git_identity: "flowd <flowd@test>".to_string(),
            }),
            repos_root: f.root.join("repos"),
            receipt_key: Some(key()),
            ..GateContext::default()
        }
    }

    pub(crate) fn req(f: &Fleet, group: &str, version: &str, sha: &str, hash: &str) -> GateRequest {
        GateRequest {
            protocol: 1,
            kind: "gate".to_string(),
            command: "release-tag".to_string(),
            project: "ctl".to_string(),
            feature_id: group.to_string(),
            repo: f.caller.display().to_string(),
            args: serde_json::json!({
                "group": group, "version": version, "head_sha": sha, "workflow_hash": hash,
                "trunk": "main",
            }),
            session_token: None,
            admitted_session_id: None,
        }
    }

    fn tag_at(f: &Fleet, tag: &str) -> Option<String> {
        let out = sh(&f.bare, &["tag", "--list", tag]);
        (!out.is_empty()).then(|| sh(&f.bare, &["rev-list", "-n", "1", tag]))
    }

    fn audit_lines(f: &Fleet) -> Vec<serde_json::Value> {
        std::fs::read_to_string(f.root.join("logs/gate-audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn a_green_group_at_x_yields_a_tag_a_signed_receipt_and_an_audit_entry() {
        let f = fleet("green");
        green(&f, &f.x, "h-web");
        let logs = f.root.join("logs");
        let resp = resolve_gate(
            req(&f, "web", "1.2.0", &f.x, "h-web"),
            &ctx(&f, 1000),
            &logs,
            1000,
            9,
            50,
        );
        let GateResponse::Done { output } = resp else {
            panic!("expected Done, got {resp:?}");
        };
        assert_eq!(tag_at(&f, "web/v1.2.0"), Some(f.x.clone()));
        let v: serde_json::Value = serde_json::from_str(&output).unwrap();
        let receipt: TagReceipt = serde_json::from_value(v["receipt"].clone()).unwrap();
        assert_eq!(receipt.payload.tag, "web/v1.2.0");
        assert_eq!(receipt.payload.commit, f.x);
        assert!(receipt.payload.pushed);
        receipt.verify(key().public_key_bytes()).unwrap();
        // Any change to what it attests breaks the signature.
        let mut forged = receipt.clone();
        forged.payload.commit = f.y.clone();
        assert!(forged.verify(key().public_key_bytes()).is_err());
        let recorded = std::fs::read_to_string(logs.join("tag-receipts.jsonl")).unwrap();
        assert_eq!(recorded.lines().count(), 1);
        let audit = audit_lines(&f);
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0]["outcome"], "done");
        assert_eq!(audit[0]["command"], "release-tag");
        assert!(audit[0]["detail"].as_str().unwrap().contains("web/v1.2.0"));
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn a_pushed_tag_queues_the_on_tag_profiles_once_and_an_existing_tag_queues_nothing() {
        let f = fleet("queue");
        green(&f, &f.x, "h-web");
        let logs = f.root.join("logs");
        let ask = || {
            resolve_gate(
                req(&f, "web", "1.2.0", &f.x, "h-web"),
                &ctx(&f, 1000),
                &logs,
                1000,
                9,
                50,
            )
        };
        assert!(matches!(ask(), GateResponse::Done { .. }));
        let queued = crate::triggers::pending_tags(&logs);
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert_eq!(queued[0].1, "web/v1.2.0");
        assert_eq!(queued[0].2, f.x);
        // The same tag again already exists: nothing new is pushed or queued.
        assert!(matches!(ask(), GateResponse::Done { .. }));
        assert_eq!(crate::triggers::pending_tags(&logs).len(), 1);
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn a_red_group_yields_no_tag_and_a_refusal_audit() {
        let f = fleet("red");
        green(&f, &f.x, "h-api"); // a different group's gate is green for X
        let logs = f.root.join("logs");
        let resp = resolve_gate(
            req(&f, "web", "1.0.0", &f.x, "h-web"),
            &ctx(&f, 1000),
            &logs,
            1000,
            9,
            50,
        );
        assert!(matches!(resp, GateResponse::Refused { .. }), "{resp:?}");
        let resp = resolve_gate(
            req(&f, "web", "1.0.0", &f.y, "h-web"),
            &ctx(&f, 1000),
            &logs,
            1000,
            9,
            50,
        );
        assert!(matches!(resp, GateResponse::Refused { .. }), "{resp:?}");
        assert_eq!(tag_at(&f, "web/v1.0.0"), None);
        assert!(!logs.join("tag-receipts.jsonl").exists());
        assert!(audit_lines(&f).iter().all(|l| l["outcome"] == "refused"));
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn re_requesting_a_tag_at_a_different_commit_is_refused_and_the_tag_stays() {
        let f = fleet("moved");
        green(&f, &f.x, "h");
        green(&f, &f.y, "h");
        let logs = f.root.join("logs");
        let c = ctx(&f, 1000);
        assert!(matches!(
            resolve_gate(req(&f, "web", "2.0.0", &f.x, "h"), &c, &logs, 1000, 9, 50),
            GateResponse::Done { .. }
        ));
        match resolve_gate(req(&f, "web", "2.0.0", &f.y, "h"), &c, &logs, 1000, 9, 50) {
            GateResponse::Refused { reason, .. } => {
                assert!(reason.contains("already exists"), "{reason}")
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(tag_at(&f, "web/v2.0.0"), Some(f.x.clone()));
        // The same commit again is a no-op that is not a second push.
        match resolve_gate(req(&f, "web", "2.0.0", &f.x, "h"), &c, &logs, 1000, 9, 50) {
            GateResponse::Done { output } => {
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["pushed"], false);
            }
            other => panic!("expected Done, got {other:?}"),
        }
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn an_agent_uid_with_no_release_grant_cannot_create_a_tag() {
        let f = fleet("agent");
        green(&f, &f.x, "h");
        let logs = f.root.join("logs");
        // The only grant is for uid 1000; the agent runs as 2000.
        let resp = resolve_gate(
            req(&f, "web", "1.0.0", &f.x, "h"),
            &ctx(&f, 1000),
            &logs,
            2000,
            9,
            50,
        );
        assert!(matches!(resp, GateResponse::Refused { .. }), "{resp:?}");
        assert_eq!(tag_at(&f, "web/v1.0.0"), None);
        // A grant for a different command does not cover tags either.
        let mut c = ctx(&f, 2000);
        c.policy[0].commands = vec!["merge-feature".to_string(), "set-ci".to_string()];
        let resp = resolve_gate(req(&f, "web", "1.0.0", &f.x, "h"), &c, &logs, 2000, 9, 50);
        assert!(matches!(resp, GateResponse::Refused { .. }), "{resp:?}");
        assert_eq!(tag_at(&f, "web/v1.0.0"), None);
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn a_grant_for_one_group_does_not_release_another_and_bad_names_are_refused() {
        let f = fleet("names");
        green(&f, &f.x, "h");
        let logs = f.root.join("logs");
        let c = ctx(&f, 1000);
        let mut r = req(&f, "web", "1.0.0", &f.x, "h");
        r.feature_id = "api".to_string();
        assert!(matches!(
            resolve_gate(r, &c, &logs, 1000, 9, 50),
            GateResponse::Refused { .. }
        ));
        for (g, v) in [
            ("..", "1"),
            ("a b", "1"),
            ("web", "1 0"),
            ("web", ""),
            ("web", "-1"),
        ] {
            let resp = resolve_gate(req(&f, g, v, &f.x, "h"), &c, &logs, 1000, 9, 50);
            assert!(
                matches!(resp, GateResponse::Refused { .. }),
                "{g} {v}: {resp:?}"
            );
        }
        let out = sh(&f.bare, &["tag", "--list"]);
        assert!(out.is_empty(), "{out}");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn without_a_receipt_key_nothing_is_tagged() {
        let f = fleet("nokey");
        green(&f, &f.x, "h");
        let logs = f.root.join("logs");
        let mut c = ctx(&f, 1000);
        c.receipt_key = None;
        let resp = resolve_gate(req(&f, "web", "1.0.0", &f.x, "h"), &c, &logs, 1000, 9, 50);
        assert!(matches!(resp, GateResponse::Refused { .. }), "{resp:?}");
        assert_eq!(tag_at(&f, "web/v1.0.0"), None);
        std::fs::remove_dir_all(&f.root).ok();
    }
}
