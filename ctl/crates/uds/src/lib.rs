//! Unix-domain socket `bind` and `connect` at any path length
//! (`uds-path-length-independent`).
//!
//! `sockaddr_un.sun_path` holds 108 bytes, NUL included, so `std`'s
//! `UnixListener::bind` and `UnixStream::connect` refuse a longer path with
//! "path must be shorter than SUN_LEN". Where a socket lands is decided by
//! configuration and by `$HOME`/`$TMPDIR`, not by the code that binds it: on
//! 2026-10-18 the suite's scratch home (`<temp>/forge-tests-home-<pid>`) under
//! a `$TMPDIR` of `/drive2/home/<user>/tmp` pushed flowd's docker-api socket to
//! 112 bytes, and the step was refused. Shortening one test's path would only
//! move the limit to the next deeper root, so every bind and connect in the
//! workspace goes through here instead, and `every_socket_call_goes_through_uds`
//! below refuses a direct call.
//!
//! A path that fits is used as given. A longer one is reached through its
//! parent directory: the directory is opened `O_PATH`, and the socket is
//! addressed as `/proc/self/fd/<fd>/<name>`, which the kernel resolves to the
//! same inode. Only the file name has to fit the limit then. Every other
//! filesystem call (`chmod`, `remove_file`, a docker bind mount) still takes
//! the real path, which `PATH_MAX` bounds, not `SUN_LEN`.

use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// Longest path `sun_path` takes: 108 bytes less the terminating NUL.
pub const MAX_SUN_PATH: usize = 107;

pub mod test_socket;

/// Maximum frame size for length-prefixed descriptor frames (16 MiB).
pub const MAX_FD_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Send a length-prefixed frame with an optional file descriptor via SCM_RIGHTS.
pub fn send_fd_frame(stream: &UnixStream, payload: &[u8], fd: Option<RawFd>) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame payload too large for u32",
        )
    })?;
    let len_bytes = len.to_be_bytes();
    let mut iov = [
        libc::iovec {
            iov_base: len_bytes.as_ptr() as *mut libc::c_void,
            iov_len: len_bytes.len(),
        },
        libc::iovec {
            iov_base: payload.as_ptr() as *mut libc::c_void,
            iov_len: payload.len(),
        },
    ];

    let mut cmsg_buf = [0u64; 4];
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = 2;

        if let Some(raw_fd) = fd {
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), raw_fd);
        }

        let ret = libc::sendmsg(stream.as_raw_fd(), &msg, 0);
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        let sent = ret as usize;
        let total = 4 + payload.len();
        if sent < total {
            if sent < 4 {
                (&*stream).write_all(&len_bytes[sent..])?;
                (&*stream).write_all(payload)?;
            } else {
                let payload_sent = sent - 4;
                (&*stream).write_all(&payload[payload_sent..])?;
            }
        }
    }
    Ok(())
}

/// Receive a length-prefixed frame with an optional file descriptor passed via SCM_RIGHTS.
pub fn recv_fd_frame(stream: &mut UnixStream) -> io::Result<(Vec<u8>, Option<std::fs::File>)> {
    let mut initial_buf = vec![0u8; 65536];
    let mut iov = libc::iovec {
        iov_base: initial_buf.as_mut_ptr().cast(),
        iov_len: initial_buf.len(),
    };
    let mut cmsg_buf = [0u64; 4];
    let (n, maybe_fd) = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&cmsg_buf) as _;

        let n = libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n <= 0 {
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "socket closed",
                ));
            }
            return Err(io::Error::last_os_error());
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        let fd = if !c.is_null() && (*c).cmsg_type == libc::SCM_RIGHTS {
            let raw = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>());
            Some(raw)
        } else {
            None
        };
        (n as usize, fd)
    };

    let file = maybe_fd.map(|fd| unsafe { std::fs::File::from_raw_fd(fd) });

    let mut len_prefix = [0u8; 4];
    let bytes_in_initial = if n < 4 {
        len_prefix[..n].copy_from_slice(&initial_buf[..n]);
        stream.read_exact(&mut len_prefix[n..])?;
        0
    } else {
        len_prefix.copy_from_slice(&initial_buf[..4]);
        n - 4
    };

    let total_len = u32::from_be_bytes(len_prefix) as usize;
    if total_len > MAX_FD_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {total_len} exceeds maximum {MAX_FD_FRAME_BYTES}"),
        ));
    }

    let mut payload = Vec::with_capacity(total_len);
    let take = bytes_in_initial.min(total_len);
    if take > 0 {
        payload.extend_from_slice(&initial_buf[4..4 + take]);
    }
    if payload.len() < total_len {
        let remaining = total_len - payload.len();
        let mut rest = vec![0u8; remaining];
        stream.read_exact(&mut rest)?;
        payload.extend_from_slice(&rest);
    }

    Ok((payload, file))
}

/// `UnixListener::bind` at `path`, whatever its length.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    with_short_path(path, |p| UnixListener::bind(p))
}

/// `UnixStream::connect` to `path`, whatever its length.
pub fn connect(path: &Path) -> io::Result<UnixStream> {
    with_short_path(path, |p| UnixStream::connect(p))
}

fn with_short_path<T>(path: &Path, op: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    if path.as_os_str().len() <= MAX_SUN_PATH {
        return op(path);
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(too_long(path));
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let dir = open_dir_path(parent)?;
    let short: PathBuf = PathBuf::from(format!(
        "/proc/self/fd/{}",
        std::os::fd::AsRawFd::as_raw_fd(&dir)
    ))
    .join(name);
    if short.as_os_str().len() > MAX_SUN_PATH {
        return Err(too_long(path));
    }
    // `dir` stays open until `op` returns: the fd is the path.
    let result = op(&short);
    drop(dir);
    result
}

fn open_dir_path(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot open {}: {e}", dir.display())))
}

fn too_long(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "socket file name in {} is longer than a Unix socket address allows ({MAX_SUN_PATH} bytes)",
            path.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// A directory whose socket path is well past `SUN_LEN`.
    fn deep_dir(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir().join(format!("uds-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        while dir.as_os_str().len() < 2 * MAX_SUN_PATH {
            dir = dir.join("a-deliberately-long-directory-name");
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(tag: &str) {
        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("uds-{}-{tag}", std::process::id())),
        );
    }

    #[test]
    fn std_refuses_the_long_path_this_module_exists_for() {
        let path = deep_dir("std").join("s.sock");
        assert!(path.as_os_str().len() > MAX_SUN_PATH);
        assert!(UnixListener::bind(&path).is_err());
        cleanup("std");
    }

    #[test]
    fn binds_and_connects_past_sun_len() {
        let path = deep_dir("long").join("s.sock");
        assert!(path.as_os_str().len() > MAX_SUN_PATH);
        let listener = bind(&path).unwrap();
        assert!(path.exists(), "the socket file is at the real path");
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.write_all(b"pong").unwrap();
        });
        let mut client = connect(&path).unwrap();
        let mut got = String::new();
        client.read_to_string(&mut got).unwrap();
        server.join().unwrap();
        assert_eq!(got, "pong");
        cleanup("long");
    }

    #[test]
    fn a_short_path_is_used_as_given() {
        let dir = std::env::temp_dir().join(format!("uds-{}-s", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let _ = std::fs::remove_file(&path);
        assert!(path.as_os_str().len() <= MAX_SUN_PATH);
        let listener = bind(&path).unwrap();
        let addr = listener.local_addr().unwrap();
        assert_eq!(addr.as_pathname(), Some(path.as_path()));
        connect(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_to_a_missing_long_path_reports_not_found() {
        let path = deep_dir("gone").join("absent.sock");
        let err = connect(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        cleanup("gone");
    }

    #[test]
    fn a_file_name_too_long_for_any_address_is_refused_by_name() {
        let name = "n".repeat(MAX_SUN_PATH);
        let path = std::env::temp_dir().join(name);
        let err = bind(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("longer than a Unix socket address allows"));
    }

    /// The permanent half of the fix: no production code may call `std`'s
    /// bind or connect directly, or the limit comes back the next time a
    /// root moves.
    #[test]
    fn every_socket_call_goes_through_uds() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut offenders = Vec::new();
        for top in ["crates", "src", "workctl/src"] {
            walk(&root.join(top), &mut offenders);
        }
        assert!(
            offenders.is_empty(),
            "call forge_uds::bind/connect instead of std's UnixListener::bind/UnixStream::connect \
             (they refuse paths past {MAX_SUN_PATH} bytes):\n{}",
            offenders.join("\n")
        );
    }

    fn walk(dir: &Path, offenders: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                // Integration tests bind fixtures at paths they chose short.
                if name != "tests" && name != "target" {
                    walk(&path, offenders);
                }
                continue;
            }
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name == "tests.rs" {
                continue;
            }
            if path.ends_with("uds/src/lib.rs") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for (line_no, line) in production_lines(&text) {
                if line.contains("UnixListener::bind(") || line.contains("UnixStream::connect(") {
                    offenders.push(format!("{}:{line_no}: {}", path.display(), line.trim()));
                }
            }
        }
    }

    /// Lines outside `#[cfg(test)]` items, comments stripped, numbered from 1.
    /// An item runs from the attribute to the `}` that closes its first `{`,
    /// or to its `;` when it has no body (`mod tests;`).
    fn production_lines(text: &str) -> Vec<(usize, &str)> {
        let mut out = Vec::new();
        let mut skipping = false;
        let mut depth = 0i32;
        let mut opened = false;
        for (i, raw) in text.lines().enumerate() {
            let line = raw.split("//").next().unwrap_or("");
            if !skipping && line.trim_start().starts_with("#[cfg(test)]") {
                skipping = true;
                depth = 0;
                opened = false;
                continue;
            }
            if !skipping {
                out.push((i + 1, line));
                continue;
            }
            for c in line.chars() {
                match c {
                    '{' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            if (opened && depth <= 0) || (!opened && line.trim_end().ends_with(';')) {
                skipping = false;
            }
        }
        out
    }

    #[test]
    fn send_and_recv_fd_frame_passes_payload_and_open_file() {
        let (tx, mut rx) = UnixStream::pair().unwrap();
        let path = std::env::temp_dir().join(format!("uds-fd-test-{}", std::process::id()));
        std::fs::write(&path, b"verified blob content").unwrap();
        let file = std::fs::File::open(&path).unwrap();

        send_fd_frame(&tx, b"{\"status\":\"ok\"}", Some(file.as_raw_fd())).unwrap();

        let (payload, received_file) = recv_fd_frame(&mut rx).unwrap();
        assert_eq!(payload, b"{\"status\":\"ok\"}");
        let mut got_file = received_file.expect("file should be passed via SCM_RIGHTS");
        let mut content = String::new();
        got_file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "verified blob content");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn send_and_recv_fd_frame_without_fd() {
        let (tx, mut rx) = UnixStream::pair().unwrap();
        send_fd_frame(&tx, b"{\"refused\":\"not found\"}", None).unwrap();

        let (payload, received_file) = recv_fd_frame(&mut rx).unwrap();
        assert_eq!(payload, b"{\"refused\":\"not found\"}");
        assert!(received_file.is_none());
    }

    #[test]
    fn production_lines_skips_test_items_only() {
        let src = "fn a() { x(); }\n#[cfg(test)]\nmod tests {\n    fn t() { y(); }\n}\nfn b() { z(); }\n#[cfg(test)]\nmod more;\nfn c() {}\n";
        let kept: Vec<_> = production_lines(src)
            .into_iter()
            .map(|(_, l)| l.trim())
            .collect();
        assert_eq!(kept, ["fn a() { x(); }", "fn b() { z(); }", "fn c() {}"]);
    }
}
