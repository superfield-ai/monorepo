//! BIP-39 recovery phrases: 24 words from the standard English list, 256 bits of entropy plus an 8 bit checksum.
//! The `bip39` crate holds the word list and does the checksum and the encoding. Blueprint: AUTH-D-007.
//! A test pins the crate's list to the SHA-256 of the standard list.
//!
//! Only the 24 word form is accepted. Shorter phrases carry less entropy than a recovery secret should have.

use bip39::{Language, Mnemonic};
use zeroize::Zeroizing;

pub const WORD_COUNT: usize = 24;
pub const ENTROPY_LEN: usize = 32;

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

/// The 24 word phrase for `entropy`.
pub fn to_phrase(entropy: &[u8; ENTROPY_LEN]) -> Zeroizing<String> {
    // The crate wipes its word indices when `mnemonic` drops.
    let mnemonic = Mnemonic::from_entropy_in(Language::English, entropy)
        .expect("32 bytes is a valid BIP-39 entropy length");
    let mut out = Zeroizing::new(String::new());
    for (n, word) in mnemonic.words().enumerate() {
        if n > 0 {
            out.push(' ');
        }
        out.push_str(word);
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
    let mut normal = Zeroizing::new(String::with_capacity(phrase.len()));
    let mut count = 0;
    for word in phrase.split_whitespace() {
        if count > 0 {
            normal.push(' ');
        }
        normal.push_str(word);
        count += 1;
    }
    if count != WORD_COUNT {
        return Err(MnemonicError::WrongWordCount);
    }
    normal.make_ascii_lowercase();
    let mnemonic =
        Mnemonic::parse_in_normalized(Language::English, &normal).map_err(|e| match e {
            bip39::Error::UnknownWord(_) | bip39::Error::AmbiguousLanguages(_) => {
                MnemonicError::UnknownWord
            }
            bip39::Error::InvalidChecksum => MnemonicError::BadChecksum,
            bip39::Error::BadWordCount(_) | bip39::Error::BadEntropyBitCount(_) => {
                MnemonicError::WrongWordCount
            }
        })?;
    // 24 words are 33 bytes: the entropy, then the checksum byte.
    let full = Zeroizing::new(mnemonic.to_entropy_array().0);
    let mut entropy: Entropy = Zeroizing::new([0u8; ENTROPY_LEN]);
    entropy.copy_from_slice(&full[..ENTROPY_LEN]);
    Ok(entropy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// The official English vectors (trezor/python-mnemonic `vectors.json`): hex entropy, then the phrase.
    const VECTORS: &str = include_str!("../tests/fixtures/bip39-english-vectors.txt");
    /// Phrases the hand-written encoder made before melt bought the `bip39` crate, with their entropy.
    const OLD_PHRASES: &str = include_str!("../tests/fixtures/old-melt-phrases.txt");

    const ZEROS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
    const SEVEN_F: &str = "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn fixture(text: &str) -> Vec<(&str, &str)> {
        text.lines()
            .map(|l| l.split_once(' ').expect("hex entropy, a space, the phrase"))
            .collect()
    }

    #[test]
    fn the_word_list_is_the_standard_one() {
        let list = Language::English.word_list();
        let joined: String = list.iter().map(|w| format!("{w}\n")).collect();
        assert_eq!(
            hex(&Sha256::digest(joined.as_bytes())),
            "2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda"
        );
        assert_eq!(list.len(), 2048);
        assert!(list.windows(2).all(|p| p[0] < p[1]), "sorted and unique");
    }

    #[test]
    fn official_vectors_encode_and_decode_and_short_ones_are_refused() {
        let vectors = fixture(VECTORS);
        assert_eq!(vectors.len(), 24);
        let mut long = 0;
        for (h, phrase) in vectors {
            if h.len() == ENTROPY_LEN * 2 {
                long += 1;
                let entropy = parse(phrase).unwrap();
                assert_eq!(hex(&entropy[..]), h, "{phrase}");
                assert_eq!(to_phrase(&entropy).as_str(), phrase, "{h}");
            } else {
                // 12 and 18 word phrases are valid BIP-39 and still refused: too little entropy.
                assert_eq!(parse(phrase).unwrap_err(), MnemonicError::WrongWordCount);
            }
        }
        assert_eq!(long, 8);
    }

    #[test]
    fn phrases_the_old_code_made_still_decode_to_the_same_entropy() {
        let old = fixture(OLD_PHRASES);
        assert_eq!(old.len(), 32);
        for (h, phrase) in old {
            let entropy = parse(phrase).unwrap();
            assert_eq!(hex(&entropy[..]), h, "{phrase}");
            assert_eq!(to_phrase(&entropy).as_str(), phrase, "{h}");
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
        // A word with a non-ASCII letter is not in the list either.
        let accented = ZEROS.replacen("abandon", "abandón", 1);
        assert_eq!(parse(&accented).unwrap_err(), MnemonicError::UnknownWord);
        // Swapping the last word breaks the checksum only.
        let swapped = ZEROS.replace(" art", " zoo");
        assert_eq!(parse(&swapped).unwrap_err(), MnemonicError::BadChecksum);
        // One changed word in an old phrase breaks its checksum too.
        let (_, phrase) = fixture(OLD_PHRASES)[0];
        let first = phrase.split(' ').next().unwrap();
        let other = if first == "abandon" {
            "ability"
        } else {
            "abandon"
        };
        let changed = phrase.replacen(first, other, 1);
        assert_eq!(parse(&changed).unwrap_err(), MnemonicError::BadChecksum);
    }
}
