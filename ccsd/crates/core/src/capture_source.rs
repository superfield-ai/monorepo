//! The extra monitor adapters of ADR 0006: a container's stdout log, one CI job
//! log, and one terminal capture. Each is its own compiled-in [`LogSource`]
//! with its own declared [`Coverage`], and none inherits another's claim.
//!
//! What they share is mechanism, not coverage. Each reads one configured file
//! through [`FileSource`], so identity is `(dev, inode)` plus generation and
//! offset, a rename drains the old file, a truncation is a counted `truncated`
//! gap, and an acknowledgment must carry the digest of exactly the raw bytes
//! served. What each adds is its own check that the file is the raw capture it
//! declares, and the refusal of a redacted stream.
//!
//! Rules, all fail closed:
//!
//! * A path that names the redacted stream (`redacted`, `public`, `masked` or
//!   `scrubbed` in the file name, or a `p<digits>.log` public segment) is
//!   [`SourceFault::RedactedStream`] at open, and nothing is read. A runner
//!   that masks secrets before writing its log gives the scanner nothing to
//!   find, so the adapter is never pointed at it by accident.
//! * A file whose name or first bytes are not the adapter's declared layout is
//!   [`SourceFault::UnsupportedSource`]. A Docker log is not a CI log.
//! * [`coverage_for`] answers every other source type with an explicit
//!   [`Coverage::Unsupported`], never silence and never another adapter's
//!   claim.
//!
//! Not proven: the files are written by a fixture in the tests. No real
//! container runtime, CI runner or terminal wrote them. The redacted-stream
//! check reads the file name and cannot tell a masked CI log written under an
//! innocent name. The monitor ran as one host UID.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::file_source::FileSource;
use crate::log_source::{
    Acked, Batch, Cursor, Defeat, Gap, GapKind, LogSource, Receipt, SourceFault, SourceHealth,
};

/// What one adapter declares it covers, and what it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Declared {
    pub adapter: &'static str,
    pub kind: &'static str,
    pub covers: &'static str,
    pub does_not_cover: &'static str,
}

/// The answer for one source type. Never inherited from another type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Supported(Declared),
    Unsupported {
        kind: &'static str,
        reason: &'static str,
    },
}

pub const CONTAINER: Declared = Declared {
    adapter: "ContainerStdoutSource",
    kind: "container",
    covers:
        "one container's raw json-file stdout and stderr log (<id>-json.log), before any redaction",
    does_not_cover:
        "other log drivers, journald, a container's files, a log the runtime already rotated away",
};
pub const CI: Declared = Declared {
    adapter: "CiLogSource",
    kind: "ci",
    covers: "one CI job's raw log file (ci-job-<id>.log) as the runner wrote it",
    does_not_cover:
        "logs a hosted runner masked before writing, artifacts, a log fetched over an API",
};
pub const TERMINAL: Declared = Declared {
    adapter: "TerminalCaptureSource",
    kind: "terminal",
    covers: "one script(1) typescript file (<name>.typescript), bytes as the pty carried them",
    does_not_cover: "a shell run outside the capture, scrollback, a multiplexer's own history",
};

/// Every source type this crate builds an adapter for, by its own name.
pub const BUILT: [Declared; 3] = [CONTAINER, CI, TERMINAL];

/// Source types named in ADR 0006 and not built, each with its own reason.
pub const NOT_BUILT: [(&str, &str); 7] = [
    ("git-hook", "no adapter: hook output is not captured"),
    ("shell-history", "no adapter: history files are not read"),
    ("clipboard", "no adapter: the clipboard is not observed"),
    ("kubernetes", "no adapter: pod logs are not read"),
    (
        "editor-file",
        "no adapter: editor buffers and files are not read",
    ),
    ("browser-tool", "no adapter: browser tools are not observed"),
    ("extension-log", "no adapter: extension logs are not read"),
];

/// The coverage of one source type. An unknown type is unsupported too.
pub fn coverage_for(kind: &str) -> Coverage {
    if let Some(d) = BUILT.iter().find(|d| d.kind == kind) {
        return Coverage::Supported(*d);
    }
    for (k, reason) in NOT_BUILT {
        if k == kind {
            return Coverage::Unsupported { kind: k, reason };
        }
    }
    Coverage::Unsupported {
        kind: "unknown",
        reason: "not a source type this build knows",
    }
}

/// The explicit unsupported-coverage report: one entry per type not built.
pub fn unsupported_report() -> Vec<Coverage> {
    NOT_BUILT
        .iter()
        .map(|(kind, reason)| Coverage::Unsupported { kind, reason })
        .collect()
}

/// Counted losses an adapter recorded, by kind, and whether the stream is
/// complete. Never inherited: each adapter reports its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counted {
    pub adapter: &'static str,
    pub truncated: usize,
    pub segment_lost: usize,
    pub restart: usize,
    pub other: usize,
    pub complete: bool,
}

fn count(adapter: &'static str, gaps: &[Gap]) -> Counted {
    let n = |k: GapKind| gaps.iter().filter(|g| g.kind == k).count();
    let (truncated, segment_lost, restart) = (
        n(GapKind::Truncated),
        n(GapKind::SegmentLost),
        n(GapKind::Restart),
    );
    let other = gaps.len() - truncated - segment_lost - restart;
    Counted {
        adapter,
        truncated,
        segment_lost,
        restart,
        other,
        complete: gaps.is_empty(),
    }
}

/// True when the file name is the redacted public stream's.
pub fn names_redacted_stream(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ["redacted", "public", "masked", "scrubbed"]
        .iter()
        .any(|t| name.contains(t))
    {
        return true;
    }
    name.strip_prefix('p')
        .and_then(|r| r.strip_suffix(".log"))
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

fn first_bytes(path: &Path, n: usize) -> Result<Vec<u8>, SourceFault> {
    let mut f = File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => SourceFault::SourceMissing,
        std::io::ErrorKind::PermissionDenied => SourceFault::PermissionLost,
        _ => SourceFault::Unreadable,
    })?;
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(_) => return Err(SourceFault::Unreadable),
        }
    }
    buf.truncate(got);
    Ok(buf)
}

macro_rules! adapter {
    ($name:ident, $decl:expr, $suffix:expr, $prefix:expr, $head:expr) => {
        /// One configured capture file as its own [`LogSource`]. See the
        /// module docs and this adapter's [`Declared`] coverage.
        pub struct $name {
            inner: FileSource,
            path: PathBuf,
            defeat: Defeat,
        }

        impl $name {
            pub const DECLARED: Declared = $decl;

            /// `path` is the one configured file. Nothing is read until
            /// [`LogSource::open`], which is where a redacted stream or a
            /// file of another layout is refused.
            pub fn new(source_id: &str, path: &Path, now: u64, held_limit: u64) -> $name {
                $name {
                    inner: FileSource::new(source_id, path, now, held_limit),
                    path: path.to_path_buf(),
                    defeat: Defeat::None,
                }
            }

            pub fn set_lag_threshold(&mut self, secs: u64) {
                self.inner.set_lag_threshold(secs);
            }

            pub fn gaps(&self) -> &[Gap] {
                self.inner.gaps()
            }

            pub fn generation(&self) -> u64 {
                self.inner.generation()
            }

            /// This adapter's own declared coverage.
            pub fn coverage(&self) -> Coverage {
                Coverage::Supported(Self::DECLARED)
            }

            /// This adapter's own counted losses.
            pub fn counted(&self) -> Counted {
                count(Self::DECLARED.adapter, self.inner.gaps())
            }

            fn check_layout(&self) -> Result<(), SourceFault> {
                if self.defeat != Defeat::AcceptRedactedStream && names_redacted_stream(&self.path)
                {
                    return Err(SourceFault::RedactedStream);
                }
                let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let suffix: &str = $suffix;
                let prefix: &str = $prefix;
                if !name.ends_with(suffix) || !name.starts_with(prefix) {
                    return Err(SourceFault::UnsupportedSource);
                }
                let head: &[u8] = $head;
                if !head.is_empty() {
                    let got = first_bytes(&self.path, head.len())?;
                    if !got.is_empty() && !got.starts_with(&head[..got.len().min(head.len())]) {
                        return Err(SourceFault::UnsupportedSource);
                    }
                }
                Ok(())
            }
        }

        impl LogSource for $name {
            fn source_id(&self) -> &str {
                self.inner.source_id()
            }

            fn open(&mut self, from: Option<&Cursor>) -> Result<Cursor, SourceFault> {
                self.check_layout()?;
                self.inner.open(from)
            }

            fn read_batch(&mut self, max_bytes: u64) -> Result<Batch, SourceFault> {
                self.inner.read_batch(max_bytes)
            }

            fn ack(&mut self, receipt: &Receipt) -> Result<Acked, SourceFault> {
                self.inner.ack(receipt)
            }

            fn health(&self, now: u64) -> SourceHealth {
                self.inner.health(now)
            }

            fn close(&mut self) {
                self.inner.close();
            }

            fn note_progress(&mut self, now: u64) {
                self.inner.note_progress(now);
            }

            fn set_defeat(&mut self, d: Defeat) {
                self.defeat = d;
                self.inner.set_defeat(d);
            }
        }
    };
}

adapter!(
    ContainerStdoutSource,
    CONTAINER,
    "-json.log",
    "",
    b"{\"log\":\""
);
adapter!(CiLogSource, CI, ".log", "ci-job-", b"");
adapter!(
    TerminalCaptureSource,
    TERMINAL,
    ".typescript",
    "",
    b"Script started on"
);
