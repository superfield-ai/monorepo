//! Out-of-band leak detection: keyed secret fingerprints, vendor key patterns
//! and high-entropy strings, over the normalized forms of ADR 0006.
//!
//! Canonical documents:
//!   - [ADR 0006](../../../docs/adr/0006-monitoring.md) — the source contract,
//!     the bounds, the normalization set and what a fingerprint is
//!   - [ADR 0010](../../../docs/adr/0010-denial-durability-and-fencing.md) —
//!     the denial a known-lease match asks for
//!
//! What this crate is, and is not. It is the detector the privileged log
//! monitor of `ccsd-core` scans a raw batch with. It holds no log, no cursor
//! and no incident: the durable incident store, the cursor, the denial latch
//! and the source freeze are `ccsd_core::monitor`. It never redacts anything
//! either. Redaction belongs to whoever formats a public stream, and CCSD's
//! monitor reads the raw stream *before* that step on purpose (chapter 7,
//! "Audit and log monitoring").
//!
//! Rules this crate keeps, all of them ADR 0006's:
//!
//! * A registered secret is held only as a keyed digest. [`Fingerprints`]
//!   consumes and wipes the plaintext; nothing stores, logs or returns it.
//! * A [`Finding`] carries the digest, the span and the lease. It never
//!   carries the matched material, not even truncated.
//! * The bounds are the ADR's: a match up to [`MAX_MATCH_BYTES`], a record up
//!   to [`MAX_RECORD_BYTES`], a batch up to [`MAX_BATCH_BYTES`],
//!   normalization depth [`NORMALIZATION_DEPTH`] and expanded bytes at most
//!   [`MAX_EXPANSION`] times the input. Anything outside them is named in
//!   [`Scan::incomplete`], never silently skipped.
//! * A match is attributed to a lease only by its fingerprint. A vendor
//!   pattern or an entropy hit is [`Attribution::Unattributed`], which ADR
//!   0006 answers with an incident and a freeze and never with a revocation.
//! * Scanning is a pure function of (input, fingerprints, version), so a
//!   re-scan after a crash finds the same findings at the same spans and the
//!   monitor's deduplication works.
//!
//! The ADR's non-claim stands: a keyed digest of a low-entropy secret is not
//! claimed to be impossible to brute-force. The key only keeps the digest set
//! from being a ready-made table for anything that reads this process.

pub mod normalize;

use std::collections::{BTreeMap, BTreeSet};

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroize;

pub use normalize::Encoding;
use normalize::{candidates, decodings, Budget, Candidate, View};

/// The longest match this detector declares it can find (ADR 0006). It is also
/// the overlap a caller must carry between two chunks of one stream, so a
/// credential cut by a chunk boundary is still seen whole.
pub const MAX_MATCH_BYTES: usize = 4096;
/// The shortest secret worth fingerprinting. Shorter is declared, not matched:
/// every short window of ordinary output would be a candidate.
pub const MIN_MATCH_BYTES: usize = 8;
/// One record (ADR 0006). A longer one is scanned raw and declared as outside
/// the normalization layer.
pub const MAX_RECORD_BYTES: usize = 64 * 1024;
/// One batch (ADR 0006).
pub const MAX_BATCH_BYTES: usize = 1024 * 1024;
/// Expanded bytes are at most this multiple of the input (ADR 0006).
pub const MAX_EXPANSION: usize = 4;
/// Normalization depth (ADR 0006): remove the whitespace, then decode once.
pub const NORMALIZATION_DEPTH: usize = 2;
/// The version of this detector. An incident is deduplicated by source
/// generation, offset and detector version, so this number is part of the
/// monitor's durable identity of an incident: raising it re-scans.
pub const DETECTOR_VERSION: u32 = 1;

/// How many leading bytes the candidate filter digests. A window is digested at
/// full length only when its first [`PREFIX_BYTES`] already match a registered
/// secret's prefix digest.
const PREFIX_BYTES: usize = 8;
const TAG_PREFIX: u8 = 1;
const TAG_FULL: u8 = 2;
const TAG_SPAN: u8 = 3;
/// The signature domain of every digest here, so no fingerprint can be
/// confused with a digest from another part of CCSD.
const DOMAIN: &[u8] = b"ccsd-leak-fingerprint-1";

/// A keyed digest of a secret, or of the bytes a pattern hit covered.
pub type Fingerprint = [u8; 32];

fn keyed(key: &[u8; 32], tag: u8, data: &[u8]) -> Fingerprint {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("hmac takes any key length");
    mac.update(DOMAIN);
    mac.update(&[tag]);
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// Why a secret was not fingerprinted. Each one is coverage the detector
/// declares it does not have, never a silent omission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    /// Shorter than [`MIN_MATCH_BYTES`].
    TooShort { lease: [u8; 16], len: usize },
    /// Longer than [`MAX_MATCH_BYTES`].
    Oversize { lease: [u8; 16], len: usize },
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegisterError::TooShort { len, .. } => write!(
                f,
                "secret-too-short: {len} bytes, under the {MIN_MATCH_BYTES} byte floor"
            ),
            RegisterError::Oversize { len, .. } => write!(
                f,
                "secret-oversize: {len} bytes, over the {MAX_MATCH_BYTES} byte declared maximum match"
            ),
        }
    }
}

impl std::error::Error for RegisterError {}

/// The known leases, as keyed digests. The plaintext never enters this state.
#[derive(Clone)]
pub struct Fingerprints {
    key: [u8; 32],
    /// Keyed digest of the first [`PREFIX_BYTES`] of each registered secret.
    prefix: BTreeSet<Fingerprint>,
    /// Secret length to (keyed digest of the whole secret -> lease id).
    by_len: BTreeMap<usize, BTreeMap<Fingerprint, [u8; 16]>>,
    declared: Vec<RegisterError>,
}

impl std::fmt::Debug for Fingerprints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fingerprints")
            .field("leases", &self.len())
            .field("declared_gaps", &self.declared.len())
            .finish_non_exhaustive()
    }
}

impl Fingerprints {
    /// `key` stays in the monitor process. ADR 0006 restricts fingerprint
    /// material to the monitor, so nothing here is written to a public report.
    pub fn new(key: [u8; 32]) -> Fingerprints {
        Fingerprints {
            key,
            prefix: BTreeSet::new(),
            by_len: BTreeMap::new(),
            declared: Vec::new(),
        }
    }

    /// Fingerprints `secret` for `lease` and wipes the caller's copy. Returns
    /// the fingerprint a match of it will carry.
    pub fn register(
        &mut self,
        lease: [u8; 16],
        secret: &mut [u8],
    ) -> Result<Fingerprint, RegisterError> {
        let len = secret.len();
        let out = if len < MIN_MATCH_BYTES {
            Err(RegisterError::TooShort { lease, len })
        } else if len > MAX_MATCH_BYTES {
            Err(RegisterError::Oversize { lease, len })
        } else {
            let digest = keyed(&self.key, TAG_FULL, secret);
            self.prefix
                .insert(keyed(&self.key, TAG_PREFIX, &secret[..PREFIX_BYTES]));
            self.by_len.entry(len).or_default().insert(digest, lease);
            Ok(digest)
        };
        secret.zeroize();
        if let Err(e) = &out {
            self.declared.push(e.clone());
        }
        out
    }

    /// Leases whose secret is outside the bounds, so coverage is incomplete.
    pub fn declared_gaps(&self) -> &[RegisterError] {
        &self.declared
    }

    pub fn len(&self) -> usize {
        self.by_len.values().map(BTreeMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The digest of a stretch of a log, for a pattern or entropy hit that
    /// names no lease. It is what the incident carries instead of an excerpt.
    pub fn span_digest(&self, bytes: &[u8]) -> Fingerprint {
        keyed(&self.key, TAG_SPAN, bytes)
    }

    fn prefix_known(&self, window: &[u8]) -> bool {
        self.prefix
            .contains(&keyed(&self.key, TAG_PREFIX, &window[..PREFIX_BYTES]))
    }

    fn lookup(&self, window: &[u8]) -> Option<(Fingerprint, [u8; 16])> {
        let d = keyed(&self.key, TAG_FULL, window);
        self.by_len
            .get(&window.len())
            .and_then(|m| m.get(&d))
            .map(|lease| (d, *lease))
    }
}

/// What a finding is attributed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Attribution {
    /// The fingerprint of a known lease's secret. ADR 0006 answers this with
    /// `emergency_stop`, then `durable_revocation`.
    KnownLease([u8; 16]),
    /// A vendor key shape or a high-entropy string, with no lease behind it.
    /// ADR 0006 answers this with an incident and the configured freeze, and
    /// never with a revocation: "do not revoke arbitrary credentials based on
    /// guesswork".
    Unattributed(Unattributed),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Unattributed {
    VendorPattern(&'static str),
    Entropy,
}

impl Attribution {
    pub fn lease(&self) -> Option<[u8; 16]> {
        match self {
            Attribution::KnownLease(l) => Some(*l),
            Attribution::Unattributed(_) => None,
        }
    }
}

/// One hit. It holds where, how long, which digest and which lease — never the
/// bytes that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Offset of the hit in the scanned input.
    pub at: u64,
    /// Length of the input span the hit covers. For an encoded hit this is the
    /// encoded span, which is the stretch of the log the credential occupied.
    pub len: u64,
    pub fingerprint: Fingerprint,
    pub attribution: Attribution,
    pub encoding: Encoding,
}

/// Coverage this scan does not have, stated instead of assumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incomplete {
    /// The input is over [`MAX_BATCH_BYTES`]; only the first that many bytes
    /// were scanned.
    BatchTruncated { scanned: u64, offered: u64 },
    /// A record over [`MAX_RECORD_BYTES`]. It was scanned raw, and left out of
    /// the normalization layer.
    OversizeRecord { at: u64, len: u64 },
    /// A token over `MAX_MATCH_BYTES * MAX_EXPANSION`. Not decoded.
    OversizeToken { at: u64, len: u64 },
    /// The expansion budget of ADR 0006 ran out before every decoding was
    /// tried.
    ExpansionCapped,
    /// A registered secret outside the match bounds.
    SecretOutOfBounds(RegisterError),
}

impl std::fmt::Display for Incomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Incomplete::BatchTruncated { scanned, offered } => {
                write!(f, "batch-truncated: scanned {scanned} of {offered} bytes")
            }
            Incomplete::OversizeRecord { at, len } => {
                write!(f, "oversize-record: {len} bytes at {at} not normalized")
            }
            Incomplete::OversizeToken { at, len } => {
                write!(f, "oversize-token: {len} bytes at {at} not decoded")
            }
            Incomplete::ExpansionCapped => write!(f, "expansion-capped: decoding budget spent"),
            Incomplete::SecretOutOfBounds(e) => write!(f, "{e}"),
        }
    }
}

/// What one scan found and what it could not cover.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scan {
    pub findings: Vec<Finding>,
    pub scanned_bytes: u64,
    pub incomplete: Vec<Incomplete>,
}

impl Scan {
    /// Findings that name a lease. These are the ones that may deny.
    pub fn attributable(&self) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(|f| f.attribution.lease().is_some())
    }
}

/// A vendor key shape. A hit is an incident and a freeze, never a revocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorPattern {
    pub name: &'static str,
    pub prefix: &'static str,
    pub min_len: usize,
}

/// The reviewed starting set. Each is a published key shape with a prefix no
/// ordinary word carries. Adding one is a review, not a configuration change,
/// because a false positive freezes a source.
pub const VENDOR_PATTERNS: &[VendorPattern] = &[
    VendorPattern {
        name: "aws-access-key-id",
        prefix: "AKIA",
        min_len: 20,
    },
    VendorPattern {
        name: "github-token",
        prefix: "ghp_",
        min_len: 36,
    },
    VendorPattern {
        name: "github-token",
        prefix: "gho_",
        min_len: 36,
    },
    VendorPattern {
        name: "github-token",
        prefix: "ghs_",
        min_len: 36,
    },
    VendorPattern {
        name: "github-pat",
        prefix: "github_pat_",
        min_len: 40,
    },
    VendorPattern {
        name: "slack-token",
        prefix: "xoxb-",
        min_len: 24,
    },
    VendorPattern {
        name: "slack-token",
        prefix: "xoxp-",
        min_len: 24,
    },
    VendorPattern {
        name: "openai-key",
        prefix: "sk-live-",
        min_len: 24,
    },
    VendorPattern {
        name: "stripe-key",
        prefix: "sk_live_",
        min_len: 24,
    },
];

/// When a token with no known fingerprint and no vendor shape is still
/// reported. Conservative on purpose: the answer is a freeze, and a freeze
/// never lifts by itself (ADR 0006).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EntropyRule {
    pub min_len: usize,
    /// Shannon entropy per byte, in bits.
    pub min_bits: f64,
}

impl Default for EntropyRule {
    fn default() -> EntropyRule {
        EntropyRule {
            min_len: 32,
            min_bits: 4.0,
        }
    }
}

/// The detector: the fingerprint set, the pattern layer, the entropy rule and
/// the reviewed benign allowlist.
#[derive(Debug, Clone)]
pub struct Detector {
    fingerprints: Fingerprints,
    patterns: Vec<VendorPattern>,
    entropy: Option<EntropyRule>,
    /// Keyed digests of reviewed benign tokens. The allowlist holds no
    /// plaintext either, so a benign-list review does not create a new place
    /// a secret could sit.
    allow: BTreeSet<Fingerprint>,
    /// False only in a defeat run: the decoders and the whitespace split are
    /// off, so only bytes the workload printed raw can match.
    normalize: bool,
}

impl Detector {
    /// Fingerprints only: no pattern layer and no entropy rule. This is the
    /// configuration that can deny, and the only one that ever denies.
    pub fn new(fingerprints: Fingerprints) -> Detector {
        Detector {
            fingerprints,
            patterns: Vec::new(),
            entropy: None,
            allow: BTreeSet::new(),
            normalize: true,
        }
    }

    /// Test-only: switches normalization off, the way a scanner that reads
    /// raw bytes only would behave. It shows what normalization prevents. No
    /// shipped path calls this.
    pub fn without_normalization(mut self) -> Detector {
        self.normalize = false;
        self
    }

    /// Adds the reviewed vendor shapes of [`VENDOR_PATTERNS`].
    pub fn with_vendor_patterns(mut self) -> Detector {
        self.patterns = VENDOR_PATTERNS.to_vec();
        self
    }

    pub fn with_entropy(mut self, rule: EntropyRule) -> Detector {
        self.entropy = Some(rule);
        self
    }

    /// Allows a reviewed benign token. It is stored as a keyed digest.
    pub fn allow_benign(&mut self, token: &[u8]) {
        let d = self.fingerprints.span_digest(token);
        self.allow.insert(d);
    }

    pub fn fingerprints(&self) -> &Fingerprints {
        &self.fingerprints
    }

    pub fn fingerprints_mut(&mut self) -> &mut Fingerprints {
        &mut self.fingerprints
    }

    /// Scans `input`. The offsets in the result are offsets into `input`; the
    /// caller maps them to positions in its stream. A pure function of the
    /// input, the fingerprint set and [`DETECTOR_VERSION`].
    pub fn scan(&self, input: &[u8]) -> Scan {
        let mut out = Scan::default();
        for e in self.fingerprints.declared_gaps() {
            out.incomplete
                .push(Incomplete::SecretOutOfBounds(e.clone()));
        }
        // A source keeps overlap plus range within this cut (log_source.rs read_batch); the report stays for any other caller.
        let input = if input.len() > MAX_BATCH_BYTES {
            out.incomplete.push(Incomplete::BatchTruncated {
                scanned: MAX_BATCH_BYTES as u64,
                offered: input.len() as u64,
            });
            &input[..MAX_BATCH_BYTES]
        } else {
            input
        };
        out.scanned_bytes = input.len() as u64;
        let oversize_records = self.oversize_records(input, &mut out);
        let mut budget = Budget::new(input.len(), MAX_EXPANSION);

        let raw = View::identity(input);
        self.scan_view(&raw, &oversize_records, &mut budget, &mut out);
        let split = if self.normalize {
            View::despaced(input)
        } else {
            None
        };
        if let Some(split) = split {
            self.scan_view(&split, &oversize_records, &mut budget, &mut out);
        }
        // Known limit: a JSON-escaped secret that contains a space or quote is not attributed (ADR 0006).
        if budget.capped {
            out.incomplete.push(Incomplete::ExpansionCapped);
        }
        self.settle(&mut out);
        out
    }

    /// Records every record over [`MAX_RECORD_BYTES`] and returns their spans.
    /// A record is a newline-delimited stretch, which is what a log writes.
    fn oversize_records(&self, input: &[u8], out: &mut Scan) -> Vec<(u64, u64)> {
        let mut spans = Vec::new();
        let mut at = 0usize;
        for end in input
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .map(|(i, _)| i + 1)
            .chain(std::iter::once(input.len()))
        {
            if end <= at {
                continue;
            }
            if end - at > MAX_RECORD_BYTES {
                spans.push((at as u64, (end - at) as u64));
                out.incomplete.push(Incomplete::OversizeRecord {
                    at: at as u64,
                    len: (end - at) as u64,
                });
            }
            at = end;
        }
        spans
    }

    fn in_oversize(spans: &[(u64, u64)], at: u64) -> bool {
        spans.iter().any(|(s, l)| at >= *s && at < s + l)
    }

    fn scan_view(&self, view: &View, oversize: &[(u64, u64)], budget: &mut Budget, out: &mut Scan) {
        self.match_windows(view, view.encoding, out);
        let mut over = Vec::new();
        let cands = candidates(
            view,
            MIN_MATCH_BYTES,
            MAX_MATCH_BYTES * MAX_EXPANSION,
            &mut over,
        );
        for (at, len) in over {
            out.incomplete.push(Incomplete::OversizeToken { at, len });
        }
        for c in cands {
            let (at, _) = view.span(c.from, c.to);
            if Self::in_oversize(oversize, at) {
                continue;
            }
            if view.encoding == Encoding::Raw {
                self.unattributed(view, c, out);
            }
            if !self.normalize {
                continue;
            }
            for decoded in decodings(view, c, MIN_MATCH_BYTES, budget) {
                self.match_windows(&decoded, decoded.encoding, out);
            }
        }
    }

    /// The window scan: one prefix digest per position, a full digest only
    /// where the prefix is already known.
    fn match_windows(&self, view: &View, encoding: Encoding, out: &mut Scan) {
        if self.fingerprints.is_empty() {
            return;
        }
        let lengths: Vec<usize> = self.fingerprints.by_len.keys().copied().collect();
        let bytes = &view.bytes;
        let n = bytes.len();
        let mut i = 0;
        while i + PREFIX_BYTES <= n {
            if !self.fingerprints.prefix_known(&bytes[i..]) {
                i += 1;
                continue;
            }
            let mut step = 1;
            for l in &lengths {
                if i + l > n {
                    continue;
                }
                if let Some((fp, lease)) = self.fingerprints.lookup(&bytes[i..i + l]) {
                    let (at, len) = view.span(i, i + l);
                    out.findings.push(Finding {
                        at,
                        len,
                        fingerprint: fp,
                        attribution: Attribution::KnownLease(lease),
                        encoding,
                    });
                    step = *l;
                    break;
                }
            }
            i += step;
        }
    }

    /// The pattern and entropy layers, which name no lease.
    fn unattributed(&self, view: &View, c: Candidate, out: &mut Scan) {
        let token = &view.bytes[c.from..c.to];
        let digest = self.fingerprints.span_digest(token);
        if self.allow.contains(&digest) {
            return;
        }
        let (at, len) = view.span(c.from, c.to);
        for p in &self.patterns {
            if token.len() >= p.min_len && token.starts_with(p.prefix.as_bytes()) {
                out.findings.push(Finding {
                    at,
                    len,
                    fingerprint: digest,
                    attribution: Attribution::Unattributed(Unattributed::VendorPattern(p.name)),
                    encoding: view.encoding,
                });
                return;
            }
        }
        let Some(rule) = self.entropy else { return };
        if token.len() < rule.min_len || benign_shape(token) {
            return;
        }
        if shannon_bits(token) >= rule.min_bits {
            out.findings.push(Finding {
                at,
                len,
                fingerprint: digest,
                attribution: Attribution::Unattributed(Unattributed::Entropy),
                encoding: view.encoding,
            });
        }
    }

    /// Orders the findings, drops exact repeats, and drops an unattributed hit
    /// that a known-lease hit already covers: an attributed incident revokes,
    /// and reporting the same bytes a second time as a guess would only freeze
    /// a source that is already being denied.
    fn settle(&self, out: &mut Scan) {
        out.findings.sort_by(|a, b| {
            (a.at, a.len, a.fingerprint, a.encoding).cmp(&(b.at, b.len, b.fingerprint, b.encoding))
        });
        out.findings
            .dedup_by(|a, b| (a.at, a.len, a.fingerprint) == (b.at, b.len, b.fingerprint));
        let known: Vec<(u64, u64)> = out
            .findings
            .iter()
            .filter(|f| f.attribution.lease().is_some())
            .map(|f| (f.at, f.len))
            .collect();
        out.findings.retain(|f| {
            f.attribution.lease().is_some()
                || !known
                    .iter()
                    .any(|(a, l)| f.at < a + l && *a < f.at + f.len.max(1))
        });
    }
}

/// A shape that is high-entropy and routinely benign: a git object id or a
/// hex digest. ADR 0006 asks for a reviewed benign allowlist; this is the
/// structural half of it, and [`Detector::allow_benign`] is the listed half.
fn benign_shape(token: &[u8]) -> bool {
    let hex = token.iter().all(u8::is_ascii_hexdigit);
    hex && matches!(token.len(), 32 | 40 | 64 | 128)
}

fn shannon_bits(token: &[u8]) -> f64 {
    let mut counts = [0u32; 256];
    for b in token {
        counts[*b as usize] += 1;
    }
    let n = token.len() as f64;
    -counts
        .iter()
        .filter(|c| **c > 0)
        .map(|c| {
            let p = f64::from(*c) / n;
            p * p.log2()
        })
        .sum::<f64>()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
