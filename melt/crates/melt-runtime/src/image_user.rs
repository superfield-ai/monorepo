//! Who an image's `user` name or number is, for a native workload (`docs/design/deploy.md`, "Native
//! replacements", "The image user").
//!
//! The native provider unpacks images itself, so melt has only the image's blobs. This reads the image's
//! `/etc/passwd` straight out of its layers, top layer first, as the merged image would show it, and writes
//! no file. Every blob is checked against its digest before anything it says is believed. The image is
//! untrusted data: at most 1 MiB of its passwd file is kept, a link is never followed, and an entry whose path
//! climbs or is not UTF-8 is no entry. The tar reader's own headers are not bounded here, as in the import.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};

use sha2::{Digest as _, Sha256};
use tar::EntryType;

use crate::error::{Error, Result};
use crate::reference::Digest;
use crate::registry::{Registry, RegistrySource};
use crate::store::{
    descriptor_digest, layers_of, parse_top, select_platform, BlobSource, Compression, Layer,
    LayoutSource, Top, MANIFEST_LIMIT,
};
use crate::unpack::{OPAQUE, WHITEOUT};
use crate::users::parse_passwd;

const PASSWD_LIMIT: u64 = 1 << 20;

/// Where an image's blobs are read from.
pub enum ImageSource<'a> {
    /// An OCI image layout directory, or an image store, which is one.
    Layout(&'a Path),
    /// A repository of a registry, read by digest.
    Registry(&'a Registry, &'a str),
}

/// The passwd file of an image, by image digest. A digest names one content, so an answer never goes stale.
static SEEN: Mutex<BTreeMap<String, Option<Arc<Vec<u8>>>>> = Mutex::new(BTreeMap::new());

/// The bytes of `/etc/passwd` as the image `digest` shows it for this host's platform, or `None` when it has
/// no such file.
pub fn image_passwd(from: ImageSource<'_>, digest: &Digest) -> Result<Option<Arc<Vec<u8>>>> {
    let key = digest.to_string();
    if let Some(seen) = SEEN.lock().unwrap().get(&key) {
        return Ok(seen.clone());
    }
    let found = match from {
        ImageSource::Layout(dir) => read(&LayoutSource::new(dir), digest),
        ImageSource::Registry(registry, repository) => {
            read(&RegistrySource::new(registry, repository), digest)
        }
    }?
    .map(Arc::new);
    SEEN.lock().unwrap().insert(key, found.clone());
    Ok(found)
}

/// The uid and primary gid of `user`, a name or a number, in an image's passwd file. A user the file does not
/// name is refused, a number too: a program that asks who it runs as would find nobody. Root is refused.
pub fn passwd_user(passwd: Option<&[u8]>, user: &str) -> std::result::Result<(u32, u32), String> {
    if user.is_empty() || user.contains(':') {
        return Err(format!(
            "user {user:?} is refused: name one user of the image, by name or by uid, without a group. The group is the user's own in the image's /etc/passwd"
        ));
    }
    let Some(passwd) = passwd else {
        return Err(format!(
            "unknown user {user:?}: the image has no /etc/passwd"
        ));
    };
    let entries = parse_passwd(passwd);
    let found = match user.parse::<u32>() {
        Ok(uid) => entries.iter().find(|e| e.uid == uid),
        Err(_) => entries.iter().find(|e| e.name == user),
    };
    let Some(e) = found else {
        return Err(format!(
            "unknown user {user:?}: the image's /etc/passwd does not name it"
        ));
    };
    if e.uid == 0 || e.gid == 0 {
        return Err(format!(
            "user {user:?} is refused: it is {}:{} in the image, and no native workload runs as root or in root's group",
            e.uid, e.gid
        ));
    }
    Ok((e.uid, e.gid))
}

/// A manifest or index, read whole and checked against its digest.
fn manifest_bytes(src: &dyn BlobSource, digest: &Digest) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    src.manifest(digest)?
        .take(MANIFEST_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MANIFEST_LIMIT {
        return Err(Error::Invalid(format!(
            "{digest} is larger than a manifest may be"
        )));
    }
    let actual = Digest::of(&bytes);
    if &actual != digest {
        return Err(Error::DigestMismatch {
            expected: digest.clone(),
            actual,
        });
    }
    Ok(bytes)
}

fn read(src: &dyn BlobSource, digest: &Digest) -> Result<Option<Vec<u8>>> {
    let mut at = digest.clone();
    for _ in 0..4 {
        match parse_top(&manifest_bytes(src, &at)?, &at)? {
            Top::Index(index) => at = descriptor_digest(&select_platform(&index, &at)?)?,
            Top::Manifest(manifest) => {
                for layer in layers_of(&manifest)?.iter().rev() {
                    match look(src, layer)? {
                        Seen::File(bytes) => return Ok(Some(bytes)),
                        Seen::Hidden => return Ok(None),
                        Seen::Absent => {}
                    }
                }
                return Ok(None);
            }
        }
    }
    Err(Error::Invalid(format!(
        "image {digest} nests indexes too deeply"
    )))
}

/// What one layer says about `/etc/passwd`.
enum Seen {
    File(Vec<u8>),
    /// It removes or covers the file of every layer below it.
    Hidden,
    Absent,
}

struct Hashing<R> {
    inner: R,
    hash: Sha256,
    read: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        self.read += n as u64;
        Ok(n)
    }
}

fn look(src: &dyn BlobSource, layer: &Layer) -> Result<Seen> {
    let mut raw = Hashing {
        inner: src.blob(&layer.digest)?.take(layer.size.saturating_add(1)),
        hash: Sha256::new(),
        read: 0,
    };
    let seen = match layer.compression {
        Compression::None => scan(&mut raw),
        Compression::Gzip => scan(flate2::read::GzDecoder::new(&mut raw)),
    };
    // The whole blob is hashed before what the scan found, or refused, is believed.
    io::copy(&mut raw, &mut io::sink())?;
    if raw.read != layer.size {
        return Err(Error::SizeMismatch {
            digest: layer.digest.clone(),
            expected: layer.size,
            actual: raw.read,
        });
    }
    let actual = Digest::from_hasher(raw.hash);
    if actual != layer.digest {
        return Err(Error::DigestMismatch {
            expected: layer.digest.clone(),
            actual,
        });
    }
    seen
}

fn scan(layer: impl Read) -> Result<Seen> {
    let gone_passwd = format!("{WHITEOUT}passwd");
    let gone_etc = format!("{WHITEOUT}etc");
    let linked = |what: &str| {
        Error::Invalid(format!(
            "{what} is a link in the image, which the user lookup does not follow"
        ))
    };
    let mut file = None;
    let mut hidden = false;
    let mut archive = tar::Archive::new(layer);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        // A part that climbs or is not UTF-8 is never dropped to make another path: the entry names neither
        // `etc` nor `etc/passwd`.
        let parts: Option<Vec<&str>> = path
            .components()
            .filter(|c| !matches!(c, Component::CurDir | Component::RootDir))
            .map(|c| match c {
                Component::Normal(n) => n.to_str(),
                _ => None,
            })
            .collect();
        let Some(parts) = parts else {
            continue;
        };
        let kind = entry.header().entry_type();
        match parts[..] {
            ["etc", "passwd"] => match kind {
                EntryType::Regular | EntryType::Continuous => {
                    let mut bytes = Vec::new();
                    (&mut entry)
                        .take(PASSWD_LIMIT + 1)
                        .read_to_end(&mut bytes)?;
                    if bytes.len() as u64 > PASSWD_LIMIT {
                        return Err(Error::Invalid(
                            "/etc/passwd in the image is larger than 1 MiB".into(),
                        ));
                    }
                    file = Some(bytes);
                }
                EntryType::Symlink | EntryType::Link => return Err(linked("/etc/passwd")),
                _ => hidden = true,
            },
            ["etc"] => match kind {
                EntryType::Directory => {}
                EntryType::Symlink | EntryType::Link => return Err(linked("/etc")),
                _ => hidden = true,
            },
            ["etc", name] if name == gone_passwd || name == OPAQUE => hidden = true,
            [name] if name == gone_etc || name == OPAQUE => hidden = true,
            _ => {}
        }
    }
    Ok(match file {
        // A layer's own file survives its own whiteout and opaque markers.
        Some(bytes) => Seen::File(bytes),
        None if hidden => Seen::Hidden,
        None => Seen::Absent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\npostgres:x:999:998::/var/lib/postgresql:/bin/bash\nops:x:5:0::/:/bin/sh\n";

    fn tar(entries: &[(&str, EntryType, &str)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, kind, body) in entries {
            let mut h = tar::Header::new_ustar();
            h.set_entry_type(*kind);
            h.set_mode(0o644);
            if *kind == EntryType::Symlink {
                h.set_size(0);
                b.append_link(&mut h, path, body).unwrap();
            } else {
                h.set_size(body.len() as u64);
                b.append_data(&mut h, path, body.as_bytes()).unwrap();
            }
        }
        b.into_inner().unwrap()
    }

    #[test]
    fn a_user_is_a_name_or_a_uid_of_the_images_passwd_and_never_root_or_unknown() {
        let p = Some(PASSWD.as_bytes());
        assert_eq!(passwd_user(p, "postgres").unwrap(), (999, 998));
        assert_eq!(passwd_user(p, "999").unwrap(), (999, 998));
        for (user, why) in [
            ("nobody", "unknown user \"nobody\""),
            ("4242", "unknown user \"4242\""),
            ("root", "root"),
            ("0", "root"),
            ("ops", "root's group"),
            ("999:998", "without a group"),
            ("", "without a group"),
        ] {
            let e = passwd_user(p, user).unwrap_err();
            assert!(e.contains(why), "{user}: {e}");
        }
        assert!(passwd_user(None, "postgres")
            .unwrap_err()
            .contains("no /etc/passwd"));
    }

    #[test]
    fn a_layer_shows_covers_or_ignores_the_passwd_file_and_a_link_is_refused() {
        use EntryType::{Directory, Regular, Symlink};
        let seen = |e: &[(&str, EntryType, &str)]| scan(&tar(e)[..]);
        assert!(matches!(
            seen(&[("etc", Directory, ""), ("etc/passwd", Regular, PASSWD)]),
            Ok(Seen::File(b)) if b == PASSWD.as_bytes()
        ));
        // A layer's own file survives its own opaque marker.
        assert!(matches!(
            seen(&[
                ("etc/passwd", Regular, "a"),
                ("etc/.wh..wh..opq", Regular, "")
            ]),
            Ok(Seen::File(_))
        ));
        for hides in ["etc/.wh.passwd", ".wh.etc", "etc/.wh..wh..opq"] {
            assert!(
                matches!(seen(&[(hides, Regular, "")]), Ok(Seen::Hidden)),
                "{hides}"
            );
        }
        assert!(matches!(
            seen(&[("usr/etc/passwd", Regular, "a")]),
            Ok(Seen::Absent)
        ));
        for link in ["etc/passwd", "etc"] {
            assert!(seen(&[(link, Symlink, "elsewhere")]).is_err(), "{link}");
        }
    }
}
