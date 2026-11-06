//! The health contract. The probe kinds, the timing, the states and the dispatch of one attempt moved into fastenv
//! (`fastenv::launcher::health`, feature `fastenv-launcher-from-melt`). This launcher keeps how a probe reaches a
//! container: [`Container`] implements `ProbeTarget` with its own network-namespace thread, unchanged. Health policy
//! (the deadline, refusing an unhealthy container, rollback) stays in `service.rs`. See `docs/design/runtime.md`.

use std::time::Duration;

use fastenv::launcher::health::ProbeTarget;
pub use fastenv::launcher::health::{Health, HealthCheck, Probe};

use crate::error::Error;
use crate::launch::Container;

impl ProbeTarget for Container {
    type Error = Error;

    fn http_get(&self, port: u16, path: &str, timeout: Duration) -> Result<(u16, String), Error> {
        Container::http_get(self, port, path, timeout)
    }

    fn tcp_connect(&self, port: u16, timeout: Duration) -> Result<(), Error> {
        Container::tcp_connect(self, port, timeout)
    }

    fn postgres_ready(
        &self,
        port: u16,
        user: &str,
        database: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<(), Error> {
        Container::postgres_ready(self, port, user, database, password, timeout)
    }

    fn postgres_broker_ready(
        &self,
        endpoint: &std::path::Path,
        socket: u16,
        user: &str,
        database: &str,
        timeout: Duration,
    ) -> Result<(), Error> {
        Container::postgres_broker_ready(self, endpoint, socket, user, database, timeout)
    }
}

/// One probe attempt against a container of this launcher. `Err` carries the reason it failed.
pub(crate) fn probe_once(c: &Container, check: &HealthCheck) -> Result<(), String> {
    fastenv::launcher::health::probe_once(c, check)
}
