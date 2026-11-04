//! The hello-service the launcher tests put in an image. It is compiled by the tests with `rustc` into one static
//! binary (`-C target-feature=+crt-static`), so the image needs no libc. Standard library only.
//!
//! Routes:
//! - `/healthz`: 200, or 503 when `HELLO_HEALTHY=0`.
//! - `/info`: `key=value` lines describing what the service sees from inside its container.
//! - `/exists/<path>`: `yes` or `no`.
//! - `/read/<path>`: the file's text, or `error: ...`.
//! - `/write/<path>`: writes one byte, and answers `ok` or `error <errno>`.
//! - `/bind/<port>`: binds `127.0.0.1:<port>` (0 asks for any), and answers `ok <port>` or `error <errno>`.
//! - `/connect/<port>`: connects to `127.0.0.1:<port>`, and answers `ok` or `error <errno>`.
//! - `/spawn/<name>`: starts `<name>` (found through `PATH`) with `HELLO_REPORT=1`, and answers `exit=<code>` and
//!   its output, or `error <errno>` when it cannot start.
//! - `/spawn-self`: the same for this program's own path (`current_exe()`), the way a service starts its worker.
//! - `/spawn-abs/<path>`: the same for the absolute path `/<path>`, as Git starts its helpers from its exec path.
//! - `/system/<path>` and `/popen/<path>`: run `HELLO_REPORT=1 /<path>` through the C library's `system()` or
//!   `popen()`, which start `/bin/sh`. They answer `status=<n>` and the program's output, or `error <errno>`.
//! - `/stat-time/<n>/<path>`: `stat` the path `n` times and answer the mean nanoseconds per call.
//! - `/hook/<path>` and `/hook-rel/<path>`: write `$TMPDIR/hook`, a `#!/bin/sh` script that runs
//!   `HELLO_REPORT=1 /<path>`, as Platform writes its Git hook at run time, then start it by its absolute path, or as
//!   `./hook` from `$TMPDIR`. They answer as `/spawn` does.
//! - `/supervisor`: attacks this process's tracer, the path supervisor: `PTRACE_ATTACH`, `PTRACE_SEIZE`, and a
//!   `process_vm_writev` of its own bytes back into it. Answers `supervisor=<pid>`, then `attach=`, `seize=`, and
//!   `vm_writev=`, each `ok` or `error <errno>`.
//! - `/fifo-exec`: makes `$TMPDIR/fifo`, a FIFO with every execute bit, and starts it. Answers as `/spawn` does.
//! - `/openat2/<resolve>/<path>`: writes `$TMPDIR/jail/<path>` (`in-jail`), and opens the absolute path `/<path>`
//!   with `openat2` from a descriptor of `$TMPDIR/jail`, with `resolve` `none`, `in-root` (`RESOLVE_IN_ROOT`), or
//!   `beneath` (`RESOLVE_BENEATH`). Answers the file's text, or `error <errno>`.
//!
//! `HELLO_REPORT=1` makes it print what it was started as and exit: `argv0=`, `exe=` (`current_exe()`), the files
//! of the C library and the dynamic loader mapped into it (`libc=`, `loader=`, or `none` when static), and the
//! program and C library of the process that started it (`parent_exe=`, `parent_libc=`).
//!
//! Two variables make it a one-shot job. `HELLO_WRITE=<path>` writes one byte to the path first, and `HELLO_EXIT=<n>`
//! then exits with that code instead of serving. `HELLO_PROBE=<port>` makes `HELLO_WRITE` hold the answer of
//! `GET http://127.0.0.1:<port>/healthz` (its status line, or `refused`) instead of one byte.
//!
//! `HELLO_LOOP=<host>:<port>` makes it ask `GET http://<host>:<port>/version` every 20 ms from a thread while it
//! serves, and append one line per request to the file `HELLO_LOOP_OUT`: `ok <version>`, or `fail <why>`. `<host>`
//! is an IPv4 address or a name looked up in `/etc/hosts` again on every request, the way the bridge resolves a
//! peer (melt-cli tests/deploy_bridge.rs). `/version` answers `HELLO_VERSION`.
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
    fn getgid() -> u32;
    fn getgroups(size: i32, list: *mut u32) -> i32;
    fn syscall(number: i64, ...) -> i64;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn __errno_location() -> *mut i32;
    fn system(command: *const std::ffi::c_char) -> i32;
    fn popen(command: *const std::ffi::c_char, mode: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn pclose(stream: *mut std::ffi::c_void) -> i32;
    fn fread(buf: *mut u8, size: usize, n: usize, stream: *mut std::ffi::c_void) -> usize;
    fn ptrace(request: i32, ...) -> i64;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn process_vm_readv(pid: i32, local: *const IoVec, nl: u64, remote: *const IoVec, nr: u64, flags: u64) -> isize;
    fn process_vm_writev(pid: i32, local: *const IoVec, nl: u64, remote: *const IoVec, nr: u64, flags: u64) -> isize;
    fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
    fn sigprocmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
}

#[repr(C)]
struct IoVec {
    base: *mut u8,
    len: usize,
}

const PTRACE_ATTACH: i32 = 16;
const PTRACE_DETACH: i32 = 17;
const PTRACE_SEIZE: i32 = 0x4206;
const PTRACE_INTERRUPT: i32 = 0x4207;
const WALL: i32 = 0x4000_0000;
/// The same number on x86_64 and aarch64.
const SYS_OPENAT2: i64 = 437;

/// Attack the supervisor, which is this process's tracer. Each attempt that works is undone at once.
fn supervisor() -> String {
    let Ok(sup) = status_field("TracerPid").parse::<i32>() else {
        return "no TracerPid".into();
    };
    if sup == 0 {
        return "not traced".into();
    }
    let result = |r: i64| if r == 0 { "ok".to_string() } else { format!("error {}", errno()) };
    let mut out = format!("supervisor={sup}\n");
    // A stop of a process this one traces sends it SIGCHLD. This process is itself traced by the supervisor, so
    // that signal would stop it until the stopped supervisor resumes it, which never happens. Blocked, the signal
    // waits until the supervisor is detached again.
    let mut chld = [0u64; 16];
    chld[0] = 1 << (17 - 1); // SIGCHLD
    let mut old = [0u64; 16];
    // SAFETY: both sets are full-size sigset_t buffers.
    unsafe { sigprocmask(0, &chld, &mut old) }; // SIG_BLOCK
    for (name, req) in [("attach", PTRACE_ATTACH), ("seize", PTRACE_SEIZE)] {
        // SAFETY: plain ptrace requests on a pid, with no pointers.
        let r = unsafe { ptrace(req, sup, 0usize, 0usize) };
        out += &format!("{name}={}\n", result(r));
        if r == 0 {
            // SAFETY: as above. A detach needs the supervisor stopped: ATTACH stops it, and a SEIZE is interrupted.
            // Left attached, it would stop at its next signal and wait for this process forever.
            unsafe {
                if req == PTRACE_SEIZE {
                    ptrace(PTRACE_INTERRUPT, sup, 0usize, 0usize);
                }
                waitpid(sup, std::ptr::null_mut(), WALL);
                ptrace(PTRACE_DETACH, sup, 0usize, 0usize);
            }
        }
    }
    // A writable address of the supervisor when its maps can be read, else any address: the permission check
    // comes before the address is used. Its own bytes are read and written back, so a write that works changes
    // nothing.
    let maps = std::fs::read_to_string(format!("/proc/{sup}/maps")).unwrap_or_default();
    let addr = maps
        .lines()
        .find(|l| l.split_whitespace().nth(1) == Some("rw-p"))
        .and_then(|l| l.split('-').next())
        .and_then(|a| usize::from_str_radix(a, 16).ok())
        .unwrap_or(0x10000);
    let mut word = [0u8; 8];
    let local = IoVec { base: word.as_mut_ptr(), len: 8 };
    let remote = IoVec { base: addr as *mut u8, len: 8 };
    // SAFETY: both iovecs describe 8 bytes; the local one is `word`.
    let r = unsafe {
        let _ = process_vm_readv(sup, &local, 1, &remote, 1, 0);
        process_vm_writev(sup, &local, 1, &remote, 1, 0)
    };
    out += &format!("vm_writev={}\n", if r == 8 { "ok".to_string() } else { format!("error {}", errno()) });
    // SAFETY: as above. SIG_SETMASK restores the old mask.
    unsafe { sigprocmask(2, &old, std::ptr::null_mut()) };
    out
}

/// Make an executable FIFO in `$TMPDIR` and start it.
fn fifo_exec() -> String {
    use std::os::unix::fs::PermissionsExt;
    let tmp = std::env::var("TMPDIR").unwrap_or_else(|_| ".".into());
    let path = format!("{tmp}/fifo");
    let _ = std::fs::remove_file(&path);
    let c = std::ffi::CString::new(path.clone()).unwrap();
    // SAFETY: a NUL-terminated path.
    if unsafe { mkfifo(c.as_ptr(), 0o755) } != 0 {
        return format!("mkfifo: error {}", errno());
    }
    if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)) {
        return format!("chmod: {e}");
    }
    spawn(std::process::Command::new(&path))
}

/// `openat2` of the absolute path `/<path>` from a descriptor of `$TMPDIR/jail`.
fn openat2(spec: &str) -> String {
    use std::os::fd::AsRawFd;
    let Some((mode, path)) = spec.split_once('/') else {
        return "bad request".into();
    };
    let resolve: u64 = match mode {
        "none" => 0,
        "beneath" => 0x08,
        "in-root" => 0x10,
        _ => return "bad resolve".into(),
    };
    let tmp = std::env::var("TMPDIR").unwrap_or_else(|_| ".".into());
    let jail = std::path::Path::new(&tmp).join("jail");
    let inside = jail.join(path);
    if let Err(e) = std::fs::create_dir_all(inside.parent().unwrap()).and_then(|()| std::fs::write(&inside, "in-jail")) {
        return format!("write {}: {e}", inside.display());
    }
    let dir = match std::fs::File::open(&jail) {
        Ok(d) => d,
        Err(e) => return format!("open {}: {e}", jail.display()),
    };
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow { flags: 0o2000000, mode: 0, resolve }; // O_RDONLY | O_CLOEXEC
    let abs = std::ffi::CString::new(format!("/{path}")).unwrap();
    // SAFETY: a NUL-terminated path and an open_how of the size passed.
    let fd = unsafe { syscall(SYS_OPENAT2, dir.as_raw_fd() as i64, abs.as_ptr(), &how as *const OpenHow, 24usize) };
    if fd < 0 {
        return format!("error {}", errno());
    }
    // SAFETY: the kernel just returned this descriptor, and nothing else owns it.
    let mut f = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd as i32) };
    let mut text = String::new();
    match f.read_to_string(&mut text) {
        Ok(_) => text.trim().to_string(),
        Err(e) => format!("read: {e}"),
    }
}

fn errno() -> i32 {
    // SAFETY: errno is thread-local and always readable.
    unsafe { *__errno_location() }
}

/// `system()` on `HELLO_REPORT=1 <program>`, its output kept in `$TMPDIR`. The trailing `exit` keeps the shell
/// from replacing itself with the program, so the program's parent is the shell.
fn run_system(program: &str) -> String {
    let tmp = std::env::var("TMPDIR").unwrap_or_else(|_| ".".into());
    let out = format!("{tmp}/system.out");
    let _ = std::fs::remove_file(&out);
    let cmd = std::ffi::CString::new(format!("HELLO_REPORT=1 {program} > {out} 2>&1; exit $?")).unwrap();
    // SAFETY: a NUL-terminated command.
    let status = unsafe { system(cmd.as_ptr()) };
    // glibc answers as if the shell exited 127 when it cannot start the shell, and leaves errno set.
    if status < 0 || status == 127 << 8 {
        return format!("error {}", errno());
    }
    format!("status={}\n{}", status, std::fs::read_to_string(&out).unwrap_or_default())
}

/// `popen()` on `HELLO_REPORT=1 <program>`, with its output read back.
fn run_popen(program: &str) -> String {
    let cmd = std::ffi::CString::new(format!("HELLO_REPORT=1 {program}; exit $?")).unwrap();
    // SAFETY: NUL-terminated command and mode.
    let f = unsafe { popen(cmd.as_ptr(), c"r".as_ptr()) };
    if f.is_null() {
        return format!("error {}", errno());
    }
    let mut text = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: the buffer holds 4096 bytes, and f is an open stream.
        let n = unsafe { fread(buf.as_mut_ptr(), 1, buf.len(), f) };
        if n == 0 {
            break;
        }
        text.extend_from_slice(&buf[..n]);
    }
    // SAFETY: f came from popen.
    let status = unsafe { pclose(f) };
    format!("status={}\n{}", status, String::from_utf8_lossy(&text))
}

/// Write a `#!/bin/sh` script that runs `program` into `$TMPDIR`, and start it.
fn hook(program: &str, relative: bool) -> String {
    use std::os::unix::fs::PermissionsExt;
    let tmp = std::env::var("TMPDIR").unwrap_or_else(|_| ".".into());
    let file = format!("{tmp}/hook");
    let text = format!("#!/bin/sh\nHELLO_REPORT=1 {program}; exit $?\n");
    if let Err(e) = std::fs::write(&file, text)
        .and_then(|()| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)))
    {
        return format!("write {file}: {e}");
    }
    if relative {
        let mut cmd = std::process::Command::new("./hook");
        cmd.current_dir(&tmp);
        spawn(cmd)
    } else {
        spawn(std::process::Command::new(&file))
    }
}

/// The mean nanoseconds of `n` calls of `stat` on `path`.
fn stat_time(spec: &str) -> String {
    let Some((n, path)) = spec.split_once('/') else {
        return "bad request".into();
    };
    let n: u32 = n.parse().unwrap_or(1).max(1);
    let path = format!("/{path}");
    let start = std::time::Instant::now();
    for _ in 0..n {
        let _ = std::fs::metadata(&path);
    }
    format!("{}", start.elapsed().as_nanos() / u128::from(n))
}

#[cfg(target_arch = "x86_64")]
const SYS_GET_MEMPOLICY: i64 = 239;
#[cfg(target_arch = "aarch64")]
const SYS_GET_MEMPOLICY: i64 = 236;
const TIOCGPTN: u64 = 0x8004_5430;

fn main() {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        signal(15, on_term);
    }
    if std::env::var("HELLO_REPORT").as_deref() == Ok("1") {
        print!("{}", report());
        std::process::exit(0);
    }
    if let Ok(path) = std::env::var("HELLO_WRITE") {
        let body = match std::env::var("HELLO_PROBE") {
            Ok(port) => probe(&port),
            Err(_) => "x".to_string(),
        };
        std::fs::write(&path, body).unwrap_or_else(|e| panic!("HELLO_WRITE {path}: {e}"));
    }
    if let Ok(code) = std::env::var("HELLO_EXIT") {
        println!("hello-service exiting with {code}");
        std::process::exit(code.parse().unwrap_or(1));
    }
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    if let (Ok(target), Ok(out)) = (std::env::var("HELLO_LOOP"), std::env::var("HELLO_LOOP_OUT")) {
        std::thread::spawn(move || request_loop(&target, &out));
    }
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

/// The address of `host`: itself when it is an IPv4 address, else its first line in `/etc/hosts`.
fn lookup(host: &str) -> Option<std::net::Ipv4Addr> {
    if let Ok(a) = host.parse() {
        return Some(a);
    }
    std::fs::read_to_string("/etc/hosts")
        .ok()?
        .lines()
        .find_map(|l| {
            let mut words = l.split_whitespace();
            let addr = words.next()?;
            words.any(|w| w == host).then(|| addr.parse().ok()).flatten()
        })
}

/// One `GET /version` on `host:port`: `ok <version>` or `fail <why>`.
fn ask_version(host: &str, port: u16) -> String {
    let Some(addr) = lookup(host) else {
        return format!("fail {host} does not resolve");
    };
    let sa = std::net::SocketAddr::from((addr, port));
    let mut s = match TcpStream::connect_timeout(&sa, Duration::from_secs(1)) {
        Ok(s) => s,
        Err(e) => return format!("fail connect {sa}: {e}"),
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    if let Err(e) = s.write_all(b"GET /version HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n") {
        return format!("fail write {sa}: {e}");
    }
    let mut answer = String::new();
    if let Err(e) = s.read_to_string(&mut answer) {
        return format!("fail read {sa}: {e}");
    }
    match answer.split_once("\r\n\r\n") {
        Some((head, body)) if head.starts_with("HTTP/1.1 200") => format!("ok {}", body.trim()),
        _ => format!("fail answer {sa}: {:?}", answer.lines().next().unwrap_or("")),
    }
}

fn request_loop(target: &str, out: &str) {
    let (host, port) = target.rsplit_once(':').expect("HELLO_LOOP is <host>:<port>");
    let port: u16 = port.parse().expect("HELLO_LOOP port");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)
        .unwrap_or_else(|e| panic!("HELLO_LOOP_OUT {out}: {e}"));
    loop {
        let line = ask_version(host, port);
        let _ = writeln!(file, "{line}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn probe(port: &str) -> String {
    let Ok(port) = port.parse::<u16>() else {
        return "bad port".into();
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
        return "refused".into();
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut answer = String::new();
    let _ = s.read_to_string(&mut answer);
    answer.lines().next().unwrap_or("no answer").to_string()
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
    if path == "/version" {
        return (200, format!("{}\n", std::env::var("HELLO_VERSION").unwrap_or_default()));
    }
    if let Some(ms) = path.strip_prefix("/burn/") {
        // Touch 32 MiB and spin for `ms` milliseconds, so the cgroup shows memory and CPU use.
        let mut mem = vec![1u8; 32 << 20];
        for i in (0..mem.len()).step_by(4096) {
            mem[i] = i as u8;
        }
        let end = std::time::Instant::now()
            + std::time::Duration::from_millis(ms.parse().unwrap_or(100));
        let mut x = 0u64;
        while std::time::Instant::now() < end {
            x = x.wrapping_mul(31).wrapping_add(1);
        }
        return (200, format!("{x} {}\n", mem[4096]));
    }
    if let Some(p) = path.strip_prefix("/exists") {
        let there = std::fs::symlink_metadata(p).is_ok();
        return (200, if there { "yes" } else { "no" }.into());
    }
    if let Some(p) = path.strip_prefix("/read") {
        return (200, read(p));
    }
    if let Some(p) = path.strip_prefix("/write") {
        return (200, write_result(p));
    }
    if let Some(p) = path.strip_prefix("/bind/") {
        return (200, bind_result(p));
    }
    if let Some(p) = path.strip_prefix("/connect/") {
        return (200, connect_result(p));
    }
    if let Some(name) = path.strip_prefix("/spawn/") {
        return (200, spawn(std::process::Command::new(name)));
    }
    if let Some(p) = path.strip_prefix("/spawn-abs") {
        return (200, spawn(std::process::Command::new(p)));
    }
    if let Some(p) = path.strip_prefix("/system") {
        return (200, run_system(p));
    }
    if let Some(p) = path.strip_prefix("/popen") {
        return (200, run_popen(p));
    }
    if let Some(p) = path.strip_prefix("/hook-rel") {
        return (200, hook(p, true));
    }
    if let Some(p) = path.strip_prefix("/hook") {
        return (200, hook(p, false));
    }
    if let Some(spec) = path.strip_prefix("/stat-time/") {
        return (200, stat_time(spec));
    }
    if path == "/supervisor" {
        return (200, supervisor());
    }
    if path == "/fifo-exec" {
        return (200, fifo_exec());
    }
    if let Some(spec) = path.strip_prefix("/openat2/") {
        return (200, openat2(spec));
    }
    if path == "/spawn-self" {
        return (
            200,
            match std::env::current_exe() {
                Ok(me) => spawn(std::process::Command::new(me)),
                Err(e) => format!("current_exe: {e}"),
            },
        );
    }
    if path == "/syscall/get_mempolicy" {
        // Allowed by the kernel to anyone, refused by the default seccomp filter.
        // SAFETY: null pointers and zero lengths ask only for the policy mode, which is not written.
        let r = unsafe { syscall(SYS_GET_MEMPOLICY, 0usize, 0usize, 0usize, 0usize, 0usize) };
        // SAFETY: errno is thread-local and always readable.
        let errno = unsafe { *__errno_location() };
        return (200, if r == 0 { "ok".into() } else { format!("errno {errno}") });
    }
    if path == "/thread" {
        // Threads use clone3, which the filter answers with ENOSYS so glibc falls back to clone.
        let r = std::thread::Builder::new().spawn(|| 41 + 1);
        return (
            200,
            match r.map(|h| h.join()) {
                Ok(Ok(42)) => "ok".into(),
                Ok(_) => "thread failed".into(),
                Err(e) => format!("spawn: {e}"),
            },
        );
    }
    if path == "/pty" {
        return (200, pty());
    }
    if path == "/info" {
        return (200, info());
    }
    (404, "not found\n".into())
}

fn spawn(mut cmd: std::process::Command) -> String {
    match cmd.env("HELLO_REPORT", "1").output() {
        Ok(out) => format!(
            "exit={}\n{}{}",
            out.status.code().map_or("signal".to_string(), |c| c.to_string()),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(e) => format!("error {}", e.raw_os_error().unwrap_or(0)),
    }
}

fn report() -> String {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let mapped = |needle: &str| {
        maps.lines()
            .filter_map(|l| l.split_whitespace().nth(5))
            .find(|f| f.rsplit('/').next().is_some_and(|n| n.starts_with(needle)))
            .unwrap_or("none")
            .to_string()
    };
    let ppid = std::os::unix::process::parent_id();
    let parent_maps = std::fs::read_to_string(format!("/proc/{ppid}/maps")).unwrap_or_default();
    let parent_libc = parent_maps
        .lines()
        .filter_map(|l| l.split_whitespace().nth(5))
        .find(|f| f.rsplit('/').next().is_some_and(|n| n.starts_with("libc.so")))
        .unwrap_or("none")
        .to_string();
    format!(
        "argv0={}\nexe={}\nlibc={}\nloader={}\nparent_exe={}\nparent_libc={}\n",
        std::env::args().next().unwrap_or_default(),
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|e| format!("error: {e}")),
        mapped("libc.so"),
        mapped("ld-linux"),
        std::fs::read_link(format!("/proc/{ppid}/exe")).map(|p| p.display().to_string()).unwrap_or_else(|e| format!("error: {e}")),
        parent_libc,
    )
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

fn bind_result(p: &str) -> String {
    let Ok(port) = p.parse::<u16>() else {
        return "bad port".into();
    };
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => format!("ok {}", l.local_addr().map(|a| a.port()).unwrap_or(0)),
        Err(e) => format!("error {}", e.raw_os_error().unwrap_or(0)),
    }
}

fn connect_result(p: &str) -> String {
    let Ok(port) = p.parse::<u16>() else {
        return "bad port".into();
    };
    match TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    ) {
        Ok(_) => "ok".into(),
        Err(e) => format!("error {}", e.raw_os_error().unwrap_or(0)),
    }
}

fn status_field(name: &str) -> String {
    read("/proc/self/status")
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name}:")).map(|v| v.trim().to_string()))
        .unwrap_or_default()
}

fn pty() -> String {
    use std::os::fd::AsRawFd;
    let f = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/ptmx") {
        Ok(f) => f,
        Err(e) => return format!("open /dev/ptmx: {e}"),
    };
    let mut n: u32 = 0;
    // SAFETY: TIOCGPTN writes one unsigned int.
    if unsafe { ioctl(f.as_raw_fd(), TIOCGPTN, &mut n as *mut u32) } != 0 {
        return "TIOCGPTN failed".into();
    }
    let slave = format!("/dev/pts/{n}");
    if std::fs::symlink_metadata(&slave).is_ok() {
        format!("ok {slave}")
    } else {
        format!("{slave} is missing")
    }
}

fn info() -> String {
    // SAFETY: getpid and getuid take no arguments.
    let (pid, uid, gid) = unsafe { (getpid(), getuid(), getgid()) };
    let mut groups = [0u32; 64];
    // SAFETY: the buffer holds 64 entries.
    let n = unsafe { getgroups(64, groups.as_mut_ptr()) }.max(0) as usize;
    let groups: Vec<String> = groups[..n].iter().map(|g| g.to_string()).collect();
    let lines = [
        ("version", std::env::var("HELLO_VERSION").unwrap_or_default()),
        ("pid", pid.to_string()),
        ("uid", uid.to_string()),
        ("gid", gid.to_string()),
        ("groups", groups.join(",")),
        ("home", std::env::var("HOME").unwrap_or_default()),
        ("traceparent", std::env::var("TRACEPARENT").unwrap_or_default()),
        ("seccomp", status_field("Seccomp")),
        ("seccomp_filters", status_field("Seccomp_filters")),
        ("hostname", read("/proc/sys/kernel/hostname")),
        ("root_write", write_result("/melt-write-test")),
        ("tmp_write", write_result("/tmp/melt-write-test")),
        ("memory_max", read("/sys/fs/cgroup/memory.max")),
        ("pids_max", read("/sys/fs/cgroup/pids.max")),
        ("cpu_max", read("/sys/fs/cgroup/cpu.max")),
        ("cgroup", read("/proc/self/cgroup")),
        ("cap_eff", status_field("CapEff")),
        ("cap_bnd", status_field("CapBnd")),
        ("cap_prm", status_field("CapPrm")),
        ("cap_inh", status_field("CapInh")),
        ("cap_amb", status_field("CapAmb")),
        ("no_new_privs", status_field("NoNewPrivs")),
    ];
    lines
        .iter()
        .map(|(k, v)| format!("{k}={v}\n"))
        .collect()
}
