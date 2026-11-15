//! The operator seal service (ADR 0022): `ccsd-seal-service --dir DIR --socket
//! PATH [--allow-uid UID]`.
//!
//! It holds the KEK in `DIR` (mode 0700, created on the first start) and wraps
//! and unwraps data keys for ccsd over a Unix socket, only for an instance
//! identity registered to one store and one incarnation. Only a peer with the
//! allowed kernel UID (default: this process's UID) is answered. Local profile
//! `operator-seal-local`: not hardened, key bytes return to core's memory.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use ccsd_core::operator_seal::SealService;

fn run() -> Result<(), String> {
    let mut dir = None;
    let mut socket = None;
    // SAFETY: getuid cannot fail.
    let mut uid = unsafe { libc::getuid() };
    #[cfg(feature = "test-defeat-seal-service-binding")]
    let mut defeat = false;
    #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
    let mut defeat_wait = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || {
            args.next()
                .filter(|v| !v.is_empty())
                .ok_or(format!("{a} needs a value"))
        };
        match a.as_str() {
            "--dir" => dir = Some(PathBuf::from(value()?)),
            "--socket" => socket = Some(PathBuf::from(value()?)),
            "--allow-uid" => uid = value()?.parse().map_err(|_| "--allow-uid needs a UID")?,
            #[cfg(feature = "test-defeat-seal-service-binding")]
            "--test-defeat-binding-check" => defeat = true,
            #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
            "--test-defeat-rotation-wait" => defeat_wait = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let (Some(dir), Some(socket)) = (dir, socket) else {
        return Err("usage: ccsd-seal-service --dir DIR --socket PATH [--allow-uid UID]".into());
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
    let listener = {
        let _ = std::fs::remove_file(&socket);
        std::os::unix::net::UnixListener::bind(&socket).map_err(|e| format!("bind: {e}"))?
    };
    std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    eprintln!("ccsd-seal-service: listening on {}", socket.display());
    ccsd_core::operator_seal::serve(
        listener,
        Arc::new(svc),
        uid,
        Arc::new(AtomicBool::new(false)),
    );
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("ccsd-seal-service: {e}");
        std::process::exit(2);
    }
}
