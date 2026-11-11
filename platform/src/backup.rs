//! Repository backup and restore (`platform/docs/architecture.md`, "Repository backup and restore").
//!
// SCOUT(platform-backup-covers-snapshots-and-artifacts) DOC: this module doc names repositories only; update it for
// snapshots/, artifacts/ and the signed manifest.
//! `superfield-platform backup <dir>` writes one `git bundle` per repository under the data directory, then a
//! `manifest.json` last. The manifest names every repository, its `HEAD`, its refs, and the SHA-256 of its
//! bundle. A backup with no manifest is incomplete, and restore refuses it. Pushes may run during a backup.
//! Each repository's refs are read once, into a snapshot that borrows the live objects. Git bundles the
//! snapshot and packs exactly the objects its refs reach, so every ref in a bundle has its full history.
//!
//! `superfield-platform restore <dir>` restores every repository into the data directory. It refuses when
//! any target repository already exists. It builds each repository in a staging directory first. There it
//! checks the bundle's SHA-256, fetches the bundle, compares the refs with the manifest, and runs `git fsck`.
//! Only when every repository passes does it move them into place. Any failure exits non-zero and places
//! nothing.
//!
//! Bundles are Git's own transfer format. They do not depend on how the worker lays out objects on disk.
//! The only layout this module reads is the repository path, `repos/<owner>/<name>.git`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::wire::{clean_line, valid_component};

pub const MANIFEST: &str = "manifest.json";
const FORMAT: &str = "superfield-platform-git-backup";
const VERSION: u64 = 1;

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

// SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: signing the manifest needs a key at backup time and one at restore
// time; the restore target is a fresh data dir with no signing.key, so name where restore finds the key (a flag or
// setting), and update the usage string and the `backup complete: {n} repositories` / `restore complete` messages if
// snapshots and artifacts are counted.
pub fn run_cli(cmd: &str, root: &Path, args: &[String]) -> Result<()> {
    match (cmd, args) {
        ("backup", [dir]) => {
            let dir = PathBuf::from(dir);
            let entries = backup(root, &dir).map_err(|e| {
                format!(
                    "backup failed: {e}. {} has no manifest, so it is not a backup.",
                    dir.display()
                )
            })?;
            println!(
                "backup complete: {} repositories in {}",
                entries.len(),
                dir.display()
            );
            Ok(())
        }
        ("restore", [dir]) => {
            let entries = restore(Path::new(dir), root)
                .map_err(|e| format!("restore failed: {e}. No repository was placed."))?;
            println!(
                "restore complete: {} repositories into {}",
                entries.len(),
                root.join("repos").display()
            );
            Ok(())
        }
        _ => Err(format!("usage: superfield-platform {cmd} <dir>")),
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

// SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: copy `root/snapshots/` and `root/artifacts/` into the
// backup (with their digests in the manifest), or keep repositories-only and state the exclusion, its reason and the
// restore behaviour (`snapshot_storage_missing`, artifact 404) in architecture.md's backup scope.
/// Back up every repository under `root` into `dir`, which must be absent or empty. The manifest is written
/// last, so a backup that fails part way has none.
pub fn backup(root: &Path, dir: &Path) -> Result<Vec<Entry>> {
    if dir.exists() {
        let mut it = fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
        if it.next().is_some() {
            return Err(format!("{} is not empty", dir.display()));
        }
    }
    fs::create_dir_all(dir.join("repos")).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let mut entries = Vec::new();
    for (owner, name) in list_repositories(root)? {
        let repo = root.join("repos").join(&owner).join(format!("{name}.git"));
        entries.push(backup_one(&repo, dir, owner, name)?);
    }
    write_manifest(dir, &entries)?;
    Ok(entries)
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

// SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: if snapshots/ and artifacts/ are backed up, add
// "snapshots" and "artifacts" sections with a per-file sha256 and bump VERSION; `parse_manifest` and its unit tests
// (`a_manifest_round_trips`, `a_malformed_manifest_is_refused`) follow.
pub fn manifest_json(entries: &[Entry]) -> serde_json::Value {
    let repos: Vec<serde_json::Value> = entries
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
    serde_json::json!({
        "format": FORMAT,
        "version": VERSION,
        "created_at": crate::pairing::now(),
        "repositories": repos,
    })
}

// SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: the manifest sits beside the bundles unauthenticated, so
// anyone who can write the backup can replace a bundle and its digest together; sign it (e.g. write `manifest.json.sig`
// with a key kept outside the backup) here.
fn write_manifest(dir: &Path, entries: &[Entry]) -> Result<()> {
    let text = serde_json::to_vec_pretty(&manifest_json(entries))
        .map_err(|e| format!("encode the manifest: {e}"))?;
    let partial = dir.join(format!("{MANIFEST}.partial"));
    fs::write(&partial, text).map_err(|e| format!("write {}: {e}", partial.display()))?;
    sync_file(&partial)?;
    let done = dir.join(MANIFEST);
    fs::rename(&partial, &done).map_err(|e| format!("rename {}: {e}", partial.display()))?;
    sync_file(dir)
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

// SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: must accept the new snapshots/artifacts sections and the signature
// check, and return more than `Vec<Entry>`, so restore and the manifest unit tests below change with it.
/// Read and check a manifest. Every name must be one safe path component, so no entry can reach outside the
/// backup or the data directory.
pub fn parse_manifest(text: &str) -> Result<Vec<Entry>> {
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
    Ok(out)
}

/// Restore every repository in the backup at `dir` into `root`. Nothing is placed unless every repository
/// passes its checks.
pub fn restore(dir: &Path, root: &Path) -> Result<Vec<Entry>> {
    let manifest = dir.join(MANIFEST);
    let text = fs::read_to_string(&manifest).map_err(|e| {
        format!(
            "cannot read {}: {e}. A backup without a manifest is incomplete",
            manifest.display()
        )
    })?;
    // SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: verify the manifest's signature before parsing and
    // refuse a changed manifest; if snapshots and artifacts are backed up, stage and place them with the repositories.
    let entries = parse_manifest(&text)?;
    let repos = root.join("repos");
    for e in &entries {
        let target = repos.join(&e.owner).join(format!("{}.git", e.name));
        if target.exists() {
            return Err(format!("{} already exists", target.display()));
        }
    }
    let staging = root.join(format!(".restore-{}", uuid::Uuid::new_v4()));
    let staged = stage_all(dir, &staging, &entries);
    let placed = staged.and_then(|()| place_all(&staging, &repos, &entries));
    let _ = fs::remove_dir_all(&staging);
    placed.map(|()| entries)
}

fn stage_all(dir: &Path, staging: &Path, entries: &[Entry]) -> Result<()> {
    for e in entries {
        let dest = staging.join(&e.owner).join(format!("{}.git", e.name));
        stage_one(dir, &dest, e)?;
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

    // SCOUT(platform-backup-covers-snapshots-and-artifacts) TEST: `a_manifest_round_trips`,
    // `a_manifest_cannot_name_a_path_outside_the_backup` and `a_malformed_manifest_is_refused` call
    // parse_manifest(manifest_json(..)); they change if the manifest version is bumped or the return type changes.
    #[test]
    fn a_manifest_round_trips() {
        let empty = Entry {
            name: "blank".into(),
            refs: BTreeMap::new(),
            sha256: None,
            ..entry()
        };
        let entries = vec![entry(), empty];
        let parsed = parse_manifest(&text(manifest_json(&entries))).unwrap();
        assert_eq!(parsed, entries);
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
                parse_manifest(&text(manifest_json(&[e]))).is_err(),
                "{owner}/{name}"
            );
        }
    }

    #[test]
    fn a_malformed_manifest_is_refused() {
        let mut doc = manifest_json(&[entry()]);
        doc["format"] = "other".into();
        assert!(parse_manifest(&text(doc)).is_err());
        let mut doc = manifest_json(&[entry()]);
        doc["repositories"][0]["refs"]["refs/heads/main"] = "not-an-oid".into();
        assert!(parse_manifest(&text(doc)).is_err());
        let mut doc = manifest_json(&[entry()]);
        doc["repositories"][0]["sha256"] = serde_json::Value::Null;
        assert!(parse_manifest(&text(doc)).is_err());
        let doc = manifest_json(&[entry(), entry()]);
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
}
