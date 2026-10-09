//! The hello-service the launcher tests put in an image. It is compiled by the tests with `rustc` into one static
//! binary (`-C target-feature=+crt-static`), so the image needs no libc. Standard library only.
//!
//! Routes:
//! - `/healthz`: 200, or 503 when `HELLO_HEALTHY=0`.
//! - `/info`: `key=value` lines describing what the service sees from inside its container.
//! - `/exists/<path>`: `yes` or `no`.
//!
//! On `SIGTERM` it prints a line and exits 0, which is how the tests tell a clean stop from a kill.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: i32) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn getpid() -> i32;
    fn getuid() -> u32;
}

fn main() {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        signal(15, on_term);
    }
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    let listener = TcpListener::bind(("0.0.0.0", port)).expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    println!("hello-service listening on {port}");
    loop {
        if STOP.load(Ordering::SeqCst) {
            println!("hello-service stopping on SIGTERM");
            std::process::exit(0);
        }
        match listener.accept() {
            Ok((s, _)) => handle(s),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => eprintln!("accept: {e}"),
        }
    }
}

fn handle(mut s: TcpStream) {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut req = Vec::new();
    let mut buf = [0u8; 1024];
    while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 16384 {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => req.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&req);
    let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
    let (status, body) = route(&path);
    let reason = if status == 200 { "OK" } else { "Error" };
    let _ = write!(
        s,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn route(path: &str) -> (u16, String) {
    if path == "/healthz" {
        if std::env::var("HELLO_HEALTHY").as_deref() == Ok("0") {
            return (503, "configured unhealthy\n".into());
        }
        return (200, "ok\n".into());
    }
    if let Some(p) = path.strip_prefix("/exists") {
        let there = std::fs::symlink_metadata(p).is_ok();
        return (200, if there { "yes" } else { "no" }.into());
    }
    if path == "/info" {
        return (200, info());
    }
    (404, "not found\n".into())
}

fn read(p: &str) -> String {
    std::fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|e| format!("error: {e}"))
}

fn write_result(p: &str) -> String {
    match std::fs::write(p, b"x") {
        Ok(()) => "ok".into(),
        Err(e) => format!("error {}", e.raw_os_error().unwrap_or(0)),
    }
}

fn status_field(name: &str) -> String {
    read("/proc/self/status")
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name}:")).map(|v| v.trim().to_string()))
        .unwrap_or_default()
}

fn info() -> String {
    // SAFETY: getpid and getuid take no arguments.
    let (pid, uid) = unsafe { (getpid(), getuid()) };
    let lines = [
        ("version", std::env::var("HELLO_VERSION").unwrap_or_default()),
        ("pid", pid.to_string()),
        ("uid", uid.to_string()),
        ("hostname", read("/proc/sys/kernel/hostname")),
        ("root_write", write_result("/melt-write-test")),
        ("tmp_write", write_result("/tmp/melt-write-test")),
        ("memory_max", read("/sys/fs/cgroup/memory.max")),
        ("pids_max", read("/sys/fs/cgroup/pids.max")),
        ("cpu_max", read("/sys/fs/cgroup/cpu.max")),
        ("cgroup", read("/proc/self/cgroup")),
        ("cap_eff", status_field("CapEff")),
        ("cap_bnd", status_field("CapBnd")),
        ("no_new_privs", status_field("NoNewPrivs")),
    ];
    lines
        .iter()
        .map(|(k, v)| format!("{k}={v}\n"))
        .collect()
}
