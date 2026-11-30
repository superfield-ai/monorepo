// log_pipeline/detect.rs — the leak detector the monitor scans with, and the
// redactor the public stream is published through.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/08-telemetry-anomaly.md ("Log capture,
//     detection, and public redaction")
//   - ccsd/docs/adr/0006-monitoring.md (the bounds, the normalization set, and
//     what a fingerprint is)
//
// What this file is, and is not. It is the bounded detector and the byte-exact
// redactor fastenv needs to keep a credential out of the public stream, plus
// the span mapping that makes a match in a normalized view removable from the
// raw bytes it came from. It is not CCSD's monitor: incident storage, provider
// revocation, the denial latch and the freeze live there
// (`ccsd/docs/adr/0006-monitoring.md`, feature `ccsd-container-log-adapter`).
//
// Rules this file keeps:
//   - A registered secret is held only as a keyed digest. The plaintext is
//     consumed by `register` and never stored, logged, or put in a match. A
//     match carries the digest and the lease id, never an excerpt.
//   - The bounds are the ADR's: matches up to 4 KiB, a record up to 64 KiB,
//     normalization depth two, expanded bytes at most four times the input. A
//     secret or a record outside them is named as incomplete coverage, never
//     silently skipped.
//   - Redaction is a pure, deterministic function of (input, fingerprint set,
//     version), so a crash between publication and its durable cursor can
//     re-publish the same bytes.
//   - `anomaly::scrub` is the pattern layer. It is not rewritten here: the
//     repository's contribution rule (`docs/engineering-strategy.md` section 3)
//     links `anomaly` for the scrub, and `fastenv = ["anomaly"]` in
//     `scripts/product-deps.toml` is that link. This file adds only what scrub
//     cannot do: find a *known lease's* secret under encoding and splitting,
//     and map the hit back to a raw byte span.

use std::collections::{BTreeMap, BTreeSet};

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::Sha256;

/// The longest match the detector declares it can find (ADR 0006). It is also
/// how much of the end of a publishable range the pipeline holds back, so a
/// secret can never straddle the publication cut.
pub const MAX_MATCH_BYTES: usize = 4096;
/// The shortest secret worth fingerprinting. A shorter one is declared as
/// incomplete coverage rather than matched: every 4-byte window of ordinary
/// output would be a candidate.
pub const MIN_MATCH_BYTES: usize = 8;
/// One record (ADR 0006).
pub const MAX_RECORD_BYTES: usize = 64 * 1024;
/// Expanded bytes are at most this multiple of the input (ADR 0006).
pub const MAX_EXPANSION: usize = 4;
/// Normalization depth (ADR 0006): whitespace removal and then one decoding.
pub const NORMALIZATION_DEPTH: usize = 2;
/// The version of this transformation. Public offsets are comparable only
/// within one version, because redaction changes byte lengths.
pub const REDACTION_VERSION: &str = "fastenv-redact-1";
/// What replaces a match. Same marker `anomaly::scrub` uses.
pub const REDACTED: &str = "[redacted]";

/// How many leading bytes the candidate filter digests. A window is only
/// digested at full length when its first `PREFIX_BYTES` already match a
/// registered secret's prefix digest, which turns the scan from
/// `O(input x lengths x length)` into `O(input x 8)` on ordinary output.
const PREFIX_BYTES: usize = 8;
const TAG_PREFIX: u8 = 1;
const TAG_FULL: u8 = 2;

/// Bytes an encoded secret is made of. `=` is not one: it separates a name
/// from its value far more often than it pads base64, so a candidate ends at
/// the first `=` and then takes any run of `=` after it as padding.
fn body_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'.' | b'%')
}

/// Why `register` would not fingerprint a secret. Each is declared coverage
/// the detector does not have, never a silent omission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    /// Shorter than [`MIN_MATCH_BYTES`].
    TooShort { lease: String, len: usize },
    /// Longer than [`MAX_MATCH_BYTES`].
    Oversize { lease: String, len: usize },
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegisterError::TooShort { lease, len } => write!(
                f,
                "secret-too-short: lease {lease} is {len} bytes, under the {MIN_MATCH_BYTES} byte floor"
            ),
            RegisterError::Oversize { lease, len } => write!(
                f,
                "secret-oversize: lease {lease} is {len} bytes, over the {MAX_MATCH_BYTES} byte declared maximum match"
            ),
        }
    }
}

impl std::error::Error for RegisterError {}

/// The known leases, as keyed digests. The plaintext never enters this type's
/// state: `register` digests it and drops it.
///
/// ADR 0006's non-claim stands and is not weakened here: a keyed digest of a
/// low-entropy secret is not claimed to be unbrute-forceable. The key only
/// keeps the digest set from being a ready-made rainbow table for anything that
/// reads the process's memory or a serialized copy.
#[derive(Clone)]
pub struct Fingerprints {
    key: [u8; 32],
    /// Keyed digest of the first [`PREFIX_BYTES`] of each registered secret.
    prefix: BTreeSet<[u8; 32]>,
    /// Secret length to (keyed digest of the whole secret -> lease id).
    by_len: BTreeMap<usize, BTreeMap<[u8; 32], String>>,
    /// Leases whose secret is outside the bounds, so coverage is incomplete.
    declared_gaps: Vec<String>,
}

impl std::fmt::Debug for Fingerprints {
    /// Never prints the key or the digests.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fingerprints")
            .field("leases", &self.len())
            .field("lengths", &self.by_len.len())
            .field("declared_gaps", &self.declared_gaps.len())
            .finish()
    }
}

impl Fingerprints {
    /// A set keyed by `key`. The operator supplies the key; CCSD supplies the
    /// leases (`ccsd-container-log-adapter`).
    pub fn new(key: [u8; 32]) -> Fingerprints {
        Fingerprints {
            key,
            prefix: BTreeSet::new(),
            by_len: BTreeMap::new(),
            declared_gaps: Vec::new(),
        }
    }

    /// Fingerprint one lease's secret. `secret` is read once and not kept.
    pub fn register(&mut self, lease: &str, secret: &[u8]) -> Result<String, RegisterError> {
        if secret.len() < MIN_MATCH_BYTES {
            self.declared_gaps
                .push(format!("secret-too-short: lease {lease}"));
            return Err(RegisterError::TooShort {
                lease: lease.to_owned(),
                len: secret.len(),
            });
        }
        if secret.len() > MAX_MATCH_BYTES {
            self.declared_gaps
                .push(format!("secret-oversize: lease {lease}"));
            return Err(RegisterError::Oversize {
                lease: lease.to_owned(),
                len: secret.len(),
            });
        }
        self.prefix
            .insert(self.keyed(TAG_PREFIX, &secret[..PREFIX_BYTES]));
        let digest = self.keyed(TAG_FULL, secret);
        self.by_len
            .entry(secret.len())
            .or_default()
            .insert(digest, lease.to_owned());
        Ok(hex::encode(digest))
    }

    pub fn len(&self) -> usize {
        self.by_len.values().map(BTreeMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.by_len.is_empty()
    }

    /// Coverage this set declares it does not have.
    pub fn declared_gaps(&self) -> &[String] {
        &self.declared_gaps
    }

    fn keyed(&self, tag: u8, data: &[u8]) -> [u8; 32] {
        // HMAC-SHA256, imported rather than written here ("Buy versus build",
        // step 5: a cryptographic primitive is inert computation).
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key)
            .expect("HMAC-SHA256 takes a key of any length");
        mac.update(&[tag]);
        mac.update(data);
        let out = mac.finalize().into_bytes();
        let mut d = [0u8; 32];
        d.copy_from_slice(&out);
        d
    }

    /// Scan `input` for registered secrets, through every normalized view.
    pub fn scan(&self, input: &[u8]) -> Scan {
        let mut out = Scan::default();
        if input.len() > MAX_RECORD_BYTES {
            out.incomplete.push(format!(
                "record-oversize: {} bytes over the {MAX_RECORD_BYTES} byte record bound",
                input.len()
            ));
        }
        for g in &self.declared_gaps {
            out.incomplete.push(g.clone());
        }
        if self.by_len.is_empty() {
            return out;
        }
        let views = views(input, &mut out.incomplete);
        out.views = views.len();
        for v in &views {
            let n = v.bytes.len();
            if n < MIN_MATCH_BYTES {
                continue;
            }
            for i in 0..=(n - PREFIX_BYTES) {
                out.bytes_hashed += PREFIX_BYTES as u64;
                if !self
                    .prefix
                    .contains(&self.keyed(TAG_PREFIX, &v.bytes[i..i + PREFIX_BYTES]))
                {
                    continue;
                }
                for (&l, by_digest) in &self.by_len {
                    if i + l > n {
                        continue;
                    }
                    out.bytes_hashed += l as u64;
                    let d = self.keyed(TAG_FULL, &v.bytes[i..i + l]);
                    if let Some(lease) = by_digest.get(&d) {
                        out.matches.push(Match {
                            start: v.map[i],
                            end: v.end[i + l - 1],
                            fingerprint: hex::encode(d),
                            lease: lease.clone(),
                            layers: v.layers.clone(),
                        });
                    }
                }
            }
        }
        out.matches.sort_by(|a, b| {
            (a.start, a.end, &a.fingerprint).cmp(&(b.start, b.end, &b.fingerprint))
        });
        out.matches
            .dedup_by(|a, b| a.start == b.start && a.end == b.end);
        out
    }
}

/// One hit, as a span of the *input* bytes. It carries no excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Byte offset in the input where the removable span starts.
    pub start: usize,
    /// One past its last byte.
    pub end: usize,
    /// Hex of the keyed digest. Stable across runs with the same key.
    pub fingerprint: String,
    pub lease: String,
    /// Which normalized view found it, for example `raw`, `whitespace+base64`.
    pub layers: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    pub matches: Vec<Match>,
    /// Recorded, not hidden: chapter 8's efficiency evidence asks for the
    /// monitor's cost.
    pub bytes_hashed: u64,
    pub views: usize,
    /// Every reason this scan does not cover its input completely.
    pub incomplete: Vec<String>,
}

/// One normalized view of the input, with each of its bytes mapped back to the
/// input span it came from, so a match can be spliced out of the raw bytes.
struct View {
    bytes: Vec<u8>,
    /// Input offset each view byte starts at.
    map: Vec<usize>,
    /// One past the last input byte each view byte came from.
    end: Vec<usize>,
    layers: String,
}

/// Where a decoding is attempted: a maximal run of [`body_byte`], plus any
/// `=` padding after it, at least [`MIN_MATCH_BYTES`] long. Splitting at `=`
/// is what makes `key=<base64>` decodable: the whole run including `key=`
/// decodes as nothing.
fn candidates(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !body_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let s = i;
        while i < bytes.len() && body_byte(bytes[i]) {
            i += 1;
        }
        let mut e = i;
        while e < bytes.len() && bytes[e] == b'=' {
            e += 1;
        }
        if e - s >= MIN_MATCH_BYTES {
            out.push((s, e));
        }
    }
    out
}

/// One bounded decoding of a token run: its name, the decoded bytes, and for
/// each decoded byte the `[start, end)` span of the run it came from.
type Decoding = (&'static str, Vec<u8>, Vec<(usize, usize)>);

/// Decode `run` every bounded way, returning the decoded bytes and, for each
/// decoded byte, the `[start, end)` span of `run` it came from.
fn decodings(run: &[u8]) -> Vec<Decoding> {
    let mut out: Vec<Decoding> = Vec::new();

    // base64, standard and url-safe, padded and not. One decoded byte belongs
    // to its four-character group, so the span is the whole group: removing it
    // removes the character that carried the byte.
    let text = run;
    for (name, decoded) in [
        ("base64", STANDARD.decode(text).ok()),
        ("base64", STANDARD_NO_PAD.decode(text).ok()),
        ("base64url", URL_SAFE.decode(text).ok()),
        ("base64url", URL_SAFE_NO_PAD.decode(text).ok()),
    ] {
        let Some(d) = decoded else { continue };
        if d.len() < MIN_MATCH_BYTES || out.iter().any(|(_, prev, _)| *prev == d) {
            continue;
        }
        let spans = (0..d.len())
            .map(|k| {
                let g = ((k / 3) * 4).min(run.len() - 1);
                (g, (g + 4).min(run.len()))
            })
            .collect();
        out.push((name, d, spans));
    }

    // hex, lower or upper, even length.
    if run.len() >= MIN_MATCH_BYTES * 2
        && run.len().is_multiple_of(2)
        && run.iter().all(u8::is_ascii_hexdigit)
    {
        if let Ok(d) = hex::decode(run) {
            if d.len() >= MIN_MATCH_BYTES {
                let spans = (0..d.len()).map(|k| (2 * k, 2 * k + 2)).collect();
                out.push(("hex", d, spans));
            }
        }
    }

    // percent encoding, one pass.
    if run.contains(&b'%') {
        let mut d = Vec::with_capacity(run.len());
        let mut spans = Vec::with_capacity(run.len());
        let mut i = 0;
        while i < run.len() {
            if run[i] == b'%' && i + 2 < run.len() {
                let hi = (run[i + 1] as char).to_digit(16);
                let lo = (run[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    d.push((hi * 16 + lo) as u8);
                    spans.push((i, i + 3));
                    i += 3;
                    continue;
                }
            }
            d.push(run[i]);
            spans.push((i, i + 1));
            i += 1;
        }
        if d.len() >= MIN_MATCH_BYTES && d != run {
            out.push(("percent", d, spans));
        }
    }
    out
}

/// Every view of `input` the detector scans, within the expansion bound.
/// Depth one is the bytes as they are and the bytes with whitespace removed.
/// Depth two is one decoding of a token run of either.
fn views(input: &[u8], incomplete: &mut Vec<String>) -> Vec<View> {
    let budget = input.len().saturating_mul(MAX_EXPANSION);
    let mut used = 0usize;
    let mut capped = false;

    let identity = View {
        bytes: input.to_vec(),
        map: (0..input.len()).collect(),
        end: (1..=input.len()).collect(),
        layers: "raw".to_owned(),
    };
    used += identity.bytes.len();

    let mut ws = View {
        bytes: Vec::new(),
        map: Vec::new(),
        end: Vec::new(),
        layers: "whitespace".to_owned(),
    };
    for (i, b) in input.iter().enumerate() {
        if b.is_ascii_whitespace() {
            continue;
        }
        ws.bytes.push(*b);
        ws.map.push(i);
        ws.end.push(i + 1);
    }
    used += ws.bytes.len();

    let mut out = Vec::new();
    // Depth two: decode the token runs of each depth-one view. `base.layers`
    // plus one decoding is `NORMALIZATION_DEPTH` transformations at most.
    for base in [&identity, &ws] {
        for (s, e) in candidates(&base.bytes) {
            for (name, decoded, spans) in decodings(&base.bytes[s..e]) {
                if used + decoded.len() > budget {
                    capped = true;
                    continue;
                }
                used += decoded.len();
                let map = spans
                    .iter()
                    .map(|(a, _)| base.map[s + *a])
                    .collect::<Vec<_>>();
                let end = spans
                    .iter()
                    .map(|(_, b)| base.end[s + b.saturating_sub(1).min(e - s - 1)])
                    .collect::<Vec<_>>();
                out.push(View {
                    bytes: decoded,
                    map,
                    end,
                    layers: format!("{}+{name}", base.layers),
                });
            }
        }
    }
    if capped {
        incomplete.push(format!(
            "expansion-capped: decoding stopped at {MAX_EXPANSION}x the input"
        ));
    }
    out.push(identity);
    out.push(ws);
    debug_assert!(out
        .iter()
        .all(|v| v.layers.split('+').count() <= NORMALIZATION_DEPTH));
    out
}

/// The public redactor: every registered lease's secret removed from the raw
/// bytes, then `anomaly::scrub`'s pattern and key layers over what is left.
#[derive(Debug, Clone)]
pub struct Redactor {
    version: String,
    fingerprints: Fingerprints,
}

/// What publication writes, and what it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    pub text: String,
    /// The spans removed, as input offsets. No excerpt.
    pub matches: Vec<Match>,
    pub incomplete: Vec<String>,
    pub bytes_hashed: u64,
}

impl Redactor {
    pub fn new(fingerprints: Fingerprints) -> Redactor {
        Redactor {
            version: REDACTION_VERSION.to_owned(),
            fingerprints,
        }
    }

    /// A redactor whose version string says what it is. Public offsets are only
    /// comparable within one version.
    pub fn with_version(version: &str, fingerprints: Fingerprints) -> Redactor {
        Redactor {
            version: version.to_owned(),
            fingerprints,
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn fingerprints(&self) -> &Fingerprints {
        &self.fingerprints
    }

    /// Scan without redacting. This is what a monitor's detector does.
    pub fn scan(&self, input: &[u8]) -> Scan {
        self.fingerprints.scan(input)
    }

    /// Redact `input`. Deterministic in `(input, fingerprints, version)`, so a
    /// republication after a crash writes the same bytes.
    pub fn redact(&self, input: &[u8]) -> Redacted {
        let scan = self.fingerprints.scan(input);
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for m in &scan.matches {
            match merged.last_mut() {
                Some(last) if m.start <= last.1 => last.1 = last.1.max(m.end),
                _ => merged.push((m.start, m.end)),
            }
        }
        let mut bytes = Vec::with_capacity(input.len());
        let mut at = 0usize;
        for (s, e) in &merged {
            let s = (*s).min(input.len());
            let e = (*e).min(input.len()).max(s);
            if s > at {
                bytes.extend_from_slice(&input[at..s]);
            }
            bytes.extend_from_slice(REDACTED.as_bytes());
            at = e.max(at);
        }
        if at < input.len() {
            bytes.extend_from_slice(&input[at..]);
        }
        // Invalid UTF-8 becomes the replacement character before the pattern
        // layer runs. That is a conservative transform, and the public stream
        // is text (`backend::LogChunk::text`).
        let text = scrub_all(&String::from_utf8_lossy(&bytes));
        Redacted {
            text,
            matches: scan.matches,
            incomplete: scan.incomplete,
            bytes_hashed: scan.bytes_hashed,
        }
    }
}

/// The pattern layer over a text of any length. `anomaly::scrub::scrub_str`
/// answers one marker for a text over the record bound, and a publication reads
/// far more than one record, so a longer text is scrubbed in pieces of at most
/// that bound, each ending at a line end or else at white space. Private key
/// blocks are removed first, because they span lines. A run with no white space
/// that is longer than a record is one piece, and the scrub replaces it whole.
fn scrub_all(text: &str) -> String {
    use anomaly::scrub::scrub_str;
    if text.len() <= MAX_RECORD_BYTES {
        return scrub_str(text);
    }
    let text = without_key_blocks(text);
    let mut rest = text.as_str();
    let mut out = String::with_capacity(rest.len());
    while rest.len() > MAX_RECORD_BYTES {
        let window = &rest.as_bytes()[..MAX_RECORD_BYTES];
        let cut = window
            .iter()
            .rposition(|b| *b == b'\n')
            .or_else(|| window.iter().rposition(u8::is_ascii_whitespace))
            .or_else(|| {
                rest.as_bytes()[MAX_RECORD_BYTES..]
                    .iter()
                    .position(u8::is_ascii_whitespace)
                    .map(|p| MAX_RECORD_BYTES + p)
            })
            .map_or(rest.len(), |p| p + 1);
        out.push_str(&scrub_str(&rest[..cut]));
        rest = &rest[cut..];
    }
    out.push_str(&scrub_str(rest));
    out
}

/// `text` with every PEM private key block replaced, through its end line, or
/// through the end of the text when it has none.
fn without_key_blocks(text: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let after = &rest[start + BEGIN.len()..];
        let private = after
            .find("-----")
            .is_some_and(|label| after[..label].contains("PRIVATE KEY"));
        if !private {
            out.push_str(&rest[..start + BEGIN.len()]);
            rest = after;
            continue;
        }
        let end = after
            .find("-----END ")
            .and_then(|e| {
                after[e + 9..]
                    .find("-----")
                    .map(|n| start + BEGIN.len() + e + 9 + n + 5)
            })
            .unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        out.push_str(REDACTED);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7u8; 32];

    #[test]
    fn a_text_over_the_record_bound_keeps_its_output_and_loses_its_credentials() {
        let r = Redactor::new(Fingerprints::new(KEY));
        let lines: String = (0..20_000).map(|i| format!("line {i:05}\n")).collect();
        assert!(lines.len() > 3 * MAX_RECORD_BYTES);
        assert_eq!(r.redact(lines.as_bytes()).text, lines);
        // A key block lies over the first piece's end, a token near the end.
        let head = &lines[..(MAX_RECORD_BYTES / 11 - 1) * 11];
        let body = "c2VjcmV0a2V5Ym9keQ\n".repeat(20);
        let input = format!(
            "{head}-----BEGIN PRIVATE KEY-----\n{body}-----END PRIVATE KEY-----\n{lines}password=hunter2\n"
        );
        let out = r.redact(input.as_bytes()).text;
        assert!(out.starts_with(head), "the output before the key is kept");
        assert!(!out.contains("c2VjcmV0"), "no key body is left");
        assert!(!out.contains("hunter2"), "no named value is left");
        assert!(out.contains(&lines), "the output after the key is kept");
        // Invalid bytes grow when read as text.
        let bad = [&[0xffu8; 10_000][..], b"\n"].concat().repeat(8);
        assert_eq!(r.redact(&bad).text.matches('\n').count(), 8);
    }
    const SECRET: &str = "sk-live-7f3a9c21d4e6b8a05c1f2e3d4b5a6978";

    fn set() -> Fingerprints {
        let mut f = Fingerprints::new(KEY);
        f.register("lease-1", SECRET.as_bytes()).expect("register");
        f
    }

    #[test]
    fn a_registered_secret_is_kept_only_as_a_keyed_digest() {
        let f = set();
        // Nothing in the debug form, the digest set or the lease map is the
        // plaintext. The only way to recognise it is to digest it again.
        let shown = format!("{f:?}");
        assert!(!shown.contains(SECRET), "{shown}");
        assert_eq!(f.len(), 1);
        let mut other = Fingerprints::new([9u8; 32]);
        let d1 = {
            let mut a = Fingerprints::new(KEY);
            a.register("lease-1", SECRET.as_bytes()).unwrap()
        };
        let d2 = other.register("lease-1", SECRET.as_bytes()).unwrap();
        assert_ne!(d1, d2, "the digest depends on the key");
    }

    #[test]
    fn the_bounds_are_declared_not_silently_skipped() {
        let mut f = Fingerprints::new(KEY);
        assert_eq!(
            f.register("short", b"abc"),
            Err(RegisterError::TooShort {
                lease: "short".to_owned(),
                len: 3
            })
        );
        let big = vec![b'a'; MAX_MATCH_BYTES + 1];
        assert_eq!(
            f.register("big", &big),
            Err(RegisterError::Oversize {
                lease: "big".to_owned(),
                len: MAX_MATCH_BYTES + 1
            })
        );
        assert_eq!(f.declared_gaps().len(), 2);
        // Those declared gaps travel with every scan the set does.
        let scan = f.scan(b"nothing here");
        assert!(scan
            .incomplete
            .iter()
            .any(|r| r.starts_with("secret-too-short")));
        assert!(scan
            .incomplete
            .iter()
            .any(|r| r.starts_with("secret-oversize")));
    }

    #[test]
    fn a_plain_encoded_and_split_secret_are_all_found_and_all_removed() {
        let r = Redactor::new(set());
        let b64 = STANDARD.encode(SECRET);
        let hexed = hex::encode(SECRET);
        let split = format!("{}\n{}", &SECRET[..9], &SECRET[9..]);
        let pct: String = SECRET
            .bytes()
            .map(|b| format!("%{:02x}", b))
            .collect::<Vec<_>>()
            .join("");
        for (what, body) in [
            ("plain", SECRET.to_owned()),
            ("base64", b64),
            ("hex", hexed),
            ("newline-split", split),
            ("percent", pct),
        ] {
            let line = format!("step output: key={body} done\n");
            let scan = r.scan(line.as_bytes());
            assert!(
                !scan.matches.is_empty(),
                "{what} was not detected in {line:?}"
            );
            assert_eq!(scan.matches[0].lease, "lease-1");
            let out = r.redact(line.as_bytes());
            assert!(
                !out.text.contains(SECRET),
                "{what}: the plain secret survived redaction: {:?}",
                out.text
            );
            assert!(
                !out.text.contains(&body[..body.len().min(24)]),
                "{what}: the encoded form survived redaction: {:?}",
                out.text
            );
            assert!(out.text.contains("step output:"), "{what}: {:?}", out.text);
            assert!(out.text.contains(REDACTED), "{what}: {:?}", out.text);
        }
    }

    #[test]
    fn redaction_is_deterministic_and_leaves_ordinary_output_alone() {
        let r = Redactor::new(set());
        let line = b"compiling 41 crates, 0 warnings, elapsed 12.4s\n";
        let a = r.redact(line);
        let b = r.redact(line);
        assert_eq!(a, b);
        assert_eq!(a.text, String::from_utf8_lossy(line));
        assert!(a.matches.is_empty());
    }

    #[test]
    fn the_pattern_layer_is_anomalys_scrub_and_is_not_rewritten() {
        let r = Redactor::new(Fingerprints::new(KEY));
        // No lease is registered, so every removal here is scrub's.
        let out = r.redact(b"Authorization: Bearer abc.def.ghi\nwrite to ada@example.com\n");
        assert!(!out.text.contains("abc.def.ghi"), "{:?}", out.text);
        assert!(!out.text.contains("ada@example.com"), "{:?}", out.text);
        assert!(out.text.contains(anomaly::scrub::REDACTED));
        assert!(
            out.matches.is_empty(),
            "no lease matched; scrub did the work"
        );
    }

    #[test]
    fn a_match_spans_back_to_the_raw_bytes_it_was_encoded_in() {
        let r = Redactor::new(set());
        let b64 = STANDARD.encode(SECRET);
        let line = format!("x={b64}");
        let scan = r.scan(line.as_bytes());
        let m = scan.matches.first().expect("the encoded secret");
        assert!(m.layers.contains("base64"), "{}", m.layers);
        assert!(m.start >= 2 && m.end <= line.len(), "{m:?}");
        // The span really covers the encoding: removing it removes it.
        let mut spliced = line.clone().into_bytes();
        spliced.splice(m.start..m.end, b"".iter().copied());
        assert!(!String::from_utf8_lossy(&spliced).contains(&b64[4..40]));
    }

    #[test]
    fn the_cost_of_a_scan_is_reported() {
        let r = Redactor::new(set());
        let body = vec![b'x'; 4096];
        let scan = r.scan(&body);
        assert!(scan.bytes_hashed >= 4096 * PREFIX_BYTES as u64 - 64);
        assert!(scan.views >= 2);
    }

    #[test]
    fn an_oversize_record_is_named_as_incomplete_coverage() {
        let r = Redactor::new(set());
        let body = vec![b'x'; MAX_RECORD_BYTES + 1];
        let scan = r.scan(&body);
        assert!(scan
            .incomplete
            .iter()
            .any(|s| s.starts_with("record-oversize")));
    }
}
