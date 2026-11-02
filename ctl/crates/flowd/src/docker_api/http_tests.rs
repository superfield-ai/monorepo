//! The proxy's request reader under hostile input: every read is bounded,
//! every refusal is explicit, and nothing panics
//! (`ctl-docker-api-bounded-requests`).

use super::http::{read_request_from, read_request_within, MAX_BODY, MAX_CHUNK_LINE, MAX_HEAD};
use super::server::ConnSlots;
use std::io::{Cursor, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Plays `prefix`, then `filler` forever, counting every byte handed out.
struct Endless {
    prefix: Cursor<Vec<u8>>,
    filler: u8,
    served: Arc<AtomicUsize>,
}

impl Endless {
    fn new(prefix: &[u8], filler: u8) -> (Self, Arc<AtomicUsize>) {
        let served = Arc::new(AtomicUsize::new(0));
        (
            Endless {
                prefix: Cursor::new(prefix.to_vec()),
                filler,
                served: served.clone(),
            },
            served,
        )
    }
}

impl Read for Endless {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.prefix.read(buf)?;
        let n = if n > 0 {
            n
        } else {
            buf.fill(self.filler);
            buf.len()
        };
        self.served.fetch_add(n, Ordering::SeqCst);
        Ok(n)
    }
}

const CHUNKED_HEAD: &[u8] =
    b"POST /v1.45/containers/create HTTP/1.1\r\nHost: docker\r\nTransfer-Encoding: chunked\r\n\r\n";

#[test]
fn an_unterminated_head_is_refused_without_reading_past_the_cap() {
    let (r, served) = Endless::new(b"GET /_ping HTTP/1.1\r\nX-Pad: ", b'a');
    let err = read_request_from(r).unwrap_err();
    assert!(err.contains("over 16 KiB"), "{err}");
    assert!(
        served.load(Ordering::SeqCst) <= MAX_HEAD,
        "read {} bytes",
        served.load(Ordering::SeqCst)
    );
}

#[test]
fn a_head_with_no_newline_at_all_is_refused_at_the_cap() {
    let (r, served) = Endless::new(b"", b'a');
    let err = read_request_from(r).unwrap_err();
    assert!(!err.is_empty());
    assert!(served.load(Ordering::SeqCst) <= MAX_HEAD);
}

#[test]
fn an_endless_chunk_size_line_is_refused_at_its_cap() {
    let (r, served) = Endless::new(CHUNKED_HEAD, b'f');
    let err = read_request_from(r).unwrap_err();
    assert!(err.contains("chunk line is over"), "{err}");
    assert!(served.load(Ordering::SeqCst) <= CHUNKED_HEAD.len() + MAX_CHUNK_LINE + 4096);
}

#[test]
fn an_endless_chunk_terminator_is_refused_at_its_cap() {
    let mut prefix = CHUNKED_HEAD.to_vec();
    prefix.extend_from_slice(b"1\r\nx");
    let (r, served) = Endless::new(&prefix, b'z');
    let err = read_request_from(r).unwrap_err();
    assert!(err.contains("chunk line is over"), "{err}");
    assert!(served.load(Ordering::SeqCst) <= prefix.len() + MAX_CHUNK_LINE + 4096);
}

#[test]
fn a_chunk_not_followed_by_a_line_break_is_refused() {
    let mut raw = CHUNKED_HEAD.to_vec();
    raw.extend_from_slice(b"1\r\nxyz\r\n0\r\n\r\n");
    let err = read_request_from(Cursor::new(raw)).unwrap_err();
    assert!(err.contains("line break"), "{err}");
}

#[test]
fn a_huge_chunk_size_is_refused_without_a_panic() {
    for size in ["ffffffffffffffff", "7fffffffffffffff", "100000000"] {
        // After a first chunk, so the addition has a non-zero left side.
        let mut raw = CHUNKED_HEAD.to_vec();
        raw.extend_from_slice(format!("1\r\nx\r\n{size}\r\n").as_bytes());
        let err = read_request_from(Cursor::new(raw)).unwrap_err();
        assert!(err.contains("over 1 MiB"), "{size}: {err}");
        // And as the first chunk.
        let mut raw = CHUNKED_HEAD.to_vec();
        raw.extend_from_slice(format!("{size}\r\n").as_bytes());
        let err = read_request_from(Cursor::new(raw)).unwrap_err();
        assert!(err.contains("over 1 MiB"), "{size}: {err}");
    }
}

#[test]
fn a_chunk_size_past_usize_is_refused_as_a_bad_size() {
    let mut raw = CHUNKED_HEAD.to_vec();
    raw.extend_from_slice(b"fffffffffffffffffffffff\r\n");
    let err = read_request_from(Cursor::new(raw)).unwrap_err();
    assert!(err.contains("bad chunk size"), "{err}");
}

#[test]
fn chunks_summing_past_the_body_cap_are_refused() {
    let big = MAX_BODY;
    let mut raw = CHUNKED_HEAD.to_vec();
    raw.extend_from_slice(format!("{big:x}\r\n").as_bytes());
    raw.extend(std::iter::repeat_n(b'a', big));
    raw.extend_from_slice(b"\r\n1\r\nx\r\n0\r\n\r\n");
    let err = read_request_from(Cursor::new(raw)).unwrap_err();
    assert!(err.contains("over 1 MiB"), "{err}");
}

#[test]
fn an_oversized_content_length_is_refused_before_any_body_is_read() {
    let raw = format!("POST /x HTTP/1.1\r\nContent-Length: {}\r\n\r\n", usize::MAX);
    let err = read_request_from(Cursor::new(raw.into_bytes())).unwrap_err();
    assert!(
        err.contains("bad Content-Length") || err.contains("over 1 MiB"),
        "{err}"
    );
    let raw = format!(
        "POST /x HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY + 1
    );
    let err = read_request_from(Cursor::new(raw.into_bytes())).unwrap_err();
    assert!(err.contains("over 1 MiB"), "{err}");
}

#[test]
fn too_many_headers_are_refused() {
    let mut raw = String::from("GET /_ping HTTP/1.1\r\n");
    for i in 0..200 {
        raw.push_str(&format!("X-{i}: v\r\n"));
    }
    raw.push_str("\r\n");
    assert!(read_request_from(Cursor::new(raw.into_bytes())).is_err());
}

#[test]
fn a_slow_client_is_refused_at_the_deadline() {
    let (mut server, mut client) = UnixStream::pair().unwrap();
    client.write_all(b"GET /_ping HTTP/1.1\r\nHost: d").unwrap();
    let started = Instant::now();
    // The client stays connected and silent.
    let err = read_request_within(&mut server, Duration::from_millis(300)).unwrap_err();
    assert!(err.contains("read deadline"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(client);
}

#[test]
fn a_client_that_trickles_bytes_still_hits_the_deadline() {
    let (mut server, mut client) = UnixStream::pair().unwrap();
    let t = std::thread::spawn(move || {
        for _ in 0..40 {
            if client.write_all(b"a").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let started = Instant::now();
    let err = read_request_within(&mut server, Duration::from_millis(400)).unwrap_err();
    assert!(err.contains("read deadline"), "{err}");
    assert!(started.elapsed() < Duration::from_millis(1500));
    drop(server);
    t.join().unwrap();
}

#[test]
fn well_formed_requests_still_parse() {
    let r = read_request_from(Cursor::new(
        b"GET /v1.45/containers/json?all=1&x=a%20b HTTP/1.1\r\nHost: docker\r\n\r\n".to_vec(),
    ))
    .unwrap();
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, "/v1.45/containers/json");
    assert_eq!(r.query("x"), Some("a b"));
    assert_eq!(r.header("host"), Some("docker"));

    let r = read_request_from(Cursor::new(
        b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello".to_vec(),
    ))
    .unwrap();
    assert_eq!(r.body, b"hello");

    let mut raw = CHUNKED_HEAD.to_vec();
    raw.extend_from_slice(b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n");
    let r = read_request_from(Cursor::new(raw)).unwrap();
    assert_eq!(r.body, b"hello world");
}

#[test]
fn bad_paths_and_versions_are_still_refused() {
    for raw in [
        "GET /a/../b HTTP/1.1\r\n\r\n",
        "GET //a HTTP/1.1\r\n\r\n",
        "GET /a%00b HTTP/1.1\r\n\r\n",
        "GET /a HTTP/2.0\r\n\r\n",
    ] {
        assert!(
            read_request_from(Cursor::new(raw.as_bytes().to_vec())).is_err(),
            "{raw}"
        );
    }
}

#[test]
fn the_connection_cap_refuses_past_the_limit_and_frees_on_drop() {
    let slots = ConnSlots::new(2);
    let a = slots.try_acquire().unwrap();
    let _b = slots.try_acquire().unwrap();
    assert!(slots.try_acquire().is_none());
    assert_eq!(slots.open(), 2);
    drop(a);
    assert_eq!(slots.open(), 1);
    assert!(slots.try_acquire().is_some());
}

#[test]
fn the_connection_cap_holds_under_contention() {
    let slots = ConnSlots::new(8);
    let held = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..32)
        .map(|_| {
            let slots = slots.clone();
            let held = held.clone();
            std::thread::spawn(move || {
                let slot = slots.try_acquire();
                if slot.is_some() {
                    held.fetch_add(1, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(100));
                drop(slot);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(held.load(Ordering::SeqCst), 8);
    assert_eq!(slots.open(), 0);
}
