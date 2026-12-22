//! The wrapper itself: hit, miss or passthrough, and never a wrong answer.

use crate::args::{self, Parsed, Verdict};
use crate::depinfo;
use crate::key;
use crate::paths::{self, Rewrites};
use crate::store::{self, Meta, Store, OUT_MARK};
use crate::{uses, warm};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const STORE_ENV: &str = "FORGE_RUSTC_CACHE_DIR";
/// `ci-uses-host-compile-store`: a second store this wrapper only ever reads.
/// CI points it at the host's store, bind mounted read-only, so a CI build
/// restores what a host build compiled while every entry it writes goes to
/// its own store, never one a host build reads.
pub const READ_ONLY_ENV: &str = "FORGE_RUSTC_CACHE_READ_ONLY_DIR";
/// The fifth field of a `hit` event served from the read-only store.
pub const READ_ONLY_SOURCE: &str = "read-only";
/// The dep-info output. Cargo reads it the moment this process exits, so a
/// stored one is turned back into the restoring side's paths
/// (`ci-host-store-keys-match-paths`).
const DEP_INFO: &str = ".d";

fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}

/// Run rustc exactly as asked, inheriting stdio.
fn passthrough(rustc: &OsStr, args: &[OsString]) -> i32 {
    match Command::new(rustc).args(args).status() {
        Ok(s) => exit_code(s),
        Err(e) => {
            eprintln!(
                "forge-rustc-cache: cannot run {}: {e}",
                rustc.to_string_lossy()
            );
            127
        }
    }
}

/// Where this run's events go: `FORGE_RUSTC_CACHE_EVENTS` (a per-run file, so
/// a run reports its own hits and misses) or `events.log` in the store.
pub fn events_path(store: &Path) -> PathBuf {
    std::env::var_os("FORGE_RUSTC_CACHE_EVENTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| store.join("events.log"))
}

/// Append one event line. The whole line, newline included, goes out in a
/// single `write` on an `O_APPEND` file: `writeln!` on an unbuffered file is
/// two writes (the text, then the newline), and units that finish together
/// interleaved them into one corrupt line that a reader counted as neither a
/// hit nor a miss (seen in CI on 2026-10-11).
pub fn record_event(path: &Path, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let mut text = String::with_capacity(line.len() + 1);
        text.push_str(line);
        text.push('\n');
        let _ = f.write_all(text.as_bytes());
    }
}

/// `superfield-shared-compile-cache`: every line carries a fourth field, the
/// pid of the cargo process that ran this wrapper, so one `cargo build` is
/// one group in `forgectl cache status`. Readers fold the first three fields.
fn event(store: &Path, line: &str) {
    record_event(
        &events_path(store),
        &format!("{line}\t{}", std::os::unix::process::parent_id()),
    );
}

/// [`event`] with trailing fields (fifth: source, `-` for the own store;
/// sixth: how a hit was restored).
fn event_tail(store: &Path, line: &str, tail: &str) {
    record_event(
        &events_path(store),
        &format!("{line}\t{}\t{tail}", std::os::unix::process::parent_id()),
    );
}

fn rustc_version(rustc: &OsStr) -> Option<String> {
    let out = Command::new(rustc).arg("-vV").output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The invocation reduced to what lists its inputs: only `dep-info` is
/// emitted, into a scratch directory, with diagnostics formatting dropped.
fn dep_info_args(p: &Parsed, scratch: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < p.raw.len() {
        let a = p.raw[i].as_str();
        let pair = matches!(
            a,
            "--emit" | "--out-dir" | "--error-format" | "--json" | "--color"
        );
        let inline = a.starts_with("--emit=")
            || a.starts_with("--out-dir=")
            || a.starts_with("--error-format=")
            || a.starts_with("--json=")
            || a.starts_with("--color=");
        if pair {
            i += 2;
            continue;
        }
        if inline {
            i += 1;
            continue;
        }
        out.push(p.raw[i].clone());
        i += 1;
    }
    out.push("--emit=dep-info".to_string());
    out.push("--out-dir".to_string());
    out.push(scratch.display().to_string());
    out
}

fn scratch_dir(store: &Path) -> std::io::Result<PathBuf> {
    let d = store.join("tmp").join(format!(
        "dep-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&d)?;
    Ok(d)
}

/// Read dep-info and compute the key; `Err` is a passthrough reason.
///
/// The dep-info run is never given the `--remap-path-prefix` arguments the
/// real compile gets: this is the run whose output says which files to
/// digest, so its paths have to be the ones on this disk.
fn key_for(
    rustc: &OsStr,
    p: &Parsed,
    store: &Path,
    version: &str,
    cwd: &Path,
    rw: &Rewrites,
) -> Result<String, &'static str> {
    let scratch = scratch_dir(store).map_err(|_| "store-unwritable")?;
    let status = Command::new(rustc)
        .args(dep_info_args(p, &scratch))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let d = scratch.join(format!("{}{}.d", p.crate_name, p.extra_filename));
    let text = std::fs::read_to_string(&d);
    let _ = std::fs::remove_dir_all(&scratch);
    if !status.map(|s| s.success()).unwrap_or(false) {
        return Err("dep-info-failed");
    }
    let info = depinfo::parse(&text.map_err(|_| "dep-info-missing")?);
    if info.inputs.is_empty() {
        return Err("no-inputs-listed");
    }
    key::compute(p, version, cwd, &info.inputs, &info.env, rw)
}

/// The complete lines in `pending`, localised, leaving a partial line behind.
fn take_lines(pending: &mut Vec<u8>, rw: &Rewrites) -> Vec<u8> {
    let Some(end) = pending.iter().rposition(|b| *b == b'\n') else {
        return Vec::new();
    };
    let rest = pending.split_off(end + 1);
    let whole = std::mem::replace(pending, rest);
    match std::str::from_utf8(&whole) {
        Ok(text) => rw.localise(text).into_bytes(),
        Err(_) => whole,
    }
}

/// Run rustc for real, streaming its output through while keeping a copy.
///
/// The copy is kept as rustc wrote it — with the tokens, so a restore on any
/// side can localise it — while what goes to the terminal and to cargo names
/// this side's own paths. A token can straddle a read, so the stream is
/// localised a line at a time.
fn run_and_capture(rustc: &OsStr, args: &[OsString], rw: &Rewrites) -> (i32, String, String) {
    let child = Command::new(rustc)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "forge-rustc-cache: cannot run {}: {e}",
                rustc.to_string_lossy()
            );
            return (127, String::new(), String::new());
        }
    };
    fn tee(
        mut from: impl Read + Send + 'static,
        to_stderr: bool,
        rw: Option<Rewrites>,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let show = |bytes: &[u8]| {
                let _ = if to_stderr {
                    std::io::stderr().write_all(bytes)
                } else {
                    std::io::stdout().write_all(bytes)
                };
            };
            let mut kept = Vec::new();
            let mut pending = Vec::new();
            let mut buf = [0u8; 8192];
            while let Ok(n) = from.read(&mut buf) {
                if n == 0 {
                    break;
                }
                kept.extend_from_slice(&buf[..n]);
                match &rw {
                    None => show(&buf[..n]),
                    Some(rw) => {
                        pending.extend_from_slice(&buf[..n]);
                        show(&take_lines(&mut pending, rw));
                    }
                }
            }
            if let Some(rw) = &rw {
                if !pending.is_empty() {
                    pending.push(b'\n');
                    let mut last = take_lines(&mut pending, rw);
                    last.pop();
                    show(&last);
                }
            }
            kept
        })
    }
    let local = (!rw.is_empty()).then(|| rw.clone());
    let out = tee(child.stdout.take().expect("piped"), false, local.clone());
    let err = tee(child.stderr.take().expect("piped"), true, local);
    let status = child.wait();
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    (
        status.map(exit_code).unwrap_or(1),
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

/// The wrapper: returns the process exit code.
pub fn wrap(rustc: &OsStr, args: &[OsString]) -> i32 {
    let Some(store_dir) = std::env::var_os(STORE_ENV).map(PathBuf::from) else {
        return passthrough(rustc, args);
    };
    if std::fs::create_dir_all(&store_dir).is_err() {
        return passthrough(rustc, args);
    }
    // `rustc-cache-warm-from-landed-candidate`: no build writes a trunk-only
    // store, whatever its environment says. Nothing is logged in it either.
    if warm::is_trunk_only(&store_dir) {
        if let Some(events) = std::env::var_os("FORGE_RUSTC_CACHE_EVENTS") {
            record_event(Path::new(&events), "pass\tstore-is-trunk-only\t-");
        }
        return passthrough(rustc, args);
    }
    // `rustc-cache-free-by-reference`: the commit whose build this is.
    let commit = uses::commit_from_env().filter(|c| uses::mark_commit(&store_dir, c).is_ok());
    let parsed = match args::parse(args) {
        Verdict::Cacheable(p) => p,
        Verdict::Passthrough(reason) => {
            event(&store_dir, &format!("pass\t{reason}\t-"));
            return passthrough(rustc, args);
        }
    };
    let Some(version) = rustc_version(rustc) else {
        return passthrough(rustc, args);
    };
    let Ok(cwd) = std::env::current_dir() else {
        event(&store_dir, &format!("pass\tno-cwd\t{}", parsed.crate_name));
        return passthrough(rustc, args);
    };
    // `ci-host-store-keys-match-paths`: the roots this invocation stands in,
    // so neither the key nor the output says where they are on this machine.
    let rewrites = if paths::enabled() {
        Rewrites::detect(
            &cwd,
            &parsed.out_dir,
            &parsed.input,
            &paths::Roots::from_env(),
        )
    } else {
        Rewrites::default()
    };
    let store = Store::new(&store_dir);
    let key = match key_for(rustc, &parsed, &store_dir, &version, &cwd, &rewrites) {
        Ok(k) => k,
        Err(reason) => {
            event(
                &store_dir,
                &format!("pass\t{reason}\t{}", parsed.crate_name),
            );
            return passthrough(rustc, args);
        }
    };
    let out_dir = parsed.out_dir.clone();
    let out_str = out_dir.to_string_lossy().into_owned();

    // The own store first, then the read-only one. Nothing is ever written
    // to the read-only store: no last-use time, no entry, no eviction.
    let read_only = std::env::var_os(READ_ONLY_ENV)
        .map(PathBuf::from)
        .filter(|d| *d != store_dir)
        .map(|d| Store::new(&d));
    let found = store.lookup(&key).map(|f| (f, false)).or_else(|| {
        let shared = read_only.as_ref()?;
        let found = shared.lookup(&key)?;
        // This side cannot write the read-only store, so the use waits in
        // its own store until the build is closed. An entry of a
        // trunk-only store is not used at all when the use cannot be
        // named: the store is freed by reference.
        let named = commit.is_some() && uses::record_borrowed(&store_dir, &key).is_ok();
        (named || !warm::is_trunk_only(shared.root())).then_some((found, true))
    });
    if let Some(((meta, entry), from_read_only)) = found {
        let _ = std::fs::create_dir_all(&out_dir);
        if !from_read_only {
            // The entry's last use, for eviction: `meta.json`'s mtime. It is
            // recorded before the restore, so a pass that frees by reference
            // sees the use while the files are still being read.
            let _ = uses::record_use(&store_dir, &key, commit.as_deref());
        }
        let mut how = store::RestoreCounts::default();
        let restored = meta.outputs.iter().try_for_each(|name| {
            let r = if from_read_only {
                store::restore_copy(&entry, name, &out_dir)
            } else {
                store::restore(&entry, name, &out_dir)
            }?;
            how.add(r);
            Ok::<(), std::io::Error>(())
        });
        let mut failure = "io";
        if let Err(e) = &restored {
            failure = store::failure_kind(e);
            if !from_read_only && e.kind() == std::io::ErrorKind::InvalidData {
                // A writable store file may have been changed through a link:
                // the entry cannot be trusted, so drop it and recompile. A
                // read-only store's entry is left for its host's eviction
                // pass, which removes every entry with a writable output.
                store.invalidate(&key);
            }
        }
        if restored.is_ok() {
            localise_dep_info(&out_dir, &meta.outputs, &rewrites, &out_str);
            let bytes: u64 = meta
                .outputs
                .iter()
                .filter_map(|o| {
                    std::fs::metadata(entry.join(format!("{o}{}", store::COMPRESSED_SUFFIX)))
                        .or_else(|_| std::fs::metadata(entry.join(o)))
                        .ok()
                })
                .map(|m| m.len())
                .sum();
            if from_read_only {
                record_event(
                    &events_path(&store_dir),
                    &format!(
                        "hit\t{}\t{bytes}\t{}\t{READ_ONLY_SOURCE}\t{}",
                        parsed.crate_name,
                        std::os::unix::process::parent_id(),
                        how.field()
                    ),
                );
            } else {
                event_tail(
                    &store_dir,
                    &format!("hit\t{}\t{bytes}", parsed.crate_name),
                    &format!("-\t{}", how.field()),
                );
            }
            // What rustc said, with this side's paths back in it.
            let say = |text: &str| rewrites.localise(text).replace(OUT_MARK, &out_str);
            let _ = std::io::stderr().write_all(say(&meta.stderr).as_bytes());
            let _ = std::io::stdout().write_all(say(&meta.stdout).as_bytes());
            return 0;
        }
        // `rustc-cache-writable-store-files-never-heal`: the fifth field is
        // the source, the sixth the failure kind, so `stats` can say why.
        let source = if from_read_only {
            READ_ONLY_SOURCE
        } else {
            "-"
        };
        event_tail(
            &store_dir,
            &format!("pass\trestore-failed\t{}", parsed.crate_name),
            &format!("{source}\t{failure}"),
        );
    }

    // A previous hit may have hardlinked the store's file into out_dir; rustc
    // writes its outputs in place, which would write through the link into the
    // store (or fail on its read-only mode). Unlink first so it creates fresh
    // files.
    for name in parsed.output_names() {
        let _ = std::fs::remove_file(out_dir.join(name));
    }
    let (code, stdout, stderr) = run_and_capture(rustc, &with_remap(args, &rewrites), &rewrites);
    if code != 0 {
        return code;
    }
    let outputs = parsed.output_names();
    if outputs.is_empty() || !outputs.iter().all(|o| out_dir.join(o).is_file()) {
        event(
            &store_dir,
            &format!("pass\toutputs-unexpected\t{}", parsed.crate_name),
        );
        return code;
    }
    let keep = |text: &str| rewrites.normalise(&text.replace(&out_str, OUT_MARK));
    let meta = Meta {
        crate_name: parsed.crate_name.clone(),
        outputs,
        stderr: keep(&stderr),
        stdout: keep(&stdout),
        rustc_version: version,
    };
    let staged = stage_dep_info(&store_dir, &out_dir, &meta.outputs, &rewrites, &out_str);
    let stamp = std::time::SystemTime::now();
    let result = store.insert_stamped(
        &key,
        &out_dir,
        &meta,
        &|name| {
            staged
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, at)| at.clone())
        },
        Some(stamp),
    );
    if let Some((_, at)) = staged.first() {
        if let Some(dir) = at.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    match result {
        Ok(bytes) => {
            // A failure leaves the entry's use unknown, which keeps it.
            if let Some(c) = &commit {
                let _ = match bytes {
                    0 => uses::record_use(&store_dir, &key, Some(c)), // another run stored it
                    _ => uses::record_stored(&store_dir, &key, c, stamp),
                };
            }
            event(&store_dir, &format!("miss\t{}\t{bytes}", parsed.crate_name));
            // The budget: throttled, lock-free for everyone who loses.
            let _ = crate::evict::maybe_evict(&store_dir);
        }
        Err(e) => event(
            &store_dir,
            &format!("pass\tstore-failed:{e}\t{}", parsed.crate_name),
        ),
    }
    code
}

/// The arguments the real compile runs with: the ones cargo gave, plus the
/// mappings that make every path rustc embeds stand for a root rather than
/// for a place on this machine. An empty [`Rewrites`] adds nothing, so rustc
/// runs exactly as asked.
fn with_remap(args: &[OsString], rw: &Rewrites) -> Vec<OsString> {
    if rw.is_empty() {
        return args.to_vec();
    }
    let mut out = args.to_vec();
    out.extend(rw.remap_args());
    out
}

/// A path-independent copy of each dep-info output, for the store: the
/// out-dir becomes [`OUT_MARK`] and every known root its token. Returns the
/// files to store in their place, all in one scratch directory.
///
/// The copy left in the out-dir is untouched, because cargo reads that one
/// to decide what is fresh next time and it must name files on this disk.
fn stage_dep_info(
    store_dir: &Path,
    out_dir: &Path,
    outputs: &[String],
    rw: &Rewrites,
    out_str: &str,
) -> Vec<(String, PathBuf)> {
    let names: Vec<&String> = outputs.iter().filter(|n| n.ends_with(DEP_INFO)).collect();
    if names.is_empty() {
        return Vec::new();
    }
    let Ok(scratch) = scratch_dir(store_dir) else {
        return Vec::new();
    };
    let mut staged = Vec::new();
    for name in names {
        let Ok(text) = std::fs::read_to_string(out_dir.join(name)) else {
            continue;
        };
        let stored = rw.normalise(&text.replace(out_str, OUT_MARK));
        let at = scratch.join(name);
        if std::fs::write(&at, &stored).is_ok() {
            staged.push((name.clone(), at));
        }
    }
    if staged.is_empty() {
        let _ = std::fs::remove_dir_all(&scratch);
    }
    staged
}

/// A restored dep-info turned back into this side's paths. Never written in
/// place: the restored file can be a hardlink into the store.
fn localise_dep_info(out_dir: &Path, outputs: &[String], rw: &Rewrites, out_str: &str) {
    for name in outputs.iter().filter(|n| n.ends_with(DEP_INFO)) {
        let at = out_dir.join(name);
        let Ok(text) = std::fs::read_to_string(&at) else {
            continue;
        };
        let local = rw.localise(&text).replace(OUT_MARK, out_str);
        if local == text {
            continue;
        }
        let _ = std::fs::remove_file(&at);
        let _ = std::fs::write(&at, local);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Many processes' worth of concurrent writers: every line arrives whole.
    #[test]
    fn concurrent_events_never_interleave_within_a_line() {
        let dir = std::env::temp_dir().join(format!("forge-rc-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("events.log");
        let threads: Vec<_> = (0..16)
            .map(|t| {
                let log = log.clone();
                std::thread::spawn(move || {
                    for n in 0..400 {
                        record_event(&log, &format!("hit\tcrate{t}\t{}", n * 1000 + t));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 16 * 400);
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            assert!(
                f.len() == 3
                    && f[0] == "hit"
                    && f[1].starts_with("crate")
                    && f[2].parse::<u64>().is_ok(),
                "corrupt line: {line:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
