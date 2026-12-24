//! `read <ref> <path>` and `tree <ref> [<path>]`: serve a blob or a tree
//! listing by id, and record the read in the open task
//! (`docs/git-backed-design.md` §5, §9, §10).
//!
//! `<ref>` is any revision spec: a branch, a commit id, a tag, a tree id.

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, Repo};
use crate::task;

pub fn command() -> Command {
    Command::new("read")
        .about("Print a file's content at a revision as JSON, recording the read in the open task")
        .arg(
            Arg::new("ref")
                .required(true)
                .help("Revision: branch, commit, tag or tree id"),
        )
        .arg(Arg::new("path").required(true).help("Path inside the tree"))
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let rev = matches.get_one::<String>("ref").expect("required");
    let path = matches.get_one::<String>("path").expect("required");
    read(repo, rev, path)
}

/// The library entry behind `read`: one file at `rev`.
pub fn read(repo: &Repo, rev: &str, path: &str) -> Result<Value, SharpError> {
    let path = path.trim_matches('/');
    let tree = gitlib::resolve_tree(repo, rev)?;
    let entry = gitlib::tree_lookup(repo, tree, path)?
        .ok_or_else(|| SharpError::ObjectNotFound(format!("{rev}:{path}")))?;
    if entry.mode == "040000" {
        return Err(SharpError::Usage(format!(
            "{path} is a directory; use `sharp tree`"
        )));
    }
    if entry.mode == "160000" {
        return Err(SharpError::Refused(format!(
            "{path} is a submodule pointer; Sharp has no submodules"
        )));
    }
    let bytes = gitlib::read_blob(repo, entry.id)?;
    let recorded = task::record_read(repo, path)?;
    let (encoding, content) = match std::str::from_utf8(&bytes) {
        Ok(s) => ("utf8", s.to_string()),
        Err(_) => ("base64", base64_encode(&bytes)),
    };
    Ok(json!({
        "ref": rev,
        "tree": tree,
        "path": path,
        "id": entry.id,
        "mode": entry.mode,
        "size": bytes.len(),
        "encoding": encoding,
        "content": content,
        "recorded": recorded,
    }))
}

pub fn tree_command() -> Command {
    Command::new("tree")
        .about("List a tree at a revision as JSON, recording the read in the open task")
        .arg(
            Arg::new("ref")
                .required(true)
                .help("Revision: branch, commit, tag or tree id"),
        )
        .arg(Arg::new("path").help("Subdirectory to list; default is the root"))
        .arg(
            Arg::new("recursive")
                .long("recursive")
                .short('r')
                .action(ArgAction::SetTrue)
                .help("List every file under the path"),
        )
}

pub fn tree_run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let rev = matches.get_one::<String>("ref").expect("required");
    let path = matches
        .get_one::<String>("path")
        .map(String::as_str)
        .unwrap_or("");
    tree(repo, rev, path, matches.get_flag("recursive"))
}

/// The library entry behind `tree`: the listing of `path` (empty for the root) at `rev`.
pub fn tree(repo: &Repo, rev: &str, path: &str, recursive: bool) -> Result<Value, SharpError> {
    let path = path.trim_matches('/');
    let root = gitlib::resolve_tree(repo, rev)?;
    let entry = gitlib::tree_lookup(repo, root, path)?
        .ok_or_else(|| SharpError::ObjectNotFound(format!("{rev}:{path}")))?;
    if entry.mode != "040000" {
        return Err(SharpError::Usage(format!(
            "{path} is not a directory; use `sharp read`"
        )));
    }
    let entries = if recursive {
        gitlib::read_tree(repo, entry.id)?
    } else {
        gitlib::read_tree_shallow(repo, entry.id)?
    };
    let read_key = if path.is_empty() {
        "/".to_string()
    } else {
        format!("{path}/")
    };
    let recorded = task::record_read(repo, &read_key)?;
    Ok(json!({
        "ref": rev,
        "root": root,
        "path": path,
        "tree": entry.id,
        "recursive": recursive,
        "entries": entries,
        "recorded": recorded,
    }))
}

/// Standard base64 without padding tricks, hand-written to avoid a dependency.
pub fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Inverse of [`base64_encode`]. Whitespace is ignored.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, SharpError> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return Err(SharpError::Usage(format!("bad base64 byte {c:#x}"))),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for s in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            &[0u8, 255, 7, 128],
        ] {
            assert_eq!(base64_decode(&base64_encode(s)).unwrap(), s);
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
    }
}
