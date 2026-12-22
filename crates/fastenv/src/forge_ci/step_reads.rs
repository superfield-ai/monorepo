//! Records the files a step opens under its source folder, with inotify.
//!
//! Mechanism: the caller's process watches every directory of the source volume's data directory on the host. A job
//! sees that directory through a bind mount, so an open inside the job is an open of the same inode, and the watch
//! reports it. This needs no privilege, loads no BPF program (N-4) and changes neither the launcher nor the job.
//!
//! What it cannot see is a fact of every record, so every record names it as a [`ReadGap`]: a `stat`, a failed
//! lookup, a file outside the source folder, the clock, the network. Such a record is incomplete, and an incomplete
//! record means the check runs again. No code path here makes a complete record today.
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

use super::{ForgeCiUnsupported, StepReadSet};

/// How many directories one record watches. Watches are a budget the whole user shares.
const MAX_DIRS: usize = 65_536;

const READS: u32 = libc::IN_OPEN | libc::IN_ACCESS;
const CHANGES: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;
const LOST: u32 = libc::IN_IGNORED | libc::IN_UNMOUNT;

/// Something a record did not observe. One is enough to make the record incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadGap {
    /// A `stat`, a `readlink`, an existence check or a failed lookup. inotify reports none of them.
    MetadataNotObserved,
    /// A file of the image, a tool, or a file of another volume.
    OutsideSourceNotObserved,
    /// The clock, the environment and random numbers.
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
}

/// A running record. Begin it before the job starts, and finish it after the job's exit was observed.
pub struct StepReadRecorder {
    step_id: String,
    stop: File,
    thread: Option<JoinHandle<Seen>>,
}

impl StepReadRecorder {
    /// Watch `source`, the source volume's data directory on the host. A folder that cannot be watched whole is
    /// refused: there is no record then, and no record means the check runs again.
    pub fn begin(source: &Path, step_id: &str) -> Result<Self, ForgeCiUnsupported> {
        let refuse = |what: &str, e: &dyn std::fmt::Display| {
            ForgeCiUnsupported::StepReadsNotStarted(format!("{what}: {e}"))
        };
        let mut watcher =
            Watcher::open(source).map_err(|e| refuse("the source folder cannot be watched", &e))?;
        // SAFETY: eventfd takes no pointer, and a non-negative result is a descriptor only this code owns.
        let stop = unsafe {
            let fd = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if fd < 0 {
                return Err(refuse("no stop signal", &io::Error::last_os_error()));
            }
            File::from(OwnedFd::from_raw_fd(fd))
        };
        let wake = stop
            .try_clone()
            .map_err(|e| refuse("no stop signal", &e))?;
        let thread = std::thread::Builder::new()
            .name("step-reads".to_string())
            .spawn(move || {
                watcher.run(&wake);
                watcher.seen
            })
            .map_err(|e| refuse("no recorder thread", &e))?;
        Ok(Self {
            step_id: step_id.to_string(),
            stop,
            thread: Some(thread),
        })
    }

    /// Stop watching and give the record. Events the kernel queued before this call are in it.
    pub fn finish(mut self, end: StepEnd) -> StepReadSet {
        let mut seen = self.stop().unwrap_or_else(|| Seen {
            paths: BTreeSet::new(),
            gaps: BTreeSet::from([ReadGap::WatchLost]),
        });
        seen.gaps.extend([
            ReadGap::MetadataNotObserved,
            ReadGap::OutsideSourceNotObserved,
            ReadGap::AmbientInputNotObserved,
        ]);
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
            let gone = |e: &io::Error| {
                e.kind() == io::ErrorKind::NotFound && !rel.as_os_str().is_empty()
            };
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
