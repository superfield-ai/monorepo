//! The operator seal service (ADR 0022): `ccsd-seal-service --dir DIR --socket
//! PATH [--allow-uid UID] [--socket-gid GID]`.
//!
//! It holds the KEK in `DIR` (mode 0700, created on the first start) and wraps
//! and unwraps data keys for ccsd over a Unix socket, only for an instance
//! identity registered to one store and one incarnation. Only a peer with the
//! allowed kernel UID (default: this process's UID) is answered. Local profile
//! `operator-seal-local`: not hardened, key bytes return to core's memory.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::operator_seal::SealService;

fn run(args: Vec<std::ffi::OsString>) -> Result<(), String> {
    let mut dir = None;
    let mut socket = None;
    let mut gid: Option<u32> = None;
    // SAFETY: getuid cannot fail.
    let mut uid = unsafe { libc::getuid() };
    #[cfg(feature = "test-defeat-seal-service-binding")]
    let mut defeat = false;
    #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
    let mut defeat_wait = false;
    let mut args = super::utf8_args(args);
    while let Some(a) = args.next() {
        let mut value = || {
            args.next()
                .filter(|v| !v.is_empty())
                .ok_or(format!("{a} needs a value"))
        };
        match a.as_str() {
            "--dir" => dir = Some(PathBuf::from(value()?)),
            "--socket" => socket = Some(PathBuf::from(value()?)),
            "--socket-gid" => gid = Some(value()?.parse().map_err(|_| "--socket-gid needs a GID")?),
            "--allow-uid" => uid = value()?.parse().map_err(|_| "--allow-uid needs a UID")?,
            #[cfg(feature = "test-defeat-seal-service-binding")]
            "--test-defeat-binding-check" => defeat = true,
            #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
            "--test-defeat-rotation-wait" => defeat_wait = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let (Some(dir), Some(socket)) = (dir, socket) else {
        return Err(
            "usage: ccsd-seal-service --dir DIR --socket PATH [--allow-uid UID] [--socket-gid GID]"
                .into(),
        );
    };
    #[cfg_attr(
        not(any(
            feature = "test-defeat-seal-service-binding",
            feature = "test-defeat-seal-service-rotation-wait"
        )),
        allow(unused_mut)
    )]
    let mut svc =
        SealService::open_or_create(&dir).map_err(|e| format!("cannot open {dir:?}: {e:?}"))?;
    #[cfg(feature = "test-defeat-seal-service-binding")]
    {
        svc.defeat_binding_check = defeat;
    }
    #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
    {
        svc.defeat_rotation_wait = defeat_wait;
    }
    // 0600 by default. With --socket-gid the group may connect (mode 0660) so a
    // core under another UID in that group can reach the service (ADR 0038).
    // The group and mode are set inside the private bind directory, before
    // the socket reaches its path, so a planted symlink is never followed
    // (finding I6). A group it cannot set leaves no socket behind.
    let listener = ccsd_peercred::bind_private_group(&socket, gid).map_err(|e| {
        let group = gid.map_or_else(String::new, |g| format!(" for --socket-gid {g}"));
        format!("cannot bind {socket:?}{group}: {e}")
    })?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    // The public key is not a secret. Core pins it as --seal-service-key.
    let key: String = svc
        .public_key()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    eprintln!("ccsd-seal-service: public key {key}");
    eprintln!("ccsd-seal-service: listening on {}", socket.display());
    crate::operator_seal::serve(
        listener,
        Arc::new(svc),
        uid,
        Arc::new(AtomicBool::new(false)),
    );
    Ok(())
}

/// The `ccsd-seal-service` program. See [the contract](crate::programs).
pub fn ccsd_seal_service(args: Vec<std::ffi::OsString>) -> ExitCode {
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ccsd-seal-service: {e}");
            ExitCode::from(2)
        }
    }
}
