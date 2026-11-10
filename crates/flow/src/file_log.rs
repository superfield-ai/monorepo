//! A [`LogStore`] over one `events.jsonl` file: one record per line, appended
//! in order, replayed in order.
//!
//! A crash can leave a last line without its newline. [`FileLog::replay`]
//! ignores that line and cuts it off the file, so the next append starts on a
//! clean line. Every complete line must decode: a bad line in the middle is an
//! error, never skipped.

use crate::ports::LogStore;
use forge_flow_model::event_log::{decode_line, encode_line, LogRecord};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct FileLog {
    path: PathBuf,
    /// The records known to be in the file, once it has been read.
    known: Option<Vec<LogRecord>>,
}

impl FileLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        FileLog {
            path: path.into(),
            known: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<Vec<LogRecord>, String> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("could not read {}: {e}", self.path.display())),
        };
        let complete = bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1);
        if complete < bytes.len() {
            // A torn last line: cut it off so appends start on a clean line.
            let file = OpenOptions::new()
                .write(true)
                .open(&self.path)
                .map_err(|e| format!("could not open {}: {e}", self.path.display()))?;
            file.set_len(complete as u64)
                .map_err(|e| format!("could not trim {}: {e}", self.path.display()))?;
        }
        let text = std::str::from_utf8(&bytes[..complete])
            .map_err(|e| format!("{} is not UTF-8: {e}", self.path.display()))?;
        let mut records = Vec::new();
        for (number, line) in text.lines().enumerate() {
            let record = decode_line(line)
                .map_err(|e| format!("{}:{}: {e}", self.path.display(), number + 1))?;
            if record.seq != number as u64 {
                return Err(format!(
                    "{}:{}: record has seq {} where {} was expected",
                    self.path.display(),
                    number + 1,
                    record.seq,
                    number
                ));
            }
            records.push(record);
        }
        Ok(records)
    }
}

impl LogStore for FileLog {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        let records = self.read()?;
        self.known = Some(records.clone());
        Ok(records)
    }

    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        if self.known.is_none() {
            self.replay()?;
        }
        let known = self.known.as_mut().expect("read above");
        let mut fresh = Vec::new();
        for record in records {
            let have = known.len() as u64 + fresh.len() as u64;
            if record.seq < have {
                // Already durable: honour the key by appending nothing.
                let existing = if (record.seq as usize) < known.len() {
                    &known[record.seq as usize]
                } else {
                    &fresh[record.seq as usize - known.len()]
                };
                if existing != record {
                    return Err(format!(
                        "{}: seq {} is already in the log with different content",
                        self.path.display(),
                        record.seq
                    ));
                }
            } else if record.seq == have {
                fresh.push(record.clone());
            } else {
                return Err(format!(
                    "{}: append has seq {} where {} was expected",
                    self.path.display(),
                    record.seq,
                    have
                ));
            }
        }
        if fresh.is_empty() {
            return Ok(());
        }
        let mut text = String::new();
        for record in &fresh {
            text.push_str(&encode_line(record));
            text.push('\n');
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("could not open {}: {e}", self.path.display()))?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_data())
            .map_err(|e| format!("could not append to {}: {e}", self.path.display()))?;
        known.extend(fresh);
        Ok(())
    }
}
