//! The multipart parser: a two-part fixture, every split point, and malformed input.

use http_body_util::{Full, StreamBody};
use hyper::body::Frame;
use melt_http::{
    boundary_from_content_type, Bytes, Multipart, MultipartError, MultipartLimits, PartHead,
};

/// The body in frames of `chunk` bytes, so the parser sees every split point.
fn chunked(
    body: &[u8],
    chunk: usize,
) -> StreamBody<impl futures_util::Stream<Item = Result<Frame<Bytes>, std::convert::Infallible>>> {
    let frames: Vec<_> = body
        .chunks(chunk)
        .map(|c| Ok(Frame::data(Bytes::copy_from_slice(c))))
        .collect();
    StreamBody::new(futures_util::stream::iter(frames))
}

const FIXTURE: &[u8] = b"preamble ignored\r\n--BOUND\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nQuarterly \"report\"\r\n--BOUND\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a b.csv\"\r\nContent-Type: text/csv\r\n\r\nid,v\r\n1,2\r\n--not-the-boundary\r\n--BOUND--\r\nepilogue";

fn expected() -> Vec<(PartHead, Vec<u8>)> {
    vec![
        (
            PartHead {
                name: "title".into(),
                filename: None,
                content_type: None,
            },
            b"Quarterly \"report\"".to_vec(),
        ),
        (
            PartHead {
                name: "file".into(),
                filename: Some("a b.csv".into()),
                content_type: Some("text/csv".into()),
            },
            b"id,v\r\n1,2\r\n--not-the-boundary".to_vec(),
        ),
    ]
}

async fn run(body: &[u8], chunk: usize) -> Result<Vec<(PartHead, Vec<u8>)>, MultipartError> {
    let mut mp = Multipart::new(chunked(body, chunk), "BOUND", MultipartLimits::default())?;
    let mut parts = Vec::new();
    while let Some(head) = mp.next_part().await? {
        parts.push((head, mp.bytes().await?.to_vec()));
    }
    Ok(parts)
}

#[tokio::test]
async fn two_part_fixture_parses_at_every_chunk_size() {
    for chunk in [1, 2, 3, 7, 16, 1000] {
        assert_eq!(
            run(FIXTURE, chunk).await.unwrap(),
            expected(),
            "chunk size {chunk}"
        );
    }
}

#[tokio::test]
async fn streaming_reader_yields_parts_and_chunks() {
    let mut mp = Multipart::new(
        Full::new(Bytes::from_static(FIXTURE)),
        "BOUND",
        MultipartLimits::default(),
    )
    .unwrap();
    let mut got = Vec::new();
    while let Some(head) = mp.next_part().await.unwrap() {
        let mut data = Vec::new();
        while let Some(c) = mp.chunk().await.unwrap() {
            data.extend_from_slice(&c);
        }
        got.push((head, data));
    }
    assert_eq!(got, expected());
    // Skipping a part's data is allowed.
    let mut mp = Multipart::new(
        Full::new(Bytes::from_static(FIXTURE)),
        "BOUND",
        MultipartLimits::default(),
    )
    .unwrap();
    assert_eq!(mp.next_part().await.unwrap().unwrap().name, "title");
    assert_eq!(mp.next_part().await.unwrap().unwrap().name, "file");
    assert!(mp.next_part().await.unwrap().is_none());
}

#[test]
fn boundary_comes_from_the_content_type() {
    assert_eq!(
        boundary_from_content_type("multipart/form-data; boundary=abc123").unwrap(),
        "abc123"
    );
    assert_eq!(
        boundary_from_content_type("Multipart/Form-Data; charset=x; boundary=\"a b\"").unwrap(),
        "a b"
    );
    for bad in [
        "text/plain; boundary=abc",
        "multipart/form-data",
        "multipart/form-data; boundary=",
        "multipart/form-data; boundary=\"abc",
        "multipart/form-data; boundary=a\"b",
        &format!("multipart/form-data; boundary={}", "x".repeat(71)),
    ] {
        assert!(
            matches!(
                boundary_from_content_type(bad),
                Err(MultipartError::BadBoundary(_))
            ),
            "{bad}"
        );
    }
    assert!(Multipart::new(Full::new(Bytes::new()), "", MultipartLimits::default()).is_err());
}

#[tokio::test]
async fn malformed_bodies_are_errors_not_panics() {
    let part = "--BOUND\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n";
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty body", b"".to_vec()),
        ("no boundary at all", b"just some text".to_vec()),
        (
            "truncated before close",
            format!("{part}hello").into_bytes(),
        ),
        (
            "truncated mid-delimiter",
            format!("{part}hello\r\n--BOU").into_bytes(),
        ),
        (
            "missing closing marker",
            format!("{part}hello\r\n--BOUND").into_bytes(),
        ),
        (
            "junk after boundary",
            format!("{part}x\r\n--BOUNDx\r\n").into_bytes(),
        ),
        (
            "header without colon",
            b"--BOUND\r\nbroken header\r\n\r\nx\r\n--BOUND--".to_vec(),
        ),
        (
            "no content-disposition",
            b"--BOUND\r\nContent-Type: a/b\r\n\r\nx\r\n--BOUND--".to_vec(),
        ),
        (
            "no name",
            b"--BOUND\r\nContent-Disposition: form-data\r\n\r\nx\r\n--BOUND--".to_vec(),
        ),
        (
            "not form-data",
            b"--BOUND\r\nContent-Disposition: attachment; name=\"a\"\r\n\r\nx\r\n--BOUND--"
                .to_vec(),
        ),
        (
            "unterminated headers",
            b"--BOUND\r\nContent-Disposition: form-data; name=\"a\"".to_vec(),
        ),
    ];
    for (label, body) in cases {
        for chunk in [1, 5, 1000] {
            assert!(
                run(&body, chunk).await.is_err(),
                "{label} (chunk {chunk}) must fail"
            );
        }
    }
}

#[tokio::test]
async fn oversize_header_block_is_refused() {
    let mut body = b"--BOUND\r\nContent-Disposition: form-data; name=\"a\"\r\nX-Pad: ".to_vec();
    body.extend_from_slice(&[b'a'; 200]);
    body.extend_from_slice(b"\r\n\r\nx\r\n--BOUND--\r\n");
    let lim = MultipartLimits {
        max_header_block: 64,
        ..MultipartLimits::default()
    };
    assert!(matches!(
        drain(lim, body).await,
        Err(MultipartError::TooLarge)
    ));
}

async fn drain(limits: MultipartLimits, body: Vec<u8>) -> Result<(), MultipartError> {
    let mut mp = Multipart::new(Full::new(Bytes::from(body)), "BOUND", limits)?;
    while mp.next_part().await?.is_some() {
        mp.bytes().await?;
    }
    Ok(())
}

#[tokio::test]
async fn body_part_and_count_limits() {
    let big = |n: usize| {
        let mut b = b"--BOUND\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n".to_vec();
        b.extend(std::iter::repeat_n(b'x', n));
        b.extend_from_slice(b"\r\n--BOUND--\r\n");
        b
    };
    let lim = MultipartLimits {
        max_body: 1000,
        max_part: 100,
        max_parts: 1,
        max_header_block: 512,
    };
    assert!(drain(lim, big(50)).await.is_ok());
    assert!(matches!(
        drain(lim, big(200)).await,
        Err(MultipartError::TooLarge)
    ));
    assert!(matches!(
        drain(lim, big(2000)).await,
        Err(MultipartError::TooLarge)
    ));
    let two = FIXTURE.to_vec();
    let lim2 = MultipartLimits {
        max_parts: 1,
        ..MultipartLimits::default()
    };
    assert!(matches!(
        drain(lim2, two).await,
        Err(MultipartError::TooManyParts)
    ));
    assert_eq!(MultipartError::TooLarge.status(), 413);
    assert_eq!(MultipartError::Incomplete.status(), 400);
}

/// A delimiter line that carries more than the boundary (`--BOUNDARY` for boundary `BOUND`) is
/// not a delimiter. The reader refuses it as a body that never reaches its closing boundary
/// (`Incomplete`, 400) at every chunk size. The hand-written parser named the same fault
/// `Malformed("bytes after boundary")`, so this case tells the two parsers apart.
#[tokio::test]
async fn a_delimiter_line_longer_than_the_boundary_is_refused_as_incomplete() {
    let part = "Content-Disposition: form-data; name=\"a\"\r\n\r\n";
    for body in [
        format!("--BOUNDARY\r\n{part}x\r\n--BOUNDARY--\r\n"),
        format!("--BOUND\r\n{part}x\r\n--BOUNDx\r\n"),
    ] {
        for chunk in [1, 7, 1000] {
            let err = run(body.as_bytes(), chunk).await.unwrap_err();
            assert!(
                matches!(err, MultipartError::Incomplete),
                "chunk {chunk}: {err:?}"
            );
            assert_eq!(err.status(), 400);
        }
    }
}
