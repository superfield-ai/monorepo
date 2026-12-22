//! The audit shipper process (ADR 0024), started and supervised by `ccsd`:
//! `ccsd-audit-shipper --core-socket PATH --sink PATH [--sink-uid N] [--verifier PATH] [--poll-ms N]`.
//! The process at the sink socket must run as `--sink-uid` (default: this
//! process's own UID), checked by the kernel before a byte is sent.
//! It holds no key. It talks to core and the sink and the verifier over their
//! Unix sockets only, and keeps no state: a restart resumes from the sequence
//! core has acknowledged.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::shipper::Shipper;
use crate::sink::RemoteSink;
use crate::verifier_server::RemoteVerifier;

/// `ccsd-audit-shipper`, under the contract of [`crate::programs`]. It returns
/// only to refuse its arguments.
pub fn ccsd_audit_shipper(args: Vec<OsString>) -> ExitCode {
    let mut m = std::collections::HashMap::new();
    let mut a = super::utf8(args);
    while let Some(f) = a.next() {
        let v = if f == "--test-lie" {
            String::new()
        } else {
            a.next().unwrap_or_default()
        };
        m.insert(f, v);
    }
    let (Some(core), Some(sink)) = (m.get("--core-socket"), m.get("--sink")) else {
        eprintln!(
            "usage: ccsd-audit-shipper --core-socket PATH --sink PATH [--sink-uid N] [--verifier PATH] [--poll-ms N]"
        );
        return ExitCode::from(2);
    };
    let poll = Duration::from_millis(
        m.get("--poll-ms")
            .and_then(|v| v.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(200),
    );
    let mut remote = RemoteSink::new(&PathBuf::from(sink));
    if let Some(uid) = m.get("--sink-uid") {
        let Ok(uid) = uid.parse() else {
            eprintln!("--sink-uid needs a UID");
            return ExitCode::from(2);
        };
        remote = remote.with_sink_uid(uid);
    }
    #[allow(unused_mut)]
    let mut shipper = Shipper::new(
        PathBuf::from(core),
        Box::new(remote),
        m.get("--verifier")
            .map(|v| RemoteVerifier::new(&PathBuf::from(v))),
    );
    #[cfg(feature = "test-lying-shipper")]
    {
        shipper.lie = m.contains_key("--test-lie");
    }
    let mut last_err = None;
    loop {
        match shipper.run_once() {
            Ok(p) => {
                last_err = None;
                if p.shipped > 0 {
                    continue;
                }
            }
            Err(e) => {
                // One line per distinct failure, not one per poll.
                if last_err.as_ref() != Some(&e) {
                    eprintln!("ccsd-audit-shipper: {e:?}");
                    last_err = Some(e);
                }
            }
        }
        std::thread::sleep(poll);
    }
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    #[test]
    fn no_arguments_return_status_2() {
        let status = super::ccsd_audit_shipper(Vec::new());
        assert_eq!(format!("{status:?}"), format!("{:?}", ExitCode::from(2)));
    }
}
