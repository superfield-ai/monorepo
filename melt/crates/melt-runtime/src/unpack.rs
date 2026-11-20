//! Unpack a layer into its own directory, ready to be an overlayfs lower directory. The compressed blob is hashed
//! first, and nothing is extracted from a blob that does not match its digest. OCI whiteouts become overlayfs
//! whiteouts: `.wh.<name>` a 0:0 character device, `.wh..wh..opq` the `trusted.overlay.opaque` attribute (`user.overlay.opaque` rootless).

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tar::EntryType;

use crate::error::{Error, Result};
use crate::reference::Digest;
use crate::rootless::{run_in_userns, Access, Enter};
use crate::store::{Compression, ImageStore, Layer};
use crate::sys;

pub(crate) const WHITEOUT: &str = ".wh.";
pub(crate) const OPAQUE: &str = ".wh..wh..opq";

/// The unpacked directory for `layer`, unpacking it first if needed.
///
/// Rootless, the layer is unpacked by a helper process that holds a user namespace, so `chown` can give a file
/// to a subordinate id, and overlayfs reads its opaque marker from `user.overlay.opaque` instead of
/// `trusted.overlay.opaque`.
pub(crate) fn ensure_layer(store: &ImageStore, layer: &Layer, access: &Access) -> Result<PathBuf> {
    let dir = store.layer_dir(&layer.digest);
    if dir.is_dir() {
        return Ok(dir);
    }
    let mut blob = File::open(store.blob_path(&layer.digest)).map_err(|e| {
        Error::NotFound(format!("layer {} is not in the store ({e})", layer.digest))
    })?;
    verify(&mut blob, &layer.digest, layer.size)?;
    blob.seek(SeekFrom::Start(0))?;

    let tmp = store.tmp_path("layer");
    fs::create_dir(&tmp)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    let opaque = opaque_attribute(access);
    let unpack = || match layer.compression {
        Compression::None => extract(blob, &tmp, opaque),
        Compression::Gzip => extract(flate2::read::GzDecoder::new(blob), &tmp, opaque),
    };
    let outcome = match access {
        Access::Root => unpack(),
        Access::Rootless(map) => run_in_userns(Enter::New(map), || {
            unpack().map_err(|e| io::Error::other(e.to_string()))
        })
        .map_err(|e| Error::Invalid(format!("layer {}: {e}", layer.digest))),
    };
    if let Err(e) = outcome {
        let _ = access.remove_tree(&tmp);
        return Err(e);
    }
    match fs::rename(&tmp, &dir) {
        Ok(()) => Ok(dir),
        // Another launch unpacked the same layer first.
        Err(_) if dir.is_dir() => {
            let _ = access.remove_tree(&tmp);
            Ok(dir)
        }
        Err(e) => {
            let _ = access.remove_tree(&tmp);
            Err(e.into())
        }
    }
}

/// The extended attribute overlayfs reads as a directory's opaque marker. An overlay mounted in a user namespace
/// (`userxattr`) reads the `user.` one, because it may not read the `trusted.` namespace.
fn opaque_attribute(access: &Access) -> &'static str {
    if access.is_rootless() {
        "user.overlay.opaque"
    } else {
        "trusted.overlay.opaque"
    }
}

/// Unpack every layer of an image, in order, into one plain directory, as an ordinary user. Each blob is hashed
/// before anything is extracted from it. Ownership and extended attributes are not set, a whiteout deletes what it
/// hides, an opaque marker empties its directory, and device nodes and fifos are skipped (no user can make them).
/// The result is the image's file system for a process that runs from it with the image's own loader.
pub(crate) fn flatten(store: &ImageStore, layers: &[Layer], dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for layer in layers {
        let mut blob = File::open(store.blob_path(&layer.digest)).map_err(|e| {
            Error::NotFound(format!("layer {} is not in the store ({e})", layer.digest))
        })?;
        verify(&mut blob, &layer.digest, layer.size)?;
        blob.seek(SeekFrom::Start(0))?;
        match layer.compression {
            Compression::None => extract_plain(blob, dst, false)?,
            Compression::Gzip => extract_plain(flate2::read::GzDecoder::new(blob), dst, false)?,
        }
    }
    Ok(())
}

/// Unpack one layer as an ordinary user into `<cache>/<layer hex>`, unless it is there. The blob is hashed first.
/// Whiteouts and opaque markers stay in the directory as empty `.wh.*` files, because the layer is merged with
/// others later (`unpriv::merge`). The directory is never written again: services see it only through hard links,
/// which Landlock makes read-only.
pub(crate) fn ensure_plain_layer(
    store: &ImageStore,
    layer: &Layer,
    cache: &Path,
) -> Result<PathBuf> {
    let dir = cache.join(layer.digest.hex());
    if dir.join(".melt-ready").is_file() {
        return Ok(dir);
    }
    let mut blob = File::open(store.blob_path(&layer.digest)).map_err(|e| {
        Error::NotFound(format!("layer {} is not in the store ({e})", layer.digest))
    })?;
    verify(&mut blob, &layer.digest, layer.size)?;
    blob.seek(SeekFrom::Start(0))?;
    fs::create_dir_all(cache)?;
    let tmp = cache.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir(&tmp)?;
    let outcome = match layer.compression {
        Compression::None => extract_plain(blob, &tmp, true),
        Compression::Gzip => extract_plain(flate2::read::GzDecoder::new(blob), &tmp, true),
    }
    .and_then(|()| fs::write(tmp.join(".melt-ready"), b"ok").map_err(Error::from));
    if let Err(e) = outcome {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    match fs::rename(&tmp, &dir) {
        Ok(()) => Ok(dir),
        // Another launch unpacked the same layer first.
        Err(_) if dir.join(".melt-ready").is_file() => {
            let _ = fs::remove_dir_all(&tmp);
            Ok(dir)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            Err(e.into())
        }
    }
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn extract_plain(reader: impl Read, dst: &Path, keep_whiteouts: bool) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(false);
    archive.set_preserve_mtime(true);
    archive.set_overwrite(true);
    archive.set_unpack_xattrs(false);
    archive.set_mask(0);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let rel = clean(&entry.path()?)?;
        let Some(name) = rel.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let parent_rel = rel.parent().unwrap_or(Path::new(""));
        if name == OPAQUE {
            let dir = inside(dst, parent_rel)?;
            if keep_whiteouts {
                fs::write(dir.join(OPAQUE), b"")?;
                continue;
            }
            for e in fs::read_dir(&dir)? {
                remove_any(&e?.path())?;
            }
            continue;
        }
        if let Some(hidden) = name.strip_prefix(WHITEOUT) {
            if hidden.is_empty() || hidden.contains('/') {
                return Err(Error::Invalid(format!("bad whiteout {}", rel.display())));
            }
            if keep_whiteouts {
                fs::write(inside(dst, parent_rel)?.join(&name), b"")?;
                continue;
            }
            remove_any(&inside(dst, parent_rel)?.join(hidden))?;
            continue;
        }
        if matches!(
            entry.header().entry_type(),
            EntryType::Char | EntryType::Block | EntryType::Fifo
        ) {
            continue;
        }
        // A directory over a file, or a file over a directory, replaces it, as in a layered file system.
        let target = inside(dst, parent_rel)?.join(&name);
        if let Ok(m) = fs::symlink_metadata(&target) {
            let is_dir = entry.header().entry_type() == EntryType::Directory;
            if m.is_dir() != is_dir {
                remove_any(&target)?;
            }
        }
        entry.unpack_in(dst)?;
        // Directories from images can be read-only for their owner. This user must be able to write into them.
        if entry.header().entry_type() == EntryType::Directory {
            let mode = fs::metadata(&target)?.permissions().mode();
            fs::set_permissions(&target, fs::Permissions::from_mode(mode | 0o700))?;
        }
    }
    Ok(())
}

fn verify(blob: &mut File, digest: &Digest, size: u64) -> Result<()> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = blob.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    if total != size {
        return Err(Error::SizeMismatch {
            digest: digest.clone(),
            expected: size,
            actual: total,
        });
    }
    let actual = Digest::from_hasher(hasher);
    if &actual != digest {
        return Err(Error::DigestMismatch {
            expected: digest.clone(),
            actual,
        });
    }
    Ok(())
}

fn extract(reader: impl Read, dst: &Path, opaque_attr: &str) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    archive.set_preserve_mtime(true);
    archive.set_overwrite(true);
    archive.set_unpack_xattrs(false);
    archive.set_mask(0);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let rel = clean(&entry.path()?)?;
        let Some(name) = rel.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue; // the layer's root directory
        };
        let parent_rel = rel.parent().unwrap_or(Path::new(""));
        if name == OPAQUE {
            let dir = inside(dst, parent_rel)?;
            sys::setxattr(&dir, opaque_attr, b"y")?;
            continue;
        }
        if let Some(hidden) = name.strip_prefix(WHITEOUT) {
            if hidden.is_empty() || hidden.contains('/') {
                return Err(Error::Invalid(format!("bad whiteout {}", rel.display())));
            }
            let target = inside(dst, parent_rel)?.join(hidden);
            remove_any(&target)?;
            sys::mknod(&target, libc::S_IFCHR, 0, 0)?;
            continue;
        }
        let kind = entry.header().entry_type();
        let special = match kind {
            EntryType::Char => Some(libc::S_IFCHR),
            EntryType::Block => Some(libc::S_IFBLK),
            EntryType::Fifo => Some(libc::S_IFIFO),
            _ => None,
        };
        if let Some(fmt) = special {
            let h = entry.header();
            let target = inside(dst, parent_rel)?.join(&name);
            remove_any(&target)?;
            let mode = h.mode()? & 0o7777;
            let major = h.device_major()?.unwrap_or(0);
            let minor = h.device_minor()?.unwrap_or(0);
            sys::mknod(&target, fmt | mode, major, minor)?;
            sys::lchown(&target, h.uid()? as u32, h.gid()? as u32)?;
            continue;
        }
        entry.unpack_in(dst)?;
    }
    Ok(())
}

/// A layer path with `./` and leading `/` removed. `..` is refused.
fn clean(p: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(Error::Invalid(format!(
                    "layer entry {} leaves the layer",
                    p.display()
                )))
            }
        }
    }
    Ok(out)
}

/// The directory `dst/rel`, created if missing. Each component must be a real directory, never a symlink, so a
/// symlink in the layer cannot place a whiteout or device node outside it.
fn inside(dst: &Path, rel: &Path) -> Result<PathBuf> {
    let mut p = dst.to_path_buf();
    for c in rel.components() {
        p.push(c);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::Invalid(format!(
                    "layer path {} passes through something that is not a directory",
                    rel.display()
                )))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&p)?;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(p)
}

fn remove_any(p: &Path) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_opaque_marker_follows_the_mode() {
        assert_eq!(opaque_attribute(&Access::Root), "trusted.overlay.opaque");
        let map = crate::rootless::IdMap {
            host_uid: 1,
            host_gid: 1,
            sub_uid: 2,
            sub_gid: 2,
        };
        assert_eq!(
            opaque_attribute(&Access::Rootless(map)),
            "user.overlay.opaque"
        );
    }

    #[test]
    fn a_pax_path_record_unpacks_to_the_full_path() {
        // 300 bytes, too long for a ustar header: the full path lives only in the PAX record, the header holds
        // a placeholder, as `melt image build` writes it.
        let mut long = String::from("app/web/docs");
        while long.len() < 280 {
            long.push_str("/Parceria");
        }
        let long = format!("{long}/{}", "z".repeat(299 - long.len()));
        assert_eq!(long.len(), 300);
        let mut b = tar::Builder::new(Vec::new());
        b.append_pax_extensions([("path", long.as_bytes())])
            .unwrap();
        let mut h = tar::Header::new_ustar();
        h.set_path("placeholder").unwrap();
        h.set_mode(0o644);
        h.set_size(7);
        h.set_entry_type(EntryType::Regular);
        h.set_cksum();
        b.append(&h, &b"payload"[..]).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        io::Write::write_all(&mut gz, &b.into_inner().unwrap()).unwrap();
        let gz = gz.finish().unwrap();

        let dst = std::env::temp_dir().join(format!("melt-unpack-pax-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dst);
        fs::create_dir_all(&dst).unwrap();
        extract_plain(flate2::read::GzDecoder::new(&gz[..]), &dst, false).unwrap();
        assert_eq!(fs::read(dst.join(&long)).unwrap(), b"payload");
        assert!(!dst.join("placeholder").exists());
        fs::remove_dir_all(&dst).unwrap();
    }

    #[test]
    fn parent_components_are_refused() {
        assert!(clean(Path::new("a/../../etc/passwd")).is_err());
        assert_eq!(
            clean(Path::new("./usr/bin/x")).unwrap(),
            PathBuf::from("usr/bin/x")
        );
        assert_eq!(clean(Path::new("/etc")).unwrap(), PathBuf::from("etc"));
    }
}
