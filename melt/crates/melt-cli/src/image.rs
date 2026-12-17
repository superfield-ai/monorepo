//! `melt image build`: one static binary plus web assets become a distroless OCI image layout.
//!
//! A standalone image holds `/app/<binary>`, the assets under `/app/web`, and a two-line `/etc/passwd` and
//! `/etc/group`. It has no shell, libc, or package database. A build may instead compose those application files
//! over a verified, digest-pinned local runtime layout. Its config names a numeric non-root user.
//! The layout is the one `melt deploy` imports (`layout:`), addressed by the manifest digest this command prints.
//!
//! A native deploy binds secret files and volumes onto paths the image must already hold, because a pinned tree is
//! never written. `--mount-dir`, `--mount-file` and `--points-from SPEC --repository REPO` write those points as empty
//! entries, and [`missing_points`] reads a layout's layers to find the ones it lacks.
//!
//! The output is reproducible: entries are sorted, every owner is 0:0, every time is 0, the gzip header carries no
//! time, and the config has no `created` field. The same inputs give the same digest. See `docs/design/deploy.md`.
//!
//! `melt image extend` takes an upstream image pinned by digest and writes a layout of the same layers plus one layer
//! of empty points, for an image melt does not build.
//!
//! `melt image verify` checks that a layout's image is the digest a runbook run names (`docs/design/runbooks.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use flate2::write::GzEncoder;
use melt_runtime::{Digest, ImageRef, ImageStore, Registry, ResolvedImage, Trust};
use serde_json::json;

use crate::deploy::Spec;
use crate::native_deploy::{image_points, ImagePoint, PointKind};

/// The numeric user of the `distroless/nonroot` images.
pub const DEFAULT_USER: u32 = 65532;
const LAYER_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const DOCKER_MANIFEST_TYPE: &str = "application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_LAYER_TYPE: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";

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
    /// A directory an extended image's base already has, written again with its own mode, uid and gid.
    BaseDir(DirMeta),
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
    /// A symbolic link.
    Link,
    Other,
}

/// The mode, uid and gid a layer gives a directory.
#[derive(Clone, Copy)]
struct DirMeta {
    mode: u32,
    uid: u64,
    gid: u64,
}

/// The paths of an image once its layers are applied, and the metadata of the directories a layer names.
#[derive(Default)]
struct Unpacked {
    held: BTreeMap<String, Held>,
    dirs: BTreeMap<String, DirMeta>,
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

/// Apply one layer's entries over `image`, whiteouts included. The paths are kept relative.
fn apply_layer(image: &mut Unpacked, layer: impl Read) -> Result<(), String> {
    let Unpacked { held: tree, dirs } = image;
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
            // A whiteout hides what lower layers hold. This layer's own entries stay, as fastenv expands it.
            remove_below(tree, &gone, &own);
            if !own.contains(&gone) {
                tree.remove(&gone);
            }
            continue;
        }
        for i in 1..parts.len() {
            let above = parts[..i].join("/");
            own.insert(above.clone());
            tree.entry(above).or_insert_with_key(|above| {
                // A directory no layer names here keeps no metadata of a removed one.
                dirs.remove(above);
                Held::Dir
            });
        }
        let full = parts.join("/");
        let held = match entry.header().entry_type() {
            tar::EntryType::Directory => Held::Dir,
            // A hard link is the file it links to.
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::Link => {
                Held::File
            }
            tar::EntryType::Symlink => Held::Link,
            _ => Held::Other,
        };
        if held != Held::Dir {
            remove_below(tree, &full, &BTreeSet::new());
        } else {
            let header = entry.header();
            // A field that is no number refuses no image: the deploy's check reads these layers too.
            let meta = DirMeta {
                mode: header.mode().unwrap_or(0o755) & 0o7777,
                uid: header.uid().unwrap_or(0),
                gid: header.gid().unwrap_or(0),
            };
            dirs.insert(full.clone(), meta);
        }
        own.insert(full.clone());
        tree.insert(full, held);
    }
    Ok(())
}

/// The paths the image `digest` of the OCI layout at `layout` holds once its layers are applied.
fn layout_tree(layout: &Path, digest: &Digest) -> Result<Unpacked, String> {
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
        let mut tree = Unpacked::default();
        for l in layers {
            let bytes = layout_blob(layout, &descriptor(l)?)?;
            let media = l["mediaType"].as_str().unwrap_or_default();
            if media.ends_with("gzip") {
                // An upstream layer may be several gzip members. fastenv reads them all.
                apply_layer(
                    &mut tree,
                    flate2::read::MultiGzDecoder::new(bytes.as_slice()),
                )?;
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
                tree.held.get(&parts[..i].join("/")) == Some(&want)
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
        let root = |mode| DirMeta {
            mode,
            uid: 0,
            gid: 0,
        };
        let (data, own, kind): (&[u8], DirMeta, _) = match node {
            Node::Dir => (&[], root(0o755), tar::EntryType::Directory),
            Node::BaseDir(own) => (&[], *own, tar::EntryType::Directory),
            Node::File(d, m) => (d, root(*m), tar::EntryType::Regular),
        };
        set_layer_path(&mut b, &mut h, path)?;
        h.set_mode(own.mode);
        h.set_uid(own.uid);
        h.set_gid(own.gid);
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
    build_image(spec, out, None)
}

fn build_image(spec: &BuildSpec, out: &Path, base: Option<&Base>) -> Result<Built, String> {
    let (uid, gid) = parse_user(&spec.user)?;
    let bin = fs::read(&spec.binary)
        .map_err(|e| format!("cannot read {}: {e}", spec.binary.display()))?;
    check_static(&bin, &spec.binary)?;
    if base.is_some() {
        let machine = u16::from_le_bytes([bin[18], bin[19]]);
        let expected = match host_arch() {
            "amd64" => 62,
            "arm64" => 183,
            _ => return Err("unsupported host architecture".into()),
        };
        if machine != expected {
            return Err(format!(
                "application ELF architecture is incompatible with linux/{}",
                host_arch()
            ));
        }
    }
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
        if base.is_some() && name == "web" {
            return Err("the application /app/web conflicts with the assets directory".into());
        }
        tree.insert("app/web".to_string(), Node::Dir);
        walk(assets, "app/web", &mut tree)?;
    }
    if base.is_none() {
        tree.insert("etc".to_string(), Node::Dir);
        let passwd = format!(
            "root:x:0:0:root:/nonexistent:/sbin/nologin\nnonroot:x:{uid}:{gid}:nonroot:/nonexistent:/sbin/nologin\n"
        );
        tree.insert(
            "etc/passwd".to_string(),
            Node::File(passwd.into_bytes(), 0o644),
        );
        tree.insert(
            "etc/group".to_string(),
            Node::File(format!("root:x:0:\nnonroot:x:{gid}:\n").into_bytes(), 0o644),
        );
    }
    let points: Vec<(PointKind, &String)> = spec
        .mount_dirs
        .iter()
        .map(|p| (PointKind::Dir, p))
        .chain(spec.mount_files.iter().map(|p| (PointKind::File, p)))
        .collect();
    if let Some(base) = base {
        return compose(spec, out, base, tree, &points, name);
    }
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
        "mediaType": MANIFEST_TYPE,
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
    write_index(out, MANIFEST_TYPE, &digest, size)?;
    Ok(Built { digest, entrypoint })
}

/// The image `melt image extend` adds points to, or `melt image build` adds an application to.
pub enum Base {
    /// `name@sha256:<hex>`, pulled from its registry.
    Registry(String),
    /// The image a digest names in an OCI layout on disk.
    Layout(PathBuf, Digest),
}

/// Check that the base config's uncompressed layer digests describe its manifest's layers.
fn verify_diff_ids(
    layout: &Path,
    manifest: &serde_json::Value,
    config: &serde_json::Value,
) -> Result<(), String> {
    use sha2::{Digest as _, Sha256};
    let layers = manifest["layers"]
        .as_array()
        .ok_or("the base manifest has no layers")?;
    let ids = config["rootfs"]["diff_ids"]
        .as_array()
        .ok_or("the base config names no rootfs.diff_ids")?;
    if layers.len() != ids.len() {
        return Err("the base config's diff_ids count does not match its layers".into());
    }
    for (layer, expected) in layers.iter().zip(ids) {
        let digest = descriptor(layer)?;
        let file = fs::File::open(layout.join("blobs/sha256").join(digest.hex()))
            .map_err(|e| format!("cannot read blob {digest}: {e}"))?;
        let media = layer["mediaType"].as_str().unwrap_or_default();
        let mut input: Box<dyn Read> = if media.ends_with("gzip") {
            Box::new(flate2::read::MultiGzDecoder::new(file))
        } else {
            Box::new(file)
        };
        let mut hash = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = input
                .read(&mut buf)
                .map_err(|e| format!("cannot decompress blob {digest}: {e}"))?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        let hex: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let actual = format!("sha256:{hex}");
        if expected.as_str() != Some(actual.as_str()) {
            return Err(format!(
                "the base layer {digest} does not match its diff_id"
            ));
        }
    }
    Ok(())
}

/// Write into `out` an OCI layout of `base` plus one layer: the application in `tree` and its points. Nothing is
/// written to `out` unless the whole run succeeds.
fn compose(
    spec: &BuildSpec,
    out: &Path,
    base: &Base,
    mut tree: BTreeMap<String, Node>,
    points: &[(PointKind, &String)],
    name: &str,
) -> Result<Built, String> {
    let (uid, gid) = parse_user(&spec.user)?;
    for value in &spec.env {
        if value.split_once('=').is_none_or(|(key, _)| key.is_empty()) || value.contains('\0') {
            return Err(format!(
                "--env {value:?} must be KEY=VALUE with a nonempty key and no NUL"
            ));
        }
    }
    for (_, point) in points {
        let rel = point_path(point)?;
        if tree.iter().any(|(path, node)| {
            matches!(node, Node::File(..))
                && path
                    .strip_prefix(rel)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        }) {
            return Err(format!(
                "the image point {point:?} would hide an application file"
            ));
        }
    }
    add_points(&mut tree, points)?;
    let paths: Vec<String> = tree.keys().cloned().collect();
    for p in &paths {
        add_parents(&mut tree, p);
    }
    // `resolve` inside refuses a base for another platform.
    let mut base = OpenBase::open(base, out)?;
    verify_diff_ids(base.store.root(), &base.manifest, &base.config)?;
    let Unpacked { held, dirs } = layout_tree(base.store.root(), &base.image.manifest)?;
    for (path, node) in &mut tree {
        if path.split('/').any(|part| part.starts_with(".wh.")) {
            return Err(format!(
                "/{path} is refused: whiteout names are not allowed"
            ));
        }
        match (held.get(path), &*node) {
            (None, _) => {}
            (Some(Held::Dir), Node::Dir) => {
                if let Some(meta) = dirs.get(path) {
                    *node = Node::BaseDir(*meta);
                }
            }
            _ => return Err(format!("/{path} conflicts with the base image")),
        }
    }
    if let Some(Node::BaseDir(meta)) = tree.get("app") {
        let bit = if meta.uid == u64::from(uid) {
            0o100
        } else if meta.gid == u64::from(gid) {
            0o010
        } else {
            0o001
        };
        if meta.mode & bit == 0 {
            return Err(format!(
                "/app in the base image is not searchable by user {uid}:{gid}"
            ));
        }
    }

    let entrypoint = format!("/app/{name}");
    let config = &mut base.config["config"];
    config["Entrypoint"] = json!([entrypoint]);
    config["User"] = json!(format!("{uid}:{gid}"));
    config["WorkingDir"] = json!("/app");
    // The base's default arguments are for its own entrypoint.
    if let Some(fields) = config.as_object_mut() {
        fields.remove("Cmd");
    }
    // Keep the runtime's environment, replacing only keys the application names.
    let mut env = config["Env"].as_array().cloned().unwrap_or_default();
    for value in &spec.env {
        let key = value.split('=').next();
        env.retain(|held| held.as_str().and_then(|held| held.split('=').next()) != key);
        env.push(value.clone().into());
    }
    config["Env"] = env.into();
    let digest = base.publish(&tree, "melt image build", out)?;
    Ok(Built { digest, entrypoint })
}

/// The layer that gives `base` the points it lacks: each missing point as an empty entry, with its parents. A parent
/// the base has is written with the base's own mode and owner, so the layer changes nothing the base holds. A point
/// the base already has stays as it is, its contents included.
fn point_layer(
    base: &Unpacked,
    points: &[(PointKind, &String)],
) -> Result<BTreeMap<String, Node>, String> {
    let mut layer = BTreeMap::new();
    for (kind, path) in points {
        let rel = point_path(path)?;
        let ends: Vec<usize> = rel
            .match_indices('/')
            .map(|(at, _)| at)
            .chain([rel.len()])
            .collect();
        for &end in &ends {
            let at = &rel[..end];
            let want = if end == rel.len() && *kind == PointKind::File {
                Held::File
            } else {
                Held::Dir
            };
            let Some(&held) = base.held.get(at) else {
                continue;
            };
            if held != want {
                let is = match held {
                    Held::Dir => "a directory",
                    Held::File => "a file",
                    Held::Link => "a symbolic link",
                    Held::Other => "a special file",
                };
                let needed = if want == Held::File {
                    "a file"
                } else {
                    "a directory"
                };
                return Err(format!(
                    "the image point {path:?} is refused: /{at} is {is} in the base image, and {needed} is needed"
                ));
            }
        }
        if base.held.contains_key(rel) {
            continue;
        }
        for &end in &ends {
            let at = &rel[..end];
            let node = match base.dirs.get(at) {
                Some(own) if base.held.contains_key(at) => Node::BaseDir(*own),
                _ if end == rel.len() && *kind == PointKind::File => Node::File(Vec::new(), 0o644),
                _ => Node::Dir,
            };
            layer.insert(at.to_string(), node);
        }
    }
    Ok(layer)
}

/// A directory beside `--out` where an extend or a composition works. It is removed however the run ends.
struct Staging(PathBuf);

impl Staging {
    fn beside(out: &Path) -> Result<Staging, String> {
        let name = out
            .file_name()
            .ok_or_else(|| format!("--out {} names no directory to create", out.display()))?;
        let parent = match out.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let dir = parent.join(format!(
            ".{}.melt-extend-{}",
            name.to_string_lossy(),
            std::process::id()
        ));
        fs::create_dir_all(parent)
            .and_then(|()| fs::create_dir(&dir))
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        Ok(Staging(dir))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `--out` must not exist, or be an empty directory.
fn check_empty(out: &Path) -> Result<(), String> {
    let cannot = |e: std::io::Error| format!("cannot read --out {}: {e}", out.display());
    match fs::symlink_metadata(out) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(cannot(e)),
        Ok(m) if m.is_dir() && fs::read_dir(out).map_err(cannot)?.next().is_none() => Ok(()),
        Ok(_) => Err(format!(
            "--out {} is not empty: name a new or an empty directory",
            out.display()
        )),
    }
}

/// Copy the base into `store`, every blob checked against its digest: a pull as `melt deploy` imports an upstream
/// image, or an import of a layout. Returns the digest the base names.
fn fetch_base(store: &ImageStore, base: &Base) -> Result<Digest, String> {
    match base {
        Base::Registry(text) => {
            let image = ImageRef::parse(text).map_err(|e| format!("--base {text:?}: {e}"))?;
            let host = image
                .registry()
                .ok_or_else(|| format!("--base {text:?} names no registry"))?;
            let registry = Registry::new(host, Trust::Authority(crate::deploy::system_roots()?))
                .map_err(|e| format!("registry {host}: {e}"))?;
            store
                .pull(&registry, &image)
                .map_err(|e| format!("pull {text}: {e}"))
        }
        Base::Layout(dir, digest) => {
            let image = ImageRef::parse(&digest.to_string()).map_err(|e| e.to_string())?;
            store
                .import_layout(dir, &image)
                .map_err(|e| format!("base layout {}: {e}", dir.display()))
        }
    }
}

/// A verified base image in a staging directory beside `--out`, ready for one more layer.
struct OpenBase {
    staging: Staging,
    store: ImageStore,
    image: ResolvedImage,
    manifest: serde_json::Value,
    config: serde_json::Value,
}

impl OpenBase {
    fn open(base: &Base, out: &Path) -> Result<OpenBase, String> {
        check_empty(out)?;
        let staging = Staging::beside(out)?;
        let store = ImageStore::open(staging.0.join("base")).map_err(|e| e.to_string())?;
        let named = fetch_base(&store, base)?;
        let image = store.resolve(&named).map_err(|e| e.to_string())?;
        let json_of = |digest: &Digest| -> Result<serde_json::Value, String> {
            serde_json::from_slice(&layout_blob(store.root(), digest)?)
                .map_err(|e| format!("blob {digest} is not JSON: {e}"))
        };
        let manifest = json_of(&image.manifest)?;
        let config = json_of(&image.config_digest)?;
        Ok(OpenBase {
            staging,
            store,
            image,
            manifest,
            config,
        })
    }

    /// Put `layer` on top of the base's own layers and move the finished layout to `out`.
    fn publish(
        self,
        layer: &BTreeMap<String, Node>,
        created_by: &str,
        out: &Path,
    ) -> Result<Digest, String> {
        let OpenBase {
            staging,
            store,
            image,
            mut manifest,
            mut config,
        } = self;
        let new = staging.0.join("out");
        let blobs = new.join("blobs/sha256");
        fs::create_dir_all(&blobs)
            .map_err(|e| format!("cannot create {}: {e}", blobs.display()))?;
        fs::write(new.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#)
            .map_err(|e| e.to_string())?;
        for held in &image.layers {
            let to = blobs.join(held.digest.hex());
            // An image may name one layer twice.
            if !to.exists() {
                fs::rename(store.blob_path(&held.digest), &to)
                    .map_err(|e| format!("cannot move blob {}: {e}", held.digest))?;
            }
        }

        let tar = layer_tar(layer)?;
        let (layer_d, layer_size) = put_blob(&new, &gzip(&tar)?)?;
        config["rootfs"]["diff_ids"]
            .as_array_mut()
            .ok_or("the base config names no rootfs.diff_ids")?
            .push(Digest::of(&tar).to_string().into());
        // A history, where there is one, has an entry for each layer. It carries no time.
        if let Some(history) = config.get_mut("history").and_then(|h| h.as_array_mut()) {
            history.push(json!({"created_by": created_by}));
        }
        let (config_d, config_size) = put_blob(
            &new,
            &serde_json::to_vec(&config).map_err(|e| e.to_string())?,
        )?;

        let media = manifest["mediaType"]
            .as_str()
            .unwrap_or(MANIFEST_TYPE)
            .to_string();
        let layer_type = if media == DOCKER_MANIFEST_TYPE {
            DOCKER_LAYER_TYPE
        } else {
            LAYER_TYPE
        };
        let described = manifest["config"]
            .as_object_mut()
            .ok_or("the base manifest names no config")?;
        // An inline copy of the base config would no longer be the config.
        described.remove("data");
        described.insert("digest".into(), config_d.to_string().into());
        described.insert("size".into(), config_size.into());
        manifest["layers"]
            .as_array_mut()
            .ok_or("the base manifest has no layers")?
            .push(
                json!({"mediaType": layer_type, "digest": layer_d.to_string(), "size": layer_size}),
            );
        let (digest, size) = put_blob(
            &new,
            &serde_json::to_vec(&manifest).map_err(|e| e.to_string())?,
        )?;
        write_index(&new, &media, &digest, size)?;
        fs::rename(&new, out).map_err(|e| format!("cannot write --out {}: {e}", out.display()))?;
        Ok(digest)
    }
}

/// Write into `out` an OCI layout of `base` plus one layer of empty points, and return the new manifest digest. Of an
/// index, this host's linux child is extended. The base layers keep their bytes, and the config keeps all it had,
/// with the new layer's diff ID added. Nothing is written to `out` unless the whole run succeeds. The output depends
/// only on the base and the points.
pub fn extend(
    base: &Base,
    mount_dirs: &[String],
    mount_files: &[String],
    out: &Path,
) -> Result<Digest, String> {
    let points: Vec<(PointKind, &String)> = mount_dirs
        .iter()
        .map(|p| (PointKind::Dir, p))
        .chain(mount_files.iter().map(|p| (PointKind::File, p)))
        .collect();
    if points.is_empty() {
        return Err(
            "no point is named: give --mount-dir, --mount-file, or --points-from with --repository"
                .into(),
        );
    }
    // The rules of a build, among the points themselves.
    add_points(&mut BTreeMap::new(), &points)?;
    // Over a base, a `.wh.` name is not an entry: it removes what a lower layer holds.
    if let Some((_, path)) = points
        .iter()
        .find(|(_, p)| p.split('/').any(|c| c.starts_with(".wh.")))
    {
        return Err(format!(
            "the image point {path:?} is refused: a name that starts with \".wh.\" is a whiteout in a layer"
        ));
    }
    let base = OpenBase::open(base, out)?;
    let layer = point_layer(
        &layout_tree(base.store.root(), &base.image.manifest)?,
        &points,
    )?;
    base.publish(&layer, "melt image extend", out)
}

fn write_index(layout: &Path, media: &str, digest: &Digest, size: u64) -> Result<(), String> {
    let index = json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": media,
            "digest": digest.to_string(),
            "size": size,
        }],
    });
    fs::write(
        layout.join("index.json"),
        serde_json::to_vec(&index).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

const USAGE: &str = "usage: melt image build --binary <static-binary> --out <layout-dir> [--assets <dir>] [--base-layout <dir> --base-digest sha256:<hex>] [--user <uid[:gid]>] [--env KEY=VALUE]... [--mount-dir <path>]... [--mount-file <path>]... [--points-from <spec.yaml> --repository <repository>] | melt image extend (--base <name>@sha256:<hex> | --base-layout <dir> --base-digest sha256:<hex>) --out <layout-dir> [--mount-dir <path>]... [--mount-file <path>]... [--points-from <spec.yaml> --repository <repository>] | melt image verify <layout-dir>";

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

/// `melt image build ...` and `melt image extend ...`. Prints the layout path and the digest to pin in a deploy spec.
pub fn cli(args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        Some("build") => build_cli(&args[1..]),
        Some("extend") => extend_cli(&args[1..]).map_err(|e| format!("image extend: {e}")),
        _ => Err(USAGE.into()),
    }
}

/// The image points the flags name: `--mount-dir`, `--mount-file`, and `--points-from` with `--repository`.
#[derive(Default)]
struct PointFlags {
    dirs: Vec<String>,
    files: Vec<String>,
    spec: Option<PathBuf>,
    repository: Option<String>,
}

impl PointFlags {
    /// The directories and the files, the spec's points among them.
    fn resolve(mut self) -> Result<(Vec<String>, Vec<String>), String> {
        match (self.spec, self.repository) {
            (None, None) => {}
            (Some(path), Some(repository)) => {
                let text = fs::read_to_string(&path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                for p in points_from(&Spec::parse(&text)?, &repository)? {
                    match p.kind {
                        PointKind::Dir => self.dirs.push(p.path),
                        PointKind::File => self.files.push(p.path),
                    }
                }
            }
            _ => {
                return Err(format!(
                    "--points-from and --repository go together\n{USAGE}"
                ))
            }
        }
        Ok((self.dirs, self.files))
    }
}

/// Read `--flag value` pairs, the point flags into `points`, each other one through `other`, which answers whether it
/// knows the flag.
fn read_flags(
    args: &[String],
    points: &mut PointFlags,
    mut other: impl FnMut(&str, String) -> bool,
) -> Result<(), String> {
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next().cloned();
        let needs = || format!("{flag} needs a value\n{USAGE}");
        match flag.as_str() {
            "--mount-dir" => points.dirs.push(value.ok_or_else(needs)?),
            "--mount-file" => points.files.push(value.ok_or_else(needs)?),
            "--points-from" => points.spec = Some(PathBuf::from(value.ok_or_else(needs)?)),
            "--repository" => points.repository = Some(value.ok_or_else(needs)?),
            name => {
                // An unknown flag is named as such, with or without a value after it.
                if !other(name, value.clone().unwrap_or_default()) {
                    return Err(format!("unknown argument {name:?}\n{USAGE}"));
                }
                value.ok_or_else(needs)?;
            }
        }
    }
    Ok(())
}

fn build_cli(args: &[String]) -> Result<String, String> {
    let mut binary = None;
    let mut out = None;
    let mut assets = None;
    let mut user = DEFAULT_USER.to_string();
    let mut env = Vec::new();
    let mut points = PointFlags::default();
    let mut base_layout = None;
    let mut base_digest = None;
    read_flags(args, &mut points, |flag, value| {
        match flag {
            "--binary" => binary = Some(PathBuf::from(value)),
            "--out" => out = Some(PathBuf::from(value)),
            "--assets" => assets = Some(PathBuf::from(value)),
            "--user" => user = value,
            "--env" => env.push(value),
            "--base-layout" => base_layout = Some(PathBuf::from(value)),
            "--base-digest" => base_digest = Some(value),
            _ => return false,
        }
        true
    })?;
    let (Some(binary), Some(out)) = (binary, out) else {
        return Err(USAGE.into());
    };
    let (mount_dirs, mount_files) = points.resolve()?;
    let spec = BuildSpec {
        binary,
        assets,
        user,
        env,
        mount_dirs,
        mount_files,
    };
    let base = match (base_layout, base_digest) {
        (None, None) => None,
        (Some(path), Some(digest)) => Some(Base::Layout(
            path,
            Digest::parse(&digest).map_err(|e| format!("--base-digest: {e}"))?,
        )),
        _ => return Err("--base-layout and --base-digest go together".into()),
    };
    let b = match &base {
        Some(_) => build_image(&spec, &out, base.as_ref())?,
        None => build(&spec, &out)?,
    };
    Ok(format!(
        "layout: {}\nentrypoint: {}\ndigest: {}\n",
        out.display(),
        b.entrypoint,
        b.digest
    ))
}

fn extend_cli(args: &[String]) -> Result<String, String> {
    let mut base = None;
    let mut base_layout = None;
    let mut base_digest = None;
    let mut out = None;
    let mut points = PointFlags::default();
    read_flags(args, &mut points, |flag, value| {
        match flag {
            "--base" => base = Some(value),
            "--base-layout" => base_layout = Some(PathBuf::from(value)),
            "--base-digest" => base_digest = Some(value),
            "--out" => out = Some(PathBuf::from(value)),
            _ => return false,
        }
        true
    })?;
    let base = match (base, base_layout, base_digest) {
        (Some(name), None, None) => Base::Registry(name),
        (None, Some(dir), Some(digest)) => Base::Layout(
            dir,
            Digest::parse(&digest).map_err(|e| format!("--base-digest: {e}"))?,
        ),
        _ => {
            return Err(format!(
                "name the base once, as --base or as --base-layout with --base-digest\n{USAGE}"
            ))
        }
    };
    let Some(out) = out else {
        return Err(USAGE.into());
    };
    let (dirs, files) = points.resolve()?;
    let digest = extend(&base, &dirs, &files, &out)?;
    Ok(format!("layout: {}\ndigest: {digest}\n", out.display()))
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

    #[test]
    fn missing_points_reports_the_base_points_and_none_of_the_extended_layout() {
        let dir = tempfile::tempdir().unwrap();
        let built = build_with(dir.path(), &["/run"], &[]).unwrap();
        let base = dir.path().join("layout");
        let dirs = ["/run/snapshot".to_string(), "/run/pg-brokers".to_string()];
        let points = dirs.clone().map(|path| ImagePoint {
            field: String::new(),
            path,
            kind: PointKind::Dir,
        });
        let missing = missing_points(&base, &built.digest, &points).unwrap();
        assert_eq!(missing, vec![&points[0], &points[1]]);
        let out = dir.path().join("extended");
        let digest = extend(&Base::Layout(base, built.digest), &dirs, &[], &out).unwrap();
        let missing = missing_points(&out, &digest, &points).unwrap();
        assert!(missing.is_empty(), "{missing:?}");
    }

    const PLAIN_BUILD_DIFF_ID: &str =
        "sha256:b18ffd51df082ac08c61ccf8cf4634cab680a7bb2d12b9a0f2c505b59920bc60";

    const GOLDEN_DIFF_ID: &str =
        "sha256:4eb731334c03d0ef1049fc1fc6ef0bf8b131f0d7b15625d6f21d44b1ab548c9e";
}
