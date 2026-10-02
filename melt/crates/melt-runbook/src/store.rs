//! Receipts, completions, and attestations, sealed so they cannot be forged or edited (design: docs/design/runbooks.md).
//!
//! One record per (runbook, digest, step). Every record is sealed with the KMS (authenticated encryption), with the
//! runbook, digest, step, and record kind as context, so a record moved to another step or digest, or edited, fails to open.
//! The store is a directory that every node can reach. Nodes share the KMS key file, not a database.

use melt_cred::kms::Kms;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const KEY_ID: &str = "melt-runbook-records";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    /// A step finished successfully for this digest. Receipts carry a lifetime and a dependency hash.
    Completion,
    /// A human decision on a gate.
    Attestation,
}

impl RecordKind {
    fn name(self) -> &'static str {
        match self {
            RecordKind::Completion => "completion",
            RecordKind::Attestation => "attestation",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub kind: RecordKind,
    pub runbook: String,
    pub digest: String,
    pub step: String,
    /// Canonical hash of the full runbook content when this record was written.
    pub flow_hash: String,
    /// For receipt steps: a hash of the files the step depends on when it ran.
    pub depends_hash: Option<String>,
    pub created_at: u64,
    /// For receipt steps: when the receipt stops counting.
    pub expires_at: Option<u64>,
    pub node: String,
    /// For an attestation: who decided, and what they wrote.
    pub who: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    /// The record exists but does not open: tampered, moved, or sealed with another key.
    Tampered(String),
    BadName(&'static str),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "record store: {e}"),
            StoreError::Tampered(p) => {
                write!(f, "record {p} is tampered with or sealed with another key")
            }
            StoreError::BadName(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

pub struct FileStore {
    dir: PathBuf,
    kms: Arc<Kms>,
}

fn safe(s: &str, what: &'static str) -> Result<(), StoreError> {
    if s.is_empty()
        || s.len() > 128
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
        || s.contains("..")
    {
        return Err(StoreError::BadName(what));
    }
    Ok(())
}

fn context(kind: RecordKind, runbook: &str, digest: &str, step: &str) -> String {
    format!("{}|{runbook}|{digest}|{step}", kind.name())
}

impl FileStore {
    pub fn new(dir: &Path, kms: Arc<Kms>) -> Result<FileStore, StoreError> {
        fs::create_dir_all(dir)?;
        Ok(FileStore {
            dir: dir.to_path_buf(),
            kms,
        })
    }

    fn path(
        &self,
        kind: RecordKind,
        runbook: &str,
        digest: &str,
        step: &str,
    ) -> Result<PathBuf, StoreError> {
        safe(
            runbook,
            "runbook name has characters a record file name cannot hold",
        )?;
        safe(
            digest,
            "digest must be 1 to 128 characters of letters, digits, . _ - and :",
        )?;
        safe(
            step,
            "step id has characters a record file name cannot hold",
        )?;
        let mut hash = Sha256::new();
        for part in [kind.name(), runbook, digest, step] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok(self.dir.join(format!("{}__{hex}.rec", kind.name())))
    }

    pub fn put(&self, r: &Record) -> Result<(), StoreError> {
        let path = self.path(r.kind, &r.runbook, &r.digest, &r.step)?;
        let body = json!({
            "kind": r.kind.name(), "runbook": r.runbook, "digest": r.digest, "step": r.step, "flow_hash": r.flow_hash, "depends_hash": r.depends_hash,
            "created_at": r.created_at, "expires_at": r.expires_at, "node": r.node, "who": r.who, "detail": r.detail,
        })
        .to_string();
        let sealed = self
            .kms
            .encrypt(
                KEY_ID,
                &context(r.kind, &r.runbook, &r.digest, &r.step),
                body.as_bytes(),
            )
            .map_err(|_| StoreError::BadName("could not seal the record"))?;
        // Write to a temporary name and rename, so a reader never sees half a record.
        // The temporary name is unique to this write, so two writers of one record never share a file.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let written = (|| -> std::io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(sealed.as_bytes())?;
            f.sync_all()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        fs::rename(&tmp, &path)?;
        // Make the rename durable, so a crash cannot lose a record the engine already acted on.
        fs::File::open(&self.dir).and_then(|d| d.sync_all())?;
        Ok(())
    }

    pub fn remove(
        &self,
        kind: RecordKind,
        runbook: &str,
        digest: &str,
        step: &str,
    ) -> Result<(), StoreError> {
        let path = self.path(kind, runbook, digest, step)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StoreError::Io(e)),
        }
    }

    pub fn get(
        &self,
        kind: RecordKind,
        runbook: &str,
        digest: &str,
        step: &str,
    ) -> Result<Option<Record>, StoreError> {
        let path = self.path(kind, runbook, digest, step)?;
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let tampered = || StoreError::Tampered(path.display().to_string());
        let plain = self
            .kms
            .decrypt(KEY_ID, &context(kind, runbook, digest, step), text.trim())
            .map_err(|_| tampered())?;
        let v: Value = serde_json::from_slice(&plain).map_err(|_| tampered())?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        let n = |k: &str| v.get(k).and_then(Value::as_u64);
        // The sealed body must agree with the name it was filed under.
        if s("runbook").as_deref() != Some(runbook)
            || s("digest").as_deref() != Some(digest)
            || s("step").as_deref() != Some(step)
        {
            return Err(tampered());
        }
        Ok(Some(Record {
            kind,
            runbook: runbook.into(),
            digest: digest.into(),
            step: step.into(),
            flow_hash: s("flow_hash").unwrap_or_default(),
            depends_hash: s("depends_hash"),
            created_at: n("created_at").ok_or_else(tampered)?,
            expires_at: n("expires_at"),
            node: s("node").unwrap_or_default(),
            who: s("who"),
            detail: s("detail"),
        }))
    }
}

impl Record {
    /// Still counting at `now`? A record with no expiry never lapses on its own. It is bound to a digest.
    pub fn is_live(&self, now: u64) -> bool {
        self.expires_at.is_none_or(|e| now < e)
    }
}
