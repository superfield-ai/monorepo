//! The https push-credential probe for `merge-feature` (`consumer-first-gate-gaps`).

use std::path::Path;

/// Whether the arbiter remote is reached over http(s), the one remote shape
/// besides ssh that needs a credential. A local path or `file://` remote never
/// does and is never probed.
pub(crate) fn is_http_remote(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Whether git's stderr for a failed push probe is an authentication failure
/// (as opposed to a network error or a rejected ref, which must not refuse a
/// remote that works today).
pub(crate) fn is_auth_failure(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    [
        "authentication failed",
        "could not read username",
        "could not read password",
        "unable to get password",
        "unable to get username",
        "unauthorized",
        "forbidden",
        "terminal prompts disabled",
        "invalid username or password",
        "http 401",
        "http 403",
        "error: 401",
        "error: 403",
        "returned error: 401",
        "returned error: 403",
        "access denied",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Run a non-interactive `git push --dry-run` against `url` from the caller's
/// repository. `Err(cause)` only for an authentication failure; anything else
/// (offline, timeout, a rejected ref, git missing) is `Ok`, because the real
/// push reports those with its own, accurate message.
pub(crate) fn probe_http_push(caller_repo: &Path, url: &str) -> Result<(), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = match Command::new("git")
        .args([
            "-c",
            "safe.directory=*",
            "-c",
            "credential.interactive=never",
        ])
        .arg("-C")
        .arg(caller_repo)
        .args([
            "push",
            "--dry-run",
            url,
            "HEAD:refs/heads/forgectl-credential-probe",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        .env("SSH_ASKPASS", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut stderr = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut stderr);
    }
    if is_auth_failure(&stderr) {
        let cause = stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && is_auth_failure(l))
            .unwrap_or("authentication failed");
        Err(cause.to_string())
    } else {
        Ok(())
    }
}
