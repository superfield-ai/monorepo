//! Repository, snapshot, and artifact backup and restore (`platform/docs/architecture.md`, "Repository backup
//! and restore").
//!
//! `superfield-platform backup <dir>` writes one `git bundle` per repository under the data directory. It copies
//! the source snapshots under `snapshots/` and the artifact files under `artifacts/`. It then writes
//! `manifest.sig` and `manifest.json`, the manifest last. The manifest names every repository, its `HEAD`, its
//! refs, and the SHA-256 of its bundle, and every copied file with its SHA-256, size, and mode. `manifest.sig` is
//! an ES256 signature of the exact manifest bytes, made with the operator's backup key (`PLATFORM_BACKUP_KEY`),
//! which is kept outside the backup. A backup with no manifest is incomplete, and restore refuses it. Pushes,
//! admissions, and releases may run during a backup. Each repository's refs are read once, into a snapshot
//! that borrows the live objects. Git bundles the snapshot and packs exactly the objects its refs reach, so
//! every ref in a bundle has its full history. Source snapshots are copied before the repositories are bundled,
//! and one is kept only when its pin ref is in its repository's bundle, so a snapshot released during the
//! backup is never restored.
//!
//! `superfield-platform restore <dir>` checks the manifest's signature with the same key, or its public half,
//! before it reads anything else. A changed manifest is refused. It refuses when any target repository,
//! snapshot, or request's artifact directory already exists. It builds everything in a staging directory
//! first. There it checks each bundle's SHA-256, fetches the bundle, compares the refs with the manifest, and
//! runs `git fsck`. It copies each file and checks its SHA-256 and size. Only when everything passes does it
//! move it into place. Any failure exits non-zero and places nothing.
//!
//! Bundles are Git's own transfer format. They do not depend on how the worker lays out objects on disk.
//! The only layouts this module reads are the repository path, `repos/<owner>/<name>.git`, the snapshot path,
//! `snapshots/<tenant>/<snapshot id>/`, and the artifact path, `artifacts/<tenant>/<request id>/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{DerSignature, SigningKey, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use sha2::{Digest, Sha256};

use crate::requests::SnapshotManifest;
use crate::wire::{clean_line, valid_component};

pub const MANIFEST: &str = "manifest.json";
/// The ES256 signature of the exact `manifest.json` bytes, DER encoded.
pub const SIGNATURE: &str = "manifest.sig";
/// The path of the operator's backup key: a P-256 private key in PEM that only its owner may read. Restore also
/// takes its public half. It is never written into a backup.
pub const KEY_ENV: &str = "PLATFORM_BACKUP_KEY";
const FORMAT: &str = "superfield-platform-git-backup";
const VERSION: u64 = 2;
/// The data directory trees copied file by file. Each holds `<tree>/<tenant>/<id>/...`.
const SNAPSHOTS: &str = "snapshots";
const ARTIFACTS: &str = "artifacts";
/// A directory admission is still writing. It becomes a snapshot only by its rename (`snapshot_admit.rs`).
const IN_PROGRESS: &str = ".tmp-";

type Result<T> = std::result::Result<T, String>;

/// One repository in a backup. `sha256` is `None` exactly when the repository had no refs, so it has no
/// bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub owner: String,
    pub name: String,
    pub head: String,
    pub refs: BTreeMap<String, String>,
    pub sha256: Option<String>,
}

impl Entry {
    fn bundle_path(&self, dir: &Path) -> PathBuf {
        dir.join("repos")
            .join(&self.owner)
            .join(format!("{}.bundle", self.name))
    }

    fn label(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// One copied file, at `path` under both the backup and the data directory. `path` is
/// `snapshots/<tenant>/<snapshot id>/...` or `artifacts/<tenant>/<request id>/...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub mode: u32,
}

impl FileEntry {
    /// The directory restore places as one: `snapshots/<tenant>/<snapshot id>` or `artifacts/<tenant>/<request id>`.
    fn unit(&self) -> String {
        self.path
            .splitn(4, '/')
            .take(3)
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// What a backup holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub repositories: Vec<Entry>,
    pub files: Vec<FileEntry>,
}

impl Manifest {
    /// The directories restore places, sorted.
    fn units(&self) -> BTreeSet<String> {
        self.files.iter().map(FileEntry::unit).collect()
    }

    fn count(&self, tree: &str) -> usize {
        let prefix = format!("{tree}/");
        self.units()
            .iter()
            .filter(|u| u.starts_with(&prefix))
            .count()
    }

    pub fn summary(&self) -> String {
        let artifacts = self
            .files
            .iter()
            .filter(|f| f.path.starts_with("artifacts/"))
            .count();
        format!(
            "{} repositories, {} snapshots, and {artifacts} artifact files",
            self.repositories.len(),
            self.count(SNAPSHOTS)
        )
    }
}

pub fn run_cli(cmd: &str, root: &Path, args: &[String]) -> Result<()> {
    match (cmd, args) {
        ("backup", [dir]) => {
            let dir = PathBuf::from(dir);
            let fail = |e: String| {
                format!(
                    "backup failed: {e}. {} has no manifest, so it is not a backup.",
                    dir.display()
                )
            };
            let key = crate::release::read_signing_key(&key_path().map_err(fail)?).map_err(fail)?;
            let manifest = backup(root, &dir, &key).map_err(fail)?;
            println!(
                "backup complete: {} in {}",
                manifest.summary(),
                dir.display()
            );
            Ok(())
        }
        ("restore", [dir]) => {
            let fail = |e: String| format!("restore failed: {e}. Nothing was placed.");
            let key = verifying_key(&key_path().map_err(fail)?).map_err(fail)?;
            let manifest = restore(Path::new(dir), root, &key).map_err(fail)?;
            println!(
                "restore complete: {} into {}",
                manifest.summary(),
                root.display()
            );
            Ok(())
        }
        _ => Err(format!(
            "usage: {KEY_ENV}=<key.pem> superfield-platform {cmd} <dir>"
        )),
    }
}

fn key_path() -> Result<PathBuf> {
    std::env::var_os(KEY_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            format!(
                "set {KEY_ENV} to the backup key, a P-256 private key in PEM that only its owner may read. \
                 Keep it outside the backup. Restore also takes its public half"
            )
        })
}

/// The key restore checks the manifest with: a public key in PEM, or the private backup key itself.
pub fn verifying_key(path: &Path) -> Result<VerifyingKey> {
    let pem =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    match VerifyingKey::from_public_key_pem(&pem) {
        Ok(key) => Ok(key),
        Err(_) => crate::release::read_signing_key(path)
            .map(|k| *k.verifying_key())
            .map_err(|_| format!("{} is not a P-256 key in PEM", path.display())),
    }
}

/// Run `git` with every repository-redirecting variable removed, so only `--git-dir` decides the target.
fn git(git_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(var);
    }
    if let Some(dir) = git_dir {
        cmd.arg("--git-dir").arg(dir);
    }
    cmd
}

/// Run a command and return its standard output, or an error that names `what` and quotes Git's message.
fn output(mut cmd: Command, what: &str) -> Result<String> {
    let out = cmd
        .output()
        .map_err(|e| format!("{what}: cannot run git: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{what}: {}", msg.trim()));
    }
    String::from_utf8(out.stdout).map_err(|_| format!("{what}: git printed non-UTF-8 output"))
}

/// As [`output`], with `input` written to the command's standard input.
fn output_with_input(mut cmd: Command, input: &[u8], what: &str) -> Result<String> {
    use std::io::Write;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{what}: cannot run git: {e}"))?;
    let written = child
        .stdin
        .take()
        .map(|mut stdin| stdin.write_all(input))
        .unwrap_or(Ok(()));
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{what}: cannot run git: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{what}: {}", msg.trim()));
    }
    written.map_err(|e| format!("{what}: write to git: {e}"))?;
    String::from_utf8(out.stdout).map_err(|_| format!("{what}: git printed non-UTF-8 output"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn sync_file(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("sync {}: {e}", path.display()))
}

/// Every repository under `root/repos`, as `(owner, name)`, sorted. Anything else there is an error, so a
/// backup never skips a repository it did not recognise.
pub fn list_repositories(root: &Path) -> Result<Vec<(String, String)>> {
    let repos = root.join("repos");
    let mut out = Vec::new();
    for owner in sorted_dir(&repos)? {
        let owner_path = repos.join(&owner);
        if !valid_component(&owner) || !owner_path.is_dir() {
            return Err(format!(
                "{} is not an owner directory",
                owner_path.display()
            ));
        }
        for repo in sorted_dir(&owner_path)? {
            let repo_path = owner_path.join(&repo);
            match repo.strip_suffix(".git") {
                Some(name) if valid_component(name) && repo_path.is_dir() => {
                    out.push((owner.clone(), name.to_string()))
                }
                _ => return Err(format!("{} is not a repository", repo_path.display())),
            }
        }
    }
    Ok(out)
}

fn sorted_dir(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read {}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{} is not a UTF-8 name", dir.join(n).display()))?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

/// Back up every repository, source snapshot, and artifact file under `root` into `dir`, which must be absent
/// or empty. The manifest is signed with `key` and written last, so a backup that fails part way has none.
pub fn backup(root: &Path, dir: &Path, key: &SigningKey) -> Result<Manifest> {
    if dir.exists() {
        let mut it = fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
        if it.next().is_some() {
            return Err(format!("{} is not empty", dir.display()));
        }
    }
    fs::create_dir_all(dir.join("repos")).map_err(|e| format!("create {}: {e}", dir.display()))?;
    // Snapshots first. A release removes the directory, then the pin ref. A snapshot is kept only when its pin
    // ref is still in the bundle made after the copy, so one released before its repository is bundled is
    // dropped, never restored.
    let snapshots = copy_snapshots(root, dir)?;
    let mut repositories = Vec::new();
    for (owner, name) in list_repositories(root)? {
        let repo = root.join("repos").join(&owner).join(format!("{name}.git"));
        repositories.push(backup_one(&repo, dir, owner, name)?);
    }
    let mut files = Vec::new();
    for s in snapshots {
        let pinned = repositories.iter().any(|e| {
            e.owner == s.tenant && e.name == s.repository && e.refs.contains_key(&s.pinned_ref)
        });
        if pinned {
            files.extend(s.files);
        } else {
            remove_tree(&dir.join(&s.unit))?;
        }
    }
    files.extend(copy_artifacts(root, dir)?);
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = Manifest {
        repositories,
        files,
    };
    write_manifest(dir, &manifest, key)?;
    Ok(manifest)
}

/// A snapshot copied into the backup, with what names its pin.
struct CopiedSnapshot {
    unit: String,
    tenant: String,
    repository: String,
    pinned_ref: String,
    files: Vec<FileEntry>,
}

/// The `<tenant>/<id>` directories of one tree, as `(tenant, id)`. A name that is not one safe component is an
/// error, never a skip. `skip` names entries that are not yet part of the tree.
fn list_units(root: &Path, tree: &str, skip: Option<&str>) -> Result<Vec<(String, String)>> {
    let base = root.join(tree);
    if !base.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for tenant in sorted_dir(&base)? {
        let tenant_path = base.join(&tenant);
        if !valid_component(&tenant) || !real_dir(&tenant_path) {
            return Err(format!(
                "{} is not a tenant directory",
                tenant_path.display()
            ));
        }
        for id in sorted_dir(&tenant_path)? {
            if skip.is_some_and(|p| id.starts_with(p)) {
                continue;
            }
            let path = tenant_path.join(&id);
            if !valid_component(&id) || !real_dir(&path) {
                return Err(format!("{} is not a {tree} directory", path.display()));
            }
            out.push((tenant.clone(), id));
        }
    }
    Ok(out)
}

/// Remove a copy that is not kept. One never made is already gone.
fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("remove {}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

/// A directory, not a link to one.
fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn copy_snapshots(root: &Path, dir: &Path) -> Result<Vec<CopiedSnapshot>> {
    let mut out = Vec::new();
    for (tenant, id) in list_units(root, SNAPSHOTS, Some(IN_PROGRESS))? {
        let unit = format!("{SNAPSHOTS}/{tenant}/{id}");
        let (files, complete) = copy_unit(root, dir, &unit)?;
        let manifest = dir.join(&unit).join("manifest.json");
        // A file that vanished means a release removed the directory during the copy. So does a missing
        // manifest: admission renames a whole directory into place, manifest included.
        if !complete || !manifest.exists() {
            remove_tree(&dir.join(&unit))?;
            continue;
        }
        let bytes = fs::read(&manifest).map_err(|e| format!("read {}: {e}", manifest.display()))?;
        let m: SnapshotManifest = serde_json::from_slice(&bytes)
            .map_err(|_| format!("{unit}: the snapshot manifest is malformed"))?;
        if m.tenant_id != tenant || m.snapshot_id != id {
            return Err(format!(
                "{unit}: the snapshot manifest names another tenant or snapshot"
            ));
        }
        out.push(CopiedSnapshot {
            unit,
            tenant,
            repository: m.repository,
            pinned_ref: m.pinned_ref,
            files,
        });
    }
    Ok(out)
}

/// Every artifact file. One the retention sweep removes during the copy is left out, as it would be a moment
/// later.
fn copy_artifacts(root: &Path, dir: &Path) -> Result<Vec<FileEntry>> {
    let mut out = Vec::new();
    for (tenant, id) in list_units(root, ARTIFACTS, None)? {
        out.extend(copy_unit(root, dir, &format!("{ARTIFACTS}/{tenant}/{id}"))?.0);
    }
    Ok(out)
}

/// Copy the directory `rel` from `root` to `dir`, with every file's digest. The flag is false when an entry
/// vanished during the copy. Anything that is not a regular file or a directory is an error.
fn copy_unit(root: &Path, dir: &Path, rel: &str) -> Result<(Vec<FileEntry>, bool)> {
    let mut files = Vec::new();
    let mut complete = true;
    let mut pending = vec![rel.to_string()];
    while let Some(rel) = pending.pop() {
        let src = root.join(&rel);
        let meta = match fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                complete = false;
                continue;
            }
            Err(e) => return Err(format!("read {}: {e}", src.display())),
        };
        let dest = dir.join(&rel);
        if meta.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| format!("create {}: {e}", dest.display()))?;
            let names = match sorted_dir(&src) {
                Ok(n) => n,
                Err(_) if !src.exists() => {
                    complete = false;
                    continue;
                }
                Err(e) => return Err(e),
            };
            pending.extend(names.into_iter().map(|n| format!("{rel}/{n}")));
        } else if meta.is_file() {
            match copy_hashed(&src, &dest, meta.permissions().mode() & 0o777) {
                Ok((sha256, size)) => files.push(FileEntry {
                    path: rel,
                    sha256,
                    size,
                    mode: meta.permissions().mode() & 0o777,
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => complete = false,
                Err(e) => return Err(format!("copy {}: {e}", src.display())),
            }
        } else {
            return Err(format!(
                "{} is not a regular file or a directory",
                src.display()
            ));
        }
    }
    Ok((files, complete))
}

/// Copy `src` to the new file `dest` with `mode`, and return the SHA-256 and size of the bytes written.
fn copy_hashed(src: &Path, dest: &Path, mode: u32) -> std::io::Result<(String, u64)> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut from = fs::File::open(src)?;
    let mut to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dest)?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        to.write_all(&buf[..n])?;
        size += n as u64;
    }
    // The umask may have narrowed the mode at create.
    to.set_permissions(fs::Permissions::from_mode(mode))?;
    to.sync_all()?;
    Ok((hex(&hasher.finalize()), size))
}

fn backup_one(repo: &Path, dir: &Path, owner: String, name: String) -> Result<Entry> {
    let label = format!("{owner}/{name}");
    let mut head = git(Some(repo));
    head.args(["symbolic-ref", "HEAD"]);
    let head = output(head, &format!("{label}: read HEAD"))?
        .trim()
        .to_string();
    // Every ref is read once, here. `git bundle create` on the live repository reads each ref twice: once to
    // choose what to pack, and again to write the bundle's header. A ref a push moves in between is left out
    // of the bundle, and a bundle with every ref left out is refused as empty.
    let mut list = git(Some(repo));
    list.args(["for-each-ref", "--format=%(objectname) %(refname)"]);
    let refs = output(list, &format!("{label}: list refs"))?;
    let mut entry = Entry {
        owner,
        name,
        head,
        refs: BTreeMap::new(),
        sha256: None,
    };
    // A repository with no refs has no bundle: Git refuses an empty one. Its manifest entry restores it empty.
    if refs.trim().is_empty() {
        return Ok(entry);
    }
    let bundle = entry.bundle_path(dir);
    let parent = bundle.parent().unwrap_or(dir);
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    // The bundle is made from a snapshot: a scratch repository that holds exactly the refs read above and
    // borrows the live repository's objects. A push writes its objects before it moves a ref, so every
    // object those refs reach is there. Pushes that land later move only the live refs.
    let snapshot = dir.join(format!(".snapshot-{}-{}.git", entry.owner, entry.name));
    let made = bundle_from_snapshot(repo, &snapshot, &bundle, &entry.head, &refs, &label);
    let _ = fs::remove_dir_all(&snapshot);
    made?;
    // The refs come from the bundle itself, so the manifest names exactly what the bundle holds.
    let mut heads = git(Some(repo));
    heads.args(["bundle", "list-heads"]).arg(&bundle);
    for line in output(heads, &format!("{label}: git bundle list-heads"))?.lines() {
        let Some((oid, refname)) = line.split_once(' ') else {
            return Err(format!("{label}: unreadable bundle head line {line:?}"));
        };
        if refname.starts_with("refs/") {
            entry.refs.insert(refname.to_string(), oid.to_string());
        }
    }
    if entry.refs.is_empty() {
        return Err(format!("{label}: the bundle holds no refs"));
    }
    sync_file(&bundle)?;
    entry.sha256 = Some(sha256_file(&bundle)?);
    Ok(entry)
}

/// Write `bundle` from a scratch repository at `snapshot` whose refs are `refs`, the `for-each-ref` lines read
/// from the live repository `repo`, and whose objects are the live repository's.
fn bundle_from_snapshot(
    repo: &Path,
    snapshot: &Path,
    bundle: &Path,
    head: &str,
    refs: &str,
    label: &str,
) -> Result<()> {
    let objects = fs::canonicalize(repo.join("objects"))
        .map_err(|e| format!("{label}: find the objects: {e}"))?;
    let mut init = git(None);
    init.args(["init", "--quiet", "--bare", "--"]).arg(snapshot);
    output(init, &format!("{label}: git init the snapshot"))?;
    let mut alternates = objects.into_os_string();
    alternates.push("\n");
    fs::write(
        snapshot.join("objects/info/alternates"),
        alternates.as_encoded_bytes(),
    )
    .map_err(|e| format!("{label}: write the snapshot's alternates: {e}"))?;
    let mut set_head = git(Some(snapshot));
    set_head.args(["symbolic-ref", "HEAD", head]);
    output(set_head, &format!("{label}: set the snapshot's HEAD"))?;
    let mut updates = String::new();
    for line in refs.lines() {
        let Some((oid, refname)) = line.split_once(' ') else {
            return Err(format!("{label}: unreadable ref line {line:?}"));
        };
        updates.push_str(&format!("create {refname} {oid}\n"));
    }
    let mut update = git(Some(snapshot));
    update.args(["update-ref", "--stdin"]);
    output_with_input(
        update,
        updates.as_bytes(),
        &format!("{label}: write the snapshot's refs"),
    )?;
    // Git packs exactly the objects the snapshot's refs reach, and writes those same refs in the header.
    let mut create = git(Some(snapshot));
    create
        .args(["bundle", "create", "--quiet"])
        .arg(bundle)
        .arg("--all");
    output(create, &format!("{label}: git bundle create"))?;
    let mut verify = git(Some(snapshot));
    verify.args(["bundle", "verify", "--quiet"]).arg(bundle);
    output(verify, &format!("{label}: git bundle verify"))?;
    Ok(())
}

pub fn manifest_json(manifest: &Manifest) -> serde_json::Value {
    let repos: Vec<serde_json::Value> = manifest
        .repositories
        .iter()
        .map(|e| {
            serde_json::json!({
                "owner": e.owner,
                "name": e.name,
                "head": e.head,
                "refs": e.refs,
                "sha256": e.sha256,
            })
        })
        .collect();
    let files: Vec<serde_json::Value> = manifest
        .files
        .iter()
        .map(|f| {
            serde_json::json!({
                "path": f.path,
                "sha256": f.sha256,
                "size": f.size,
                "mode": f.mode,
            })
        })
        .collect();
    serde_json::json!({
        "format": FORMAT,
        "version": VERSION,
        "created_at": crate::pairing::now(),
        "repositories": repos,
        "files": files,
    })
}

/// Write `manifest.sig`, then `manifest.json`, so a backup with a manifest always has its signature.
fn write_manifest(dir: &Path, manifest: &Manifest, key: &SigningKey) -> Result<()> {
    let text = serde_json::to_vec_pretty(&manifest_json(manifest))
        .map_err(|e| format!("encode the manifest: {e}"))?;
    let sig = dir.join(SIGNATURE);
    fs::write(&sig, crate::release::sign(key, &text))
        .map_err(|e| format!("write {}: {e}", sig.display()))?;
    sync_file(&sig)?;
    let partial = dir.join(format!("{MANIFEST}.partial"));
    fs::write(&partial, text).map_err(|e| format!("write {}: {e}", partial.display()))?;
    sync_file(&partial)?;
    let done = dir.join(MANIFEST);
    fs::rename(&partial, &done).map_err(|e| format!("rename {}: {e}", partial.display()))?;
    sync_file(dir)
}

/// Refuse a manifest whose bytes `key` did not sign.
fn verify_manifest(key: &VerifyingKey, manifest: &[u8], signature: &[u8]) -> Result<()> {
    let sig = DerSignature::try_from(signature)
        .map_err(|_| format!("{SIGNATURE} is not a DER signature"))?;
    key.verify(manifest, &sig).map_err(|_| {
        "the manifest signature does not verify with the backup key. The manifest was changed, or \
             another key signed it"
            .to_string()
    })
}

fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A SHA-1 or SHA-256 object name.
fn object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && lower_hex(value)
}

fn refname(value: &str) -> bool {
    value.starts_with("refs/") && clean_line(value) && !value.contains("..") && !value.contains(' ')
}

/// A copied file's path: `snapshots/` or `artifacts/`, a tenant, an ID, and at least one name below. The tenant and
/// the ID are each one safe component, and no part is empty, `.`, or `..`, so no file can reach outside the backup
/// or its own directory in the data directory.
fn file_path(value: &str) -> bool {
    let parts: Vec<&str> = value.split('/').collect();
    parts.len() >= 4
        && (parts[0] == SNAPSHOTS || parts[0] == ARTIFACTS)
        && valid_component(parts[1])
        && valid_component(parts[2])
        && clean_line(value)
        && parts
            .iter()
            .all(|p| !p.is_empty() && *p != "." && *p != "..")
}

/// Read and check a manifest. Every name must be one safe path component, so no entry can reach outside the
/// backup or the data directory. The caller checks the signature first.
pub fn parse_manifest(text: &str) -> Result<Manifest> {
    let doc: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("the manifest is not JSON: {e}"))?;
    if doc["format"] != FORMAT || doc["version"] != VERSION {
        return Err(format!(
            "the manifest is not a {FORMAT} version {VERSION} manifest"
        ));
    }
    let repos = doc["repositories"]
        .as_array()
        .ok_or("the manifest has no repository list")?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for r in repos {
        let field = |k: &str| r[k].as_str().map(str::to_string);
        let (Some(owner), Some(name), Some(head)) = (field("owner"), field("name"), field("head"))
        else {
            return Err("a manifest entry lacks its owner, name, or head".into());
        };
        if !valid_component(&owner) || !valid_component(&name) || !refname(&head) {
            return Err(format!(
                "the manifest entry {owner:?}/{name:?} is malformed"
            ));
        }
        if !seen.insert((owner.clone(), name.clone())) {
            return Err(format!("the manifest names {owner}/{name} twice"));
        }
        let mut refs = BTreeMap::new();
        for (k, v) in r["refs"]
            .as_object()
            .ok_or("a manifest entry has no refs")?
        {
            match v.as_str() {
                Some(oid) if refname(k) && object_id(oid) => {
                    refs.insert(k.clone(), oid.to_string());
                }
                _ => return Err(format!("{owner}/{name}: the ref {k:?} is malformed")),
            }
        }
        let sha256 = match &r["sha256"] {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) if s.len() == 64 && lower_hex(s) => Some(s.clone()),
            _ => return Err(format!("{owner}/{name}: the bundle digest is malformed")),
        };
        if sha256.is_none() != refs.is_empty() {
            return Err(format!(
                "{owner}/{name}: a bundle digest needs refs, and refs need a bundle"
            ));
        }
        out.push(Entry {
            owner,
            name,
            head,
            refs,
            sha256,
        });
    }
    let mut files = Vec::new();
    let mut paths = BTreeSet::new();
    for f in doc["files"]
        .as_array()
        .ok_or("the manifest has no file list")?
    {
        let path = f["path"].as_str().unwrap_or_default().to_string();
        let sha256 = f["sha256"].as_str().unwrap_or_default().to_string();
        let (Some(size), Some(mode)) = (f["size"].as_u64(), f["mode"].as_u64()) else {
            return Err(format!("the manifest file {path:?} lacks its size or mode"));
        };
        if !file_path(&path) || sha256.len() != 64 || !lower_hex(&sha256) || mode > 0o777 {
            return Err(format!("the manifest file {path:?} is malformed"));
        }
        if !paths.insert(path.clone()) {
            return Err(format!("the manifest names {path} twice"));
        }
        files.push(FileEntry {
            path,
            sha256,
            size,
            mode: mode as u32,
        });
    }
    Ok(Manifest {
        repositories: out,
        files,
    })
}

/// Restore everything in the backup at `dir` into `root`. The manifest must be signed by `key`. Nothing is
/// placed unless every repository and every file passes its checks.
pub fn restore(dir: &Path, root: &Path, key: &VerifyingKey) -> Result<Manifest> {
    let read = |name: &str| {
        let path = dir.join(name);
        fs::read(&path).map_err(|e| {
            format!(
                "cannot read {}: {e}. A backup without its manifest and signature is incomplete",
                path.display()
            )
        })
    };
    let bytes = read(MANIFEST)?;
    verify_manifest(key, &bytes, &read(SIGNATURE)?)?;
    let text = String::from_utf8(bytes).map_err(|_| "the manifest is not UTF-8".to_string())?;
    let manifest = parse_manifest(&text)?;
    let repos = root.join("repos");
    for e in &manifest.repositories {
        let target = repos.join(&e.owner).join(format!("{}.git", e.name));
        if target.exists() {
            return Err(format!("{} already exists", target.display()));
        }
    }
    for unit in manifest.units() {
        let target = root.join(&unit);
        if target.exists() {
            return Err(format!("{} already exists", target.display()));
        }
    }
    let staging = root.join(format!(".restore-{}", uuid::Uuid::new_v4()));
    let staged = stage_all(dir, &staging.join("repos"), &manifest.repositories)
        .and_then(|()| stage_files(dir, &staging, &manifest.files));
    let placed = staged
        .and_then(|()| place_all(&staging.join("repos"), &repos, &manifest.repositories))
        .and_then(|()| place_units(&staging, root, &manifest.units()));
    let _ = fs::remove_dir_all(&staging);
    placed.map(|()| manifest)
}

fn stage_all(dir: &Path, staging: &Path, entries: &[Entry]) -> Result<()> {
    for e in entries {
        let dest = staging.join(&e.owner).join(format!("{}.git", e.name));
        stage_one(dir, &dest, e)?;
    }
    Ok(())
}

/// Copy every file into `staging` at its own path, and check its SHA-256 and size against the manifest.
fn stage_files(dir: &Path, staging: &Path, files: &[FileEntry]) -> Result<()> {
    for f in files {
        let dest = staging.join(&f.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let (sha256, size) = copy_hashed(&dir.join(&f.path), &dest, f.mode)
            .map_err(|e| format!("{}: {e}", f.path))?;
        if sha256 != f.sha256 || size != f.size {
            return Err(format!(
                "{}: the file's SHA-256 is {sha256} and its size {size}, but the manifest says {} and {}",
                f.path, f.sha256, f.size
            ));
        }
    }
    Ok(())
}

/// Move each staged snapshot and request directory into place.
fn place_units(staging: &Path, root: &Path, units: &BTreeSet<String>) -> Result<()> {
    for unit in units {
        let to = root.join(unit);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        if to.exists() {
            return Err(format!("{} appeared during the restore", to.display()));
        }
        fs::rename(staging.join(unit), &to).map_err(|e| format!("move {unit} into place: {e}"))?;
    }
    Ok(())
}

fn stage_one(dir: &Path, dest: &Path, e: &Entry) -> Result<()> {
    let label = e.label();
    let mut init = git(None);
    init.args(["init", "--quiet", "--bare", "--initial-branch=main", "--"])
        .arg(dest);
    output(init, &format!("{label}: git init"))?;
    // The worker sets the same flag when it creates a repository: git-http-backend needs it to accept a push.
    let mut cfg = git(Some(dest));
    cfg.args(["config", "http.receivepack", "true"]);
    output(cfg, &format!("{label}: git config"))?;
    let mut head = git(Some(dest));
    head.args(["symbolic-ref", "HEAD", &e.head]);
    output(head, &format!("{label}: set HEAD"))?;
    let Some(want) = &e.sha256 else {
        return Ok(());
    };
    let bundle = e.bundle_path(dir);
    let got = sha256_file(&bundle).map_err(|m| format!("{label}: {m}"))?;
    if &got != want {
        return Err(format!(
            "{label}: the bundle's SHA-256 is {got}, but the manifest says {want}"
        ));
    }
    // Fetching checks every object and that each ref's history is complete.
    let mut fetch = git(Some(dest));
    fetch
        .args(["fetch", "--quiet", "--no-write-fetch-head"])
        .arg(&bundle)
        .arg("+refs/*:refs/*");
    output(fetch, &format!("{label}: git fetch from the bundle"))?;
    let mut list = git(Some(dest));
    list.args(["for-each-ref", "--format=%(refname) %(objectname)"]);
    let mut got = BTreeMap::new();
    for line in output(list, &format!("{label}: list restored refs"))?.lines() {
        if let Some((name, oid)) = line.split_once(' ') {
            got.insert(name.to_string(), oid.to_string());
        }
    }
    if got != e.refs {
        return Err(format!(
            "{label}: the restored refs do not match the manifest"
        ));
    }
    let mut fsck = git(Some(dest));
    fsck.args(["fsck", "--full", "--no-progress", "--no-dangling"]);
    output(fsck, &format!("{label}: git fsck"))?;
    Ok(())
}

fn place_all(staging: &Path, repos: &Path, entries: &[Entry]) -> Result<()> {
    for e in entries {
        let from = staging.join(&e.owner).join(format!("{}.git", e.name));
        let owner_dir = repos.join(&e.owner);
        fs::create_dir_all(&owner_dir)
            .map_err(|err| format!("create {}: {err}", owner_dir.display()))?;
        let to = owner_dir.join(format!("{}.git", e.name));
        if to.exists() {
            return Err(format!("{} appeared during the restore", to.display()));
        }
        fs::rename(&from, &to).map_err(|err| format!("move {} into place: {err}", e.label()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Entry {
        Entry {
            owner: "acme".into(),
            name: "app".into(),
            head: "refs/heads/main".into(),
            refs: BTreeMap::from([("refs/heads/main".into(), "a".repeat(40))]),
            sha256: Some("b".repeat(64)),
        }
    }

    fn text(v: serde_json::Value) -> String {
        v.to_string()
    }

    fn file(path: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            sha256: "c".repeat(64),
            size: 3,
            mode: 0o644,
        }
    }

    fn only(repositories: Vec<Entry>) -> Manifest {
        Manifest {
            repositories,
            files: Vec::new(),
        }
    }

    #[test]
    fn a_manifest_round_trips() {
        let empty = Entry {
            name: "blank".into(),
            refs: BTreeMap::new(),
            sha256: None,
            ..entry()
        };
        let manifest = Manifest {
            repositories: vec![entry(), empty],
            files: vec![
                file("snapshots/t/s/manifest.json"),
                file("artifacts/t/r/1/report.json"),
            ],
        };
        let parsed = parse_manifest(&text(manifest_json(&manifest))).unwrap();
        assert_eq!(parsed, manifest);
        assert_eq!(
            manifest.summary(),
            "2 repositories, 1 snapshots, and 1 artifact files"
        );
    }

    #[test]
    fn a_manifest_cannot_name_a_path_outside_the_backup() {
        for (owner, name) in [
            ("..", "app"),
            ("acme", "../x"),
            ("a/b", "app"),
            ("acme", ""),
        ] {
            let e = Entry {
                owner: owner.into(),
                name: name.into(),
                ..entry()
            };
            assert!(
                parse_manifest(&text(manifest_json(&only(vec![e])))).is_err(),
                "{owner}/{name}"
            );
        }
        for path in [
            "snapshots/t/../x",
            "snapshots/t/s",
            "repos/t/s/x",
            "artifacts/../s/x",
            "artifacts/t/.tmp-s/x",
            "/snapshots/t/s/x",
            "snapshots/t/s//x",
            "snapshots/t/s/./x",
        ] {
            let m = Manifest {
                repositories: Vec::new(),
                files: vec![file(path)],
            };
            assert!(parse_manifest(&text(manifest_json(&m))).is_err(), "{path}");
        }
    }

    #[test]
    fn a_malformed_manifest_is_refused() {
        let one = || manifest_json(&only(vec![entry()]));
        let mut doc = one();
        doc["format"] = "other".into();
        assert!(parse_manifest(&text(doc)).is_err());
        let mut doc = one();
        doc["version"] = 1.into();
        assert!(parse_manifest(&text(doc)).is_err());
        let mut doc = one();
        doc["repositories"][0]["refs"]["refs/heads/main"] = "not-an-oid".into();
        assert!(parse_manifest(&text(doc)).is_err());
        let mut doc = one();
        doc["repositories"][0]["sha256"] = serde_json::Value::Null;
        assert!(parse_manifest(&text(doc)).is_err());
        let mut doc = one();
        doc.as_object_mut().unwrap().remove("files");
        assert!(parse_manifest(&text(doc)).is_err());
        let doc = manifest_json(&only(vec![entry(), entry()]));
        assert!(parse_manifest(&text(doc)).is_err());
        let twice = Manifest {
            repositories: Vec::new(),
            files: vec![file("snapshots/t/s/x"), file("snapshots/t/s/x")],
        };
        assert!(parse_manifest(&text(manifest_json(&twice))).is_err());
        let mut doc = manifest_json(&Manifest {
            repositories: Vec::new(),
            files: vec![file("snapshots/t/s/x")],
        });
        doc["files"][0]["mode"] = 0o4755.into();
        assert!(parse_manifest(&text(doc)).is_err());
        assert!(parse_manifest("{").is_err());
    }

    #[test]
    fn listing_refuses_what_it_does_not_recognise() {
        let root =
            std::env::temp_dir().join(format!("platform-backup-list-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("repos/acme/app.git")).unwrap();
        fs::create_dir_all(root.join("repos/beta/tool.git")).unwrap();
        assert_eq!(
            list_repositories(&root).unwrap(),
            vec![
                ("acme".to_string(), "app".to_string()),
                ("beta".to_string(), "tool".to_string())
            ]
        );
        fs::write(root.join("repos/acme/stray"), "x").unwrap();
        assert!(list_repositories(&root).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    const TENANT: &str = "11111111-1111-4111-8111-111111111111";
    const REQUEST: &str = "22222222-2222-4222-8222-222222222222";

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = git(None)
            .arg("-C")
            .arg(dir)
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

    /// A scratch directory under `$HOME/tmp`, removed on drop.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Scratch {
        let root = PathBuf::from(std::env::var("HOME").unwrap())
            .join("tmp")
            .join(format!("platform-backup-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        Scratch(root)
    }

    /// A data directory with one repository, `app`, holding one commit with an executable file, and a snapshot
    /// of that commit made by admission. Returns the snapshot.
    fn admitted(data: &Path, work: &Path) -> SnapshotManifest {
        fs::create_dir_all(work).unwrap();
        run(work, &["init", "-q", "-b", "main"]);
        fs::write(work.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(work.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(work.join(".github")).unwrap();
        fs::write(work.join(".github/ci.yml"), "on: push\n").unwrap();
        run(work, &["add", "-A"]);
        run(work, &["commit", "-qm", "c"]);
        let bare = data.join("repos").join(TENANT).join("app.git");
        fs::create_dir_all(bare.parent().unwrap()).unwrap();
        run(data, &["init", "-q", "--bare", bare.to_str().unwrap()]);
        run(
            work,
            &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
        );
        let sha = run(work, &["rev-parse", "HEAD"]);
        let limits = crate::snapshot_admit::Limits {
            max_bytes: 1 << 20,
            max_entries: 100,
            max_listing_bytes: 1 << 20,
            preflight: true,
        };
        crate::snapshot_admit::admit(
            data,
            TENANT,
            None,
            "app",
            &sha,
            &limits,
            &mut Default::default(),
        )
        .unwrap()
    }

    /// The restore test: a request's snapshot and artifact both resolve after a restore into a fresh data
    /// directory. A snapshot released during the backup (its directory still there, its pin ref gone) and one
    /// admission is still writing are not restored.
    #[test]
    fn a_requests_snapshot_and_artifact_resolve_after_restore() {
        let tmp = scratch("files");
        let data = tmp.0.join("data");
        let kept = admitted(&data, &tmp.0.join("work"));
        let released = crate::snapshot_admit::admit(
            &data,
            TENANT,
            None,
            "app",
            &kept.commit_sha,
            &crate::snapshot_admit::Limits::from_env(),
            &mut Default::default(),
        )
        .unwrap();
        run(
            &data,
            &[
                "--git-dir",
                data.join("repos")
                    .join(TENANT)
                    .join("app.git")
                    .to_str()
                    .unwrap(),
                "update-ref",
                "-d",
                &released.pinned_ref,
            ],
        );
        let writing = data.join("snapshots").join(TENANT).join(".tmp-x");
        fs::create_dir_all(&writing).unwrap();
        let artifact = data
            .join("artifacts")
            .join(TENANT)
            .join(REQUEST)
            .join("1")
            .join("report.json");
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, br#"{"ok":true}"#).unwrap();

        let key = melt_auth::token::generate_signing_key().unwrap();
        let dir = tmp.0.join("backup");
        let made = backup(&data, &dir, &key).unwrap();
        assert_eq!(
            made.summary(),
            "1 repositories, 1 snapshots, and 1 artifact files"
        );
        assert!(!dir
            .join(SNAPSHOTS)
            .join(TENANT)
            .join(&released.snapshot_id)
            .exists());

        let fresh = tmp.0.join("fresh");
        let restored = restore(&dir, &fresh, key.verifying_key()).unwrap();
        assert_eq!(restored, made);
        let got = crate::requests::verify_retained_source(&fresh, TENANT, "app", &kept.snapshot_id)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(got.manifest_digest, kept.manifest_digest);
        let files = fresh
            .join(SNAPSHOTS)
            .join(TENANT)
            .join(&kept.snapshot_id)
            .join("files");
        let out = Command::new(files.join("run.sh")).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
        assert_eq!(
            fs::read_to_string(files.join(".github/ci.yml")).unwrap(),
            "on: push\n"
        );
        let (status, body) =
            crate::requests::verify_retained_source(&fresh, TENANT, "app", &released.snapshot_id)
                .unwrap_err();
        assert_eq!(
            (status, &body["error"]),
            (500, &serde_json::json!("snapshot_storage_missing"))
        );
        let back = fresh.join(artifact.strip_prefix(&data).unwrap());
        assert_eq!(fs::read(&back).unwrap(), br#"{"ok":true}"#);
        assert!(!fresh.join(SNAPSHOTS).join(TENANT).join(".tmp-x").exists());

        // A second restore into the same directory refuses, and changes nothing.
        let err = restore(&dir, &fresh, key.verifying_key()).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        // A changed copied file fails the whole restore.
        let copy = dir.join(artifact.strip_prefix(&data).unwrap());
        fs::write(&copy, br#"{"ok":false}"#).unwrap();
        let other = tmp.0.join("other");
        let err = restore(&dir, &other, key.verifying_key()).unwrap_err();
        assert!(
            err.contains("report.json") && err.contains("SHA-256"),
            "{err}"
        );
        assert!(!other.join("repos").join(TENANT).exists());
        assert!(!other.join(SNAPSHOTS).exists());
    }

    /// The defeat run: one flipped byte of the manifest, or another key, and restore refuses before it reads the
    /// manifest's contents.
    #[test]
    fn a_changed_manifest_or_another_key_is_refused() {
        let tmp = scratch("signed");
        let data = tmp.0.join("data");
        admitted(&data, &tmp.0.join("work"));
        let key = melt_auth::token::generate_signing_key().unwrap();
        let dir = tmp.0.join("backup");
        backup(&data, &dir, &key).unwrap();
        let original = fs::read(dir.join(MANIFEST)).unwrap();

        let other = melt_auth::token::generate_signing_key().unwrap();
        let err = restore(&dir, &tmp.0.join("a"), other.verifying_key()).unwrap_err();
        assert!(err.contains("does not verify"), "{err}");

        let mut flipped = original.clone();
        let at = flipped.len() / 2;
        flipped[at] ^= 0x01;
        fs::write(dir.join(MANIFEST), &flipped).unwrap();
        let fresh = tmp.0.join("b");
        let err = restore(&dir, &fresh, key.verifying_key()).unwrap_err();
        assert!(err.contains("does not verify"), "{err}");
        assert!(!fresh.exists(), "a refused manifest placed nothing");

        fs::write(dir.join(MANIFEST), &original).unwrap();
        fs::remove_file(dir.join(SIGNATURE)).unwrap();
        let err = restore(&dir, &tmp.0.join("c"), key.verifying_key()).unwrap_err();
        assert!(err.contains(SIGNATURE), "{err}");
    }
}
