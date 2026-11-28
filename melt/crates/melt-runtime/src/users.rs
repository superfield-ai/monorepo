//! The image `User` field, resolved against the image's own `/etc/passwd` and `/etc/group`, never the host's.
//!
//! The files are read from the unpacked layers, top layer first, the way the overlay would show them: the first
//! layer that has the file wins, and a whiteout of the file, or of `etc`, or an opaque `etc`, hides every layer
//! below it. The rules follow runc's `GetExecUser`, so an image runs as it does under Docker:
//!
//! - empty: uid 0, gid 0;
//! - `name` or `uid`, then optionally `:group` or `:gid`;
//! - a name must be in the file, or the launch is refused, naming the step;
//! - a numeric uid need not be in the file; its gid is the entry's gid when it is, and 0 when it is not;
//! - supplementary groups are every group in `/etc/group` that lists the user's name;
//! - `HOME` comes from the passwd entry, or `/` when there is none.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

const STEP: &str = "resolve the image user";
const FILE_LIMIT: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExecUser {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
}

pub(crate) struct PasswdEntry {
    pub(crate) name: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    home: String,
}

struct GroupEntry {
    name: String,
    gid: u32,
    members: Vec<String>,
}

fn refused(reason: String) -> Error {
    Error::Refused { step: STEP, reason }
}

/// Resolve `user` against the layers, given top layer first.
pub(crate) fn resolve(user: &str, layers_top_first: &[PathBuf]) -> Result<ExecUser> {
    let passwd = image_file(layers_top_first, "etc/passwd")?
        .map(|b| parse_passwd(&b))
        .unwrap_or_default();
    let groups = image_file(layers_top_first, "etc/group")?
        .map(|b| parse_group(&b))
        .unwrap_or_default();
    let (u, g) = match user.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (user, None),
    };
    let entry = if u.is_empty() {
        passwd.iter().find(|e| e.uid == 0)
    } else if let Ok(uid) = u.parse::<u32>() {
        passwd.iter().find(|e| e.uid == uid)
    } else {
        Some(
            passwd
                .iter()
                .find(|e| e.name == u)
                .ok_or_else(|| refused(format!("user {u:?} is not in the image's /etc/passwd")))?,
        )
    };
    let uid = match (u.parse::<u32>(), entry) {
        (Ok(uid), _) => uid,
        (Err(_), Some(e)) => e.uid,
        (Err(_), None) => 0, // empty user field
    };
    let gid = match g {
        None | Some("") => entry.map_or(0, |e| e.gid),
        Some(g) => match g.parse::<u32>() {
            Ok(gid) => gid,
            Err(_) => {
                groups
                    .iter()
                    .find(|e| e.name == g)
                    .ok_or_else(|| {
                        refused(format!("group {g:?} is not in the image's /etc/group"))
                    })?
                    .gid
            }
        },
    };
    let mut supplementary: Vec<u32> = match entry {
        Some(e) => groups
            .iter()
            .filter(|gr| gr.members.iter().any(|m| m == &e.name))
            .map(|gr| gr.gid)
            .collect(),
        None => Vec::new(),
    };
    supplementary.sort_unstable();
    supplementary.dedup();
    Ok(ExecUser {
        uid,
        gid,
        groups: supplementary,
        home: entry
            .map(|e| e.home.clone())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "/".into()),
    })
}

pub(crate) fn parse_passwd(bytes: &[u8]) -> Vec<PasswdEntry> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            if f.len() < 7 {
                return None;
            }
            Some(PasswdEntry {
                name: f[0].to_string(),
                uid: f[2].parse().ok()?,
                gid: f[3].parse().ok()?,
                home: f[5].to_string(),
            })
        })
        .collect()
}

fn parse_group(bytes: &[u8]) -> Vec<GroupEntry> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            if f.len() < 4 {
                return None;
            }
            Some(GroupEntry {
                name: f[0].to_string(),
                gid: f[2].parse().ok()?,
                members: f[3]
                    .split(',')
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect()
}

/// What one layer says about a path.
enum Seen {
    File(PathBuf),
    Hidden,
    Absent,
}

fn is_whiteout(m: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.file_type().is_char_device() && m.rdev() == 0
}

fn is_opaque(dir: &Path) -> bool {
    let Ok(c) = crate::sys::cstr(dir) else {
        return false;
    };
    let mut v = [0u8; 2];
    // SAFETY: valid C strings and a buffer of the given length.
    let n = unsafe {
        libc::lgetxattr(
            c.as_ptr(),
            c"trusted.overlay.opaque".as_ptr(),
            v.as_mut_ptr().cast(),
            v.len(),
        )
    };
    n == 1 && v[0] == b'y'
}

fn look(layer: &Path, rel: &str) -> io::Result<Seen> {
    let mut p = layer.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        p.push(part);
        let m = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // An opaque parent hides the same path in lower layers.
                let parent = p.parent().unwrap_or(layer);
                return Ok(if i > 0 && is_opaque(parent) {
                    Seen::Hidden
                } else {
                    Seen::Absent
                });
            }
            Err(e) => return Err(e),
        };
        if is_whiteout(&m) {
            return Ok(Seen::Hidden);
        }
        let last = i + 1 == parts.len();
        if last {
            if m.file_type().is_file() {
                return Ok(Seen::File(p));
            }
            if m.file_type().is_symlink() {
                return Err(io::Error::other(format!(
                    "/{rel} is a symlink in the image, which the user lookup does not follow"
                )));
            }
            return Ok(Seen::Hidden);
        }
        if !m.file_type().is_dir() {
            return Ok(Seen::Hidden);
        }
    }
    Ok(Seen::Absent)
}

/// The bytes of `rel` (`etc/passwd`) as the merged image shows it, or `None` when the image has no such file.
fn image_file(layers_top_first: &[PathBuf], rel: &str) -> Result<Option<Vec<u8>>> {
    for layer in layers_top_first {
        match look(layer, rel).map_err(|e| refused(e.to_string()))? {
            Seen::File(p) => {
                let mut bytes = Vec::new();
                fs::File::open(&p)?
                    .take(FILE_LIMIT + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 > FILE_LIMIT {
                    return Err(refused(format!("/{rel} in the image is larger than 1 MiB")));
                }
                return Ok(Some(bytes));
            }
            Seen::Hidden => return Ok(None),
            Seen::Absent => {}
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let p = std::env::temp_dir().join(format!("melt-users-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        for (rel, body) in files {
            let f = p.join(rel);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
        fs::create_dir_all(&p).unwrap();
        p
    }

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1001:App:/home/app:/bin/sh\n";
    const GROUP: &str = "root:x:0:\nappgrp:x:1001:\nstaff:x:50:app,other\nwheel:x:10:root\n";

    #[test]
    fn names_resolve_from_the_image_files() {
        let l = layer("names", &[("etc/passwd", PASSWD), ("etc/group", GROUP)]);
        let ls = [l.clone()];
        assert_eq!(
            resolve("app", &ls).unwrap(),
            ExecUser {
                uid: 1000,
                gid: 1001,
                groups: vec![50],
                home: "/home/app".into()
            }
        );
        assert_eq!(resolve("app:staff", &ls).unwrap().gid, 50);
        assert_eq!(resolve("app:7", &ls).unwrap().gid, 7);
        assert_eq!(
            resolve("1000", &ls).unwrap().gid,
            1001,
            "a known uid takes its entry's gid"
        );
        assert_eq!(
            resolve("4242", &ls).unwrap().gid,
            0,
            "an unknown uid gets gid 0"
        );
        assert_eq!(resolve("", &ls).unwrap().groups, vec![10]);
        assert_eq!(resolve("", &ls).unwrap().home, "/root");
        for bad in ["nobody", "app:nogroup"] {
            match resolve(bad, &ls) {
                Err(Error::Refused { step, .. }) => assert_eq!(step, STEP),
                other => panic!("{bad}: expected a refusal, got {other:?}"),
            }
        }
        fs::remove_dir_all(l).unwrap();
    }

    #[test]
    fn the_top_layer_wins_and_no_file_means_numeric_only() {
        let top = layer("top", &[("etc/passwd", "app:x:2000:2000::/srv:/bin/sh\n")]);
        let bottom = layer("bottom", &[("etc/passwd", PASSWD)]);
        assert_eq!(
            resolve("app", &[top.clone(), bottom.clone()]).unwrap().uid,
            2000
        );
        let empty = layer("empty", &[]);
        assert!(resolve("app", std::slice::from_ref(&empty)).is_err());
        assert_eq!(
            resolve("1000:1000", std::slice::from_ref(&empty))
                .unwrap()
                .uid,
            1000
        );
        for d in [top, bottom, empty] {
            fs::remove_dir_all(d).unwrap();
        }
    }
}
