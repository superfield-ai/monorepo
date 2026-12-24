//! End-to-end tests of the `ccsd` daemon over its Unix socket.
//!
//! Each test starts the real `ccsd` binary on a socket in a fresh temporary
//! directory and talks to it with a blocking client built on
//! `ccsd-protocol`. Authorization is exercised through the kernel's peer
//! credentials: the test process's UID is either in the daemon's allow list or
//! deliberately left out of it.

use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ccsd_protocol::{read_frame, write_frame, ErrorCode, Frame, Message, RequestId};

struct Daemon {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn start(allowed_uids: &[u32], extra_args: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ccsd.sock");
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket").arg(&socket);
        for uid in allowed_uids {
            cmd.arg("--allow-uid").arg(uid.to_string());
        }
        cmd.args(extra_args)
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let started = Instant::now();
        while !socket.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {status}");
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "ccsd did not bind"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon {
            child,
            socket,
            _dir: dir,
        }
    }

    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(300)))
            .unwrap();
        stream
    }

    /// Stops the daemon with SIGTERM and returns its stderr.
    fn stop(mut self) -> String {
        let pid = self.child.id().to_string();
        let status = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        assert!(status.success());
        let exit = self.child.wait().unwrap();
        assert!(exit.success(), "ccsd exited with {exit}");
        assert!(!self.socket.exists(), "ccsd left its socket behind");
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        stderr
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The effective UID of this test process: the owner of a file it creates.
fn own_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    std::fs::metadata(dir.path()).unwrap().uid()
}

fn request_id(seed: u8) -> RequestId {
    std::array::from_fn(|i| seed.wrapping_mul(31).wrapping_add(i as u8))
}

fn ping(seed: u8, body: &[u8]) -> Frame {
    Frame {
        request_id: request_id(seed),
        message: Message::Ping(body.to_vec()),
    }
}

/// Reads one frame, which must be an `Error`, then asserts the daemon closed
/// the connection.
fn expect_error_then_close(stream: &mut UnixStream) -> (RequestId, ErrorCode) {
    let frame = read_frame(stream).unwrap();
    let Message::Error(code) = frame.message else {
        panic!("expected an Error frame, got {frame:?}");
    };
    assert_closed(stream);
    (frame.request_id, code)
}

/// Asserts the daemon closed the connection. Linux reports a reset instead of
/// end of stream when the daemon closed with client bytes still unread.
fn assert_closed(stream: &mut UnixStream) {
    let mut rest = Vec::new();
    match stream.read_to_end(&mut rest) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(e) => panic!("expected the daemon to close the connection: {e}"),
    }
    assert!(rest.is_empty(), "unexpected bytes after close: {rest:?}");
}

#[test]
fn authorized_peer_round_trips_frames() {
    let daemon = Daemon::start(&[own_uid()], &[]);
    let mut stream = daemon.connect();

    // Several frames on one connection, each answered with its own request ID
    // and body, including an empty body and one at the string limit.
    let bodies: [&[u8]; 3] = [b"hello ccsd", b"", &[0xa5; ccsd_protocol::MAX_STRING_LEN]];
    for (seed, body) in bodies.iter().enumerate() {
        let request = ping(seed as u8, body);
        write_frame(&mut stream, &request).unwrap();
        let reply = read_frame(&mut stream).unwrap();
        assert_eq!(reply.request_id, request.request_id);
        assert_eq!(reply.message, Message::Pong(body.to_vec()));
    }

    // Credentials are checked per connection: a second connection works too.
    let mut second = daemon.connect();
    write_frame(&mut second, &ping(9, b"again")).unwrap();
    assert_eq!(
        read_frame(&mut second).unwrap().message,
        Message::Pong(b"again".to_vec())
    );

    // A clean close between frames ends the connection without an error.
    drop(stream);
    drop(second);
    let log = daemon.stop();
    assert!(!log.contains("refused"), "unexpected refusal: {log}");
    assert!(!log.contains("rejected"), "unexpected rejection: {log}");
}

#[test]
fn unauthorized_peer_is_refused() {
    let me = own_uid();
    let other = me.wrapping_add(1);
    let daemon = Daemon::start(&[other], &[]);

    for _ in 0..2 {
        let mut stream = daemon.connect();
        // The daemon refuses before reading anything, so a request sent by the
        // unauthorized peer is never answered with a Pong.
        let _ = write_frame(&mut stream, &ping(1, b"let me in"));
        let (rid, code) = expect_error_then_close(&mut stream);
        assert_eq!(code, ErrorCode::Unauthorized);
        assert_eq!(rid, [0; 16]);
    }

    let log = daemon.stop();
    let expected = format!("refused connection: peer uid={me} ");
    assert_eq!(log.matches(&expected).count(), 2, "daemon log: {log}");
}

#[test]
fn malformed_frames_are_rejected_and_close_the_connection() {
    let daemon = Daemon::start(&[own_uid()], &[]);
    let valid = ping(1, b"x").encode_payload();

    let with_prefix = |payload: &[u8]| {
        let mut out = (payload.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    };
    let mut trailing = valid.clone();
    trailing.push(0);
    let mut non_minimal = valid.clone();
    non_minimal.splice(1..2, [0x18, 0x01]);
    let mut bad_version = valid.clone();
    bad_version[1] = 0x02;
    let mut unknown_type = valid.clone();
    unknown_type[2] = 0x09;
    let mut float_body = valid[..valid.len() - 2].to_vec();
    float_body.extend([0xf9, 0x3c, 0x00]); // half-precision 1.0
    let mut tagged_body = valid[..valid.len() - 2].to_vec();
    tagged_body.extend([0xc2, 0x41, 0x01]); // tag 2 around a byte string
    let mut deep_body = valid[..valid.len() - 2].to_vec();
    deep_body.extend([0x81; 16]);
    deep_body.push(0x00);
    let mut long_string = valid[..valid.len() - 2].to_vec();
    long_string.extend([0x5a, 0x00, 0x01, 0x00, 0x01]); // bytes(65537)
    long_string.extend(vec![0; 65_537]);

    let cases: Vec<(&str, Vec<u8>, ErrorCode)> = vec![
        ("zero length", vec![0, 0, 0, 0], ErrorCode::Malformed),
        (
            "oversized length",
            (1_048_577u32).to_be_bytes().to_vec(),
            ErrorCode::Malformed,
        ),
        ("not CBOR", with_prefix(&[0xff]), ErrorCode::Malformed),
        (
            "trailing bytes",
            with_prefix(&trailing),
            ErrorCode::Malformed,
        ),
        (
            "non-minimal integer",
            with_prefix(&non_minimal),
            ErrorCode::Malformed,
        ),
        ("float", with_prefix(&float_body), ErrorCode::Malformed),
        ("tag", with_prefix(&tagged_body), ErrorCode::Malformed),
        ("too deep", with_prefix(&deep_body), ErrorCode::Malformed),
        (
            "string too long",
            with_prefix(&long_string),
            ErrorCode::Malformed,
        ),
        (
            "version 2",
            with_prefix(&bad_version),
            ErrorCode::UnsupportedVersion,
        ),
        (
            "unknown type",
            with_prefix(&unknown_type),
            ErrorCode::UnknownMessageType,
        ),
    ];
    for (name, bytes, expected) in cases {
        let mut stream = daemon.connect();
        // A good frame first proves the rejection is per frame, not per peer.
        write_frame(&mut stream, &ping(7, b"ok")).unwrap();
        assert_eq!(
            read_frame(&mut stream).unwrap().message,
            Message::Pong(b"ok".to_vec())
        );
        stream.write_all(&bytes).unwrap();
        let (_, code) = expect_error_then_close(&mut stream);
        assert_eq!(code, expected, "case {name}");
    }

    // A client may not send daemon-to-client messages. The error echoes the
    // request ID because the frame itself was well formed.
    let mut stream = daemon.connect();
    let pong = Frame {
        request_id: request_id(3),
        message: Message::Pong(vec![]),
    };
    write_frame(&mut stream, &pong).unwrap();
    let (rid, code) = expect_error_then_close(&mut stream);
    assert_eq!(code, ErrorCode::UnexpectedMessage);
    assert_eq!(rid, request_id(3));
}

#[test]
fn incomplete_frame_hits_the_assembly_deadline() {
    let daemon = Daemon::start(&[own_uid()], &["--frame-deadline-ms", "300"]);
    let mut stream = daemon.connect();

    // An idle connection is not timed out: the deadline starts at a frame's
    // first byte.
    std::thread::sleep(Duration::from_millis(600));
    write_frame(&mut stream, &ping(1, b"still here")).unwrap();
    assert_eq!(
        read_frame(&mut stream).unwrap().message,
        Message::Pong(b"still here".to_vec())
    );

    // Half a frame, then silence.
    let bytes = ping(2, b"never finished").encode();
    stream.write_all(&bytes[..bytes.len() / 2]).unwrap();
    let started = Instant::now();
    let (_, code) = expect_error_then_close(&mut stream);
    assert_eq!(code, ErrorCode::Deadline);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn daemon_refuses_to_start_without_an_allowed_uid() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("ccsd.sock");
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(&socket)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--allow-uid is required"));
    assert!(!socket.exists());
}

#[test]
fn daemon_refuses_to_replace_an_existing_socket_path() {
    let first = Daemon::start(&[own_uid()], &[]);
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(&first.socket)
        .args(["--allow-uid", &own_uid().to_string()])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot bind"));
    // The running daemon still answers.
    let mut stream = first.connect();
    write_frame(&mut stream, &ping(4, b"alive")).unwrap();
    assert_eq!(
        read_frame(&mut stream).unwrap().message,
        Message::Pong(b"alive".to_vec())
    );
}
