//! The unix socket front of [`Core`]: one JSON request per connection
//! (client writes, half-closes; server answers, closes), a ticker thread
//! that detects expiry every `tick`, and one enforcement thread per
//! expired attempt so a slow termination never delays another detection.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::core::Core;
use crate::protocol::{Request, Response};

/// Largest request accepted (a request is a few hundred bytes).
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

/// Answer one connection.
pub fn handle_connection(core: &Core, mut stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let response = match (&mut stream).take(MAX_REQUEST_BYTES).read_to_end(&mut raw) {
        Err(e) => Response::Error {
            message: format!("cannot read request: {e}"),
        },
        Ok(_) => match serde_json::from_slice::<Request>(&raw) {
            Ok(request) => core.handle(request),
            Err(e) => Response::Error {
                message: format!("malformed request: {e}"),
            },
        },
    };
    if let Ok(bytes) = serde_json::to_vec(&response) {
        let _ = stream.write_all(&bytes);
        let _ = stream.flush();
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Write the authorization token flowd reads: a fresh random value per
/// start, `0600`, in the watchdog's own directory. Containers never see
/// the host's `/run/flowd`.
pub fn write_token(path: &Path) -> Result<String, String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    crate::registry::write_atomic(path, token.as_bytes())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot chmod {}: {e}", path.display()))?;
    Ok(token)
}

/// Start the ticker thread: detect every `tick`, enforce each expired
/// attempt on its own thread.
pub fn start_ticker(core: Arc<Core>, tick: Duration) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || loop {
        for id in core.tick() {
            let core = Arc::clone(&core);
            std::thread::spawn(move || {
                let _ = core.enforce(&id);
            });
        }
        std::thread::sleep(tick);
    })
}

/// Bind `socket` (replacing a stale file), mode `0660`, and serve
/// forever. Returns only on a bind error.
pub fn serve(core: Arc<Core>, socket: &Path, tick: Duration) -> Result<(), String> {
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let _ = std::fs::remove_file(socket);
    let listener =
        UnixListener::bind(socket).map_err(|e| format!("cannot bind {}: {e}", socket.display()))?;
    let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o660));
    let _ticker = start_ticker(Arc::clone(&core), tick);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let core = Arc::clone(&core);
                std::thread::spawn(move || handle_connection(&core, stream));
            }
            Err(e) => eprintln!("flowd-watchdog: accept failed: {e}"),
        }
    }
    Ok(())
}

/// Serve on a background thread (tests and flowd's in-process fallback).
pub fn spawn(core: Arc<Core>, socket: &Path, tick: Duration) -> std::thread::JoinHandle<()> {
    let socket = socket.to_path_buf();
    std::thread::spawn(move || {
        if let Err(e) = serve(core, &socket, tick) {
            eprintln!("flowd-watchdog: {e}");
        }
    })
}
