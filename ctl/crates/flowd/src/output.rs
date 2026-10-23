//! Continuous subprocess output draining, cross-chunk secret scrubbing,
//! and bounded memory/storage accounting (docs/flowd-transports.md §8.4).
//!
//! Subprocess pipes are continuously drained through bounded memory and
//! storage accounting. Scrubbing matches secrets across chunks before spool
//! or stream, handles non-UTF-8 data, sequences events, and requests termination
//! on output exhaustion with `OUTPUT_LIMIT_EXCEEDED`.

use forge_flowd_protocol::EventKind;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Diagnostic marker recorded when output limit is exceeded.
pub const OUTPUT_LIMIT_EXCEEDED: &str = "OUTPUT_LIMIT_EXCEEDED";

/// Default per-run maximum output bytes (50 MiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 50 * 1024 * 1024;

/// Default buffer chunk size for continuous draining (16 KiB).
pub const DRAIN_CHUNK_SIZE: usize = 16 * 1024;

/// Secret scrubber that operates on arbitrary byte streams, redacting
/// occurrences of registered secret values even when split across chunk
/// boundaries or containing arbitrary non-UTF-8 bytes.
#[derive(Debug, Clone)]
pub struct SecretScrubber {
    secrets: Vec<Vec<u8>>,
    max_secret_len: usize,
    buffer: Vec<u8>,
}

impl SecretScrubber {
    /// Create a new scrubber from a list of secret byte sequences.
    /// Empty secrets are ignored.
    pub fn new(secrets: &[Vec<u8>]) -> Self {
        let valid_secrets: Vec<Vec<u8>> =
            secrets.iter().filter(|s| !s.is_empty()).cloned().collect();
        let max_secret_len = valid_secrets.iter().map(|s| s.len()).max().unwrap_or(0);
        SecretScrubber {
            secrets: valid_secrets,
            max_secret_len,
            buffer: Vec::new(),
        }
    }

    /// Create from string secrets (UTF-8).
    pub fn from_strings<S: AsRef<str>>(secrets: &[S]) -> Self {
        let byte_secrets: Vec<Vec<u8>> = secrets
            .iter()
            .map(|s| s.as_ref().as_bytes().to_vec())
            .collect();
        Self::new(&byte_secrets)
    }

    /// Process a new chunk of incoming subprocess bytes.
    /// Returns the scrubbed bytes that are safe to emit (cannot form a prefix
    /// of a secret with future chunks).
    pub fn scrub_chunk(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.secrets.is_empty() {
            return chunk.to_vec();
        }

        self.buffer.extend_from_slice(chunk);
        self.redact_in_buffer();

        if self.buffer.len() > self.max_secret_len {
            let flush_len = self.buffer.len() - (self.max_secret_len - 1);
            let flushed = self.buffer[..flush_len].to_vec();
            self.buffer = self.buffer[flush_len..].to_vec();
            flushed
        } else {
            Vec::new()
        }
    }

    /// Flush all remaining buffered bytes at EOF and redact any secrets.
    pub fn finish(&mut self) -> Vec<u8> {
        if self.secrets.is_empty() {
            return std::mem::take(&mut self.buffer);
        }
        self.redact_in_buffer();
        std::mem::take(&mut self.buffer)
    }

    fn redact_in_buffer(&mut self) {
        let replacement = b"[REDACTED]";
        for secret in &self.secrets {
            let mut i = 0;
            while i + secret.len() <= self.buffer.len() {
                if &self.buffer[i..i + secret.len()] == secret.as_slice() {
                    let mut new_buf = Vec::with_capacity(self.buffer.len() + replacement.len());
                    new_buf.extend_from_slice(&self.buffer[..i]);
                    new_buf.extend_from_slice(replacement);
                    new_buf.extend_from_slice(&self.buffer[i + secret.len()..]);
                    self.buffer = new_buf;
                    i += replacement.len();
                } else {
                    i += 1;
                }
            }
        }
    }
}

/// Bounded output accounting tracker.
#[derive(Debug, Clone)]
pub struct OutputAccounting {
    total_drained_bytes: u64,
    max_output_bytes: u64,
    exhausted: bool,
}

impl OutputAccounting {
    pub fn new(max_output_bytes: u64) -> Self {
        OutputAccounting {
            total_drained_bytes: 0,
            max_output_bytes,
            exhausted: false,
        }
    }

    /// Accumulate bytes and return true if output limit is exceeded.
    pub fn record_bytes(&mut self, len: usize) -> bool {
        self.total_drained_bytes = self.total_drained_bytes.saturating_add(len as u64);
        if self.total_drained_bytes > self.max_output_bytes {
            self.exhausted = true;
            true
        } else {
            false
        }
    }

    pub fn total_drained_bytes(&self) -> u64 {
        self.total_drained_bytes
    }

    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }
}

/// Result of draining continuous output from a process stream.
pub struct DrainResult {
    pub scrubbed_bytes: Vec<u8>,
    pub total_raw_bytes: u64,
    pub limit_exceeded: bool,
}

/// Continuously drain a reader with secret scrubbing and output bounds.
/// When output exceeds limit, sets cancel_requested flag and stops reading.
pub fn drain_stream<R: Read>(
    mut reader: R,
    mut scrubber: SecretScrubber,
    max_output_bytes: u64,
    cancel_requested: Option<Arc<AtomicBool>>,
    mut on_chunk: impl FnMut(&[u8], EventKind),
    kind: EventKind,
) -> DrainResult {
    let mut accounting = OutputAccounting::new(max_output_bytes);
    let mut scrubbed_all = Vec::new();
    let mut buf = [0u8; DRAIN_CHUNK_SIZE];

    loop {
        if let Some(ref cancel) = cancel_requested {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
        }

        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                if accounting.record_bytes(n) {
                    if let Some(ref cancel) = cancel_requested {
                        cancel.store(true, Ordering::SeqCst);
                    }
                    let scrubbed = scrubber.scrub_chunk(chunk);
                    if !scrubbed.is_empty() {
                        on_chunk(&scrubbed, kind);
                        scrubbed_all.extend_from_slice(&scrubbed);
                    }
                    break;
                }

                let scrubbed = scrubber.scrub_chunk(chunk);
                if !scrubbed.is_empty() {
                    on_chunk(&scrubbed, kind);
                    scrubbed_all.extend_from_slice(&scrubbed);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    let remaining = scrubber.finish();
    if !remaining.is_empty() {
        on_chunk(&remaining, kind);
        scrubbed_all.extend_from_slice(&remaining);
    }

    DrainResult {
        scrubbed_bytes: scrubbed_all,
        total_raw_bytes: accounting.total_drained_bytes(),
        limit_exceeded: accounting.is_exhausted(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubber_redacts_single_chunk_secrets() {
        let mut scrubber = SecretScrubber::from_strings(&["my-secret-token", "password123"]);
        let chunk = b"Hello my-secret-token and password123!";
        let scrubbed = scrubber.scrub_chunk(chunk);
        let remaining = scrubber.finish();
        let full = [scrubbed, remaining].concat();
        let s = String::from_utf8_lossy(&full);
        assert_eq!(s, "Hello [REDACTED] and [REDACTED]!");
    }

    #[test]
    fn scrubber_redacts_across_chunk_boundaries() {
        let mut scrubber = SecretScrubber::from_strings(&["SUPER_SECRET"]);
        // Split SUPER_SECRET: "SUPER_" then "SECRET"
        let chunk1 = b"The key is SUPE";
        let chunk2 = b"R_SECR";
        let chunk3 = b"ET is here";

        let mut out = Vec::new();
        out.extend(scrubber.scrub_chunk(chunk1));
        out.extend(scrubber.scrub_chunk(chunk2));
        out.extend(scrubber.scrub_chunk(chunk3));
        out.extend(scrubber.finish());

        let result = String::from_utf8_lossy(&out);
        assert_eq!(result, "The key is [REDACTED] is here");
    }

    #[test]
    fn scrubber_handles_single_byte_splits_at_every_boundary() {
        let secret = "SECRET";
        for split_pos in 1..secret.len() {
            let mut scrubber = SecretScrubber::from_strings(&[secret]);
            let p1 = &secret.as_bytes()[..split_pos];
            let p2 = &secret.as_bytes()[split_pos..];

            let mut out = Vec::new();
            out.extend(scrubber.scrub_chunk(b"prefix-"));
            out.extend(scrubber.scrub_chunk(p1));
            out.extend(scrubber.scrub_chunk(p2));
            out.extend(scrubber.scrub_chunk(b"-suffix"));
            out.extend(scrubber.finish());

            let result = String::from_utf8_lossy(&out);
            assert_eq!(
                result, "prefix-[REDACTED]-suffix",
                "failed for split_pos {}",
                split_pos
            );
        }
    }

    #[test]
    fn scrubber_handles_arbitrary_non_utf8_bytes() {
        let secret = vec![0xFF, 0xFE, 0xAA, 0xBB];
        let mut scrubber = SecretScrubber::new(&[secret]);

        let data = [0x00, 0x80, 0xFF, 0xFE, 0xAA, 0xBB, 0x01, 0x99];
        let mut out = Vec::new();
        out.extend(scrubber.scrub_chunk(&data[..4]));
        out.extend(scrubber.scrub_chunk(&data[4..]));
        out.extend(scrubber.finish());

        assert!(!out.windows(4).any(|w| w == [0xFF, 0xFE, 0xAA, 0xBB]));
        assert!(String::from_utf8_lossy(&out).contains("[REDACTED]"));
    }

    #[test]
    fn output_accounting_detects_limit_exceeded() {
        let mut accounting = OutputAccounting::new(100);
        assert!(!accounting.record_bytes(50));
        assert!(!accounting.is_exhausted());
        assert!(!accounting.record_bytes(50));
        assert!(!accounting.is_exhausted());
        // 101 bytes > 100 limit
        assert!(accounting.record_bytes(1));
        assert!(accounting.is_exhausted());
    }

    #[test]
    fn drain_stream_terminates_on_output_exhaustion() {
        let data = [b'A'; 200];
        let scrubber = SecretScrubber::new(&[]);
        let cancel = Arc::new(AtomicBool::new(false));

        let res = drain_stream(
            &data[..],
            scrubber,
            100, // limit 100 bytes
            Some(Arc::clone(&cancel)),
            |_chunk, _kind| {},
            EventKind::Stdout,
        );

        assert!(res.limit_exceeded);
        assert!(cancel.load(Ordering::SeqCst));
        assert!(res.total_raw_bytes > 100);
    }
}
