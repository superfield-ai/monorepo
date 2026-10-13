//! Shamir secret sharing for privileged operations (blueprint AUTH-D-006). A key is split into N shares, and any M of
//! them rebuild it. Fewer than M reveal nothing about it.
//!
//! The sharing arithmetic is the `blahaj` crate, a maintained fork of `sharks` that fixed a coefficient bias in the
//! original. Melt wraps it for what it leaves out: shares that say which set they belong to and carry a checksum, a
//! check that the rebuilt secret is the one that was split, and limits that keep the parameters safe.
//!
//! Limits: at least two shares are needed (M is 2 or more), at least three shares are made (the blueprint's minimum
//! is 2-of-3), at most 255, and a secret is at most 4096 bytes.
//!
//! A share is one line of text: `melt-share-1:<set>:<m>:<n>:<index>:<data>:<check>`. `<check>` is the first four bytes
//! of SHA-256 over everything before it, so a mistyped share is found before any arithmetic runs.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use blahaj::{Share, Sharks};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub const MAX_SECRET: usize = 4096;
const VERIFIER: usize = 8;
const PREFIX: &str = "melt-share-1";

#[derive(Debug, PartialEq, Eq)]
pub enum ShamirError {
    /// The parameters are outside what is safe.
    Params(&'static str),
    NoRandomness,
    /// A share is not in the expected form, or its checksum does not match. Names its position in the list.
    Malformed(usize),
    /// The shares come from different splits, or disagree about M or N.
    Mixed,
    TooFew {
        have: usize,
        need: usize,
    },
    /// The shares were well formed and enough, but they do not rebuild the split secret.
    WrongSecret,
}

impl std::fmt::Display for ShamirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShamirError::Params(m) => f.write_str(m),
            ShamirError::NoRandomness => f.write_str("the system has no randomness"),
            ShamirError::Malformed(i) => write!(f, "share {} is damaged or mistyped", i + 1),
            ShamirError::Mixed => f.write_str("the shares come from different splits"),
            ShamirError::TooFew { have, need } => write!(
                f,
                "{have} distinct shares are not enough, {need} are needed"
            ),
            ShamirError::WrongSecret => {
                f.write_str("the shares do not rebuild the secret that was split")
            }
        }
    }
}

impl std::error::Error for ShamirError {}

pub(crate) fn check_of(body: &str) -> String {
    Sha256::digest(body.as_bytes())[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether a recovered tag equals the verifier, compared in constant time. A different length is refused.
fn tag_matches(tag: &[u8], expected: &[u8]) -> bool {
    bool::from(tag.ct_eq(expected))
}

fn verifier(secret: &[u8]) -> [u8; VERIFIER] {
    let mut out = [0u8; VERIFIER];
    out.copy_from_slice(&Sha256::digest(secret)[..VERIFIER]);
    out
}

/// The checksum for a share body. Exposed to tests in this crate that forge shares on purpose.
#[cfg(test)]
pub(crate) fn check_for_test(body: &str) -> String {
    check_of(body)
}

/// Split `secret` into `shares` shares, any `threshold` of which rebuild it.
pub fn split(
    secret: &[u8],
    threshold: u8,
    shares: u8,
) -> Result<Vec<Zeroizing<String>>, ShamirError> {
    if threshold < 2 {
        return Err(ShamirError::Params(
            "the threshold must be at least 2, so no one holder can rebuild the key",
        ));
    }
    if shares < 3 {
        return Err(ShamirError::Params(
            "make at least 3 shares (the minimum acceptable is 2 of 3)",
        ));
    }
    if threshold > shares {
        return Err(ShamirError::Params(
            "the threshold cannot be more than the number of shares",
        ));
    }
    if secret.is_empty() || secret.len() > MAX_SECRET {
        return Err(ShamirError::Params("the secret must be 1 to 4096 bytes"));
    }
    let mut set = [0u8; 8];
    getrandom::fill(&mut set).map_err(|_| ShamirError::NoRandomness)?;
    let set: String = set.iter().map(|b| format!("{b:02x}")).collect();
    let mut payload = Zeroizing::new(secret.to_vec());
    payload.extend_from_slice(&verifier(secret));
    let out = Sharks(threshold)
        .dealer(&payload)
        .take(usize::from(shares))
        .map(|s| {
            let raw = Zeroizing::new(Vec::<u8>::from(&s));
            let index = raw[0];
            // Every piece of share text is wiped when it is dropped. The share polynomial inside `blahaj` is not,
            // and this crate cannot reach it.
            let data = Zeroizing::new(URL_SAFE_NO_PAD.encode(&raw[1..]));
            let body = Zeroizing::new(format!(
                "{PREFIX}:{set}:{threshold}:{shares}:{index}:{}",
                data.as_str()
            ));
            let check = check_of(&body);
            Zeroizing::new(format!("{}:{check}", body.as_str()))
        })
        .collect();
    Ok(out)
}

/// One parsed share.
pub(crate) struct Parsed {
    pub set: String,
    pub threshold: u8,
    pub shares: u8,
    pub index: u8,
    data: Zeroizing<Vec<u8>>,
}

pub(crate) fn parse_share(text: &str) -> Option<Parsed> {
    let (body, check) = text.trim().rsplit_once(':')?;
    if check != check_of(body) {
        return None;
    }
    let f: Vec<&str> = body.split(':').collect();
    if f.len() != 6
        || f[0] != PREFIX
        || f[1].len() != 16
        || !f[1].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let (threshold, shares, index): (u8, u8, u8) =
        (f[2].parse().ok()?, f[3].parse().ok()?, f[4].parse().ok()?);
    if threshold < 2
        || shares < threshold
        || index == 0
        || index > shares
        || threshold.to_string() != f[2]
        || shares.to_string() != f[3]
        || index.to_string() != f[4]
    {
        return None;
    }
    let data = URL_SAFE_NO_PAD.decode(f[5]).ok()?;
    if data.len() <= VERIFIER || data.len() > MAX_SECRET + VERIFIER {
        return None;
    }
    Some(Parsed {
        set: f[1].to_string(),
        threshold,
        shares,
        index,
        data: Zeroizing::new(data),
    })
}

/// Rebuild the secret from share lines. Duplicate shares are counted once. Extra shares beyond the threshold are ignored.
pub fn recover(texts: &[&str]) -> Result<Zeroizing<Vec<u8>>, ShamirError> {
    let mut parsed: Vec<Parsed> = Vec::new();
    for (i, t) in texts.iter().enumerate() {
        parsed.push(parse_share(t).ok_or(ShamirError::Malformed(i))?);
    }
    let first = parsed
        .first()
        .ok_or(ShamirError::TooFew { have: 0, need: 2 })?;
    let (set, threshold, total, len) = (
        first.set.clone(),
        first.threshold,
        first.shares,
        first.data.len(),
    );
    if parsed.iter().any(|p| {
        p.set != set || p.threshold != threshold || p.shares != total || p.data.len() != len
    }) {
        return Err(ShamirError::Mixed);
    }
    let mut seen = BTreeSet::new();
    let mut distinct: Vec<&Parsed> = parsed.iter().filter(|p| seen.insert(p.index)).collect();
    if distinct.len() < usize::from(threshold) {
        return Err(ShamirError::TooFew {
            have: distinct.len(),
            need: usize::from(threshold),
        });
    }
    // The same index with different data is a forgery of one share, not two shares.
    if parsed.iter().any(|p| {
        distinct
            .iter()
            .any(|d| d.index == p.index && !bool::from(d.data.as_slice().ct_eq(p.data.as_slice())))
    }) {
        return Err(ShamirError::WrongSecret);
    }
    distinct.sort_by_key(|p| p.index);
    let shares: Vec<Share> = distinct
        .iter()
        .map(|p| {
            let mut raw = vec![p.index];
            raw.extend_from_slice(&p.data);
            let share = Share::try_from(raw.as_slice());
            raw.iter_mut().for_each(|b| *b = 0);
            share.map_err(|_| ShamirError::Malformed(0))
        })
        .collect::<Result<_, _>>()?;
    // With exactly M shares there is one way to rebuild. With more, a forged share at a distinct index must not block a
    // rebuild that M good shares can make, so try M-subsets until one passes the verifier. The tries are capped.
    let m = usize::from(threshold);
    let mut picks: Vec<usize> = (0..m).collect();
    for _ in 0..MAX_SUBSET_TRIES {
        let subset: Vec<Share> = picks.iter().map(|&i| shares[i].clone()).collect();
        if let Ok(payload) = Sharks(threshold).recover(&subset) {
            let payload = Zeroizing::new(payload);
            let (secret, tag) = payload.split_at(payload.len() - VERIFIER);
            if tag_matches(tag, &verifier(secret)) {
                return Ok(Zeroizing::new(secret.to_vec()));
            }
        }
        if !next_combination(&mut picks, shares.len()) {
            break;
        }
    }
    Err(ShamirError::WrongSecret)
}

/// The most subsets `recover` tries. C(12, 6) is 924, so any realistic custody group is covered in full.
const MAX_SUBSET_TRIES: usize = 2000;

/// Advance `picks`, a sorted list of indexes below `n`, to the next combination in lexicographic order.
fn next_combination(picks: &mut [usize], n: usize) -> bool {
    let k = picks.len();
    let Some(i) = (0..k).rev().find(|&i| picks[i] < n - (k - i)) else {
        return false;
    };
    picks[i] += 1;
    for j in i + 1..k {
        picks[j] = picks[j - 1] + 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(v: &[Zeroizing<String>]) -> Vec<&str> {
        v.iter().map(|s| s.as_str()).collect()
    }

    #[test]
    fn the_sharing_arithmetic_matches_an_independent_computation() {
        // f(x) = s + a*x over GF(256) with the 0x11d polynomial, worked out in Python, not with this crate.
        // Secret [0x42, 0x99] and slopes [0x1f, 0xc3] give these shares at x = 1, 2, 3.
        let shares: Vec<Share> = [[1u8, 0x5d, 0x5a], [2, 0x7c, 0x02], [3, 0x63, 0xc1]]
            .iter()
            .map(|b| Share::try_from(&b[..]).unwrap())
            .collect();
        for pair in [[0, 1], [0, 2], [1, 2]] {
            let two = [shares[pair[0]].clone(), shares[pair[1]].clone()];
            assert_eq!(
                Sharks(2).recover(&two).unwrap(),
                vec![0x42, 0x99],
                "{pair:?}"
            );
        }
    }

    #[test]
    fn every_threshold_sized_subset_rebuilds_the_secret_and_fewer_cannot() {
        let secret = b"a root key that must never be held by one person".to_vec();
        let shares = split(&secret, 3, 5).unwrap();
        assert_eq!(shares.len(), 5);
        let all = refs(&shares);
        for a in 0..5 {
            for b in (a + 1)..5 {
                for c in (b + 1)..5 {
                    assert_eq!(
                        *recover(&[all[a], all[b], all[c]]).unwrap(),
                        secret,
                        "{a}{b}{c}"
                    );
                }
            }
        }
        for pair in [[0, 1], [0, 4], [3, 4]] {
            let e = recover(&[all[pair[0]], all[pair[1]]]).unwrap_err();
            assert_eq!(e, ShamirError::TooFew { have: 2, need: 3 });
        }
        assert_eq!(
            recover(&[]).unwrap_err(),
            ShamirError::TooFew { have: 0, need: 2 }
        );
        // More than enough is fine, and so is the full set.
        assert_eq!(*recover(&all).unwrap(), secret);
        assert_eq!(*recover(&all[..4]).unwrap(), secret);
    }

    #[test]
    fn shares_differ_between_splits_and_hide_the_secret() {
        let secret = [7u8; 32];
        let a = split(&secret, 2, 3).unwrap();
        let b = split(&secret, 2, 3).unwrap();
        assert_ne!(a[0].as_str(), b[0].as_str());
        let dump = a.iter().map(|s| s.as_str()).collect::<String>();
        assert!(!dump.contains(&URL_SAFE_NO_PAD.encode(secret)));
        // Look inside the shares, not only at their text: no share's decoded data holds the plain payload or any
        // run of the secret.
        for share in &a {
            let data = URL_SAFE_NO_PAD
                .decode(share.split(':').nth(5).unwrap())
                .unwrap();
            assert!(
                !data.windows(8).any(|w| w == &secret[..8]),
                "a share holds the secret in the clear"
            );
        }
        // One share of a 2-of-3 split says nothing that a share of a different secret would not.
        let other = split(&[9u8; 32], 2, 3).unwrap();
        let data_len = |s: &Zeroizing<String>| s.rsplit(':').nth(1).unwrap().len();
        assert_eq!(data_len(&a[0]), data_len(&other[0]));
    }

    #[test]
    fn parameters_outside_what_is_safe_are_refused() {
        let s = b"secret";
        for (label, m, n) in [
            ("one of three", 1u8, 3u8),
            ("zero", 0, 3),
            ("two of two", 2, 2),
            ("three of two", 3, 2),
            ("two of one", 2, 1),
        ] {
            assert!(
                matches!(split(s, m, n), Err(ShamirError::Params(_))),
                "{label}"
            );
        }
        assert!(split(s, 2, 3).is_ok(), "the blueprint's minimum, 2 of 3");
        assert!(split(s, 3, 5).is_ok(), "the recommended 3 of 5");
        assert!(split(s, 255, 255).is_ok(), "the largest");
        assert!(matches!(split(&[], 2, 3), Err(ShamirError::Params(_))));
        assert!(split(&vec![1u8; MAX_SECRET], 2, 3).is_ok());
        assert!(matches!(
            split(&vec![1u8; MAX_SECRET + 1], 2, 3),
            Err(ShamirError::Params(_))
        ));
    }

    #[test]
    fn a_mistyped_or_damaged_share_is_found_before_any_arithmetic() {
        let shares = split(b"secret", 2, 3).unwrap();
        let good = refs(&shares);
        // Change one character of the data field, the index, and the check.
        for pos in [40usize, good[0].len() - 3] {
            let mut bad = good[0].to_string();
            let c = if bad.as_bytes()[pos] == b'a' {
                "b"
            } else {
                "a"
            };
            bad.replace_range(pos..pos + 1, c);
            assert_eq!(
                recover(&[&bad, good[1]]).unwrap_err(),
                ShamirError::Malformed(0),
                "position {pos}"
            );
        }
        assert_eq!(
            recover(&[good[0], "not a share"]).unwrap_err(),
            ShamirError::Malformed(1)
        );
        assert_eq!(
            recover(&[good[0], ""]).unwrap_err(),
            ShamirError::Malformed(1)
        );
        // Surrounding whitespace from a paste is tolerated.
        let padded = format!("  {}\n", good[0]);
        assert!(recover(&[&padded, good[1]]).is_ok());
    }

    #[test]
    fn shares_from_different_splits_or_shapes_are_never_combined() {
        let a = split(b"first secret", 2, 3).unwrap();
        let b = split(b"first secret", 2, 3).unwrap();
        assert_eq!(
            recover(&[a[0].as_str(), b[1].as_str()]).unwrap_err(),
            ShamirError::Mixed
        );
        let c = split(b"first secret", 3, 5).unwrap();
        assert_eq!(
            recover(&[a[0].as_str(), c[1].as_str()]).unwrap_err(),
            ShamirError::Mixed
        );
        // Same set id but a different length of data is also refused.
        let d = split(b"a much longer secret than the first one", 2, 3).unwrap();
        assert_eq!(
            recover(&[a[0].as_str(), d[1].as_str()]).unwrap_err(),
            ShamirError::Mixed
        );
    }

    #[test]
    fn the_verifier_tag_must_match_exactly() {
        let good = verifier(b"secret");
        assert!(tag_matches(&good, &verifier(b"secret")));
        assert!(!tag_matches(&verifier(b"secreT"), &good));
        assert!(!tag_matches(&good[..VERIFIER - 1], &good));
        assert!(!tag_matches(&[], &good));
    }

    #[test]
    fn a_duplicate_share_counts_once_and_a_forged_duplicate_is_caught() {
        let shares = split(b"secret", 2, 3).unwrap();
        let s = refs(&shares);
        assert_eq!(
            recover(&[s[0], s[0]]).unwrap_err(),
            ShamirError::TooFew { have: 1, need: 2 }
        );
        assert_eq!(
            recover(&[s[0], s[0], s[0]]).unwrap_err(),
            ShamirError::TooFew { have: 1, need: 2 }
        );
        // Same index, other data, with a correct checksum: someone re-signed a share.
        let mut forged = s[0].to_string();
        let (body, _) = forged.rsplit_once(':').unwrap();
        let mut fields: Vec<String> = body.split(':').map(String::from).collect();
        fields[5] = URL_SAFE_NO_PAD.encode(vec![0x55u8; fields[5].len() * 3 / 4]);
        let new_body = fields.join(":");
        forged = format!("{new_body}:{}", check_of(&new_body));
        assert!(matches!(
            recover(&[s[0], &forged, s[1]]),
            Err(ShamirError::WrongSecret)
        ));
    }

    #[test]
    fn well_formed_shares_that_do_not_rebuild_the_secret_are_caught_by_the_verifier() {
        // Rebuild with a share whose data was changed and re-checksummed: it parses, and the verifier still says no.
        let shares = split(b"secret value", 2, 3).unwrap();
        let s = refs(&shares);
        let (body, _) = s[1].rsplit_once(':').unwrap();
        let mut fields: Vec<String> = body.split(':').map(String::from).collect();
        let mut data = URL_SAFE_NO_PAD.decode(&fields[5]).unwrap();
        data[0] ^= 0xff;
        fields[5] = URL_SAFE_NO_PAD.encode(data);
        let new_body = fields.join(":");
        let tampered = format!("{new_body}:{}", check_of(&new_body));
        assert_eq!(
            recover(&[s[0], &tampered]).unwrap_err(),
            ShamirError::WrongSecret
        );
        // Positive control: the untouched pair works.
        assert!(recover(&[s[0], s[1]]).is_ok());
    }

    fn forge(share: &str, edit: impl FnOnce(&mut Vec<String>)) -> String {
        let (body, _) = share.rsplit_once(':').unwrap();
        let mut fields: Vec<String> = body.split(':').map(String::from).collect();
        edit(&mut fields);
        let new_body = fields.join(":");
        format!("{new_body}:{}", check_of(&new_body))
    }

    #[test]
    fn a_share_with_another_format_name_is_refused_even_with_a_good_checksum() {
        let shares = split(b"abc", 2, 3).unwrap();
        let other = forge(shares[0].as_str(), |f| f[0] = "melt-share-2".into());
        assert!(parse_share(&other).is_none());
        assert_eq!(
            recover(&[&other, shares[1].as_str()]).unwrap_err(),
            ShamirError::Malformed(0)
        );
    }

    #[test]
    fn a_threshold_above_the_share_count_is_refused() {
        assert!(matches!(split(b"s", 4, 3), Err(ShamirError::Params(_))));
        assert!(matches!(split(b"s", 6, 5), Err(ShamirError::Params(_))));
        assert!(split(b"s", 5, 5).is_ok(), "equal is allowed");
    }

    #[test]
    fn shares_that_agree_on_the_set_but_not_on_m_n_or_length_are_mixed() {
        let shares = split(b"secret value", 2, 4).unwrap();
        let s = refs(&shares);
        let other_m = forge(s[1], |f| {
            f[2] = "3".into();
        });
        assert_eq!(recover(&[s[0], &other_m]).unwrap_err(), ShamirError::Mixed);
        let other_n = forge(s[1], |f| {
            f[3] = "5".into();
        });
        assert_eq!(recover(&[s[0], &other_n]).unwrap_err(), ShamirError::Mixed);
        let other_len = forge(s[1], |f| {
            f[5] = URL_SAFE_NO_PAD.encode(vec![1u8; 30]);
        });
        assert_eq!(
            recover(&[s[0], &other_len]).unwrap_err(),
            ShamirError::Mixed
        );
        let other_set = forge(s[1], |f| {
            f[1] = "ffffffffffffffff".into();
        });
        assert_eq!(
            recover(&[s[0], &other_set]).unwrap_err(),
            ShamirError::Mixed
        );
    }

    #[test]
    fn the_data_length_of_a_share_is_bounded_on_both_sides() {
        let shares = split(b"abc", 2, 3).unwrap();
        let base = shares[0].as_str();
        let with_len = |n: usize| forge(base, |f| f[5] = URL_SAFE_NO_PAD.encode(vec![7u8; n]));
        assert!(
            parse_share(&with_len(VERIFIER)).is_none(),
            "nothing but a verifier is not a share"
        );
        assert!(parse_share(&with_len(VERIFIER + 1)).is_some());
        assert!(parse_share(&with_len(MAX_SECRET + VERIFIER)).is_some());
        assert!(parse_share(&with_len(MAX_SECRET + VERIFIER + 1)).is_none());
        assert!(parse_share(&with_len(0)).is_none());
    }

    #[test]
    fn a_forged_extra_share_does_not_block_a_rebuild_that_enough_good_shares_can_make() {
        let secret = b"another secret value".to_vec();
        let shares = split(&secret, 3, 5).unwrap();
        let s = refs(&shares);
        // Index 5 carries altered data with a valid checksum.
        let bad_five = forge(s[4], |f| {
            let mut data = URL_SAFE_NO_PAD.decode(&f[5]).unwrap();
            data[0] ^= 0xff;
            f[5] = URL_SAFE_NO_PAD.encode(data);
        });
        assert_eq!(*recover(&[&bad_five, s[0], s[1], s[2]]).unwrap(), secret);
        // A forged share at a LOW index does not block it either: the rebuild finds the good subset.
        let bad_one = forge(s[0], |f| {
            let mut data = URL_SAFE_NO_PAD.decode(&f[5]).unwrap();
            data[0] ^= 0x55;
            f[5] = URL_SAFE_NO_PAD.encode(data);
        });
        assert_eq!(
            *recover(&[&bad_one, s[1], s[2], s[3], s[4]]).unwrap(),
            secret
        );
        // With only three offered, one of them forged, there is no good subset.
        assert_eq!(
            recover(&[&bad_one, s[1], s[2]]).unwrap_err(),
            ShamirError::WrongSecret
        );
        // Offered as one of only three, it is used and the verifier refuses.
        assert_eq!(
            recover(&[&bad_five, s[0], s[1]]).unwrap_err(),
            ShamirError::WrongSecret
        );
    }

    #[test]
    fn the_share_text_has_the_documented_shape_and_parses_back() {
        let shares = split(b"abc", 2, 4).unwrap();
        for (i, s) in shares.iter().enumerate() {
            let p = parse_share(s).unwrap();
            assert_eq!((p.threshold, p.shares, usize::from(p.index)), (2, 4, i + 1));
            assert!(s.starts_with("melt-share-1:"));
            assert_eq!(s.split(':').count(), 7);
        }
        let a = parse_share(&shares[0]).unwrap();
        let b = parse_share(&shares[1]).unwrap();
        assert_eq!(a.set, b.set);
        for junk in [
            "",
            "melt-share-1",
            "melt-share-2:0011223344556677:2:3:1:AAAAAAAAAAAA:00000000",
        ] {
            assert!(parse_share(junk).is_none(), "{junk}");
        }
        // Header numbers must be canonical and describe a possible share index.
        for header in [
            "0011223344556677:2:3:0",
            "0011223344556677:2:3:4",
            "0011223344556677:2:3:+2",
            "0011223344556677:2:3:003",
            "0011223344556677:1:3:1",
            "0011223344556677:4:3:1",
            "00112233:2:3:1",
        ] {
            let body = format!("melt-share-1:{header}:AAAAAAAAAAAAAAAA");
            let text = format!("{body}:{}", check_of(&body));
            assert!(parse_share(&text).is_none(), "{header}");
        }
    }
}
