//! `melt image build`: one static binary plus web assets become a distroless OCI image layout.
//!
//! The image holds only `/app/<binary>`, the assets under `/app/web`, and a two-line `/etc/passwd` and
//! `/etc/group`. It has no shell, no libc, and no package database. Its config names a numeric non-root user.
//! The layout is the one `melt deploy` imports (`layout:`), addressed by the manifest digest this command prints.
//!
//! A native deploy binds secret files and volumes onto paths the image must already hold, because a pinned tree is
//! never written. `--mount-dir`, `--mount-file` and `--points-from SPEC --repository REPO` write those points as empty
//! entries, and [`missing_points`] reads a layout's layers to find the ones it lacks.
//!
//! The output is reproducible: entries are sorted, every owner is 0:0, every time is 0, the gzip header carries no
//! time, and the config has no `created` field. The same inputs give the same digest. See `docs/design/deploy.md`.
//!
//! `melt image verify` checks that a layout's image is the digest a runbook run names (`docs/design/runbooks.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use flate2::write::GzEncoder;
use melt_runtime::{Digest, ImageRef};
use serde_json::json;

use crate::deploy::Spec;
use crate::native_deploy::{image_points, ImagePoint, PointKind};

/// The numeric user of the `distroless/nonroot` images.
pub const DEFAULT_USER: u32 = 65532;
const LAYER_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

/// What goes into one image.
pub struct BuildSpec {
    pub binary: PathBuf,
    pub assets: Option<PathBuf>,
    /// `uid` or `uid:gid`, numeric. Root (0) is refused.
    pub user: String,
    pub env: Vec<String>,
    /// In-image directories a native deploy mounts a volume onto, absolute.
    pub mount_dirs: Vec<String>,
    /// In-image files a native deploy delivers a file onto, absolute.
    pub mount_files: Vec<String>,
}

pub struct Built {
    /// The manifest digest. This is what a deploy spec pins.
    pub digest: Digest,
    pub entrypoint: String,
}

/// Parse `uid[:gid]`. Both must be numeric and neither may be 0, so the image never runs as root.
pub fn parse_user(user: &str) -> Result<(u32, u32), String> {
    let (u, g) = user.split_once(':').unwrap_or((user, user));
    let num = |s: &str, what: &str| {
        s.parse::<u32>()
            .map_err(|_| format!("the image {what} must be a non-root number, not {s:?}"))
    };
    let (uid, gid) = (num(u, "user")?, num(g, "group")?);
    if uid == 0 || gid == 0 {
        return Err(format!(
            "the image user {user:?} is root: an image must run as a non-root numeric user"
        ));
    }
    Ok((uid, gid))
}

/// Whether the file is an ELF with no `PT_INTERP`, that is, needs no loader and no shared library.
fn check_static(bin: &[u8], path: &Path) -> Result<(), String> {
    let bad = |why: &str| format!("{} {why}", path.display());
    if bin.len() < 64 || &bin[..4] != b"\x7fELF" || bin[4] != 2 || bin[5] != 1 {
        return Err(bad("is not a 64-bit little-endian ELF binary"));
    }
    let word = |lo: usize, n: usize| -> u64 {
        bin[lo..lo + n]
            .iter()
            .rev()
            .fold(0, |a, b| (a << 8) | *b as u64)
    };
    let (phoff, phentsize, phnum) = (word(0x20, 8), word(0x36, 2), word(0x38, 2));
    for i in 0..phnum {
        let at = (phoff + i * phentsize) as usize;
        if at + 4 > bin.len() {
            return Err(bad("has a program header table outside the file"));
        }
        if word(at, 4) == 3 {
            return Err(bad(
                "is dynamically linked (it has an interpreter), but a distroless image has no loader or libc: build it static",
            ));
        }
    }
    Ok(())
}

enum Node {
    Dir,
    File(Vec<u8>, u32),
}

fn add_parents(tree: &mut BTreeMap<String, Node>, path: &str) {
    let mut p = String::new();
    let parts: Vec<&str> = path.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        if !p.is_empty() {
            p.push('/');
        }
        p.push_str(part);
        tree.entry(p.clone()).or_insert(Node::Dir);
    }
}

fn walk(dir: &Path, prefix: &str, tree: &mut BTreeMap<String, Node>) -> Result<(), String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    names.sort_by_key(|e| e.file_name());
    for e in names {
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| format!("{} has a name that is not UTF-8", e.path().display()))?;
        let rel = format!("{prefix}/{name}");
        let ty = e.file_type().map_err(|e| e.to_string())?;
        if ty.is_symlink() {
            return Err(format!(
                "{} is a symbolic link: assets must be plain files",
                e.path().display()
            ));
        } else if ty.is_dir() {
            tree.insert(rel.clone(), Node::Dir);
            walk(&e.path(), &rel, tree)?;
        } else if ty.is_file() {
            let data = fs::read(e.path())
                .map_err(|x| format!("cannot read {}: {x}", e.path().display()))?;
            use std::os::unix::fs::PermissionsExt;
            let exec = e
                .metadata()
                .map_err(|x| x.to_string())?
                .permissions()
                .mode()
                & 0o111
                != 0;
            tree.insert(rel, Node::File(data, if exec { 0o755 } else { 0o644 }));
        } else {
            return Err(format!("{} is not a plain file", e.path().display()));
        }
    }
    Ok(())
}

/// The top directories fastenv's layer cache makes itself: a launch puts its own file systems there.
const RUNTIME_DIRS: [&str; 3] = ["proc", "dev", "tmp"];

/// A point's path in the layer: absolute, only plain parts, and not under `/proc`, `/dev` or `/tmp`.
pub(crate) fn point_path(path: &str) -> Result<&str, String> {
    let refuse = |why: &str| Err(format!("the image point {path:?} is refused: {why}"));
    let Some(rel) = path.strip_prefix('/') else {
        return refuse("it is not an absolute path");
    };
    if rel.contains('\0')
        || rel
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return refuse("it is not a clean path: it has an empty, \".\" or \"..\" part");
    }
    let top = rel.split('/').next().unwrap_or_default();
    if RUNTIME_DIRS.contains(&top) {
        return refuse("it lies under /proc, /dev or /tmp, which the launch mounts itself");
    }
    Ok(rel)
}

/// Add each point as an empty entry, with its missing parents as directories. An entry the image already has with
/// the same kind stays as it is. One with the other kind is refused by name.
fn add_points(
    tree: &mut BTreeMap<String, Node>,
    points: &[(PointKind, &String)],
) -> Result<(), String> {
    for (kind, path) in points {
        let refuse = |why: String| Err(format!("the image point {path:?} is refused: {why}"));
        let rel = point_path(path)?;
        for (at, _) in rel.match_indices('/') {
            let parent = &rel[..at];
            if let Node::File(..) = tree.entry(parent.to_string()).or_insert(Node::Dir) {
                return refuse(format!(
                    "/{parent} is a file in the image, and a directory is needed"
                ));
            }
        }
        let node = tree.entry(rel.to_string()).or_insert_with(|| match kind {
            PointKind::Dir => Node::Dir,
            PointKind::File => Node::File(Vec::new(), 0o644),
        });
        match (kind, node) {
            (PointKind::Dir, Node::File(..)) => {
                return refuse("it is a file in the image, and a directory is needed".into())
            }
            (PointKind::File, Node::Dir) => {
                return refuse("it is a directory in the image, and a file is needed".into())
            }
            _ => {}
        }
    }
    Ok(())
}

/// The points of every job and service of `spec` whose image names `repository` (registry and path; the tag and the
/// digest are ignored), as the native mapping mounts and delivers them. It reads no secret file and needs no host
/// path to exist.
pub fn points_from(spec: &Spec, repository: &str) -> Result<Vec<ImagePoint>, String> {
    let name_of = |r: &ImageRef| {
        (
            r.registry().map(str::to_owned),
            r.repository().map(str::to_owned),
        )
    };
    let bare = repository.split('@').next().unwrap_or_default();
    let want = ImageRef::parse(&format!("{bare}@sha256:{}", "0".repeat(64)))
        .map(|r| name_of(&r))
        .map_err(|e| format!("--repository {repository:?}: {e}"))?;
    let mut found = false;
    let mut out = Vec::new();
    for w in spec.jobs.iter().chain(&spec.services) {
        let image = ImageRef::parse(&w.image).map_err(|e| format!("{}: {e}", w.name))?;
        if name_of(&image) == want {
            found = true;
            out.extend(image_points(w));
        }
    }
    if !found {
        return Err(format!(
            "--repository {repository:?}: no job or service of the spec names an image of that repository"
        ));
    }
    Ok(out)
}

/// What one path of an unpacked image is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    Dir,
    File,
    Other,
}

/// A blob of the layout, checked against its digest.
fn layout_blob(layout: &Path, digest: &Digest) -> Result<Vec<u8>, String> {
    let bytes = fs::read(layout.join("blobs/sha256").join(digest.hex()))
        .map_err(|e| format!("cannot read blob {digest}: {e}"))?;
    if &Digest::of(&bytes) != digest {
        return Err(format!("blob {digest} does not match its digest"));
    }
    Ok(bytes)
}

fn descriptor(v: &serde_json::Value) -> Result<Digest, String> {
    let text = v["digest"].as_str().ok_or("a descriptor names no digest")?;
    Digest::parse(text).map_err(|e| e.to_string())
}

/// Remove every path below `dir` that `keep` does not name. The empty `dir` is the root.
fn remove_below(tree: &mut BTreeMap<String, Held>, dir: &str, keep: &BTreeSet<String>) {
    tree.retain(|p, _| {
        let below = dir.is_empty() || p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'));
        !below || keep.contains(p)
    });
}

/// Apply one layer's entries over `tree`, whiteouts included. The paths are kept relative.
fn apply_layer(tree: &mut BTreeMap<String, Held>, layer: impl Read) -> Result<(), String> {
    let bad = |e: std::io::Error| format!("cannot read a layer: {e}");
    let mut archive = tar::Archive::new(layer);
    // What this layer wrote: its own entries survive its own opaque marker.
    let mut own = BTreeSet::new();
    for entry in archive.entries().map_err(bad)? {
        let entry = entry.map_err(bad)?;
        let path = entry.path().map_err(bad)?;
        let parts: Vec<String> = path
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        let Some((name, parents)) = parts.split_last() else {
            continue;
        };
        let parent = parents.join("/");
        if name == ".wh..wh..opq" {
            remove_below(tree, &parent, &own);
            continue;
        }
        if let Some(gone) = name.strip_prefix(".wh.") {
            let gone = if parent.is_empty() {
                gone.to_string()
            } else {
                format!("{parent}/{gone}")
            };
            remove_below(tree, &gone, &BTreeSet::new());
            tree.remove(&gone);
            continue;
        }
        for i in 1..parts.len() {
            let above = parts[..i].join("/");
            own.insert(above.clone());
            tree.entry(above).or_insert(Held::Dir);
        }
        let full = parts.join("/");
        let held = match entry.header().entry_type() {
            tar::EntryType::Directory => Held::Dir,
            // A hard link is the file it links to.
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::Link => {
                Held::File
            }
            _ => Held::Other,
        };
        if held != Held::Dir {
            remove_below(tree, &full, &BTreeSet::new());
        }
        own.insert(full.clone());
        tree.insert(full, held);
    }
    Ok(())
}

/// The paths the image `digest` of the OCI layout at `layout` holds once its layers are applied.
fn layout_tree(layout: &Path, digest: &Digest) -> Result<BTreeMap<String, Held>, String> {
    let mut at = digest.clone();
    for _ in 0..4 {
        let v: serde_json::Value = serde_json::from_slice(&layout_blob(layout, &at)?)
            .map_err(|e| format!("manifest {at} is not JSON: {e}"))?;
        if let Some(children) = v["manifests"].as_array() {
            let child = children
                .iter()
                .find(|c| {
                    c["platform"].is_null()
                        || (c["platform"]["os"] == "linux"
                            && c["platform"]["architecture"] == host_arch())
                })
                .ok_or_else(|| format!("index {at} has no linux/{} image", host_arch()))?;
            at = descriptor(child)?;
            continue;
        }
        let layers = v["layers"]
            .as_array()
            .ok_or_else(|| format!("manifest {at} has no layers"))?;
        let mut tree = BTreeMap::new();
        for l in layers {
            let bytes = layout_blob(layout, &descriptor(l)?)?;
            let media = l["mediaType"].as_str().unwrap_or_default();
            if media.ends_with("gzip") {
                apply_layer(&mut tree, flate2::read::GzDecoder::new(bytes.as_slice()))?;
            } else {
                apply_layer(&mut tree, bytes.as_slice())?;
            }
        }
        return Ok(tree);
    }
    Err(format!("image {digest} nests indexes too deeply"))
}

/// The `points` the image `digest` of the layout does not hold as a launch needs them: a mount point as a plain
/// directory, a delivered file as a plain file, and every parent as a plain directory. `/proc`, `/dev` and `/tmp`
/// are made by fastenv's layer cache.
pub fn missing_points<'a>(
    layout: &Path,
    digest: &Digest,
    points: &'a [ImagePoint],
) -> Result<Vec<&'a ImagePoint>, String> {
    let tree = layout_tree(layout, digest)?;
    Ok(points
        .iter()
        .filter(|p| {
            let parts: Vec<&str> = p.path.split('/').filter(|c| !c.is_empty()).collect();
            if p.kind == PointKind::Dir && parts.len() == 1 && RUNTIME_DIRS.contains(&parts[0]) {
                return false;
            }
            !(1..=parts.len()).all(|i| {
                let want = if i == parts.len() && p.kind == PointKind::File {
                    Held::File
                } else {
                    Held::Dir
                };
                tree.get(&parts[..i].join("/")) == Some(&want)
            })
        })
        .collect())
}

/// One PAX `path` record: `<len> path=<value>\n`, where `<len>` counts the whole record, its own digits included.
fn pax_path_record(path: &str) -> Vec<u8> {
    let rest = " path=\n".len() + path.len();
    let mut len = rest + 1;
    while len != rest + len.to_string().len() {
        len = rest + len.to_string().len();
    }
    format!("{len} path={path}\n").into_bytes()
}

/// Set the entry path. A path a ustar header cannot hold (over 255 bytes, a last component over 100 bytes, or no
/// slash to split at) gets a PAX extended header with a `path` record first. Every reader applies that record. The
/// ustar header then holds the path's first 100 bytes as a placeholder, which readers replace with the record. The
/// PAX header is fixed (name `PaxHeader`, mode 0644, owner 0:0, time 0), so the bytes still depend only on the
/// contents. A path that fits writes exactly what it always did.
fn set_layer_path(
    b: &mut tar::Builder<Vec<u8>>,
    h: &mut tar::Header,
    path: &str,
) -> Result<(), String> {
    if h.set_path(path).is_ok() {
        return Ok(());
    }
    let record = pax_path_record(path);
    let mut x = tar::Header::new_ustar();
    x.set_path("PaxHeader").map_err(|e| e.to_string())?;
    x.set_mode(0o644);
    x.set_uid(0);
    x.set_gid(0);
    x.set_mtime(0);
    x.set_size(record.len() as u64);
    x.set_entry_type(tar::EntryType::XHeader);
    x.set_cksum();
    b.append(&x, record.as_slice())
        .map_err(|e| format!("{path}: {e}"))?;
    // A refused set_path can leave part of the path in the prefix and name fields: start from a clean header.
    *h = tar::Header::new_ustar();
    let name = &mut h.as_old_mut().name;
    let n = path.len().min(name.len());
    name[..n].copy_from_slice(&path.as_bytes()[..n]);
    Ok(())
}

/// The uncompressed layer tar. A `BTreeMap` iterates in path order, so the bytes depend only on the contents.
fn layer_tar(tree: &BTreeMap<String, Node>) -> Result<Vec<u8>, String> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, node) in tree {
        let mut h = tar::Header::new_ustar();
        let (data, mode, kind): (&[u8], u32, _) = match node {
            Node::Dir => (&[], 0o755, tar::EntryType::Directory),
            Node::File(d, m) => (d, *m, tar::EntryType::Regular),
        };
        set_layer_path(&mut b, &mut h, path)?;
        h.set_mode(mode);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(data.len() as u64);
        h.set_entry_type(kind);
        h.set_cksum();
        b.append(&h, data).map_err(|e| e.to_string())?;
    }
    b.into_inner().map_err(|e| e.to_string())
}

fn gzip(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut e = GzEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(bytes).map_err(|e| e.to_string())?;
    e.finish().map_err(|e| e.to_string())
}

fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn put_blob(layout: &Path, bytes: &[u8]) -> Result<(Digest, u64), String> {
    let d = Digest::of(bytes);
    let dir = layout.join("blobs/sha256");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    fs::write(dir.join(d.hex()), bytes).map_err(|e| format!("cannot write blob {d}: {e}"))?;
    Ok((d, bytes.len() as u64))
}

/// Build the image into the OCI layout directory `out`, replacing its `index.json`.
pub fn build(spec: &BuildSpec, out: &Path) -> Result<Built, String> {
    let (uid, gid) = parse_user(&spec.user)?;
    let bin = fs::read(&spec.binary)
        .map_err(|e| format!("cannot read {}: {e}", spec.binary.display()))?;
    check_static(&bin, &spec.binary)?;
    let name = spec
        .binary
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.starts_with('.'))
        .ok_or("the binary needs a plain file name")?;

    let mut tree = BTreeMap::new();
    tree.insert("app".to_string(), Node::Dir);
    tree.insert(format!("app/{name}"), Node::File(bin, 0o755));
    if let Some(assets) = &spec.assets {
        tree.insert("app/web".to_string(), Node::Dir);
        walk(assets, "app/web", &mut tree)?;
    }
    tree.insert("etc".to_string(), Node::Dir);
    tree.insert(
        "etc/passwd".to_string(),
        Node::File(
            format!(
                "root:x:0:0:root:/nonexistent:/sbin/nologin\nnonroot:x:{uid}:{gid}:nonroot:/nonexistent:/sbin/nologin\n"
            )
            .into_bytes(),
            0o644,
        ),
    );
    tree.insert(
        "etc/group".to_string(),
        Node::File(format!("root:x:0:\nnonroot:x:{gid}:\n").into_bytes(), 0o644),
    );
    let points: Vec<(PointKind, &String)> = spec
        .mount_dirs
        .iter()
        .map(|p| (PointKind::Dir, p))
        .chain(spec.mount_files.iter().map(|p| (PointKind::File, p)))
        .collect();
    add_points(&mut tree, &points)?;
    let paths: Vec<String> = tree.keys().cloned().collect();
    for p in &paths {
        add_parents(&mut tree, p);
    }

    let tar = layer_tar(&tree)?;
    let diff_id = Digest::of(&tar);

    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    fs::write(out.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#)
        .map_err(|e| e.to_string())?;
    let (layer, layer_size) = put_blob(out, &gzip(&tar)?)?;
    let entrypoint = format!("/app/{name}");
    let config = json!({
        "architecture": host_arch(),
        "os": "linux",
        "config": {
            "Entrypoint": [entrypoint],
            "Env": spec.env,
            "User": format!("{uid}:{gid}"),
            "WorkingDir": "/app",
        },
        "rootfs": {"type": "layers", "diff_ids": [diff_id.to_string()]},
    });
    let (config_d, config_size) = put_blob(
        out,
        &serde_json::to_vec(&config).map_err(|e| e.to_string())?,
    )?;
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config_d.to_string(),
            "size": config_size,
        },
        "layers": [{"mediaType": LAYER_TYPE, "digest": layer.to_string(), "size": layer_size}],
    });
    let (digest, size) = put_blob(
        out,
        &serde_json::to_vec(&manifest).map_err(|e| e.to_string())?,
    )?;
    let index = json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": digest.to_string(),
            "size": size,
        }],
    });
    fs::write(
        out.join("index.json"),
        serde_json::to_vec(&index).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(Built { digest, entrypoint })
}

const USAGE: &str = "usage: melt image build --binary <static-binary> --out <layout-dir> [--assets <dir>] [--user <uid[:gid]>] [--env KEY=VALUE]... [--mount-dir <path>]... [--mount-file <path>]... [--points-from <spec.yaml> --repository <repository>] | melt image verify <layout-dir>";

/// The manifest digest of the layout's image, the one [`build`] returns: `manifests[0]` of `index.json`, whose blob
/// is read and checked against it.
fn layout_digest(layout: &Path) -> Result<Digest, String> {
    let path = layout.join("index.json");
    let bytes = fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let index: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    let digest = descriptor(&index["manifests"][0])?;
    layout_blob(layout, &digest)?;
    Ok(digest)
}

/// `melt image verify <layout-dir>`: the layout's image is the one `TARGET_DIGEST` names, which `melt runbook step`
/// sets from `MELT_DIGEST`. It is the dev form of the runbook's `image-provenance` check: a dev build is not signed.
/// Exit 0 on a match, 1 when the digests differ or the layout does not hold what it names, 2 on a usage error or a
/// `TARGET_DIGEST` that is no digest.
pub fn verify(args: &[String], target: Option<String>) -> ExitCode {
    let [layout] = args else {
        eprintln!("error: {USAGE}");
        return ExitCode::from(2);
    };
    let hex = |h: &str| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let Some(target) = target.filter(|t| t.strip_prefix("sha256:").is_some_and(hex)) else {
        eprintln!("error: image verify: TARGET_DIGEST must be set to sha256: followed by 64 lowercase hex characters");
        return ExitCode::from(2);
    };
    match layout_digest(Path::new(layout)) {
        Ok(digest) if digest.to_string() == target => {
            println!("image verify: {layout} is {digest}");
            ExitCode::SUCCESS
        }
        Ok(digest) => {
            eprintln!("image verify: layout digest {digest} is not TARGET_DIGEST {target}");
            ExitCode::from(1)
        }
        Err(e) => {
            eprintln!("error: image verify: {e}");
            ExitCode::from(1)
        }
    }
}

/// `melt image build ...`. Prints the layout path and the digest to pin in a deploy spec.
pub fn cli(args: &[String]) -> Result<String, String> {
    if args.first().map(String::as_str) != Some("build") {
        return Err(USAGE.into());
    }
    let mut binary = None;
    let mut out = None;
    let mut assets = None;
    let mut user = DEFAULT_USER.to_string();
    let mut env = Vec::new();
    let mut mount_dirs = Vec::new();
    let mut mount_files = Vec::new();
    let mut points_spec = None;
    let mut repository = None;
    let mut it = args[1..].iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match flag.as_str() {
            "--binary" => binary = Some(PathBuf::from(value()?)),
            "--out" => out = Some(PathBuf::from(value()?)),
            "--assets" => assets = Some(PathBuf::from(value()?)),
            "--user" => user = value()?,
            "--env" => env.push(value()?),
            "--mount-dir" => mount_dirs.push(value()?),
            "--mount-file" => mount_files.push(value()?),
            "--points-from" => points_spec = Some(PathBuf::from(value()?)),
            "--repository" => repository = Some(value()?),
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    let (Some(binary), Some(out)) = (binary, out) else {
        return Err(USAGE.into());
    };
    match (points_spec, repository) {
        (None, None) => {}
        (Some(path), Some(repository)) => {
            let text = fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            for p in points_from(&Spec::parse(&text)?, &repository)? {
                match p.kind {
                    PointKind::Dir => mount_dirs.push(p.path),
                    PointKind::File => mount_files.push(p.path),
                }
            }
        }
        _ => {
            return Err(format!(
                "--points-from and --repository go together\n{USAGE}"
            ))
        }
    }
    let spec = BuildSpec {
        binary,
        assets,
        user,
        env,
        mount_dirs,
        mount_files,
    };
    let b = build(&spec, &out)?;
    Ok(format!(
        "layout: {}\nentrypoint: {}\ndigest: {}\n",
        out.display(),
        b.entrypoint,
        b.digest
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elf(with_interp: bool) -> Vec<u8> {
        let mut h = vec![0u8; 64 + 56];
        h[..4].copy_from_slice(b"\x7fELF");
        h[4] = 2;
        h[5] = 1;
        h[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        h[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        h[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
        let t: u32 = if with_interp { 3 } else { 1 };
        h[64..68].copy_from_slice(&t.to_le_bytes());
        h
    }

    #[test]
    fn root_users_are_refused_and_numeric_ones_parse() {
        assert_eq!(parse_user("65532").unwrap(), (65532, 65532));
        assert_eq!(parse_user("1001:2002").unwrap(), (1001, 2002));
        for bad in ["0", "root", "0:0", "1000:0", "", "nobody"] {
            assert!(parse_user(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dynamic_and_non_elf_binaries_are_refused() {
        let p = Path::new("x");
        assert!(check_static(&elf(false), p).is_ok());
        assert!(check_static(&elf(true), p)
            .unwrap_err()
            .contains("dynamically linked"));
        assert!(check_static(b"#!/bin/sh\n", p).is_err());
    }

    /// A fixed tree whose paths all fit a ustar header: the files, the executable bit, nested directories, and a
    /// path that needs the ustar prefix field (over 100 bytes, under 255, with a slash to split at).
    fn short_tree() -> BTreeMap<String, Node> {
        let mut tree = BTreeMap::new();
        tree.insert("app".to_string(), Node::Dir);
        tree.insert(
            "app/hello".to_string(),
            Node::File(b"\x7fELF".to_vec(), 0o755),
        );
        tree.insert("app/web".to_string(), Node::Dir);
        tree.insert(
            "app/web/index.html".to_string(),
            Node::File(b"<h1>hi</h1>".to_vec(), 0o644),
        );
        let deep = format!("app/web/{}", "d".repeat(90));
        tree.insert(deep.clone(), Node::Dir);
        tree.insert(
            format!("{deep}/{}.css", "f".repeat(60)),
            Node::File(b"body{}".to_vec(), 0o644),
        );
        tree.insert("etc".to_string(), Node::Dir);
        tree.insert(
            "etc/group".to_string(),
            Node::File(b"root:x:0:\n".to_vec(), 0o644),
        );
        tree
    }

    #[test]
    fn short_paths_keep_the_layer_bytes() {
        // Captured from layer_tar at 32a6811b5, before PAX path records existed. A layer whose paths all fit must
        // stay byte-identical, so digests already pinned in deploy specs keep resolving.
        let tar = layer_tar(&short_tree()).unwrap();
        assert_eq!(Digest::of(&tar).to_string(), GOLDEN_DIFF_ID);
    }

    #[test]
    fn a_path_ustar_cannot_hold_gets_a_pax_path_record() {
        let mut tree = short_tree();
        // 300 bytes in all, every component under 100: too long for name plus prefix. Its 200-byte parent fits.
        let mut parent = "app/web".to_string();
        while parent.len() < 190 {
            parent.push_str("/abcdefghi");
        }
        parent.push_str(&"/xy"[..200 - parent.len()]);
        let long = format!("{parent}/{}", "z".repeat(99));
        assert_eq!((parent.len(), long.len()), (200, 300));
        // Short overall, but its last component is 120 bytes: too long for the name field.
        let wide = format!("app/web/{}", "w".repeat(120));
        for p in [&long, &wide] {
            add_parents(&mut tree, p);
            tree.insert(p.clone(), Node::File(p.as_bytes().to_vec(), 0o644));
        }
        let tar = layer_tar(&tree).unwrap();

        let mut read = tar::Archive::new(tar.as_slice());
        let mut seen = Vec::new();
        for e in read.entries().unwrap() {
            let mut e = e.unwrap();
            let path = e.path().unwrap().to_str().unwrap().to_string();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut e, &mut data).unwrap();
            if path == long || path == wide {
                assert_eq!(data, path.as_bytes());
            }
            seen.push(path);
        }
        let want: Vec<&String> = tree.keys().collect();
        assert_eq!(seen.iter().collect::<Vec<_>>(), want);

        // Raw, the PAX header is its own entry: exactly one before each long path and none anywhere else.
        let mut raw = tar::Archive::new(tar.as_slice());
        let kinds: Vec<(u8, Vec<u8>)> = raw
            .entries()
            .unwrap()
            .raw(true)
            .map(|e| {
                let e = e.unwrap();
                (
                    e.header().entry_type().as_byte(),
                    e.path_bytes().into_owned(),
                )
            })
            .collect();
        assert!(
            kinds.iter().all(|(k, _)| *k != b'L'),
            "no GNU long-name entry"
        );
        let mut pax_before = Vec::new();
        for (i, (k, _)) in kinds.iter().enumerate() {
            if *k == b'x' {
                assert_ne!(kinds[i + 1].0, b'x', "one PAX header per entry");
                pax_before.push(kinds[i + 1].1[..100].to_vec());
            }
        }
        assert_eq!(
            pax_before,
            vec![
                long.as_bytes()[..100].to_vec(),
                wide.as_bytes()[..100].to_vec()
            ]
        );
        assert_eq!(kinds.iter().filter(|(k, _)| *k != b'x').count(), tree.len());
    }

    /// A build of `elf`, named `hello`, with the given points, into `<dir>/layout`.
    fn build_with(dir: &Path, dirs: &[&str], files: &[&str]) -> Result<Built, String> {
        let binary = dir.join("hello");
        fs::write(&binary, elf(false)).unwrap();
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        let spec = BuildSpec {
            binary,
            assets: None,
            user: DEFAULT_USER.to_string(),
            env: Vec::new(),
            mount_dirs: owned(dirs),
            mount_files: owned(files),
        };
        build(&spec, &dir.join("layout"))
    }

    #[test]
    fn points_become_empty_dirs_and_files_owned_by_root() {
        let dir = tempfile::tempdir().unwrap();
        let built = build_with(
            dir.path(),
            &["/var/lib/data", "/run/melt-db/pg-app"],
            &["/run/secrets/token"],
        )
        .unwrap();
        let layout = dir.path().join("layout");
        let blob =
            |d: &str| fs::read(layout.join("blobs/sha256").join(&d["sha256:".len()..])).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&blob(&built.digest.to_string())).unwrap();
        let gz = blob(manifest["layers"][0]["digest"].as_str().unwrap());
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(gz.as_slice()));
        let mut got = BTreeMap::new();
        for e in archive.entries().unwrap() {
            let e = e.unwrap();
            let h = e.header();
            assert_eq!(
                (h.uid().unwrap(), h.gid().unwrap(), h.mtime().unwrap()),
                (0, 0, 0)
            );
            got.insert(
                e.path().unwrap().to_str().unwrap().to_string(),
                (h.entry_type(), h.mode().unwrap(), h.size().unwrap()),
            );
        }
        let a_dir = (tar::EntryType::Directory, 0o755, 0);
        for d in [
            "var",
            "var/lib",
            "var/lib/data",
            "run",
            "run/melt-db",
            "run/melt-db/pg-app",
            "run/secrets",
        ] {
            assert_eq!(got.get(d), Some(&a_dir), "{d} in {got:?}");
        }
        assert_eq!(
            got.get("run/secrets/token"),
            Some(&(tar::EntryType::Regular, 0o644, 0))
        );
        // The deploy's check reads the same layout: it holds every point it was given, and no other.
        let point = |path: &str, kind| ImagePoint {
            field: String::new(),
            path: path.into(),
            kind,
        };
        let points = [
            point("/var/lib/data", PointKind::Dir),
            point("/run/melt-db/pg-app", PointKind::Dir),
            point("/run/secrets/token", PointKind::File),
            point("/tmp", PointKind::Dir),
            point("/run/secrets/other", PointKind::File),
            point("/var/lib/data", PointKind::File),
        ];
        let missing = missing_points(&layout, &built.digest, &points).unwrap();
        assert_eq!(missing, vec![&points[4], &points[5]]);
    }

    #[test]
    fn a_bad_or_colliding_point_is_refused_by_name() {
        let cases: [(&[&str], &[&str], &str); 11] = [
            (&["var/data"], &[], "var/data"),
            (&[], &["run/secrets/t"], "run/secrets/t"),
            (&["/var/../etc"], &[], "/var/../etc"),
            (&["/proc/x"], &[], "/proc/x"),
            (&["/dev"], &[], "/dev"),
            (&[], &["/tmp/t"], "/tmp/t"),
            (&["/app/hello"], &[], "/app/hello"),
            (&["/etc/passwd/x"], &[], "/etc/passwd/x"),
            (&[], &["/app"], "/app"),
            (&["/data/a"], &["/data"], "/data"),
            (&["/data/f/x"], &["/data/f"], "/data/f/x"),
        ];
        for (dirs, files, named) in cases {
            let dir = tempfile::tempdir().unwrap();
            let e = build_with(dir.path(), dirs, files)
                .err()
                .unwrap_or_else(|| panic!("{named} was accepted"));
            // A dir point under a file point is met from either side, so its file is named too.
            assert!(
                e.contains(&format!("{named:?}")) || e.contains("\"/data/f\""),
                "{named}: {e}"
            );
            assert!(
                !dir.path().join("layout").exists(),
                "{named}: wrote a layout"
            );
        }
    }

    /// The diff_id of the layer in the layout at `out`.
    fn diff_id_of(out: &Path) -> String {
        let blob = |d: &str| -> serde_json::Value {
            let hex = d.strip_prefix("sha256:").unwrap();
            serde_json::from_slice(&fs::read(out.join("blobs/sha256").join(hex)).unwrap()).unwrap()
        };
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("index.json")).unwrap()).unwrap();
        let manifest = blob(index["manifests"][0]["digest"].as_str().unwrap());
        let config = blob(manifest["config"]["digest"].as_str().unwrap());
        config["rootfs"]["diff_ids"][0]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_build_without_points_keeps_its_layer_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("hello");
        fs::write(&binary, elf(false)).unwrap();
        let assets = dir.path().join("web");
        fs::create_dir_all(assets.join("css")).unwrap();
        fs::write(assets.join("index.html"), "<h1>hi</h1>").unwrap();
        fs::write(assets.join("css/app.css"), "body{}").unwrap();
        let spec = BuildSpec {
            binary,
            assets: Some(assets),
            user: DEFAULT_USER.to_string(),
            env: Vec::new(),
            mount_dirs: Vec::new(),
            mount_files: Vec::new(),
        };
        let out = dir.path().join("layout");
        build(&spec, &out).unwrap();
        // Captured from `build` at origin/main 7cf7584c5, before image points existed.
        assert_eq!(diff_id_of(&out), PLAIN_BUILD_DIFF_ID);
    }

    const PLAIN_BUILD_DIFF_ID: &str =
        "sha256:b18ffd51df082ac08c61ccf8cf4634cab680a7bb2d12b9a0f2c505b59920bc60";

    const GOLDEN_DIFF_ID: &str =
        "sha256:4eb731334c03d0ef1049fc1fc6ef0bf8b131f0d7b15625d6f21d44b1ab548c9e";
}
