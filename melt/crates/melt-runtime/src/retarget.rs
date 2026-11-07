//! Point every program of an unpacked image at the image's own loader and libraries, so that a program the service
//! starts runs the same way the entry does. Design: `docs/design/runtime-unprivileged.md`, "Starting other programs
//! of the image".
//!
//! With no mount namespace, the loader path in a program's `PT_INTERP` header names the host's loader, which
//! Landlock refuses. [`tree`] walks a merged tree and replaces, by a copy and a rename, each file that needs it:
//!
//! - a dynamic program (ELF64 little-endian, `PT_INTERP`, no `DT_SONAME`) gets the tree's loader as its `PT_INTERP`
//!   and one `DT_RPATH` that lists the image's library directories in the tree;
//! - a shared library with `DT_RPATH` or `DT_RUNPATH` gets its entries moved into the tree, as one `DT_RPATH`;
//! - a script whose `#!` interpreter is in the tree names that interpreter's path in the tree.
//!
//! The new headers live in one new read-write `PT_LOAD` segment at the end of the copy, so nothing in the original
//! layout moves. A file is never written in place: the tree's entry may be a hard link into the layer cache, and
//! the rename replaces only that link.
//!
//! Every copy is written first. Then each copy is flushed with its own `fsync`, [`FLUSHERS`] at a time, and only
//! when all have returned is each renamed over its entry. No rename ever names a copy whose bytes are not on disk.
//! Flushes that run together share the file system's journal commits, so an image of hundreds of programs waits for
//! a few commits instead of one commit per copy, one after another.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::plain;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const DT_NULL: i64 = 0;
const DT_STRTAB: i64 = 5;
const DT_SONAME: i64 = 14;
const DT_RPATH: i64 = 15;
const DT_RUNPATH: i64 = 29;
const PHENT: usize = 56;
const DYNENT: usize = 16;
/// The last bytes of every file this module rewrote, so a second pass leaves it alone.
const MARK: &[u8] = b"\0melt-retarget-1\0";
/// The kernel reads this many bytes of a script for its `#!` line.
const SHEBANG_MAX: usize = 256;
/// More padding than this before the new segment means the file is not a program this module understands.
const MAX_PAD: u64 = 1 << 30;

static SEQ: AtomicU64 = AtomicU64::new(0);

/// What [`tree`] changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Changed {
    pub programs: usize,
    pub libraries: usize,
    pub scripts: usize,
}

/// Rewrite the programs, libraries, and scripts of `root` that need it (module comment). Safe to repeat: a file
/// rewritten before is left alone. Fails on an I/O error, or when `root` holds a character the library path cannot
/// carry.
pub(crate) fn tree(root: &Path) -> io::Result<Changed> {
    let root_text = root.to_string_lossy().into_owned();
    if root_text.contains(':') || root_text.contains('$') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the tree {} holds ':' or '$', which a library path cannot carry",
                root.display()
            ),
        ));
    }
    let dirs = library_dirs(root);
    let mut job = Job {
        root,
        rpath_tail: dirs.join(":").into_bytes(),
        loader: plain::find_loader(root).ok(),
        done: HashMap::new(),
        pending: Vec::new(),
        changed: Changed::default(),
    };
    let walked = job.walk(root);
    let outcome = walked.and_then(|()| job.commit());
    // A copy left over is unrenamed: an error stopped the walk or the commit before its rename.
    for (tmp, _) in job.pending.drain(..) {
        let _ = fs::remove_file(&tmp);
    }
    outcome?;
    Ok(job.changed)
}

/// How many copies are flushed at once. Not `syncfs`: it waits for every dirty page of the whole file system, which
/// on a shared host is other programs' writes too, and a loaded test spent most of 24 minutes in it.
const FLUSHERS: usize = 16;

/// `fsync` each copy, [`FLUSHERS`] at a time. Returns the first error after every flush has returned.
fn flush_all(copies: &[(PathBuf, PathBuf)]) -> io::Result<()> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        let flushers: Vec<_> = (0..FLUSHERS.min(copies.len()))
            .map(|_| {
                s.spawn(|| -> io::Result<()> {
                    while let Some((copy, _)) = copies.get(next.fetch_add(1, Ordering::Relaxed)) {
                        File::open(copy)?.sync_all()?;
                    }
                    Ok(())
                })
            })
            .collect();
        flushers.into_iter().try_for_each(|f| {
            f.join()
                .unwrap_or_else(|_| Err(io::Error::other("a flush thread panicked")))
        })
    })
}

struct Job<'a> {
    root: &'a Path,
    rpath_tail: Vec<u8>,
    loader: Option<PathBuf>,
    /// The (device, inode) of each original file already rewritten, and its copy, so names that shared an inode
    /// in the layer share the rewritten one too.
    done: HashMap<(u64, u64), PathBuf>,
    /// Each copy written and not yet renamed, with the entry it replaces. A name that shares an inode gets its own
    /// hard link to the copy.
    pending: Vec<(PathBuf, PathBuf)>,
    changed: Changed,
}

impl Job<'_> {
    /// Make every copy durable ([`flush_all`]), then rename each over its entry. A rename that fails leaves the
    /// copies after it for [`tree`] to remove.
    fn commit(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        flush_all(&self.pending)?;
        let mut left = std::mem::take(&mut self.pending).into_iter();
        while let Some((tmp, path)) = left.next() {
            if let Err(e) = fs::rename(&tmp, &path) {
                self.pending.push((tmp, path));
                self.pending.extend(left);
                return Err(e);
            }
        }
        Ok(())
    }

    fn walk(&mut self, dir: &Path) -> io::Result<()> {
        let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let path = e.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                self.walk(&path)?;
            } else if meta.is_file() {
                self.file(&path, &meta)?;
            }
        }
        Ok(())
    }

    fn file(&mut self, path: &Path, meta: &fs::Metadata) -> io::Result<()> {
        let key = (meta.dev(), meta.ino());
        if let Some(copy) = self.done.get(&key) {
            let tmp = tmp_name(path);
            fs::hard_link(copy, &tmp)?;
            self.pending.push((tmp, path.to_path_buf()));
            return Ok(());
        }
        let mut head = [0u8; SHEBANG_MAX];
        let n = match File::open(path).and_then(|mut f| read_up_to(&mut f, &mut head)) {
            Ok(n) => n,
            // A file its owner cannot read is no program the image's loader could start either.
            Err(_) => return Ok(()),
        };
        let head = &head[..n];
        let rewritten = if head.starts_with(b"\x7fELF") {
            self.elf(path)?
        } else if head.starts_with(b"#!") && meta.permissions().mode() & 0o111 != 0 {
            self.script(head).map(|line| {
                self.changed.scripts += 1;
                Rewrite::Script(line)
            })
        } else {
            None
        };
        let Some(rewritten) = rewritten else {
            return Ok(());
        };
        let tmp = tmp_name(path);
        if let Err(e) = write_new(path, &tmp, meta, &rewritten) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        self.pending.push((tmp.clone(), path.to_path_buf()));
        self.done.insert(key, tmp);
        Ok(())
    }

    fn elf(&mut self, path: &Path) -> io::Result<Option<Rewrite>> {
        let bytes = fs::read(path)?;
        if bytes.ends_with(MARK) {
            return Ok(None);
        }
        let Some(elf) = Elf::parse(&bytes) else {
            return Ok(None);
        };
        let program = elf.interp.is_some() && !elf.soname;
        let has_path = elf
            .dynamic
            .iter()
            .any(|(t, _)| *t == DT_RPATH || *t == DT_RUNPATH);
        if !program && !has_path {
            return Ok(None);
        }
        let mut rpath = Vec::new();
        if let Some(own) = &elf.rpath {
            rpath.extend(self.moved_entries(own));
        }
        if program {
            if !rpath.is_empty() && !self.rpath_tail.is_empty() {
                rpath.push(b':');
            }
            rpath.extend_from_slice(&self.rpath_tail);
        }
        let interp = if program {
            let own =
                String::from_utf8_lossy(elf.interp.as_deref().unwrap_or_default()).into_owned();
            let p = plain::resolve_in(self.root, &own)
                .filter(|p| p.is_file())
                .or_else(|| self.loader.clone())
                // No loader in the tree: a path that does not exist, so the start fails and never reaches the host.
                .unwrap_or_else(|| self.root.join(own.trim_start_matches('/')));
            Some(p.to_string_lossy().into_owned().into_bytes())
        } else {
            None
        };
        let Some(patch) = elf.patch(interp.as_deref(), &rpath) else {
            return Ok(None);
        };
        if program {
            self.changed.programs += 1;
        } else {
            self.changed.libraries += 1;
        }
        Ok(Some(Rewrite::Elf(bytes, patch)))
    }

    /// A library path's entries with each absolute one moved into the tree. `$ORIGIN` and relative entries stay.
    fn moved_entries(&self, own: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(own);
        let moved: Vec<String> = text
            .split(':')
            .filter(|e| !e.is_empty())
            .map(|e| {
                if e.starts_with('/') {
                    self.root
                        .join(e.trim_start_matches('/'))
                        .to_string_lossy()
                        .into_owned()
                } else {
                    e.to_string()
                }
            })
            .collect();
        moved.join(":").into_bytes()
    }

    /// The script's first line naming the tree's interpreter, or `None` when it stays.
    fn script(&self, head: &[u8]) -> Option<Vec<u8>> {
        let end = head.iter().position(|b| *b == b'\n')?;
        let line = std::str::from_utf8(&head[2..end]).ok()?;
        let body = line.trim_start_matches([' ', '\t']);
        let split = body.find([' ', '\t']).unwrap_or(body.len());
        let (interp, rest) = body.split_at(split);
        if !interp.starts_with('/') {
            return None;
        }
        let real = plain::resolve_in(self.root, interp).filter(|p| p.is_file())?;
        let out = format!("#!{}{rest}\n", real.display()).into_bytes();
        (out.len() <= SHEBANG_MAX).then_some(out)
    }
}

enum Rewrite {
    /// The original bytes, and the patch to apply to them.
    Elf(Vec<u8>, Patch),
    /// A new first line, to be followed by the old file from its second line.
    Script(Vec<u8>),
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

fn tmp_name(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(
        ".{name}.melt-retarget-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn write_new(original: &Path, tmp: &Path, meta: &fs::Metadata, r: &Rewrite) -> io::Result<()> {
    let mut out = File::create(tmp)?;
    match r {
        Rewrite::Elf(bytes, patch) => {
            out.write_all(&patch.head)?;
            out.write_all(&bytes[patch.head.len()..])?;
            // Seeking past the end leaves a hole, so the padding takes no disk.
            out.seek(SeekFrom::Start(patch.offset))?;
            out.write_all(&patch.segment)?;
            out.write_all(MARK)?;
        }
        Rewrite::Script(line) => {
            let mut f = io::BufReader::new(File::open(original)?);
            // Skip the old first line, which ends at its first newline.
            let mut old = Vec::new();
            io::BufRead::read_until(&mut f, b'\n', &mut old)?;
            out.write_all(line)?;
            io::copy(&mut f, &mut out)?;
        }
    }
    // The owner's bits only. No set-id bit: nothing here runs with another identity.
    // Not flushed here: [`Job::commit`] flushes the copies together, before any rename.
    out.set_permissions(fs::Permissions::from_mode(
        meta.permissions().mode() & 0o1777,
    ))
}

// ---------------------------------------------------------------------------------------------------------------
// ELF
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

impl Phdr {
    fn read(b: &[u8]) -> Phdr {
        Phdr {
            p_type: u32_at(b, 0),
            p_flags: u32_at(b, 4),
            p_offset: u64_at(b, 8),
            p_vaddr: u64_at(b, 16),
            p_paddr: u64_at(b, 24),
            p_filesz: u64_at(b, 32),
            p_memsz: u64_at(b, 40),
            p_align: u64_at(b, 48),
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.p_type.to_le_bytes());
        out.extend_from_slice(&self.p_flags.to_le_bytes());
        for v in [
            self.p_offset,
            self.p_vaddr,
            self.p_paddr,
            self.p_filesz,
            self.p_memsz,
            self.p_align,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// The parts of an ELF64 little-endian program or library that [`Elf::patch`] reads.
#[derive(Debug)]
pub(crate) struct Elf {
    header: [u8; 64],
    len: u64,
    phdrs: Vec<Phdr>,
    pub interp: Option<Vec<u8>>,
    /// The dynamic entries up to the first `DT_NULL`.
    dynamic: Vec<(i64, u64)>,
    soname: bool,
    /// The string of `DT_RPATH`, or of `DT_RUNPATH` when there is no `DT_RPATH`.
    pub rpath: Option<Vec<u8>>,
    strtab: Option<u64>,
}

/// Where the new segment goes, and the bytes that change.
#[derive(Debug)]
struct Patch {
    /// The ELF header with its new program header offset and count.
    head: Vec<u8>,
    offset: u64,
    segment: Vec<u8>,
}

fn round_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

impl Elf {
    /// `None` for anything but a well-formed ELF64 little-endian executable or shared object.
    pub(crate) fn parse(b: &[u8]) -> Option<Elf> {
        if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
            return None;
        }
        let e_type = u16_at(b, 0x10);
        if e_type != 2 && e_type != 3 {
            return None;
        }
        let phoff = usize::try_from(u64_at(b, 0x20)).ok()?;
        let phentsize = u16_at(b, 0x36) as usize;
        let phnum = u16_at(b, 0x38) as usize;
        if phentsize != PHENT || phnum == 0 || phnum >= 0xfff0 {
            return None;
        }
        let table = b.get(phoff..phoff.checked_add(phnum * PHENT)?)?;
        let phdrs: Vec<Phdr> = table.chunks(PHENT).map(Phdr::read).collect();
        let slice = |off: u64, len: u64| -> Option<&[u8]> {
            let off = usize::try_from(off).ok()?;
            b.get(off..off.checked_add(usize::try_from(len).ok()?)?)
        };
        let mut interp = None;
        let mut dynamic = Vec::new();
        for p in &phdrs {
            match p.p_type {
                PT_INTERP => {
                    let s = slice(p.p_offset, p.p_filesz)?;
                    let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
                    interp = Some(s[..end].to_vec());
                }
                PT_DYNAMIC => {
                    let s = slice(p.p_offset, p.p_filesz)?;
                    for e in s.as_chunks::<DYNENT>().0 {
                        let tag = u64_at(e, 0) as i64;
                        if tag == DT_NULL {
                            break;
                        }
                        dynamic.push((tag, u64_at(e, 8)));
                    }
                }
                _ => {}
            }
        }
        if !phdrs.iter().any(|p| p.p_type == PT_LOAD) {
            return None;
        }
        let tag = |t: i64| dynamic.iter().find(|(k, _)| *k == t).map(|(_, v)| *v);
        let strtab = tag(DT_STRTAB);
        let mut elf = Elf {
            header: b[..64].try_into().ok()?,
            len: b.len() as u64,
            soname: tag(DT_SONAME).is_some(),
            rpath: None,
            strtab,
            phdrs,
            interp,
            dynamic: dynamic.clone(),
        };
        if let Some(at) = tag(DT_RPATH).or_else(|| tag(DT_RUNPATH)) {
            let off = elf.file_offset(strtab?.checked_add(at)?)?;
            let s = b.get(usize::try_from(off).ok()?..)?;
            let end = s.iter().position(|c| *c == 0)?;
            elf.rpath = Some(s[..end].to_vec());
        }
        Some(elf)
    }

    /// The file offset of a virtual address inside a loaded segment.
    fn file_offset(&self, vaddr: u64) -> Option<u64> {
        self.phdrs
            .iter()
            .filter(|p| p.p_type == PT_LOAD)
            .find(|p| vaddr >= p.p_vaddr && vaddr < p.p_vaddr + p.p_filesz)
            .map(|p| p.p_offset + (vaddr - p.p_vaddr))
    }

    /// The new header and the new segment: a program header table with one more `PT_LOAD`, the dynamic entries
    /// with one `DT_RPATH` of `rpath` in place of any `DT_RPATH` or `DT_RUNPATH`, `interp`, and `rpath`. `None` when
    /// the file has no dynamic section to carry a library path, or would need absurd padding.
    fn patch(&self, interp: Option<&[u8]>, rpath: &[u8]) -> Option<Patch> {
        let strtab = self.strtab?;
        let loads: Vec<&Phdr> = self.phdrs.iter().filter(|p| p.p_type == PT_LOAD).collect();
        let align = loads.iter().map(|p| p.p_align).max().unwrap_or(0).max(4096);
        if !align.is_power_of_two() {
            return None;
        }
        let max_end = loads.iter().map(|p| p.p_vaddr + p.p_memsz).max()?;
        let first = loads[0];
        // Place the segment so that its address minus its offset equals that of the first segment. Then the ELF
        // header that the first segment maps names the new table at the address where it is mapped, for any rule
        // a kernel or a program uses to find the program headers.
        let delta = first
            .p_vaddr
            .checked_sub(first.p_offset)
            .filter(|d| d % align == 0);
        let (offset, vaddr) = match delta {
            Some(d) => {
                let off = round_up(self.len, align).max(round_up(max_end, align).saturating_sub(d));
                (off, off + d)
            }
            None => (round_up(self.len, align), round_up(max_end, align)),
        };
        if offset - self.len > MAX_PAD {
            return None;
        }

        let count = self.phdrs.len() + 1;
        let table = count * PHENT;
        let mut entries: Vec<(i64, u64)> = self
            .dynamic
            .iter()
            .filter(|(t, _)| *t != DT_RPATH && *t != DT_RUNPATH)
            .copied()
            .collect();
        let rpath_slot = entries.len();
        entries.push((DT_RPATH, 0));
        entries.push((DT_NULL, 0));
        entries.push((DT_NULL, 0));
        let dyn_at = table; // a multiple of 8
        let interp_at = dyn_at + entries.len() * DYNENT;
        let rpath_at = interp_at + interp.map_or(0, |i| i.len() + 1);
        let size = rpath_at + rpath.len() + 1;
        entries[rpath_slot].1 = (vaddr + rpath_at as u64).checked_sub(strtab)?;

        let at = |o: usize| (offset + o as u64, vaddr + o as u64);
        let mut seg = Vec::with_capacity(size);
        let last_load = self.phdrs.iter().rposition(|p| p.p_type == PT_LOAD)?;
        for (i, p) in self.phdrs.iter().enumerate() {
            let mut p = p.clone();
            match p.p_type {
                PT_PHDR => {
                    (p.p_offset, p.p_vaddr) = at(0);
                    p.p_paddr = p.p_vaddr;
                    p.p_filesz = table as u64;
                    p.p_memsz = table as u64;
                }
                PT_INTERP => {
                    if let Some(i) = interp {
                        (p.p_offset, p.p_vaddr) = at(interp_at);
                        p.p_paddr = p.p_vaddr;
                        p.p_filesz = i.len() as u64 + 1;
                        p.p_memsz = p.p_filesz;
                    }
                }
                PT_DYNAMIC => {
                    (p.p_offset, p.p_vaddr) = at(dyn_at);
                    p.p_paddr = p.p_vaddr;
                    p.p_filesz = (entries.len() * DYNENT) as u64;
                    p.p_memsz = p.p_filesz;
                }
                _ => {}
            }
            p.write(&mut seg);
            if i == last_load {
                // Read-write: the loader writes `DT_DEBUG` and, on some CPUs, relocates the dynamic entries.
                Phdr {
                    p_type: PT_LOAD,
                    p_flags: PF_R | PF_W,
                    p_offset: offset,
                    p_vaddr: vaddr,
                    p_paddr: vaddr,
                    p_filesz: size as u64,
                    p_memsz: size as u64,
                    p_align: align,
                }
                .write(&mut seg);
            }
        }
        for (t, v) in &entries {
            seg.extend_from_slice(&t.to_le_bytes());
            seg.extend_from_slice(&v.to_le_bytes());
        }
        if let Some(i) = interp {
            seg.extend_from_slice(i);
            seg.push(0);
        }
        seg.extend_from_slice(rpath);
        seg.push(0);
        debug_assert_eq!(seg.len(), size);

        let mut head = self.header.to_vec();
        head[0x20..0x28].copy_from_slice(&offset.to_le_bytes());
        head[0x38..0x3a].copy_from_slice(&(count as u16).to_le_bytes());
        Some(Patch {
            head,
            offset,
            segment: seg,
        })
    }
}

/// The image's library directories inside the tree, in the loader's order: the directories its `/etc/ld.so.conf`
/// names, then the standard ones. Only directories that exist are listed.
pub(crate) fn library_dirs(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |d: &str| {
        if let Some(p) = plain::resolve_in(root, d).filter(|p| p.is_dir()) {
            let s = p.to_string_lossy().into_owned();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    };
    let mut conf = Vec::new();
    read_conf(root, "/etc/ld.so.conf", 0, &mut conf);
    for d in &conf {
        add(d);
    }
    for d in plain::standard_lib_dirs() {
        add(&d);
    }
    out
}

/// The directories of one `ld.so.conf` file inside the tree, following `include` lines (with `*` in the last
/// component) up to a small depth.
fn read_conf(root: &Path, file: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    let Some(text) = plain::resolve_in(root, file).and_then(|p| fs::read_to_string(p).ok()) else {
        return;
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(pattern) = line.strip_prefix("include").map(str::trim) {
            let pattern = if pattern.starts_with('/') {
                pattern.to_string()
            } else {
                format!("/etc/{pattern}")
            };
            let (dir, name) = pattern.rsplit_once('/').unwrap_or(("", &pattern));
            let Some(real) = plain::resolve_in(root, if dir.is_empty() { "/" } else { dir }) else {
                continue;
            };
            let (pre, suf) = name.split_once('*').unwrap_or((name, ""));
            let mut names: Vec<String> = fs::read_dir(real)
                .map(|it| {
                    it.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| {
                            if name.contains('*') {
                                n.starts_with(pre)
                                    && n.ends_with(suf)
                                    && n.len() >= pre.len() + suf.len()
                            } else {
                                n == name
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            for n in names {
                read_conf(root, &format!("{dir}/{n}"), depth + 1, out);
            }
        } else if line.starts_with('/') {
            out.push(line.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn scratch(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        let d = PathBuf::from(home).join("tmp").join(format!(
            "retarget-unit-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Run `cmd` to completion, retrying while exec reports ETXTBSY.
    ///
    /// A test thread that writes a program and then execs it races every other test thread that forks: the
    /// forked child holds a copy of the writer's descriptor until its own exec, and exec of a file open for
    /// writing fails with ETXTBSY. The descriptor is gone within microseconds, so a bounded retry makes the
    /// exec deterministic without serialising the tests. Any other error returns at once.
    fn output_retrying_busy(cmd: &mut Command) -> std::io::Result<std::process::Output> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match cmd.output() {
                Err(e)
                    if e.raw_os_error() == Some(libc::ETXTBSY)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                r => return r,
            }
        }
    }

    fn triple() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "aarch64-linux-gnu"
        } else {
            "x86_64-linux-gnu"
        }
    }

    /// The host files `ldd` lists for `bin`, loader included.
    fn libs_of(bin: &str) -> Vec<PathBuf> {
        let out = Command::new("ldd").arg(bin).output().unwrap();
        assert!(out.status.success(), "ldd {bin}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let p = match l.split_once("=>") {
                    Some((_, rest)) => rest.split_whitespace().next(),
                    None => l.split_whitespace().next(),
                }?;
                p.starts_with('/').then(|| PathBuf::from(p))
            })
            .collect()
    }

    /// A tree with the host's `cat` as `/bin/cat` (and a hard link `/bin/kitten`), and its libraries and loader
    /// under `/lib/<triple>` only. `layer` holds the originals, as the layer cache does.
    fn image_with_cat(t: &Path) -> (PathBuf, PathBuf) {
        let (layer, root) = (t.join("layer"), t.join("root"));
        let lib = format!("lib/{}", triple());
        for d in [&layer, &root] {
            fs::create_dir_all(d.join("bin")).unwrap();
            fs::create_dir_all(d.join(&lib)).unwrap();
        }
        fs::copy("/bin/cat", layer.join("bin/cat")).unwrap();
        for l in libs_of("/bin/cat") {
            fs::copy(&l, layer.join(&lib).join(l.file_name().unwrap())).unwrap();
        }
        // The tree links to the layer, as `unpriv::merge` does.
        fs::hard_link(layer.join("bin/cat"), root.join("bin/cat")).unwrap();
        fs::hard_link(layer.join("bin/cat"), root.join("bin/kitten")).unwrap();
        for e in fs::read_dir(layer.join(&lib)).unwrap() {
            let e = e.unwrap();
            fs::hard_link(e.path(), root.join(&lib).join(e.file_name())).unwrap();
        }
        (layer, root)
    }

    #[test]
    fn a_rewritten_program_runs_with_the_trees_loader_and_libraries_and_the_original_is_untouched()
    {
        let t = scratch("cat");
        let (layer, root) = image_with_cat(&t);
        let before = fs::read(layer.join("bin/cat")).unwrap();
        let changed = tree(&root).unwrap();
        assert_eq!(changed.programs, 1, "{changed:?}");

        // The headers name the tree's loader and the tree's library directories.
        let bytes = fs::read(root.join("bin/cat")).unwrap();
        let elf = Elf::parse(&bytes).unwrap();
        let lib_dir = root.join(format!("lib/{}", triple()));
        let interp = String::from_utf8(elf.interp.clone().unwrap()).unwrap();
        assert!(
            interp.starts_with(&lib_dir.display().to_string()),
            "{interp}"
        );
        let rpath = String::from_utf8(elf.rpath.clone().unwrap()).unwrap();
        assert!(rpath.contains(&lib_dir.display().to_string()), "{rpath}");
        assert!(
            elf.dynamic.iter().all(|(t, _)| *t != DT_RUNPATH),
            "no DT_RUNPATH is left"
        );

        // Started directly, with no Landlock and the host's loader cache readable, it maps only the tree's libc
        // and loader: the library path in its own headers comes first.
        let out = output_retrying_busy(
            Command::new(root.join("bin/cat"))
                .arg("/proc/self/maps")
                .env_clear(),
        )
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        let maps = String::from_utf8_lossy(&out.stdout);
        let files: Vec<&str> = maps
            .lines()
            .filter_map(|l| l.split_whitespace().nth(5))
            .filter(|f| f.contains(".so"))
            .collect();
        assert!(files.iter().any(|f| f.contains("libc.so")), "{maps}");
        for f in &files {
            assert!(
                f.starts_with(&root.display().to_string()),
                "{f} is not the tree's: {maps}"
            );
        }
        assert!(
            maps.contains(&format!("{}/bin/cat", root.display())),
            "the program itself is mapped from the tree"
        );

        // The layer's file was not written, and the hard link to it was replaced, never edited.
        assert_eq!(fs::read(layer.join("bin/cat")).unwrap(), before);
        let ino = |p: &Path| fs::metadata(p).unwrap().ino();
        assert_ne!(ino(&layer.join("bin/cat")), ino(&root.join("bin/cat")));
        // Two names of one inode share one rewritten inode.
        assert_eq!(ino(&root.join("bin/cat")), ino(&root.join("bin/kitten")));
        // Libraries with no library path of their own stay links.
        let libc = format!("lib/{}/libc.so.6", triple());
        assert_eq!(ino(&layer.join(&libc)), ino(&root.join(&libc)));

        // A second pass changes nothing.
        assert_eq!(tree(&root).unwrap(), Changed::default());
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn a_walk_that_fails_after_a_copy_renames_nothing_and_leaves_no_copy() {
        let t = scratch("failed-walk");
        let (layer, root) = image_with_cat(&t);
        // Walked after `bin` and `lib`, and unreadable, so the walk fails once `bin/cat` has its copy.
        let shut = root.join("zz");
        fs::create_dir(&shut).unwrap();
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).unwrap();
        let failed = tree(&root);
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(failed.is_err(), "{failed:?}");
        let ino = |p: &Path| fs::metadata(p).unwrap().ino();
        // Both names are still the layer's inode: no copy was renamed before every copy was flushed.
        assert_eq!(ino(&layer.join("bin/cat")), ino(&root.join("bin/cat")));
        assert_eq!(ino(&layer.join("bin/cat")), ino(&root.join("bin/kitten")));
        let left: Vec<_> = fs::read_dir(root.join("bin"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("melt-retarget"))
            .collect();
        assert!(left.is_empty(), "copies left behind: {left:?}");
        // Once the tree can be read, the same call finishes the job.
        assert_eq!(tree(&root).unwrap().programs, 1);
        assert_eq!(ino(&root.join("bin/cat")), ino(&root.join("bin/kitten")));
        assert_ne!(ino(&layer.join("bin/cat")), ino(&root.join("bin/cat")));
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn a_program_in_a_tree_with_no_loader_names_a_missing_tree_path_and_never_the_hosts() {
        let t = scratch("noloader");
        fs::create_dir_all(t.join("bin")).unwrap();
        fs::copy("/bin/cat", t.join("bin/cat")).unwrap();
        tree(&t).unwrap();
        let elf = Elf::parse(&fs::read(t.join("bin/cat")).unwrap()).unwrap();
        let interp = String::from_utf8(elf.interp.unwrap()).unwrap();
        assert!(interp.starts_with(&t.display().to_string()), "{interp}");
        let e = output_retrying_busy(&mut Command::new(t.join("bin/cat"))).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOENT), "{e}");
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn scripts_name_the_trees_interpreter_and_others_stay() {
        let t = scratch("script");
        fs::create_dir_all(t.join("bin")).unwrap();
        let put = |name: &str, body: &[u8], mode: u32| {
            fs::write(t.join(name), body).unwrap();
            fs::set_permissions(t.join(name), fs::Permissions::from_mode(mode)).unwrap();
        };
        put("bin/sh", b"not elf", 0o755);
        put("run.sh", b"#!/bin/sh -e\necho hi\nline two\n", 0o755);
        put("other.sh", b"#!/usr/bin/python3\nprint(1)\n", 0o755);
        put("plain.txt", b"#!/bin/sh\nnot executable\n", 0o644);
        let long = format!("#!/bin/sh {}\nx\n", "a".repeat(300));
        put("long.sh", long.as_bytes(), 0o755);
        let changed = tree(&t).unwrap();
        assert_eq!(changed.scripts, 1, "{changed:?}");
        assert_eq!(
            fs::read_to_string(t.join("run.sh")).unwrap(),
            format!("#!{}/bin/sh -e\necho hi\nline two\n", t.display())
        );
        assert_eq!(
            fs::metadata(t.join("run.sh")).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::read(t.join("other.sh")).unwrap(),
            b"#!/usr/bin/python3\nprint(1)\n",
            "an interpreter the tree lacks is left for Landlock to refuse"
        );
        assert_eq!(
            fs::read(t.join("plain.txt")).unwrap(),
            b"#!/bin/sh\nnot executable\n"
        );
        assert_eq!(fs::read_to_string(t.join("long.sh")).unwrap(), long);
        // Repeating changes nothing: the new interpreter path does not resolve inside the tree.
        assert_eq!(tree(&t).unwrap(), Changed::default());
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn library_directories_follow_the_images_ld_so_conf_then_the_standard_ones() {
        let t = scratch("conf");
        let lib = format!("lib/{}", triple());
        for d in [
            "etc/ld.so.conf.d",
            "opt/app/lib",
            "usr/local/lib",
            "usr/lib",
            &lib,
        ] {
            fs::create_dir_all(t.join(d)).unwrap();
        }
        let conf = t.join("etc");
        fs::write(
            conf.join("ld.so.conf"),
            "include /etc/ld.so.conf.d/*.conf\n",
        )
        .unwrap();
        fs::write(
            conf.join("ld.so.conf.d/a.conf"),
            "# app\n/opt/app/lib\n/missing\n",
        )
        .unwrap();
        fs::write(conf.join("ld.so.conf.d/b.conf"), "/usr/local/lib\n").unwrap();
        fs::write(conf.join("ld.so.conf.d/c.txt"), "/usr/lib\n").unwrap();
        let prefix = t.display().to_string();
        let rel: Vec<String> = library_dirs(&t)
            .iter()
            .map(|d| d.strip_prefix(&prefix).unwrap().to_string())
            .collect();
        assert_eq!(
            rel,
            vec![
                "/opt/app/lib".to_string(),
                "/usr/local/lib".into(),
                format!("/{lib}"),
                "/lib".into(),
                "/usr/lib".into(),
            ]
        );
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn a_library_path_keeps_origin_and_moves_absolute_entries_into_the_tree() {
        let job = Job {
            root: Path::new("/c/root"),
            rpath_tail: Vec::new(),
            loader: None,
            done: HashMap::new(),
            pending: Vec::new(),
            changed: Changed::default(),
        };
        assert_eq!(
            job.moved_entries(b"$ORIGIN/../lib::/opt/x/lib:rel"),
            b"$ORIGIN/../lib:/c/root/opt/x/lib:rel".to_vec()
        );
    }

    #[test]
    fn a_tree_path_a_library_path_cannot_carry_is_refused_by_name() {
        let t = scratch("colon");
        let bad = t.join("a:b");
        fs::create_dir_all(&bad).unwrap();
        let e = tree(&bad).unwrap_err();
        assert!(e.to_string().contains("':' or '$'"), "{e}");
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn files_that_are_not_elf64_programs_are_not_parsed() {
        assert!(Elf::parse(b"#!/bin/sh\n").is_none());
        let mut elf32 = vec![0u8; 64];
        elf32[..4].copy_from_slice(b"\x7fELF");
        elf32[4] = 1;
        assert!(Elf::parse(&elf32).is_none());
    }
}
