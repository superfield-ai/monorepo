//! The client flowd links: one connection per request. The token is
//! re-read from its file on every `renew`, because the watchdog writes a
//! fresh one each time it starts.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::protocol::{Request, Response};
use crate::registry::StatusReport;

#[derive(Debug, Clone)]
pub struct WatchdogClient {
    socket: PathBuf,
    token: PathBuf,
    timeout: Duration,
}

impl WatchdogClient {
    pub fn new(socket: &Path, token: &Path) -> Self {
        WatchdogClient {
            socket: socket.to_path_buf(),
            token: token.to_path_buf(),
            timeout: Duration::from_secs(5),
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Send one request and read its response.
    pub fn call(&self, request: &Request) -> Result<Response, String> {
        let mut stream = UnixStream::connect(&self.socket)
            .map_err(|e| format!("watchdog at {} unreachable: {e}", self.socket.display()))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));
        let bytes = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        stream
            .write_all(&bytes)
            .and_then(|_| stream.shutdown(std::net::Shutdown::Write))
            .map_err(|e| format!("cannot send to watchdog: {e}"))?;
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| format!("no answer from watchdog: {e}"))?;
        serde_json::from_slice(&raw).map_err(|e| format!("malformed watchdog answer: {e}"))
    }

    fn read_token(&self) -> Result<String, String> {
        std::fs::read_to_string(&self.token)
            .map(|t| t.trim().to_string())
            .map_err(|e| format!("cannot read watchdog token {}: {e}", self.token.display()))
    }

    /// `Ok(lease_until)` only on `Armed`.
    pub fn arm(
        &self,
        attempt_id: &str,
        runtime_name: &str,
        runtime_identity: Option<&str>,
        max_deadline: u64,
    ) -> Result<u64, String> {
        match self.call(&Request::Arm {
            attempt_id: attempt_id.to_string(),
            runtime_name: runtime_name.to_string(),
            runtime_identity: runtime_identity.map(str::to_string),
            max_deadline,
        })? {
            Response::Armed { lease_until } => Ok(lease_until),
            Response::Refused { reason } => Err(format!("watchdog refused to arm: {reason}")),
            Response::Error { message } => Err(format!("watchdog error: {message}")),
            other => Err(format!("unexpected watchdog answer to arm: {other:?}")),
        }
    }

    /// `Ok(lease_until)` only on `Renewed`.
    pub fn renew(
        &self,
        attempt_id: &str,
        lease_until: u64,
        runtime_identity: Option<&str>,
    ) -> Result<u64, String> {
        let token = self.read_token()?;
        match self.call(&Request::Renew {
            attempt_id: attempt_id.to_string(),
            lease_until,
            token,
            runtime_identity: runtime_identity.map(str::to_string),
        })? {
            Response::Renewed { lease_until } => Ok(lease_until),
            Response::Refused { reason } => Err(format!("watchdog refused renewal: {reason}")),
            Response::Error { message } => Err(format!("watchdog error: {message}")),
            other => Err(format!("unexpected watchdog answer to renew: {other:?}")),
        }
    }

    /// `Ok(termination_confirmed)`.
    pub fn disarm(&self, attempt_id: &str, termination_confirmed: bool) -> Result<bool, String> {
        match self.call(&Request::Disarm {
            attempt_id: attempt_id.to_string(),
            termination_confirmed,
        })? {
            Response::Disarmed {
                termination_confirmed,
            } => Ok(termination_confirmed),
            Response::Error { message } => Err(format!("watchdog error: {message}")),
            other => Err(format!("unexpected watchdog answer to disarm: {other:?}")),
        }
    }

    pub fn status(&self) -> Result<StatusReport, String> {
        match self.call(&Request::Status)? {
            Response::Status(report) => Ok(report),
            Response::Error { message } => Err(format!("watchdog error: {message}")),
            other => Err(format!("unexpected watchdog answer to status: {other:?}")),
        }
    }
}
