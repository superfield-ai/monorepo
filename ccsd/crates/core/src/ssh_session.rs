//! A session CCSD itself owns (ADR 0017, section 3).
//!
//! CCSD starts the `ssh` client, so it can kill and reap that one process.
//! That is a local close. It is never a claim about the server: OpenSSH keeps
//! an established connection past certificate expiry and revocation, and no
//! server-side control is built here.

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};

use crate::ssh_issue::{split_secret, SshIssued};

/// The client process CCSD started, and the files it needs.
pub struct SshSession {
    child: Child,
    stdout: Option<BufReader<ChildStdout>>,
    dir: PathBuf,
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)
}

impl SshSession {
    /// Starts `ssh` as the issued target with hardened fixed options and runs
    /// `command` there. `dir` is a fresh path under a directory the caller
    /// owns. It is created 0700 and removed on close.
    pub fn open(issued: &SshIssued, dir: &Path, command: &str) -> std::io::Result<Self> {
        let (key, cert) = split_secret(&issued.grant.secret)
            .ok_or_else(|| std::io::Error::other("malformed secret"))?;
        fs::DirBuilder::new().mode(0o700).create(dir)?;
        let session = Self::start(issued, dir, key, cert, command);
        if session.is_err() {
            let _ = fs::remove_dir_all(dir);
        }
        session
    }

    fn start(
        issued: &SshIssued,
        dir: &Path,
        key: &[u8],
        cert: &[u8],
        command: &str,
    ) -> std::io::Result<Self> {
        let key_path = dir.join("id");
        let cert_path = dir.join("id-cert.pub");
        let hosts_path = dir.join("known_hosts");
        write_private(&key_path, key)?;
        write_private(&cert_path, cert)?;
        write_private(&hosts_path, issued.known_hosts.as_bytes())?;
        let t = &issued.target;
        let opt = |k: &str, v: &str| ["-o".to_string(), format!("{k}={v}")];
        let mut cmd = Command::new("ssh");
        cmd.args(["-F", "/dev/null", "-T", "-n"])
            .args(opt("BatchMode", "yes"))
            .args(opt("IdentitiesOnly", "yes"))
            .args(opt("IdentityFile", &key_path.to_string_lossy()))
            .args(opt("CertificateFile", &cert_path.to_string_lossy()))
            .args(opt("UserKnownHostsFile", &hosts_path.to_string_lossy()))
            .args(opt("GlobalKnownHostsFile", "/dev/null"))
            .args(opt("StrictHostKeyChecking", "yes"))
            .args(opt("ForwardAgent", "no"))
            .args(opt("ForwardX11", "no"))
            .args(opt("ClearAllForwardings", "yes"))
            .args(opt("PreferredAuthentications", "publickey"))
            .args(opt("PasswordAuthentication", "no"))
            .args(opt("KbdInteractiveAuthentication", "no"))
            .args(opt("ConnectTimeout", "10"))
            .env_remove("SSH_AUTH_SOCK")
            .args([
                "-p",
                &t.port.to_string(),
                "-l",
                &t.account,
                &t.host,
                command,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().map(BufReader::new);
        Ok(Self {
            child,
            stdout,
            dir: dir.to_path_buf(),
        })
    }

    /// Reads one line the remote command printed. None when the client ended
    /// without one, such as a refused authentication.
    pub fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = self.stdout.as_mut()?.read_line(&mut line).ok()?;
        (n > 0).then(|| line.trim_end().to_string())
    }

    /// Waits for the local client to end and returns its exit code.
    pub fn wait(&mut self) -> Option<i32> {
        self.child.wait().ok().and_then(|s| s.code())
    }

    /// Whether the local client process is still running.
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Kills and reaps the local client. True only when it is gone. Says
    /// nothing about the server's side of the connection.
    pub fn close(mut self) -> bool {
        let _ = self.child.kill();
        let gone = self.child.wait().is_ok();
        let _ = fs::remove_dir_all(&self.dir);
        gone
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}
