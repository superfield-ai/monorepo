//! Chunked encryption of large content: each chunk is its own [`Kms`] envelope (AES-256-GCM, a fresh nonce, the same
//! derived key and format as any other value), so a reader holds one chunk at a time.
//!
//! Content of `size` bytes is [`chunk_count`] chunks of [`CHUNK_LEN`] bytes, the last one shorter. Empty content is one
//! empty chunk, so its length is authenticated too. A chunk's authenticated context names the content, the total size,
//! the chunk size, its index, and the total count. A chunk moved to another index or another content, and a chunk of a
//! content whose size or count was changed, fail to open (`melt/docs/design/data.md`).
//!
//! The nonces are random, as for every envelope, so the usual bound of 2^32 envelopes per key id and key version counts
//! every chunk: at this chunk size that is 4 PiB per key version.

use crate::kms::{Kms, KmsError};
use zeroize::Zeroizing;

/// The plaintext bytes of every chunk but the last. Part of the stored format and of the authenticated context.
pub const CHUNK_LEN: usize = 1024 * 1024;

/// The longest envelope a chunk can have: base64url, with no padding, of the version, nonce, chunk, and tag.
pub const MAX_CHUNK_ENVELOPE_LEN: usize = ((4 + 12 + CHUNK_LEN + 16) * 4).div_ceil(3);

const PREFIX: &str = "melt-chunk-v1";

/// How many chunks content of `size` bytes has. At least one.
pub fn chunk_count(size: u64) -> u64 {
    size.div_ceil(CHUNK_LEN as u64).max(1)
}

/// The plaintext length of chunk `index` of content of `size` bytes, or `None` past the last chunk.
pub fn chunk_len(size: u64, index: u64) -> Option<usize> {
    if index >= chunk_count(size) {
        return None;
    }
    // At most CHUNK_LEN, so it fits a usize.
    Some((size - index * CHUNK_LEN as u64).min(CHUNK_LEN as u64) as usize)
}

/// The context of one chunk. `content` comes last and every number before it is delimited, so no two different chunks
/// share a context.
fn context(content: &str, size: u64, index: u64) -> String {
    let count = chunk_count(size);
    format!("{PREFIX}|{size}|{CHUNK_LEN}|{index}|{count}|{content}")
}

impl Kms {
    /// Seal chunk `index` of the content named `content`, whose whole length is `size` bytes. `plaintext` must be
    /// exactly [`chunk_len`] bytes. `content` must name one stored content and no other.
    pub fn encrypt_chunk(
        &self,
        key_id: &str,
        content: &str,
        size: u64,
        index: u64,
        plaintext: &[u8],
    ) -> Result<String, KmsError> {
        if chunk_len(size, index) != Some(plaintext.len()) {
            return Err(KmsError::BadChunk);
        }
        self.encrypt(key_id, &context(content, size, index), plaintext)
    }

    /// Open chunk `index` of `content`. It fails with [`KmsError::DecryptFailed`] unless the envelope was sealed as
    /// exactly this chunk of this content at this size.
    pub fn decrypt_chunk(
        &self,
        key_id: &str,
        content: &str,
        size: u64,
        index: u64,
        envelope: &str,
    ) -> Result<Zeroizing<Vec<u8>>, KmsError> {
        let expected = chunk_len(size, index).ok_or(KmsError::BadChunk)?;
        if envelope.len() > MAX_CHUNK_ENVELOPE_LEN {
            return Err(KmsError::BadEnvelope);
        }
        let plain = self.decrypt(key_id, &context(content, size, index), envelope)?;
        // The sealer checks the length, so this only fails for an envelope made some other way.
        if plain.len() != expected {
            return Err(KmsError::BadChunk);
        }
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kms::KEY_LEN;

    const SIZE: u64 = 2 * CHUNK_LEN as u64 + 5;

    fn kms() -> Kms {
        Kms::new(vec![(1, [7u8; KEY_LEN])]).unwrap()
    }

    fn plain(index: u64) -> Vec<u8> {
        vec![index as u8 + 1; chunk_len(SIZE, index).unwrap()]
    }

    fn sealed(k: &Kms, content: &str) -> Vec<String> {
        (0..chunk_count(SIZE))
            .map(|i| {
                k.encrypt_chunk("content", content, SIZE, i, &plain(i))
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn counts_and_lengths() {
        let c = CHUNK_LEN as u64;
        assert_eq!(
            [0, 1, c, c + 1, 3 * c].map(chunk_count),
            [1, 1, 1, 2, 3],
            "empty content is one chunk"
        );
        assert_eq!(chunk_len(0, 0), Some(0));
        assert_eq!(chunk_len(0, 1), None);
        assert_eq!(chunk_len(c, 0), Some(CHUNK_LEN));
        assert_eq!(chunk_len(c, 1), None);
        assert_eq!(chunk_len(c + 1, 1), Some(1));
        assert_eq!(chunk_count(u64::MAX), u64::MAX / c + 1);
        assert_eq!(chunk_len(u64::MAX, u64::MAX / c), Some(CHUNK_LEN - 1));
    }

    #[test]
    fn every_chunk_round_trips_and_the_longest_envelope_is_the_bound() {
        let k = kms();
        let envelopes = sealed(&k, "c1");
        assert_eq!(envelopes.len(), 3);
        assert_eq!(envelopes[0].len(), MAX_CHUNK_ENVELOPE_LEN);
        for (i, env) in envelopes.iter().enumerate() {
            let i = i as u64;
            let got = k.decrypt_chunk("content", "c1", SIZE, i, env).unwrap();
            assert_eq!(got.as_slice(), plain(i));
        }
        let empty = k.encrypt_chunk("content", "c1", 0, 0, b"").unwrap();
        assert!(k
            .decrypt_chunk("content", "c1", 0, 0, &empty)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_moved_or_relabelled_chunk_does_not_open() {
        let k = kms();
        let a = sealed(&k, "c1");
        let b = sealed(&k, "c2");
        let open = |content: &str, size: u64, i: u64, env: &str| {
            k.decrypt_chunk("content", content, size, i, env)
                .map(|_| ())
        };
        let refused = Err(KmsError::DecryptFailed);
        assert_eq!(open("c1", SIZE, 1, &a[0]), refused, "swapped");
        assert_eq!(open("c1", SIZE, 0, &a[1]), refused, "reordered");
        assert_eq!(open("c1", SIZE, 0, &b[0]), refused, "other content");
        // The same count, another size.
        assert_eq!(open("c1", SIZE + 1, 0, &a[0]), refused, "size changed");
        // A shorter content, as if the tail had been cut off and the total rewritten.
        assert_eq!(
            open("c1", 2 * CHUNK_LEN as u64, 0, &a[0]),
            refused,
            "count changed"
        );
        assert_eq!(
            k.decrypt_chunk("other", "c1", SIZE, 0, &a[0]).map(|_| ()),
            refused,
            "another type's key"
        );
        let short = &a[0][..a[0].len() - 8];
        assert_eq!(open("c1", SIZE, 0, short), refused, "truncated envelope");
        assert_eq!(
            open("c1", SIZE, 3, &a[0]),
            Err(KmsError::BadChunk),
            "past the end"
        );
        let long = "A".repeat(MAX_CHUNK_ENVELOPE_LEN + 1);
        assert_eq!(open("c1", SIZE, 0, &long), Err(KmsError::BadEnvelope));
    }

    #[test]
    fn a_chunk_of_the_wrong_length_is_not_sealed_or_accepted() {
        let k = kms();
        assert_eq!(
            k.encrypt_chunk("content", "c1", SIZE, 0, b"short"),
            Err(KmsError::BadChunk)
        );
        assert_eq!(
            k.encrypt_chunk("content", "c1", SIZE, 3, b""),
            Err(KmsError::BadChunk)
        );
        // Sealed around the length check, under the right context: still refused.
        let forged = k
            .encrypt("content", &context("c1", SIZE, 0), b"short")
            .unwrap();
        assert_eq!(
            k.decrypt_chunk("content", "c1", SIZE, 0, &forged)
                .map(|_| ()),
            Err(KmsError::BadChunk)
        );
    }

    #[test]
    fn the_context_is_pinned() {
        // The stored format: a change here makes every stored chunk unreadable.
        assert_eq!(
            context("a/b", 1_048_577, 1),
            "melt-chunk-v1|1048577|1048576|1|2|a/b"
        );
    }
}
