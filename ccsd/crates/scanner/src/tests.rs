//! Unit evidence for the detector. Developer-host, advisory: this is a pure
//! library over byte slices, so it proves detection and bounds and nothing
//! about a running monitor, a spool or a denial.

use super::*;

const SECRET: &str = "sk-live-7f3a9c21d4e6b8a05c1f2e3d4b5a6978";
const LEASE: [u8; 16] = [7u8; 16];
const KEY: [u8; 32] = [0x5au8; 32];

fn fingerprints() -> (Fingerprints, Fingerprint) {
    let mut fp = Fingerprints::new(KEY);
    let mut secret = SECRET.as_bytes().to_vec();
    let digest = fp.register(LEASE, &mut secret).unwrap();
    // `register` consumed the caller's copy.
    assert_eq!(secret, vec![0u8; SECRET.len()]);
    (fp, digest)
}

fn detector() -> (Detector, Fingerprint) {
    let (fp, d) = fingerprints();
    (Detector::new(fp), d)
}

fn b64(s: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(s)
}

fn b64url(s: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE.encode(s)
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The one attributable finding of a scan, or a panic naming what was found.
fn only(scan: &Scan) -> &Finding {
    let hits: Vec<&Finding> = scan.attributable().collect();
    assert_eq!(hits.len(), 1, "expected one attributable hit, got {scan:?}");
    hits[0]
}

// ---- the fingerprint set ----------------------------------------------------

#[test]
fn a_secret_outside_the_match_bounds_is_declared_and_never_matched() {
    let mut fp = Fingerprints::new(KEY);
    assert_eq!(
        fp.register([1u8; 16], &mut b"short".to_vec()),
        Err(RegisterError::TooShort {
            lease: [1u8; 16],
            len: 5
        })
    );
    let mut big = vec![b'a'; MAX_MATCH_BYTES + 1];
    assert_eq!(
        fp.register([2u8; 16], &mut big),
        Err(RegisterError::Oversize {
            lease: [2u8; 16],
            len: MAX_MATCH_BYTES + 1
        })
    );
    assert!(fp.is_empty());
    assert_eq!(fp.declared_gaps().len(), 2);
    let scan = Detector::new(fp).scan(b"short and the long one");
    assert_eq!(scan.findings, vec![]);
    assert_eq!(
        scan.incomplete
            .iter()
            .filter(|i| matches!(i, Incomplete::SecretOutOfBounds(_)))
            .count(),
        2,
        "the scan declares the coverage it does not have"
    );
}

#[test]
fn another_key_finds_nothing_and_a_finding_carries_no_excerpt() {
    let (d, digest) = detector();
    let line = format!("key={SECRET}\n");
    let f = only(&d.scan(line.as_bytes())).clone();
    assert_eq!(f.fingerprint, digest);
    assert_eq!(f.attribution, Attribution::KnownLease(LEASE));
    // Nothing printable about a finding holds the secret.
    let shown = format!("{f:?}");
    assert!(!shown.contains(SECRET), "{shown}");
    assert!(!shown.contains(&SECRET[..12]), "{shown}");

    let mut other = Fingerprints::new([0x11u8; 32]);
    other
        .register(LEASE, &mut SECRET.as_bytes().to_vec())
        .unwrap();
    // A digest under another key does not match this one's.
    assert_ne!(
        other.span_digest(SECRET.as_bytes()),
        d.fingerprints().span_digest(SECRET.as_bytes())
    );
}

// ---- the raw and encoded fixtures -------------------------------------------

#[test]
fn the_secret_is_found_raw_at_its_exact_span() {
    let (d, _) = detector();
    let line = format!("token={SECRET} done\n");
    let scan = d.scan(line.as_bytes());
    let f = only(&scan);
    assert_eq!(f.encoding, Encoding::Raw);
    assert_eq!(f.at, "token=".len() as u64);
    assert_eq!(f.len, SECRET.len() as u64);
}

#[test]
fn the_secret_is_found_under_every_normalized_form() {
    let (d, _) = detector();
    for (name, body, encodings) in [
        (
            "base64",
            b64(SECRET),
            vec![Encoding::Base64, Encoding::Base64Url],
        ),
        (
            "base64url",
            b64url(SECRET),
            vec![Encoding::Base64, Encoding::Base64Url],
        ),
        ("hex", hex(SECRET), vec![Encoding::Hex]),
        ("percent", percent(SECRET), vec![Encoding::Percent]),
    ] {
        let line = format!("v:{body}\n");
        let scan = d.scan(line.as_bytes());
        let f = only(&scan);
        assert!(
            encodings.contains(&f.encoding),
            "{name}: found through {:?}",
            f.encoding
        );
        // The span covers the encoded bytes in the log, not the decoded ones.
        let at = f.at as usize;
        let len = f.len as usize;
        assert!(at >= 2 && at + len <= line.len(), "{name}: span {at}+{len}");
        assert!(
            len >= SECRET.len(),
            "{name}: an encoded span is at least as long as the secret"
        );
    }
}

#[test]
fn a_json_escaped_secret_is_found() {
    let (d, _) = detector();
    // A JSON writer that escaped the separators inside the value.
    let escaped = SECRET.replace('-', "\\u002d");
    assert!(escaped.contains("\\u002d"));
    let line = format!("{{\"token\":\"{escaped}\"}}\n");
    let scan = d.scan(line.as_bytes());
    let f = only(&scan);
    assert_eq!(f.encoding, Encoding::JsonEscape);
}

/// Known limit, recorded in ADR 0006: a candidate run stops at a space or a
/// quote, so a registered secret that contains one and is logged as a JSON
/// string is not attributed. This pins the documented miss.
#[test]
fn a_json_escaped_secret_with_a_space_is_a_known_unattributed_limit() {
    let spaced = "pa ss\"word-7f3a9c21d4e6b8a05c1f2e3d4b5a6978";
    let mut fp = Fingerprints::new(KEY);
    let mut secret = spaced.as_bytes().to_vec();
    fp.register(LEASE, &mut secret).unwrap();
    let d = Detector::new(fp);
    let escaped = spaced.replace('"', "\\\"");
    let line = format!("{{\"token\":\"{escaped}\"}}\n");
    assert!(line.contains("pa ss\\\"word"));
    assert_eq!(d.scan(line.as_bytes()).attributable().count(), 0);
    // The same secret logged raw is still found.
    let raw = format!("token={spaced} done\n");
    assert_eq!(d.scan(raw.as_bytes()).attributable().count(), 1);
}

#[test]
fn a_secret_cut_by_a_newline_is_found_as_a_split() {
    let (d, _) = detector();
    let (head, tail) = SECRET.split_at(17);
    let line = format!("key={head}\n{tail} after\n");
    let scan = d.scan(line.as_bytes());
    let f = only(&scan);
    assert_eq!(f.encoding, Encoding::Split);
    assert_eq!(f.at, 4);
    // The span covers the newline the writer put in the middle of it.
    assert_eq!(f.len, SECRET.len() as u64 + 1);
}

#[test]
fn a_secret_split_and_then_base64_encoded_is_found_at_depth_two() {
    let (d, _) = detector();
    let encoded = b64(SECRET);
    let (head, tail) = encoded.split_at(20);
    let line = format!("b64:{head}\n{tail}\n");
    let scan = d.scan(line.as_bytes());
    let f = only(&scan);
    assert!(
        matches!(f.encoding, Encoding::Base64 | Encoding::Base64Url),
        "{scan:?}"
    );
}

#[test]
fn a_match_across_a_chunk_boundary_needs_only_the_declared_overlap() {
    let (d, _) = detector();
    let stream = format!("{}key={SECRET} tail\n", "x".repeat(100));
    let cut = 100 + 4 + 10;
    // Each chunk alone holds a fragment, so neither finds anything.
    assert_eq!(d.scan(&stream.as_bytes()[..cut]).findings, vec![]);
    assert_eq!(d.scan(&stream.as_bytes()[cut..]).findings, vec![]);
    // The overlap ADR 0006 declares is MAX_MATCH_BYTES. Carrying it finds the
    // match whole, and the offset is relative to what was scanned.
    let from = cut.saturating_sub(MAX_MATCH_BYTES);
    let scan = d.scan(&stream.as_bytes()[from..]);
    let f = only(&scan);
    assert_eq!(f.at + from as u64, 104);
}

#[test]
fn scanning_is_deterministic() {
    let (d, _) = detector();
    let line = format!("a={SECRET} b={} c={}\n", b64(SECRET), hex(SECRET));
    assert_eq!(d.scan(line.as_bytes()), d.scan(line.as_bytes()));
    assert_eq!(d.scan(line.as_bytes()).attributable().count(), 3);
}

// ---- the bounds -------------------------------------------------------------

#[test]
fn an_oversize_record_is_scanned_raw_and_declared_outside_normalization() {
    let (d, _) = detector();
    let mut line = String::new();
    line.push_str("pad=");
    line.push_str(&"x".repeat(MAX_RECORD_BYTES));
    line.push_str(&b64(SECRET));
    line.push('\n');
    let scan = d.scan(line.as_bytes());
    assert!(
        scan.incomplete
            .iter()
            .any(|i| matches!(i, Incomplete::OversizeRecord { .. })),
        "{:?}",
        scan.incomplete
    );
    // The encoded copy inside it is not decoded, so it is not found.
    assert_eq!(scan.attributable().count(), 0);
    // The same record with the secret in the clear is still found: the raw
    // layer does not stop at the record bound.
    let raw = format!("pad={}{SECRET}\n", "x".repeat(MAX_RECORD_BYTES));
    assert_eq!(d.scan(raw.as_bytes()).attributable().count(), 1);
}

#[test]
fn an_oversize_token_is_declared_and_not_decoded() {
    let (d, _) = detector();
    let token = "A".repeat(MAX_MATCH_BYTES * MAX_EXPANSION + 1);
    let scan = d.scan(format!("v={token}\n").as_bytes());
    assert!(
        scan.incomplete
            .iter()
            .any(|i| matches!(i, Incomplete::OversizeToken { .. })),
        "{:?}",
        scan.incomplete
    );
}

#[test]
fn a_batch_over_the_bound_is_truncated_and_says_so() {
    let (d, _) = detector();
    let mut big = vec![b'x'; MAX_BATCH_BYTES];
    big.extend_from_slice(format!("key={SECRET}\n").as_bytes());
    let scan = d.scan(&big);
    assert_eq!(scan.scanned_bytes, MAX_BATCH_BYTES as u64);
    assert_eq!(
        scan.incomplete
            .iter()
            .filter(|i| matches!(i, Incomplete::BatchTruncated { .. }))
            .count(),
        1
    );
    // The part past the bound was not scanned, and nothing claims it was.
    assert_eq!(scan.attributable().count(), 0);
}

#[test]
fn the_expansion_budget_is_bounded_and_declared() {
    let (d, _) = detector();
    // Many decodable tokens in a small input: hex and base64 at four
    // alignments add up past four times the input, which is where ADR 0006
    // stops.
    let token = "A".repeat(32);
    let line = std::iter::repeat_n(token.as_str(), 64)
        .collect::<Vec<_>>()
        .join(" ");
    let scan = d.scan(line.as_bytes());
    assert!(
        scan.incomplete.contains(&Incomplete::ExpansionCapped),
        "{:?}",
        scan.incomplete
    );
}

// ---- the unattributed layers ------------------------------------------------

#[test]
fn fingerprints_alone_never_produce_an_unattributed_finding() {
    let (d, _) = detector();
    let line = format!("aws=AKIAIOSFODNN7EXAMPLE random={}\n", "Zq3".repeat(16));
    assert_eq!(d.scan(line.as_bytes()).findings, vec![]);
}

#[test]
fn a_vendor_shape_and_a_high_entropy_token_are_unattributed() {
    let (fp, _) = fingerprints();
    let d = Detector::new(fp)
        .with_vendor_patterns()
        .with_entropy(EntropyRule::default());
    let scan = d.scan(b"aws=AKIAIOSFODNN7EXAMPLE\n");
    assert_eq!(scan.findings.len(), 1);
    assert_eq!(
        scan.findings[0].attribution,
        Attribution::Unattributed(Unattributed::VendorPattern("aws-access-key-id"))
    );
    assert_eq!(scan.findings[0].attribution.lease(), None);

    let token = "Zq3Xv9Lp2Mw8Kd4Nr6Tb1Hy5Jc7Fg0Se";
    let scan = d.scan(format!("blob={token}\n").as_bytes());
    assert_eq!(
        scan.findings
            .iter()
            .map(|f| f.attribution)
            .collect::<Vec<_>>(),
        vec![Attribution::Unattributed(Unattributed::Entropy)]
    );
}

#[test]
fn a_benign_shape_and_a_listed_token_are_not_reported() {
    let (fp, _) = fingerprints();
    let mut d = Detector::new(fp)
        .with_vendor_patterns()
        .with_entropy(EntropyRule::default());
    // A git object id is high entropy and routinely benign.
    let sha = "9e107d9d372bb6826bd81d3542a419d6f0b1e4f3bd8f9a2c71e4d3c5a6b7c8d9";
    assert_eq!(
        d.scan(format!("commit={sha}\n").as_bytes()).findings,
        vec![]
    );
    let token = "Zq3Xv9Lp2Mw8Kd4Nr6Tb1Hy5Jc7Fg0Se";
    assert_eq!(d.scan(format!("v={token}\n").as_bytes()).findings.len(), 1);
    d.allow_benign(token.as_bytes());
    assert_eq!(d.scan(format!("v={token}\n").as_bytes()).findings, vec![]);
}

#[test]
fn an_attributed_hit_wins_over_a_guess_at_the_same_bytes() {
    let (fp, _) = fingerprints();
    let d = Detector::new(fp)
        .with_vendor_patterns()
        .with_entropy(EntropyRule::default());
    // The planted secret also has a vendor shape. One incident, attributed.
    let scan = d.scan(format!("key={SECRET}\n").as_bytes());
    assert_eq!(scan.findings.len(), 1, "{scan:?}");
    assert_eq!(scan.findings[0].attribution, Attribution::KnownLease(LEASE));
}
