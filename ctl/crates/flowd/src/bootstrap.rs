//! Flowd v2 authority bootstrap (`clean-vm-install-test`, `docs/flowd-transports.md`
//! §6.1–6.2, `docs/technical/daemon.md` §9.4).
//!
//! `flowd bootstrap operator` is the trusted installer's or the operator's
//! out-of-band command that mints the first operator credential of an
//! installation. It is never a network method: it opens the durable session
//! store on the local disk, as the `flowd` account or as the owner of the
//! config in a same-user install (root only with `--privileged`), writes the
//! operator session with only a SHA-256 verifier of the secret, appends the
//! `session.bootstrap` audit record the store keeps, and returns the secret
//! once — to the invoking terminal or to a `0600` file the caller names. The
//! secret never enters process arguments, logs, the audit log or a URL.
//!
//! Recovery from a lost operator credential is `--recover --privileged`: the
//! same command, root only, which revokes the previous operator session and
//! every descendant (`session.revoke`, `emergency`) before minting a new
//! one. There is no network path to either.
//!
//! The command also prints the SHA-256 fingerprint of the configured server
//! certificate's DER bytes, so a client can verify the server trust anchor
//! out of band instead of trusting the first process listening.

use forge_flowd_proto_grpc::{SessionInfo, SessionStore};
use forge_flowd_protocol::BearerToken;
use std::path::{Path, PathBuf};

/// Result of bootstrapping an operator on an installation.
#[derive(Debug, Clone)]
pub struct BootstrapResult {
    pub session_info: SessionInfo,
    pub credential_id: String,
    pub bearer_token: BearerToken,
}

/// Initialize an in-memory flowd v2 session store with the initial root
/// operator credential — the library form tests and the gate harness use.
pub fn bootstrap_operator(
    installation: &str,
    operator_session_id: &str,
) -> (SessionStore, BootstrapResult) {
    let session_store = SessionStore::new(installation);
    let (session_info, credential_id, bearer_token) =
        session_store.bootstrap_operator(operator_session_id);

    (
        session_store,
        BootstrapResult {
            session_info,
            credential_id,
            bearer_token,
        },
    )
}

/// The session id the first operator is minted under.
pub const OPERATOR_SESSION_ID: &str = "operator";

/// Who is running the command, as the command needs to know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invoker {
    pub euid: u32,
    /// `uid_of("flowd")`, when the account exists.
    pub flowd_uid: Option<u32>,
    pub flowd_gid: Option<u32>,
}

impl Invoker {
    /// The real process identity.
    pub fn real() -> Self {
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let euid = unsafe { libc::geteuid() };
        Invoker {
            euid,
            flowd_uid: crate::selfcheck::uid_of("flowd").ok(),
            flowd_gid: crate::selfcheck::gid_of("flowd").ok(),
        }
    }

    fn is_root(&self) -> bool {
        self.euid == 0
    }

    fn is_flowd(&self) -> bool {
        self.flowd_uid == Some(self.euid)
    }
}

/// What the command was asked to do.
#[derive(Debug, Clone)]
pub struct BootstrapRequest {
    pub config_path: PathBuf,
    /// Write the credential here (created `0600`) instead of printing it.
    pub out: Option<PathBuf>,
    /// Revoke the existing operator (and every descendant) first. Needs
    /// `privileged`.
    pub recover: bool,
    /// Run the root-only steps: `--recover`, and handing the new store to
    /// the flowd account. Refused by name when the invoker is not root, so
    /// nothing in this command needs root unless the operator asks for it.
    pub privileged: bool,
}

/// Everything the command reports, with the secret kept apart from the
/// lines that may be printed or logged.
#[derive(Debug)]
pub struct BootstrapOutcome {
    pub installation: String,
    pub session_id: String,
    pub credential_id: String,
    /// The secret. Printed once by the caller, or written to `out`; never
    /// part of [`Self::lines`].
    pub bearer_token: BearerToken,
    pub durable_root: PathBuf,
    pub audit_path: PathBuf,
    /// `sha256:<hex>` of the configured `tls_cert`'s DER bytes, when one is
    /// configured and parses.
    pub server_fingerprint: Option<String>,
    /// How many sessions `--recover` revoked (operator plus descendants).
    pub revoked_sessions: u32,
    /// Where the credential went: the file, or the terminal.
    pub written_to: Option<PathBuf>,
}

impl BootstrapOutcome {
    /// The report lines: everything an operator needs, and never the secret.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![
            format!("installation: {}", self.installation),
            format!("operator session: {}", self.session_id),
            format!("credential id: {}", self.credential_id),
            format!("session store: {}", self.durable_root.display()),
            format!("audit log: {}", self.audit_path.display()),
        ];
        if self.revoked_sessions > 0 {
            out.push(format!(
                "recovered: revoked the previous operator and {} session(s) in total",
                self.revoked_sessions
            ));
        }
        match &self.server_fingerprint {
            Some(fp) => out.push(format!(
                "server certificate fingerprint: {fp} — verify this out of band before trusting the endpoint"
            )),
            None => out.push(
                "server certificate fingerprint: none (no tls_cert configured; the TLS endpoint will not start)"
                    .to_string(),
            ),
        }
        match &self.written_to {
            Some(path) => out.push(format!(
                "credential: written once to {} (mode 0600); it is not stored anywhere else",
                path.display()
            )),
            None => out.push(
                "credential: printed once on the next line; it is not stored anywhere else"
                    .to_string(),
            ),
        }
        out
    }
}

/// Run the bootstrap against the installation `request.config_path`
/// describes, as `invoker`.
pub fn run(request: &BootstrapRequest, invoker: Invoker) -> Result<BootstrapOutcome, String> {
    // `flowd-same-user-install`: the default install runs flowd as the
    // invoking user, so the user who owns the config is the account flowd
    // runs as, and bootstraps as itself with no root.
    let owns_config = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&request.config_path).is_ok_and(|m| m.uid() == invoker.euid)
    };
    if request.privileged && !invoker.is_root() {
        return Err(format!(
            "refusing: --privileged needs root, and euid {} is not root; run it as root or drop \
             --privileged",
            invoker.euid
        ));
    }
    if !(request.privileged || invoker.is_flowd() || owns_config) {
        return Err(format!(
            "refusing: bootstrap runs only as the flowd account, as the user who owns {} in a \
             same-user install, or as root with --privileged (euid {}{}); it acts directly on \
             the session store and is never offered over the network",
            request.config_path.display(),
            invoker.euid,
            match invoker.flowd_uid {
                Some(uid) => format!(", flowd is uid {uid}"),
                None => ", no flowd account on this host".to_string(),
            }
        ));
    }
    if request.recover && !request.privileged {
        return Err(
            "refusing: --recover revokes the previous operator and needs --privileged (root)"
                .to_string(),
        );
    }
    let config = crate::config::load_flowd_config(&request.config_path)
        .map_err(|e| format!("cannot read {}: {e}", request.config_path.display()))?;
    let installation = config
        .installation
        .clone()
        .unwrap_or_else(|| "installation-42".to_string());
    let durable_root = match config.durable_root.clone() {
        Some(root) => root,
        None => {
            crate::config::default_layout()
                .ok_or_else(|| format!("refusing: {}", forge_core::config::NO_USER_LAYOUT_REFUSAL))?
                .durable_root
        }
    };
    if durable_root.starts_with(&config.run_root) || config.run_root.starts_with(&durable_root) {
        return Err(format!(
            "refusing: durable_root ({}) must live outside run_root ({})",
            durable_root.display(),
            config.run_root.display()
        ));
    }
    if let Some(out) = &request.out {
        if out.exists() {
            return Err(format!(
                "refusing: {} already exists; the credential is written once to a new file",
                out.display()
            ));
        }
    }

    // The closed-account profile runs flowd as the account that owns the store, which has no fixed name.
    let store_owner = match &config.closed_account {
        Some(_) => {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::symlink_metadata(&durable_root)
                .map_err(|e| format!("refusing: {}: {e}", durable_root.display()))?;
            if !meta.is_dir() || meta.uid() == 0 {
                return Err(format!(
                    "refusing: {} must be a directory of the closed account",
                    durable_root.display()
                ));
            }
            Some((meta.uid(), meta.gid()))
        }
        None => invoker.flowd_uid.zip(invoker.flowd_gid),
    };
    // Every process of a closed account can write in the store, and could put a link there for root to follow. So root
    // steps down to that account while it works in the store, and nothing has to change its owner afterwards.
    let stepped_down = match store_owner {
        Some((uid, gid)) if request.privileged && config.closed_account.is_some() => {
            Some(SteppedDown::to(uid, gid)?)
        }
        _ => None,
    };
    let store = forge_flowd_proto_grpc::DurableStore::create_or_open(
        &durable_root,
        &installation,
        forge_flowd_proto_grpc::DurableConfig::with_control_plane(config.control_plane.clone()),
    )
    .map_err(|e| {
        format!(
            "cannot open the session store at {}: {e}",
            durable_root.display()
        )
    })?;

    let existing = store.operator_sessions();
    let mut revoked_sessions = 0u32;
    if !existing.is_empty() {
        if !request.recover {
            let ids: Vec<&str> = existing.iter().map(|s| s.session_id.as_str()).collect();
            return Err(format!(
                "refusing: an operator credential already exists for installation {installation} \
                 (session {}). Recovery from a lost credential is `flowd bootstrap operator \
                 --recover --privileged` as root, which revokes it and every session it issued.",
                ids.join(", ")
            ));
        }
        for session in &existing {
            let (_, _, count) = store
                .revoke_session_as_authority(&session.session_id, true)
                .map_err(|e| {
                    format!("cannot revoke operator session {}: {e}", session.session_id)
                })?;
            revoked_sessions += count;
        }
    }

    let (info, credential_id, token) = store
        .bootstrap_operator(OPERATOR_SESSION_ID)
        .map_err(|e| format!("cannot bootstrap the operator: {e}"))?;

    // Running privileged leaves root-owned files the daemon (uid flowd) cannot
    // write to; hand the store to flowd before anything reads it. Without
    // `--privileged` the files stay owned by the invoking account, which is
    // the account that runs the store in a same-user install.
    let audit_path = store.audit_path().to_path_buf();
    if stepped_down.is_some() {
        // The store closes its files as the account too.
        drop(store);
    } else if request.privileged {
        if let Some((uid, gid)) = store_owner {
            chown_tree(&durable_root, uid, gid)?;
        }
    }
    drop(stepped_down);

    let written_to = match &request.out {
        Some(path) => {
            write_secret_file(path, token.as_str())?;
            Some(path.clone())
        }
        None => None,
    };

    let server_fingerprint = config
        .tls_cert
        .as_deref()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|pem| certificate_fingerprint(&pem));

    Ok(BootstrapOutcome {
        installation,
        session_id: info.session_id,
        credential_id,
        bearer_token: token,
        durable_root,
        audit_path,
        server_fingerprint,
        revoked_sessions,
        written_to,
    })
}

/// Create `path` with mode `0600` and the secret as its only content. The
/// file must not exist: a credential is returned once, never overwritten in.
fn write_secret_file(path: &Path, secret: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    file.write_all(secret.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Root working as the owner of the store. Dropping it makes the process root again.
struct SteppedDown {
    groups: Vec<libc::gid_t>,
    gid: libc::gid_t,
}

impl SteppedDown {
    fn to(uid: u32, gid: u32) -> Result<Self, String> {
        let failed = |what: &str| {
            let why = std::io::Error::last_os_error();
            Err(format!("refusing: cannot work as uid {uid}: {what}: {why}"))
        };
        // SAFETY: `getgroups` writes at most the count it is given, into a buffer of that size.
        let (groups, own) = unsafe {
            let count = libc::getgroups(0, std::ptr::null_mut());
            let Ok(size) = usize::try_from(count) else {
                return failed("getgroups");
            };
            let mut groups = vec![0; size];
            if libc::getgroups(count, groups.as_mut_ptr()) != count {
                return failed("getgroups");
            }
            (groups, libc::getegid())
        };
        let root = SteppedDown { groups, gid: own };
        // SAFETY: these calls take integers and an empty list. From here on `root` undoes them.
        unsafe {
            if libc::setgroups(0, std::ptr::null()) != 0 {
                return failed("setgroups");
            }
            if libc::setegid(gid) != 0 {
                return failed("setegid");
            }
            if libc::seteuid(uid) != 0 {
                return failed("seteuid");
            }
        }
        Ok(root)
    }
}

impl Drop for SteppedDown {
    fn drop(&mut self) {
        // SAFETY: as in `to`. The list is the one `getgroups` filled.
        let back = unsafe {
            libc::seteuid(0) == 0
                && libc::setegid(self.gid) == 0
                && libc::setgroups(self.groups.len(), self.groups.as_ptr()) == 0
        };
        if !back {
            eprintln!("flowd bootstrap: cannot become root again");
            std::process::abort();
        }
    }
}

/// Give the store to flowd's account. A link is refused and never followed: the store holds none, so somebody put it there.
fn chown_tree(root: &Path, uid: u32, gid: u32) -> Result<(), String> {
    use std::os::unix::fs::lchown;
    lchown(root, Some(uid), Some(gid))
        .map_err(|e| format!("cannot chown {}: {e}", root.display()))?;
    for entry in
        std::fs::read_dir(root).map_err(|e| format!("cannot read {}: {e}", root.display()))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if kind.is_symlink() {
            return Err(format!(
                "refusing: {} is a link, and the session store holds none",
                path.display()
            ));
        }
        if kind.is_dir() {
            chown_tree(&path, uid, gid)?;
        } else {
            lchown(&path, Some(uid), Some(gid))
                .map_err(|e| format!("cannot chown {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// `sha256:<hex>` over the DER of the first certificate in `pem` — what
/// `openssl x509 -fingerprint -sha256` prints, lowercase and unpunctuated.
pub fn certificate_fingerprint(pem: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(pem);
    let start = text.find("-----BEGIN CERTIFICATE-----")?;
    let rest = &text[start + "-----BEGIN CERTIFICATE-----".len()..];
    let end = rest.find("-----END CERTIFICATE-----")?;
    let body: String = rest[..end].chars().filter(|c| !c.is_whitespace()).collect();
    let der = base64_decode(&body)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &der);
    let mut hex = String::with_capacity(64);
    for b in digest.as_ref() {
        hex.push_str(&format!("{b:02x}"));
    }
    Some(format!("sha256:{hex}"))
}

/// Standard base64 (RFC 4648), as PEM uses; `None` on any malformed input.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a') as u32 + 26),
            b'0'..=b'9' => Some((c - b'0') as u32 + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = text.as_bytes();
    let trimmed = bytes.iter().rev().take_while(|b| **b == b'=').count();
    if trimmed > 2 || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        let mut pad = 0;
        for &c in chunk {
            acc <<= 6;
            if c == b'=' {
                pad += 1;
            } else {
                acc |= value(c)?;
            }
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad < 1 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bootstrap_operator() {
        let (store, result) = bootstrap_operator("test-installation-42", "root-operator");
        assert_eq!(result.session_info.session_id, "root-operator");
        assert_eq!(result.session_info.depth, 0);
        assert!(result
            .session_info
            .actions
            .contains(&"admin.enroll".to_string()));
        assert!(!result.credential_id.is_empty());
        assert!(!result.bearer_token.as_str().is_empty());

        // Verify that the bootstrapped token authenticates successfully
        let auth = store
            .authenticate_and_authorize(result.bearer_token.as_str(), "admin.enroll", None)
            .expect("bootstrapped operator must authenticate");
        assert_eq!(auth.session_id, "root-operator");
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("flowd-bootstrap-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A config whose paths all sit under `dir`; no tls unless `cert` is set.
    fn write_config(dir: &Path, cert: Option<&Path>) -> PathBuf {
        let mut text = format!(
            "socket: {d}/run/flowd.sock\ncache_root: {d}/cache\nrun_root: {d}/runs\nlog_root: {d}/log\ndurable_root: {d}/durable\ninstallation: test-install\ncapability_grants: []\n",
            d = dir.display()
        );
        if let Some(cert) = cert {
            text.push_str(&format!(
                "endpoint: https://127.0.0.1:7443\ntls_cert: {}\ntls_key: {}\n",
                cert.display(),
                cert.display()
            ));
        }
        let path = dir.join("config.yaml");
        std::fs::write(&path, text).unwrap();
        path
    }

    /// The store's lifetime lock is released when its last handle drops,
    /// which a background task of a store opened moments ago can delay by
    /// a few milliseconds under load; wait for it rather than race it.
    ///
    /// The other holder is a sibling test's fork: between `fork` and `exec`
    /// the child shares every open file description of this process,
    /// `store.lock` included, so the `flock` outlives our drop until the
    /// child execs. `O_CLOEXEC` cannot close that window (std already opens
    /// the lock with it, and it only acts at `exec`), so every test that
    /// reopens a store it dropped goes through a bounded retry instead, as
    /// `tests/flowd_v2_conformance.rs` `reopen_after_drop` does.
    fn run_waiting_out_lock(
        request: &BootstrapRequest,
        invoker: Invoker,
    ) -> Result<BootstrapOutcome, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match run(request, invoker) {
                Err(why)
                    if why.contains("store locked") && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => return other,
            }
        }
    }

    fn run_once_unlocked(request: &BootstrapRequest, invoker: Invoker) -> BootstrapOutcome {
        run_waiting_out_lock(request, invoker).unwrap_or_else(|why| panic!("{why}"))
    }

    fn as_root() -> Invoker {
        Invoker {
            euid: 0,
            flowd_uid: None,
            flowd_gid: None,
        }
    }

    /// Reopen the durable store a `run` just closed, waiting out the
    /// lifetime lock a sibling's fork may still hold (see
    /// `run_waiting_out_lock`).
    fn open_durable(root: &Path) -> forge_flowd_proto_grpc::DurableStore {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match forge_flowd_proto_grpc::DurableStore::open(
                root,
                "test-install",
                forge_flowd_proto_grpc::DurableConfig::default(),
            ) {
                Ok(store) => return store,
                Err(forge_flowd_proto_grpc::DurableError::StoreLocked { .. })
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(why) => panic!("{why}"),
            }
        }
    }

    fn open_store(root: &Path) -> forge_flowd_proto_grpc::SessionStore {
        forge_flowd_proto_grpc::SessionStore::with_durable(std::sync::Arc::new(open_durable(root)))
    }

    /// `bootstrap-test-store-lock-fork-race`: a lock held elsewhere when
    /// the test reopens the store (as a sibling's fork holds it until exec)
    /// is waited out by both reopen paths, not reported as `StoreLocked`.
    #[test]
    fn reopening_waits_out_a_lifetime_lock_held_by_another_description() {
        let dir = scratch("fork-window");
        let config = write_config(&dir, None);
        let request = BootstrapRequest {
            config_path: config,
            out: None,
            recover: false,
            privileged: true,
        };
        let first = run(&request, as_root()).unwrap();
        let lock_path = first
            .durable_root
            .join(forge_flowd_proto_grpc::durable::STORE_LOCK_FILE);
        let hold = |lock_path: PathBuf| {
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            held.lock().unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                drop(held);
            })
        };

        let holder = hold(lock_path.clone());
        assert!(matches!(
            forge_flowd_proto_grpc::DurableStore::open(
                &first.durable_root,
                "test-install",
                forge_flowd_proto_grpc::DurableConfig::default(),
            ),
            Err(forge_flowd_proto_grpc::DurableError::StoreLocked { .. })
        ));
        drop(open_durable(&first.durable_root));
        holder.join().unwrap();

        let holder = hold(lock_path);
        let err = run_waiting_out_lock(&request, as_root()).unwrap_err();
        assert!(
            err.contains("an operator credential already exists"),
            "{err}"
        );
        holder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC1/AC2: root mints one operator with a 256-bit secret, stores only
    /// its verifier, records the event without the secret, and refuses a
    /// second mint by name.
    #[test]
    fn bootstrap_mints_once_stores_a_verifier_only_and_refuses_a_second_time() {
        let dir = scratch("once");
        let config = write_config(&dir, None);
        let request = BootstrapRequest {
            config_path: config.clone(),
            out: None,
            recover: false,
            privileged: true,
        };
        let outcome = run(&request, as_root()).unwrap();
        let token = outcome.bearer_token.as_str().to_string();
        assert_eq!(token.len(), 64, "32 random bytes, hex: {token}");
        assert_eq!(outcome.session_id, OPERATOR_SESSION_ID);
        assert_eq!(outcome.installation, "test-install");
        for line in outcome.lines() {
            assert!(
                !line.contains(&token),
                "the secret must never be in a report line: {line}"
            );
        }
        // On disk: the session file carries the verifier, not the token;
        // the audit log carries the event, not the token.
        let mut on_disk = String::new();
        for entry in walk(&outcome.durable_root) {
            on_disk.push_str(&std::fs::read_to_string(&entry).unwrap_or_default());
        }
        assert!(!on_disk.contains(&token), "the secret must not be stored");
        assert!(
            on_disk.contains("verifier_sha256"),
            "a verifier must be stored"
        );
        let audit = std::fs::read_to_string(&outcome.audit_path).unwrap();
        assert!(
            audit.contains("\"method\":\"session.bootstrap\""),
            "{audit}"
        );
        assert!(!audit.contains(&token));
        // The token authenticates against a store reopened from disk.
        let session = open_store(&outcome.durable_root);
        session
            .authenticate_and_authorize(&token, "admin.enroll", None)
            .expect("the printed credential is the operator's");
        drop(session);

        let err = run_waiting_out_lock(&request, as_root()).unwrap_err();
        assert!(
            err.contains("an operator credential already exists"),
            "{err}"
        );
        assert!(err.contains("--recover"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(root) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(walk(&p));
                } else {
                    out.push(p);
                }
            }
        }
        out
    }

    /// AC2: only root or the flowd account may run it; AC3: recovery needs
    /// root, revokes the previous operator and its descendants, is audited,
    /// and the old credential stops working.
    /// `flowd-same-user-install`: the user who owns the config bootstraps
    /// as itself, with no root and no flowd account on the host.
    #[test]
    fn the_config_owner_bootstraps_a_same_user_install_without_root() {
        let dir = scratch("same-user");
        let config = write_config(&dir, None);
        let request = BootstrapRequest {
            config_path: config,
            out: None,
            recover: false,
            privileged: false,
        };
        // SAFETY: no arguments, cannot fail.
        let me = unsafe { libc::geteuid() };
        let outcome = run(
            &request,
            Invoker {
                euid: me,
                flowd_uid: None,
                flowd_gid: None,
            },
        )
        .expect("the config's owner may bootstrap");
        assert_eq!(outcome.session_id, OPERATOR_SESSION_ID);
    }

    #[test]
    fn only_root_or_flowd_may_bootstrap_and_recovery_revokes_the_old_tree() {
        let dir = scratch("recover");
        let config = write_config(&dir, None);
        let request = BootstrapRequest {
            config_path: config.clone(),
            out: None,
            recover: false,
            privileged: false,
        };
        let nobody = Invoker {
            euid: 65534,
            flowd_uid: Some(999),
            flowd_gid: Some(999),
        };
        let err = run(&request, nobody).unwrap_err();
        assert!(
            err.contains("bootstrap runs only as the flowd account"),
            "{err}"
        );
        let flowd = Invoker {
            euid: 999,
            flowd_uid: Some(999),
            flowd_gid: Some(999),
        };
        let first = run(&request, flowd).unwrap();
        let old_token = first.bearer_token.as_str().to_string();
        // The operator enrols a controller; recovery must take it down too.
        {
            let store = open_durable(&first.durable_root);
            store
                .enroll_controller(
                    &old_token,
                    "controller-1",
                    vec!["run.submit".into()],
                    None,
                    Default::default(),
                    false,
                    3600,
                    7200,
                )
                .expect("enrol");
        }
        // `--recover` is refused without `--privileged`, and `--privileged`
        // is refused by name for a non-root invoker.
        let unprivileged_recover = BootstrapRequest {
            recover: true,
            ..request.clone()
        };
        let err = run(&unprivileged_recover, flowd).unwrap_err();
        assert!(
            err.contains("--recover") && err.contains("--privileged"),
            "{err}"
        );
        let recover = BootstrapRequest {
            recover: true,
            privileged: true,
            ..request.clone()
        };
        let err = run(&recover, flowd).unwrap_err();
        assert!(
            err.contains("--privileged") && err.contains("root"),
            "{err}"
        );
        let second = run_once_unlocked(&recover, as_root());
        assert_eq!(second.revoked_sessions, 2, "operator plus its controller");
        assert_ne!(second.bearer_token.as_str(), old_token);
        let session = open_store(&second.durable_root);
        assert!(
            session
                .authenticate_and_authorize(&old_token, "admin.enroll", None)
                .is_err(),
            "the lost credential is dead"
        );
        session
            .authenticate_and_authorize(second.bearer_token.as_str(), "admin.enroll", None)
            .unwrap();
        let audit = std::fs::read_to_string(&second.audit_path).unwrap();
        assert!(
            audit.contains("\"method\":\"session.revoke\"")
                && audit.contains("\"outcome\":\"emergency\""),
            "{audit}"
        );
        assert!(!audit.contains(&old_token) && !audit.contains(second.bearer_token.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC1: `--out` writes the credential once to a new `0600` file; AC2: the
    /// configured server certificate's fingerprint is printed.
    #[test]
    fn out_file_is_created_0600_once_and_the_certificate_fingerprint_is_reported() {
        let dir = scratch("out");
        let cert_path = dir.join("server.crt");
        let gen = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-keyout",
            ])
            .arg(dir.join("server.key"))
            .arg("-out")
            .arg(&cert_path)
            .output()
            .unwrap();
        assert!(
            gen.status.success(),
            "{}",
            String::from_utf8_lossy(&gen.stderr)
        );
        let config = write_config(&dir, Some(&cert_path));
        let out = dir.join("operator.token");
        let request = BootstrapRequest {
            config_path: config,
            out: Some(out.clone()),
            recover: false,
            privileged: true,
        };
        let outcome = run(&request, as_root()).unwrap();
        let on_disk = std::fs::read_to_string(&out).unwrap();
        assert_eq!(on_disk.trim(), outcome.bearer_token.as_str());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let expected = std::process::Command::new("openssl")
            .args(["x509", "-noout", "-fingerprint", "-sha256", "-in"])
            .arg(&cert_path)
            .output()
            .unwrap();
        let expected = String::from_utf8_lossy(&expected.stdout)
            .trim()
            .split('=')
            .nth(1)
            .unwrap()
            .replace(':', "")
            .to_lowercase();
        assert_eq!(
            outcome.server_fingerprint.as_deref(),
            Some(format!("sha256:{expected}").as_str())
        );
        assert!(outcome.lines().iter().any(|l| l.contains(&expected)));
        // A second write never overwrites a credential file.
        let dir2 = scratch("out-again");
        let config2 = write_config(&dir2, None);
        let err = run(
            &BootstrapRequest {
                config_path: config2,
                out: Some(out.clone()),
                recover: false,
                privileged: true,
            },
            as_root(),
        )
        .unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn base64_and_pem_parsing_are_exact() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGk=").unwrap(), b"hi");
        assert_eq!(base64_decode("").unwrap(), b"");
        assert!(base64_decode("aGk").is_none());
        assert!(base64_decode("a*k=").is_none());
        assert!(certificate_fingerprint(b"not a certificate").is_none());
    }
}
