//! Records the files a step opens under its source folder, with inotify, and closes what inotify cannot see.
//!
//! Mechanism: the caller's process watches every directory of the source volume's data directory on the host. A job
//! sees that directory through a bind mount, so an open inside the job is an open of the same inode, and the watch
//! reports it. This needs no privilege, loads no BPF program (N-4) and changes neither the launcher nor the job.
//!
//! inotify reports no `stat`, no failed lookup and no file outside the folder. Those are not watched. They are pinned:
//!
//! - inside the folder, every such answer comes from the tree's names and metadata, so the record holds a digest of
//!   the whole tree ([`super::source_tree`]);
//! - outside it, the caller states what the job sees ([`StepInputs`]): a digest of the image, command and settings,
//!   and the other mounts, which must be empty.
//!
//! What nothing can observe from outside is the clock, random numbers, the kernel's own files, file times and the
//! order of a listing. Only a person can say that a step does not depend on them. Without that statement the record
//! names the gap. The record is complete only when no gap is left, and an incomplete record means the check runs again.
//!
//! Two ways were rejected. A seccomp notification or a tracer reads the path from the job's memory, and another thread
//! can change it after the read, so it can miss a file. Answering the call for the job would go around the job's own
//! Landlock rules.
//!
//! The record can hold more than the step read. Any process that opens a source file during the step is in it.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

use super::{source_tree, ForgeCiUnsupported, StepReadSet};

/// How many directories one record watches. Watches are a budget the whole user shares.
const MAX_DIRS: usize = 65_536;

const READS: u32 = libc::IN_OPEN | libc::IN_ACCESS;
const CHANGES: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_CLOSE_WRITE
    | libc::IN_ATTRIB
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;
const LOST: u32 = libc::IN_IGNORED | libc::IN_UNMOUNT;

/// Something a record did not observe. One is enough to make the record incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadGap {
    /// A `stat`, a `readlink`, an existence check or a failed lookup, because the tree holds an entry its digest
    /// cannot describe.
    MetadataNotObserved,
    /// A file of the image, a tool, or a file of another volume. The caller did not pin them, or a mount it called
    /// empty was not.
    OutsideSourceNotObserved,
    /// The clock, random numbers, the kernel's own files, file times and listing order. Nobody declared that the
    /// step does not depend on them.
    AmbientInputNotObserved,
    /// The job could reach the network.
    NetworkNotObserved,
    /// The kernel dropped events because the queue was full.
    QueueOverflow,
    /// A watch went away, or the events could not be read.
    WatchLost,
    /// The source folder changed during the step.
    TreeChanged,
    /// A file name is not UTF-8, so the record cannot hold it.
    PathNotText,
    /// The step was not seen to end, so it may still read.
    StepNotEnded,
    /// A file the step opened could not be read again for its digest.
    ContentsNotRead,
}

/// What the caller states about everything the step can see besides its source folder. The default states nothing, and
/// then no record is complete.
#[derive(Debug, Clone, Default)]
pub struct StepInputs {
    /// A digest over everything else that decides the step: the pinned image, the command, the environment, the limits
    /// and the mount paths. `None` when any of them is not pinned.
    pub outside: Option<String>,
    /// The host folder of each writable mount. Each must be empty before the job starts.
    pub empty_at_start: Vec<PathBuf>,
    /// The host folder of each other read-only mount. Each must be empty from the start to the end.
    pub empty_throughout: Vec<PathBuf>,
    /// A person declared that the step does not depend on the clock, on random numbers, on the kernel's own files, on
    /// file times or on listing order.
    pub declared_deterministic: bool,
}

/// What the caller knows about the step when it ends the record.
#[derive(Debug, Clone, Copy)]
pub struct StepEnd {
    /// The step's job was observed to exit.
    pub exited: bool,
    /// The job was granted any egress endpoint.
    pub had_network: bool,
}

#[derive(Default)]
struct Seen {
    paths: BTreeSet<String>,
    gaps: BTreeSet<ReadGap>,
    shape: Option<String>,
    contents: Option<String>,
}

/// A running record. Begin it before the job starts, and finish it after the job's exit was observed.
pub struct StepReadRecorder {
    step_id: String,
    inputs: StepInputs,
    /// The stamp of each folder of `inputs.empty_throughout` at the start. `None` when a stated folder was not empty.
    still: Option<Vec<String>>,
    stop: File,
    thread: Option<JoinHandle<Seen>>,
}

impl StepReadRecorder {
    /// Watch `source`, the source volume's data directory on the host. A folder that cannot be watched whole is
    /// refused: there is no record then, and no record means the check runs again.
    pub fn begin(source: &Path, step_id: &str) -> Result<Self, ForgeCiUnsupported> {
        Self::begin_with(source, step_id, StepInputs::default())
    }

    /// [`Self::begin`] for a step whose other inputs the caller pinned.
    pub fn begin_with(
        source: &Path,
        step_id: &str,
        inputs: StepInputs,
    ) -> Result<Self, ForgeCiUnsupported> {
        let refuse = |what: &str, e: &dyn std::fmt::Display| {
            ForgeCiUnsupported::StepReadsNotStarted(format!("{what}: {e}"))
        };
        let mut watcher =
            Watcher::open(source).map_err(|e| refuse("the source folder cannot be watched", &e))?;
        let still = empty_stamps(&inputs.empty_at_start)
            .and_then(|_| empty_stamps(&inputs.empty_throughout));
        let source = source.to_path_buf();
        // Read after the watches are in place, so a change from here on is either reported or moves the stamp.
        let before = source_tree::read(&source).ok();
        watcher.drain(false);
        // SAFETY: eventfd takes no pointer, and a non-negative result is a descriptor only this code owns.
        let stop = unsafe {
            let fd = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if fd < 0 {
                return Err(refuse("no stop signal", &io::Error::last_os_error()));
            }
            File::from(OwnedFd::from_raw_fd(fd))
        };
        let wake = stop.try_clone().map_err(|e| refuse("no stop signal", &e))?;
        let thread = std::thread::Builder::new()
            .name("step-reads".to_string())
            .spawn(move || {
                watcher.run(&wake);
                watcher.close(&source, before);
                watcher.seen
            })
            .map_err(|e| refuse("no recorder thread", &e))?;
        Ok(Self {
            step_id: step_id.to_string(),
            inputs,
            still,
            stop,
            thread: Some(thread),
        })
    }

    /// Stop watching and give the record. Events the kernel queued before this call are in it.
    pub fn finish(mut self, end: StepEnd) -> StepReadSet {
        let mut seen = self.stop().unwrap_or_else(|| Seen {
            gaps: BTreeSet::from([ReadGap::WatchLost]),
            ..Seen::default()
        });
        if seen.shape.is_none() {
            seen.gaps.insert(ReadGap::MetadataNotObserved);
        }
        if seen.contents.is_none() {
            seen.gaps.insert(ReadGap::ContentsNotRead);
        }
        let still =
            self.still.is_some() && empty_stamps(&self.inputs.empty_throughout) == self.still;
        if self.inputs.outside.is_none() || !still {
            seen.gaps.insert(ReadGap::OutsideSourceNotObserved);
        }
        if !self.inputs.declared_deterministic {
            seen.gaps.insert(ReadGap::AmbientInputNotObserved);
        }
        if end.had_network {
            seen.gaps.insert(ReadGap::NetworkNotObserved);
        }
        if !end.exited {
            seen.gaps.insert(ReadGap::StepNotEnded);
        }
        StepReadSet {
            step_id: std::mem::take(&mut self.step_id),
            paths: seen.paths.into_iter().collect(),
            complete: seen.gaps.is_empty(),
            gaps: seen.gaps.into_iter().collect(),
            shape: seen.shape,
            contents: seen.contents,
            outside: self.inputs.outside.take(),
            declared_deterministic: self.inputs.declared_deterministic,
        }
    }

    fn stop(&mut self) -> Option<Seen> {
        let thread = self.thread.take()?;
        // An eventfd write of one fails only when the counter is full, and then the thread is already awake.
        let _ = self.stop.write_all(&1u64.to_ne_bytes());
        thread.join().ok()
    }
}

impl Drop for StepReadRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The stamp of each folder, or `None` when one of them holds anything or cannot be read.
fn empty_stamps(dirs: &[PathBuf]) -> Option<Vec<String>> {
    dirs.iter()
        .map(|dir| {
            if std::fs::read_dir(dir).ok()?.next().is_some() {
                return None;
            }
            source_tree::read(dir).ok().map(|t| t.stamp)
        })
        .collect()
}

struct Watcher {
    events: File,
    /// Watch descriptor to the directory's path relative to the source. The source itself is the empty path.
    dirs: HashMap<i32, PathBuf>,
    seen: Seen,
}

impl Watcher {
    fn open(source: &Path) -> io::Result<Self> {
        // SAFETY: inotify_init1 takes no pointer, and a non-negative result is a descriptor only this code owns.
        let events = unsafe {
            let fd = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            File::from(OwnedFd::from_raw_fd(fd))
        };
        let mut watcher = Self {
            events,
            dirs: HashMap::new(),
            seen: Seen::default(),
        };
        watcher.watch_tree(source)?;
        Ok(watcher)
    }

    /// Watch each directory before it is listed, so a directory made meanwhile is either listed or reported.
    fn watch_tree(&mut self, source: &Path) -> io::Result<()> {
        let mut pending = vec![PathBuf::new()];
        while let Some(rel) = pending.pop() {
            if self.dirs.len() >= MAX_DIRS {
                return Err(io::Error::other(format!(
                    "it holds more than {MAX_DIRS} directories"
                )));
            }
            let dir = source.join(&rel);
            let gone =
                |e: &io::Error| e.kind() == io::ErrorKind::NotFound && !rel.as_os_str().is_empty();
            match self.add_watch(&dir, &rel) {
                Ok(()) => {}
                Err(e) if gone(&e) => {
                    self.seen.gaps.insert(ReadGap::TreeChanged);
                    continue;
                }
                Err(e) => return Err(e),
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if gone(&e) => {
                    self.seen.gaps.insert(ReadGap::TreeChanged);
                    continue;
                }
                Err(e) => return Err(e),
            };
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    pending.push(rel.join(entry.file_name()));
                }
            }
            // The walk's own opens are not the step's. Drained per directory, they cannot fill the queue.
            self.drain(false);
        }
        Ok(())
    }

    fn add_watch(&mut self, dir: &Path, rel: &Path) -> io::Result<()> {
        let path = CString::new(dir.as_os_str().as_bytes())?;
        let mask = READS | CHANGES | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        let wd = unsafe { libc::inotify_add_watch(self.events.as_raw_fd(), path.as_ptr(), mask) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        if self.dirs.insert(wd, rel.to_path_buf()).is_some() {
            // One directory under two paths: an event would name only one of them.
            self.seen.gaps.insert(ReadGap::WatchLost);
        }
        Ok(())
    }

    /// Collect until `stop` is signalled, then take what is still queued.
    fn run(&mut self, stop: &File) {
        let mut fds = [
            libc::pollfd {
                fd: self.events.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            // SAFETY: `fds` is an array of two valid entries, and both descriptors outlive the loop.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.seen.gaps.insert(ReadGap::WatchLost);
                return;
            }
            if !self.drain(true) || fds[1].revents != 0 {
                return;
            }
        }
    }

    /// After the step: read the tree and the opened files again, and then take what changed meanwhile. The opens this
    /// makes are not the step's.
    fn close(&mut self, source: &Path, before: Option<source_tree::Tree>) {
        self.drain(true);
        let paths: Vec<String> = self.seen.paths.iter().cloned().collect();
        self.seen.contents = source_tree::contents(source, &paths).ok();
        if let (Some(before), Ok(after)) = (before, source_tree::read(source)) {
            if before.stamp != after.stamp {
                self.seen.gaps.insert(ReadGap::TreeChanged);
            }
            self.seen.shape = Some(after.shape);
        }
        self.drain(false);
    }

    /// Read every queued event. With `record` false an open is dropped, and a change still counts. False when the
    /// events cannot be read any more.
    fn drain(&mut self, record: bool) -> bool {
        let mut buf = [0u8; 65_536];
        loop {
            match self.events.read(&mut buf) {
                Ok(0) => return true,
                Ok(n) => self.take(&buf[..n], record),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.seen.gaps.insert(ReadGap::WatchLost);
                    return false;
                }
            }
        }
    }

    /// `struct inotify_event`: wd, mask, cookie, len, each four bytes, then `len` bytes of a NUL-padded name.
    fn take(&mut self, mut bytes: &[u8], record: bool) {
        const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
        while bytes.len() >= HEADER {
            let word = |at: usize| {
                u32::from_ne_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
            };
            let (wd, mask, len) = (word(0) as i32, word(4), word(12) as usize);
            let Some(name) = bytes.get(HEADER..HEADER + len) else {
                self.seen.gaps.insert(ReadGap::WatchLost);
                return;
            };
            let name = name.split(|b| *b == 0).next().unwrap_or_default();
            self.event(wd, mask, OsStr::from_bytes(name), record);
            bytes = &bytes[HEADER + len..];
        }
    }

    fn event(&mut self, wd: i32, mask: u32, name: &OsStr, record: bool) {
        if mask & libc::IN_Q_OVERFLOW != 0 {
            self.seen.gaps.insert(ReadGap::QueueOverflow);
        }
        if mask & LOST != 0 {
            self.seen.gaps.insert(ReadGap::WatchLost);
        }
        if mask & CHANGES != 0 {
            self.seen.gaps.insert(ReadGap::TreeChanged);
        }
        if !record || mask & READS == 0 {
            return;
        }
        let Some(dir) = self.dirs.get(&wd) else {
            self.seen.gaps.insert(ReadGap::WatchLost);
            return;
        };
        let path = if name.is_empty() {
            dir.clone()
        } else {
            dir.join(name)
        };
        match path.to_str() {
            // A listed directory ends in a slash. The source folder itself is `./`.
            Some("") => self.seen.paths.insert("./".to_string()),
            Some(text) if mask & libc::IN_ISDIR != 0 => self.seen.paths.insert(format!("{text}/")),
            Some(text) => self.seen.paths.insert(text.to_string()),
            None => self.seen.gaps.insert(ReadGap::PathNotText),
        };
    }
}
