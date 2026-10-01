//! BIP-39 recovery phrases: 24 words from the standard English list, 256 bits of entropy plus an 8 bit checksum.
//! The word list is data (`bip39-english.txt`, 2048 words) and its SHA-256 is pinned by a test. Blueprint: AUTH-D-007.
//!
//! Only the 24 word form is accepted. Shorter phrases carry less entropy than a recovery secret should have.

use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use zeroize::Zeroizing;

pub const WORD_COUNT: usize = 24;
pub const ENTROPY_LEN: usize = 32;

const LIST: &str = include_str!("bip39-english.txt");

fn words() -> &'static [&'static str] {
    static WORDS: OnceLock<Vec<&'static str>> = OnceLock::new();
    WORDS.get_or_init(|| LIST.lines().collect())
}

/// Why a phrase was refused. It never says which word was wrong beyond "not in the list".
#[derive(Debug, PartialEq, Eq)]
pub enum MnemonicError {
    WrongWordCount,
    UnknownWord,
    BadChecksum,
    NoRandomness,
}

impl std::fmt::Display for MnemonicError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            MnemonicError::WrongWordCount => "a recovery phrase has exactly 24 words",
            MnemonicError::UnknownWord => "a word is not in the recovery word list",
            MnemonicError::BadChecksum => "the recovery phrase checksum does not match",
            MnemonicError::NoRandomness => "the system has no randomness",
        })
    }
}

impl std::error::Error for MnemonicError {}

/// The secret a phrase encodes. Wiped when dropped.
pub type Entropy = Zeroizing<[u8; ENTROPY_LEN]>;

fn checksum(entropy: &[u8; ENTROPY_LEN]) -> u8 {
    Sha256::digest(entropy)[0]
}

/// The 24 word phrase for `entropy`.
pub fn to_phrase(entropy: &[u8; ENTROPY_LEN]) -> Zeroizing<String> {
    let mut bits = Zeroizing::new(Vec::with_capacity(ENTROPY_LEN * 8 + 8));
    for byte in entropy.iter().chain(std::iter::once(&checksum(entropy))) {
        for i in (0..8).rev() {
            bits.push((byte >> i) & 1);
        }
    }
    let list = words();
    let mut out = Zeroizing::new(String::new());
    for (n, chunk) in bits.chunks(11).enumerate() {
        let index = chunk
            .iter()
            .fold(0usize, |acc, b| (acc << 1) | usize::from(*b));
        if n > 0 {
            out.push(' ');
        }
        out.push_str(list[index]);
    }
    out
}

/// A fresh random phrase and the entropy behind it.
pub fn generate() -> Result<(Zeroizing<String>, Entropy), MnemonicError> {
    let mut entropy: Entropy = Zeroizing::new([0u8; ENTROPY_LEN]);
    getrandom::fill(&mut entropy[..]).map_err(|_| MnemonicError::NoRandomness)?;
    Ok((to_phrase(&entropy), entropy))
}

/// Read a phrase. Case and extra spaces are ignored, as people type them.
pub fn parse(phrase: &str) -> Result<Entropy, MnemonicError> {
    let given: Vec<String> = phrase
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if given.len() != WORD_COUNT {
        return Err(MnemonicError::WrongWordCount);
    }
    let list = words();
    let mut bits = Zeroizing::new(Vec::with_capacity(WORD_COUNT * 11));
    for w in &given {
        // The list is sorted, so a binary search finds the index.
        let index = list
            .binary_search(&w.as_str())
            .map_err(|_| MnemonicError::UnknownWord)?;
        for i in (0..11).rev() {
            bits.push(((index >> i) & 1) as u8);
        }
    }
    let mut bytes = Zeroizing::new([0u8; ENTROPY_LEN + 1]);
    for (i, chunk) in bits.chunks(8).enumerate() {
        bytes[i] = chunk.iter().fold(0u8, |acc, b| (acc << 1) | b);
    }
    let mut entropy: Entropy = Zeroizing::new([0u8; ENTROPY_LEN]);
    entropy.copy_from_slice(&bytes[..ENTROPY_LEN]);
    if checksum(&entropy) != bytes[ENTROPY_LEN] {
        return Err(MnemonicError::BadChecksum);
    }
    Ok(entropy)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Official BIP-39 test vectors (256 bit entropy, English list).
    const ZEROS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
    const SEVEN_F: &str = "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title";
    const EIGHTY: &str = "letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic bless";
    const ONES: &str = "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo vote";

    #[test]
    fn the_word_list_is_the_standard_one() {
        let digest = Sha256::digest(LIST.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda"
        );
        let w = words();
        assert_eq!(w.len(), 2048);
        assert!(w.windows(2).all(|p| p[0] < p[1]), "sorted and unique");
    }

    #[test]
    fn official_vectors_encode_and_decode() {
        for (byte, phrase) in [
            (0x00u8, ZEROS),
            (0x7f, SEVEN_F),
            (0x80, EIGHTY),
            (0xff, ONES),
        ] {
            let entropy = [byte; ENTROPY_LEN];
            assert_eq!(to_phrase(&entropy).as_str(), phrase, "{byte:02x}");
            assert_eq!(*parse(phrase).unwrap(), entropy, "{byte:02x}");
        }
    }

    #[test]
    fn a_generated_phrase_round_trips_and_differs_each_time() {
        let (p1, e1) = generate().unwrap();
        let (p2, _) = generate().unwrap();
        assert_ne!(p1.as_str(), p2.as_str());
        assert_eq!(p1.split(' ').count(), 24);
        assert_eq!(*parse(&p1).unwrap(), *e1);
    }

    #[test]
    fn typing_variations_are_accepted() {
        let messy = format!("  {}  ", SEVEN_F.to_uppercase().replace(' ', "  \n "));
        assert_eq!(*parse(&messy).unwrap(), [0x7f; ENTROPY_LEN]);
    }

    #[test]
    fn bad_phrases_are_refused_for_their_reason() {
        let short = ZEROS.rsplit_once(' ').unwrap().0;
        assert_eq!(parse(short).unwrap_err(), MnemonicError::WrongWordCount);
        assert_eq!(
            parse(&format!("{ZEROS} art")).unwrap_err(),
            MnemonicError::WrongWordCount
        );
        assert_eq!(parse("").unwrap_err(), MnemonicError::WrongWordCount);
        let unknown = ZEROS.replacen("abandon", "abandxn", 1);
        assert_eq!(parse(&unknown).unwrap_err(), MnemonicError::UnknownWord);
        // Swapping the last word breaks the checksum only.
        let swapped = ZEROS.replace(" art", " zoo");
        assert_eq!(parse(&swapped).unwrap_err(), MnemonicError::BadChecksum);
        // A 12 word phrase is valid BIP-39 and still refused: too little entropy.
        let twelve = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        assert_eq!(parse(twelve).unwrap_err(), MnemonicError::WrongWordCount);
    }
}
