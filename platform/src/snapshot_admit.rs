//! Source admission: pin a commit and materialize its tree as an immutable snapshot, within bounds.
//!
//! Admission runs in two passes. The preflight lists the tree with `git ls-tree -r -z -l`, bounds the listing
//! itself, counts the entries, sums the blob sizes the listing already carries, and refuses special entries. It
//! reads no blob. Only a tree under every bound reaches the second pass, which streams each blob through one
//! `git cat-file --batch` into its file in the staging directory with a running size bound, so no path holds a
//! whole file, let alone the whole tree, in memory. Executable files keep their bit. Symlinks and other special
//! entries are refused, never restored.
//!
//! The bounds and the manifest digest rules are in `platform/docs/architecture.md`, "Source snapshots".

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dave;
use crate::requests::{SnapshotFile, SnapshotManifest};

/// What admission allows. `from_env` reads the deployment's settings.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Most bytes of file content in one snapshot.
    pub max_bytes: u64,
    /// Most files in one snapshot.
    pub max_entries: u64,
    /// Most bytes of `git ls-tree` output admission reads.
    pub max_listing_bytes: u64,
    /// Run the preflight. Always true outside the tests: the defeat run turns it off to show what it saves.
    pub preflight: bool,
}

impl Limits {
    pub fn from_env() -> Limits {
        let (_, max_bytes, _) = crate::quota::artifact_limits();
        let (max_entries, max_listing_bytes) = crate::quota::snapshot_tree_limits();
        Limits {
            max_bytes,
            max_entries,
            max_listing_bytes,
            preflight: true,
        }
    }
}

/// What admission did, for the tests.
#[derive(Debug, Default)]
pub struct Progress {
    pub blobs_read: u64,
}

type Refusal = (u16, Value);

fn exec_failed() -> Refusal {
    (500, json!({ "error": "git_exec_failed" }))
}

fn over(limit: &str) -> Refusal {
    (413, json!({ "error": "quota_exceeded", "limit": limit }))
}

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--git-dir")
        .arg(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    c
}

/// One regular file the tree lists.
struct Entry {
    path: String,
    sha: String,
    size: u64,
    executable: bool,
}

/// Materialize or durably pin an authorized immutable source snapshot before accepting executable work.
pub fn pin_and_materialize_snapshot(
    root: &Path,
    tenant: &str,
    project_id: Option<&str>,
    repo_name: &str,
    commit_sha: &str,
) -> Result<SnapshotManifest, Refusal> {
    admit(
        root,
        tenant,
        project_id,
        repo_name,
        commit_sha,
        &Limits::from_env(),
        &mut Progress::default(),
    )
}

pub fn admit(
    root: &Path,
    tenant: &str,
    project_id: Option<&str>,
    repo_name: &str,
    commit_sha: &str,
    limits: &Limits,
    progress: &mut Progress,
) -> Result<SnapshotManifest, Refusal> {
    let repo = root
        .join("repos")
        .join(tenant)
        .join(format!("{repo_name}.git"));

    let tree_out = git(&repo)
        .args(["rev-parse", "--verify", &format!("{commit_sha}^{{tree}}")])
        .output()
        .map_err(|_| exec_failed())?;
    if !tree_out.status.success() {
        return Err((422, json!({ "error": "commit_not_on_superfield_remote" })));
    }
    let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    let listing = read_listing(&repo, commit_sha, limits.max_listing_bytes)?;
    let entries = preflight(&listing, limits)?;
    drop(listing);

    // SCOUT(platform-request-storage-released-and-bounded) EDIT: every admission writes a fresh snapshot directory (up
    // to the 25 MiB `max_bytes`) and a pin ref, with no per-tenant bound; if the quota path is chosen, check the
    // tenant's live snapshot bytes plus this preflight's total against a tenant cap here, before `build`.
    let snapshot_id = uuid::Uuid::new_v4().to_string();
    let snap_base = root.join("snapshots").join(tenant);
    let snap_dir = snap_base.join(&snapshot_id);
    let tmp_dir = snap_base.join(format!(".tmp-{snapshot_id}"));
    if tmp_dir.exists() {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    let built = build(
        &repo,
        &tmp_dir,
        &entries,
        limits,
        progress,
        &tree_sha,
        commit_sha,
        &snapshot_id,
        tenant,
        project_id,
        repo_name,
    );
    match built {
        Ok(manifest) => {
            if fs::rename(&tmp_dir, &snap_dir).is_err() {
                let _ = fs::remove_dir_all(&tmp_dir);
                return Err(dave::fail(500, "storage_failed"));
            }
            Ok(manifest)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            Err(e)
        }
    }
}

/// The `ls-tree` output, read up to `max` bytes. A longer listing is refused and the child killed.
fn read_listing(repo: &Path, commit_sha: &str, max: u64) -> Result<Vec<u8>, Refusal> {
    let mut child = git(repo)
        .args(["ls-tree", "-r", "-z", "-l", commit_sha])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| exec_failed())?;
    let mut out = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or_else(exec_failed)?
        .take(max.saturating_add(1))
        .read_to_end(&mut out);
    if read.is_err() {
        reap(&mut child);
        return Err(exec_failed());
    }
    if out.len() as u64 > max {
        reap(&mut child);
        return Err(over("snapshot_max_tree_bytes"));
    }
    match child.wait() {
        Ok(s) if s.success() => Ok(out),
        _ => Err((422, json!({ "error": "invalid_commit_tree" }))),
    }
}

fn reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Check every listed entry and the totals without reading a blob.
fn preflight(listing: &[u8], limits: &Limits) -> Result<Vec<Entry>, Refusal> {
    let mut entries = Vec::new();
    let mut total: u64 = 0;
    for chunk in listing.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let Some(tab_idx) = chunk.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let header_str = String::from_utf8_lossy(&chunk[..tab_idx]);
        let path_str = String::from_utf8_lossy(&chunk[tab_idx + 1..]).to_string();
        let parts: Vec<&str> = header_str.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let (mode, obj_type, obj_sha) = (parts[0], parts[1], parts[2]);

        if mode == "160000"
            || obj_type == "commit"
            || path_str == ".gitmodules"
            || path_str.ends_with("/.gitmodules")
        {
            return Err((
                422,
                json!({ "error": "submodule_escape_rejected", "path": path_str }),
            ));
        }
        if path_str.starts_with('/') || path_str.starts_with('\\') || path_str.contains('\\') {
            return Err((
                422,
                json!({ "error": "path_traversal_detected", "path": path_str }),
            ));
        }
        for comp in path_str.split('/') {
            if comp == ".." || comp == "." || comp == ".git" {
                return Err((
                    422,
                    json!({ "error": "path_traversal_detected", "path": path_str }),
                ));
            }
        }
        let executable = match mode {
            "100644" => false,
            "100755" => true,
            "120000" => {
                return Err((
                    422,
                    json!({ "error": "symlink_rejected", "path": path_str }),
                ));
            }
            _ => {
                return Err((
                    422,
                    json!({ "error": "special_entry_rejected", "path": path_str, "mode": mode }),
                ));
            }
        };
        if obj_type != "blob" {
            return Err((
                422,
                json!({ "error": "special_entry_rejected", "path": path_str, "mode": mode }),
            ));
        }
        let size: u64 = parts
            .get(3)
            .and_then(|s| s.parse().ok())
            .unwrap_or(u64::MAX);
        if limits.preflight {
            if entries.len() as u64 >= limits.max_entries {
                return Err(over("snapshot_max_entries"));
            }
            total = total.saturating_add(size);
            if total > limits.max_bytes {
                return Err(over("snapshot_max_bytes"));
            }
        }
        entries.push(Entry {
            path: path_str,
            sha: obj_sha.to_string(),
            size,
            executable,
        });
    }
    Ok(entries)
}

/// Stream the blobs into `tmp_dir/files`, pin the ref, and write the manifest. The caller renames or removes.
#[allow(clippy::too_many_arguments)]
fn build(
    repo: &Path,
    tmp_dir: &Path,
    entries: &[Entry],
    limits: &Limits,
    progress: &mut Progress,
    tree_sha: &str,
    commit_sha: &str,
    snapshot_id: &str,
    tenant: &str,
    project_id: Option<&str>,
    repo_name: &str,
) -> Result<SnapshotManifest, Refusal> {
    let tmp_files = tmp_dir.join("files");
    fs::create_dir_all(&tmp_files).map_err(|_| dave::fail(500, "storage_failed"))?;

    let mut files = Vec::with_capacity(entries.len());
    let mut total_bytes: u64 = 0;
    if !entries.is_empty() {
        let mut child = git(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| exec_failed())?;
        let result = stream_blobs(
            &mut child,
            &tmp_files,
            entries,
            limits,
            progress,
            &mut files,
            &mut total_bytes,
        );
        drop(child.stdin.take());
        reap(&mut child);
        result?;
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut hasher = Sha256::new();
    hasher.update(format!("tree:{tree_sha}\n"));
    for f in &files {
        hasher.update(f.digest_line());
    }
    let manifest_digest = hex::encode(hasher.finalize());

    let pinned_ref = format!("refs/superfield/snapshots/{snapshot_id}");
    let pin_out = git(repo)
        .args(["update-ref", &pinned_ref, commit_sha])
        .output();
    if !matches!(pin_out, Ok(o) if o.status.success()) {
        return Err((500, json!({ "error": "git_pin_ref_failed" })));
    }

    let manifest = SnapshotManifest {
        snapshot_id: snapshot_id.to_string(),
        tenant_id: tenant.to_string(),
        project_id: project_id.map(str::to_string),
        repository: repo_name.to_string(),
        commit_sha: commit_sha.to_string(),
        tree_sha: tree_sha.to_string(),
        manifest_digest,
        pinned_ref,
        size_bytes: total_bytes,
        files,
    };
    let manifest_bytes = serde_json::to_vec(&manifest)
        .map_err(|_| dave::fail(500, "manifest_serialization_failed"))?;
    fs::write(tmp_dir.join("manifest.json"), manifest_bytes)
        .map_err(|_| dave::fail(500, "storage_failed"))?;
    Ok(manifest)
}

fn stream_blobs(
    child: &mut Child,
    tmp_files: &Path,
    entries: &[Entry],
    limits: &Limits,
    progress: &mut Progress,
    files: &mut Vec<SnapshotFile>,
    total_bytes: &mut u64,
) -> Result<(), Refusal> {
    let mut stdin = child.stdin.take().ok_or_else(exec_failed)?;
    let mut out = BufReader::new(child.stdout.take().ok_or_else(exec_failed)?);
    let mut buf = vec![0u8; 64 * 1024];
    for e in entries {
        stdin
            .write_all(format!("{}\n", e.sha).as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|_| exec_failed())?;
        progress.blobs_read += 1;
        let mut header = Vec::new();
        (&mut out)
            .take(512)
            .read_until(b'\n', &mut header)
            .map_err(|_| exec_failed())?;
        let header = String::from_utf8_lossy(&header);
        let fields: Vec<&str> = header.split_whitespace().collect();
        if fields.len() != 3 || fields[1] != "blob" {
            return Err((500, json!({ "error": "git_cat_file_failed" })));
        }
        let size: u64 = fields[2]
            .parse()
            .map_err(|_| (500, json!({ "error": "git_cat_file_failed" })))?;
        // The running bound: a blob that would pass the limit is refused before one byte of it is read.
        if total_bytes.saturating_add(size) > limits.max_bytes {
            return Err(over("snapshot_max_bytes"));
        }
        if limits.preflight && size != e.size {
            return Err((500, json!({ "error": "git_cat_file_failed" })));
        }
        let dest = tmp_files.join(&e.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|_| dave::fail(500, "storage_failed"))?;
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|_| dave::fail(500, "storage_failed"))?;
        let mut hasher = Sha256::new();
        let mut left = size;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            out.read_exact(&mut buf[..want])
                .map_err(|_| (500, json!({ "error": "git_cat_file_failed" })))?;
            hasher.update(&buf[..want]);
            file.write_all(&buf[..want])
                .map_err(|_| dave::fail(500, "storage_failed"))?;
            left -= want as u64;
        }
        let mut nl = [0u8; 1];
        out.read_exact(&mut nl)
            .map_err(|_| (500, json!({ "error": "git_cat_file_failed" })))?;
        let mode = if e.executable { 0o755 } else { 0o644 };
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|_| dave::fail(500, "storage_failed"))?;
        *total_bytes += size;
        files.push(SnapshotFile {
            path: e.path.clone(),
            size_bytes: size,
            sha256: hex::encode(hasher.finalize()),
            executable: e.executable,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    const TENANT: &str = "11111111-1111-4111-8111-111111111111";

    struct Fixture {
        root: PathBuf,
        work: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A real bare repository at `<root>/repos/<tenant>/app.git` with a work tree to commit from.
    fn fixture(tag: &str) -> Fixture {
        let home = std::env::var("HOME").unwrap();
        let root = PathBuf::from(home)
            .join("tmp")
            .join(format!("snapshot-admit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        run(&work, &["init", "-q", "-b", "main"]);
        let bare = root.join("repos").join(TENANT).join("app.git");
        fs::create_dir_all(bare.parent().unwrap()).unwrap();
        run(&root, &["init", "-q", "--bare", bare.to_str().unwrap()]);
        Fixture { root, work }
    }

    impl Fixture {
        fn commit(&self) -> String {
            run(&self.work, &["add", "-A"]);
            run(&self.work, &["commit", "-qm", "c"]);
            let bare = self.root.join("repos").join(TENANT).join("app.git");
            run(
                &self.work,
                &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
            );
            run(&self.work, &["rev-parse", "HEAD"])
        }

        fn admit(&self, sha: &str, limits: &Limits) -> (Result<SnapshotManifest, Refusal>, u64) {
            let mut p = Progress::default();
            let r = admit(&self.root, TENANT, None, "app", sha, limits, &mut p);
            (r, p.blobs_read)
        }
    }

    fn limits(max_bytes: u64) -> Limits {
        Limits {
            max_bytes,
            max_entries: 1_000,
            max_listing_bytes: 1 << 20,
            preflight: true,
        }
    }

    /// Peak resident set of this process, in KiB, since the last reset.
    fn reset_peak() {
        let _ = fs::write("/proc/self/clear_refs", "5");
    }

    fn peak_kib() -> u64 {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// One 2 MiB blob under 64 paths: 128 MiB listed, far over a 4 MiB test cap, a few KiB in the repository.
    fn repeated_blob(f: &Fixture) -> String {
        let blob = vec![b'a'; 2 * 1024 * 1024];
        fs::write(f.work.join("blob"), &blob).unwrap();
        for i in 0..64 {
            fs::create_dir_all(f.work.join(format!("d{i}"))).unwrap();
            fs::copy(f.work.join("blob"), f.work.join(format!("d{i}/f"))).unwrap();
        }
        fs::remove_file(f.work.join("blob")).unwrap();
        f.commit()
    }

    #[test]
    fn a_repeated_blob_over_the_cap_is_refused_before_any_blob_is_read_within_a_small_peak() {
        let f = fixture("repeat");
        let sha = repeated_blob(&f);
        reset_peak();
        let before = peak_kib();
        let (r, blobs) = f.admit(&sha, &limits(4 * 1024 * 1024));
        let grew = peak_kib().saturating_sub(before);
        let (status, body) = r.unwrap_err();
        assert_eq!(status, 413);
        assert_eq!(body["limit"], "snapshot_max_bytes");
        assert_eq!(blobs, 0, "the preflight refuses before any blob is read");
        assert!(
            grew < 32 * 1024,
            "peak grew {grew} KiB against a 128 MiB tree"
        );
        let snaps = f.root.join("snapshots").join(TENANT);
        assert!(
            !snaps.exists() || fs::read_dir(&snaps).unwrap().next().is_none(),
            "a refusal leaves no staging directory"
        );
    }

    /// The defeat run: without the preflight the same tree is read blob by blob until the running bound trips.
    #[test]
    fn defeat_run_without_the_preflight_the_repeated_blob_is_read_before_the_refusal() {
        let f = fixture("defeat");
        let sha = repeated_blob(&f);
        let mut l = limits(4 * 1024 * 1024);
        l.preflight = false;
        let (r, blobs) = f.admit(&sha, &l);
        assert_eq!(r.unwrap_err().0, 413, "the running bound is the backstop");
        assert!(blobs > 0, "the preflight is what stops the blob reads");
    }

    #[test]
    fn one_huge_blob_over_the_cap_is_refused_before_it_is_read() {
        let f = fixture("huge");
        fs::write(f.work.join("big"), vec![b'z'; 8 * 1024 * 1024]).unwrap();
        let sha = f.commit();
        let (r, blobs) = f.admit(&sha, &limits(1024 * 1024));
        assert_eq!(r.unwrap_err().0, 413);
        assert_eq!(blobs, 0);
    }

    #[test]
    fn oversized_tree_metadata_is_refused_by_entry_count_and_by_listing_size() {
        let f = fixture("meta");
        for i in 0..50 {
            fs::write(f.work.join(format!("file-with-a-longer-name-{i}")), "x").unwrap();
        }
        let sha = f.commit();
        let mut l = limits(1 << 20);
        l.max_entries = 10;
        let (r, blobs) = f.admit(&sha, &l);
        let (status, body) = r.unwrap_err();
        assert_eq!(
            (status, &body["limit"]),
            (413, &json!("snapshot_max_entries"))
        );
        assert_eq!(blobs, 0);
        let mut l = limits(1 << 20);
        l.max_listing_bytes = 100;
        let (r, blobs) = f.admit(&sha, &l);
        let (status, body) = r.unwrap_err();
        assert_eq!(
            (status, &body["limit"]),
            (413, &json!("snapshot_max_tree_bytes"))
        );
        assert_eq!(blobs, 0);
    }

    #[test]
    fn an_executable_file_stays_executable_and_runs_after_admission() {
        let f = fixture("exec");
        fs::write(f.work.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(f.work.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(f.work.join("plain.txt"), "hello\n").unwrap();
        let sha = f.commit();
        let (r, _) = f.admit(&sha, &limits(1 << 20));
        let m = r.unwrap();
        let by: std::collections::BTreeMap<_, _> =
            m.files.iter().map(|x| (x.path.as_str(), x)).collect();
        assert!(by["run.sh"].executable);
        assert!(!by["plain.txt"].executable);
        let dir = f
            .root
            .join("snapshots")
            .join(TENANT)
            .join(&m.snapshot_id)
            .join("files");
        let out = Command::new(dir.join("run.sh")).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
        let mode = fs::metadata(dir.join("plain.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0);
        // The digest covers the bit: the same content without it digests differently, and a manifest with
        // no executable file keeps the line format it always had.
        let mut flipped = by["run.sh"].clone();
        flipped.executable = false;
        assert_ne!(flipped.digest_line(), by["run.sh"].digest_line());
        assert_eq!(
            by["plain.txt"].digest_line(),
            format!("plain.txt:6:{}\n", by["plain.txt"].sha256)
        );
    }

    #[test]
    fn a_symlink_is_refused_with_its_path_named() {
        let f = fixture("link");
        fs::create_dir_all(f.work.join("sub")).unwrap();
        fs::write(f.work.join("sub/real"), "x").unwrap();
        symlink("real", f.work.join("sub/alias")).unwrap();
        let sha = f.commit();
        let (r, blobs) = f.admit(&sha, &limits(1 << 20));
        let (status, body) = r.unwrap_err();
        assert_eq!(status, 422);
        assert_eq!(body["error"], "symlink_rejected");
        assert_eq!(body["path"], "sub/alias");
        assert_eq!(blobs, 0);
    }

    #[test]
    fn a_valid_repository_under_every_bound_is_admitted_with_identical_contents() {
        let f = fixture("ok");
        let mut want = std::collections::BTreeMap::new();
        for i in 0..20u8 {
            let body: Vec<u8> = (0..(1000 + i as usize * 37))
                .map(|n| (n as u8).wrapping_mul(i + 1))
                .collect();
            let path = format!("dir{}/f{i}.bin", i % 3);
            fs::create_dir_all(f.work.join(format!("dir{}", i % 3))).unwrap();
            fs::write(f.work.join(&path), &body).unwrap();
            want.insert(path, body);
        }
        fs::write(f.work.join("empty"), "").unwrap();
        want.insert("empty".into(), Vec::new());
        let sha = f.commit();
        let (r, _) = f.admit(&sha, &limits(1 << 20));
        let m = r.unwrap();
        assert_eq!(m.files.len(), want.len());
        let dir = f
            .root
            .join("snapshots")
            .join(TENANT)
            .join(&m.snapshot_id)
            .join("files");
        for (path, body) in &want {
            assert_eq!(&fs::read(dir.join(path)).unwrap(), body, "{path}");
        }
        assert_eq!(
            m.size_bytes,
            want.values().map(|b| b.len() as u64).sum::<u64>()
        );
        assert!(f
            .root
            .join("snapshots")
            .join(TENANT)
            .join(&m.snapshot_id)
            .join("manifest.json")
            .is_file());
    }

    #[test]
    fn a_manifest_recorded_before_the_bit_was_kept_still_parses_and_recomputes() {
        let old = r#"{"path":"a.txt","size_bytes":6,"sha256":"ab"}"#;
        let f: SnapshotFile = serde_json::from_str(old).unwrap();
        assert!(!f.executable);
        assert_eq!(f.digest_line(), "a.txt:6:ab\n");
        assert_eq!(serde_json::to_string(&f).unwrap(), old);
    }
}
