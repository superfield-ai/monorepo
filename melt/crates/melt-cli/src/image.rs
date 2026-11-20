//! `melt image build`: one static binary plus web assets become a distroless OCI image layout.
//!
//! The image holds only `/app/<binary>`, the assets under `/app/web`, and a two-line `/etc/passwd` and
//! `/etc/group`. It has no shell, no libc, and no package database. Its config names a numeric non-root user.
//! The layout is the one `melt deploy` imports (`layout:`), addressed by the manifest digest this command prints.
//!
//! The output is reproducible: entries are sorted, every owner is 0:0, every time is 0, the gzip header carries no
//! time, and the config has no `created` field. The same inputs give the same digest. See `docs/design/deploy.md`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use melt_runtime::Digest;
use serde_json::json;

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

const USAGE: &str = "usage: melt image build --binary <static-binary> --out <layout-dir> [--assets <dir>] [--user <uid[:gid]>] [--env KEY=VALUE]...";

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
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    let (Some(binary), Some(out)) = (binary, out) else {
        return Err(USAGE.into());
    };
    let spec = BuildSpec {
        binary,
        assets,
        user,
        env,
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

    const GOLDEN_DIFF_ID: &str =
        "sha256:4eb731334c03d0ef1049fc1fc6ef0bf8b131f0d7b15625d6f21d44b1ab548c9e";
}
