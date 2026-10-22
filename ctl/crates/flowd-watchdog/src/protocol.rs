//! The socket protocol: one serde_json request per connection, one
//! serde_json response, then the connection closes (the same shape as
//! flowd's own legacy unix socket). Documented for operators in
//! `docs/technical/daemon.md` §4.2.

use serde::{Deserialize, Serialize};

use crate::registry::StatusReport;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Register an attempt before any runtime for it exists. `max_deadline`
    /// is absolute (epoch seconds) and immutable: no later request can
    /// move it. `runtime_identity` is the container id once known; it may
    /// be absent at arm time and filled in by a later `Renew`.
    Arm {
        attempt_id: String,
        runtime_name: String,
        #[serde(default)]
        runtime_identity: Option<String>,
        max_deadline: u64,
    },
    /// Move the lease to `lease_until` (≤ `max_deadline`, earlier or
    /// later than the current lease). Requires the authorization token.
    Renew {
        attempt_id: String,
        lease_until: u64,
        token: String,
        #[serde(default)]
        runtime_identity: Option<String>,
    },
    /// The attempt is over. With `termination_confirmed: false` the
    /// watchdog confirms absence itself, and enforces if it cannot.
    Disarm {
        attempt_id: String,
        termination_confirmed: bool,
    },
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Armed { lease_until: u64 },
    Renewed { lease_until: u64 },
    Refused { reason: String },
    Disarmed { termination_confirmed: bool },
    Status(StatusReport),
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_as_tagged_json() {
        let arm = Request::Arm {
            attempt_id: "a".into(),
            runtime_name: "flowd-x-a".into(),
            runtime_identity: None,
            max_deadline: 10,
        };
        let text = serde_json::to_string(&arm).unwrap();
        assert!(text.contains(r#""op":"arm""#));
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), arm);
        let resp = Response::Refused {
            reason: "beyond horizon".into(),
        };
        let text = serde_json::to_string(&resp).unwrap();
        assert!(text.contains(r#""result":"refused""#));
        assert_eq!(serde_json::from_str::<Response>(&text).unwrap(), resp);
    }
}
