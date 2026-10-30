//! Durable execution identity and journal. The journal binds one execution id to one graph digest. A restart
//! replays it, so an acknowledged node is never run again and the retry bound survives the restart.
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// An attempt began. Written before the effect, so a crash mid-attempt still counts against the bound.
    Started {
        node: String,
        attempt: u64,
    },
    /// The node finished: a workload acknowledged, an approval verified, or a join satisfied.
    Done {
        node: String,
    },
    Cancelled,
}

#[derive(Debug, PartialEq, Eq)]
pub enum JournalError {
    /// The execution id is already bound to another graph digest.
    DigestMismatch,
    Io(String),
    Corrupt(String),
}

pub trait Journal: Send {
    /// Bind the execution id to the graph digest, or confirm an existing binding.
    fn bind(&mut self, execution: &str, digest: &[u8; 32]) -> Result<(), JournalError>;
    fn append(&mut self, event: Event) -> Result<(), JournalError>;
    fn replay(&self) -> Result<Vec<Event>, JournalError>;
}

fn hex(d: &[u8; 32]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// In-memory journal. The same value can be handed to a second runner to model a restart.
#[derive(Default)]
pub struct MemoryJournal {
    binding: Option<(String, [u8; 32])>,
    events: Vec<Event>,
}

impl Journal for MemoryJournal {
    fn bind(&mut self, execution: &str, digest: &[u8; 32]) -> Result<(), JournalError> {
        match &self.binding {
            Some((e, d)) if e == execution && d == digest => Ok(()),
            Some(_) => Err(JournalError::DigestMismatch),
            None => {
                self.binding = Some((execution.to_string(), *digest));
                Ok(())
            }
        }
    }
    fn append(&mut self, event: Event) -> Result<(), JournalError> {
        self.events.push(event);
        Ok(())
    }
    fn replay(&self) -> Result<Vec<Event>, JournalError> {
        Ok(self.events.clone())
    }
}

/// Append-only line file, synced on every append. Ids are validated by the runner to `[A-Za-z0-9_.-]`.
pub struct FileJournal {
    path: PathBuf,
}

impl FileJournal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    fn write(&self, line: &str) -> Result<(), JournalError> {
        let mut f: File = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| JournalError::Io(e.to_string()))?;
        writeln!(f, "{line}").map_err(|e| JournalError::Io(e.to_string()))?;
        f.sync_all().map_err(|e| JournalError::Io(e.to_string()))
    }
    fn lines(&self) -> Result<Vec<String>, JournalError> {
        match File::open(&self.path) {
            Ok(f) => BufReader::new(f)
                .lines()
                .collect::<Result<_, _>>()
                .map_err(|e| JournalError::Io(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(JournalError::Io(e.to_string())),
        }
    }
}

impl Journal for FileJournal {
    fn bind(&mut self, execution: &str, digest: &[u8; 32]) -> Result<(), JournalError> {
        let want = format!("H {execution} {}", hex(digest));
        match self.lines()?.first() {
            Some(l) if *l == want => Ok(()),
            Some(l) if l.starts_with("H ") => Err(JournalError::DigestMismatch),
            Some(l) => Err(JournalError::Corrupt(l.clone())),
            None => self.write(&want),
        }
    }
    fn append(&mut self, event: Event) -> Result<(), JournalError> {
        self.write(&match event {
            Event::Started { node, attempt } => format!("S {node} {attempt}"),
            Event::Done { node } => format!("D {node}"),
            Event::Cancelled => "C".to_string(),
        })
    }
    fn replay(&self) -> Result<Vec<Event>, JournalError> {
        let mut out = Vec::new();
        for l in self.lines()?.iter().skip(1) {
            let p: Vec<&str> = l.split(' ').collect();
            out.push(match p.as_slice() {
                ["S", n, a] => Event::Started {
                    node: n.to_string(),
                    attempt: a.parse().map_err(|_| JournalError::Corrupt(l.clone()))?,
                },
                ["D", n] => Event::Done {
                    node: n.to_string(),
                },
                ["C"] => Event::Cancelled,
                _ => return Err(JournalError::Corrupt(l.clone())),
            });
        }
        Ok(out)
    }
}
