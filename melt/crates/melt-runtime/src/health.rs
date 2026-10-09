//! The health contract: one probe per service, run by the launcher inside the container's network namespace.
//! The probe kinds and health states mirror fastenv's `deployment::HealthProbe` and `HealthStatus`
//! (`crates/fastenv/src/deployment.rs`), read, not linked. See `docs/design/runtime.md`.

use std::time::Duration;

use crate::launch::Container;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// `GET http://127.0.0.1:<port><path>` inside the container. A 2xx status is healthy.
    Http { port: u16, path: String },
    /// A TCP connect to `127.0.0.1:<port>` inside the container.
    Tcp { port: u16 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthCheck {
    pub probe: Probe,
    /// The limit on one probe attempt.
    pub timeout: Duration,
    /// The pause between attempts while a new container starts.
    pub interval: Duration,
    /// How long a new container has to become healthy before it is stopped and refused.
    pub deadline: Duration,
}

impl HealthCheck {
    /// An HTTP probe with a 2 second timeout, a 100 ms interval, and a 30 second deadline.
    pub fn http(port: u16, path: &str) -> HealthCheck {
        HealthCheck {
            probe: Probe::Http {
                port,
                path: path.to_string(),
            },
            timeout: Duration::from_secs(2),
            interval: Duration::from_millis(100),
            deadline: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// The probe passed.
    Healthy,
    /// A new container whose probe has not passed yet.
    Starting,
    /// The probe failed.
    Unhealthy,
    /// PID 1 has exited, or no container runs.
    Stopped,
}

/// One probe attempt. `Err` carries the reason it failed.
pub(crate) fn probe_once(c: &Container, check: &HealthCheck) -> Result<(), String> {
    match &check.probe {
        Probe::Http { port, path } => match c.http_get(*port, path, check.timeout) {
            Ok((status, _)) if (200..300).contains(&status) => Ok(()),
            Ok((status, _)) => Err(format!("GET {path} answered {status}")),
            Err(e) => Err(e.to_string()),
        },
        Probe::Tcp { port } => c
            .tcp_connect(*port, check.timeout)
            .map_err(|e| e.to_string()),
    }
}
