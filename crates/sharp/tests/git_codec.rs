//! Git codec tests: Sharp reads real Git object stores through the bought
//! gitoxide codec, and writes objects Git accepts.
//!
//! Each test builds its own repository in a temporary directory with the
//! `git` binary. None of them runs git against the Sharp checkout. A missing
//! `git` binary fails the tests. It never skips them.
//!
//! - `ofs_delta_pack_every_object_round_trips`: `git gc --aggressive` packs
//!   the history with `OFS_DELTA` entries. Sharp reads every object. Each one
//!   matches `git cat-file` byte for byte. Sharp writes them all back as loose
//!   objects, and `git fsck --strict` accepts the result.
//! - `ref_delta_pack_every_object_round_trips`: the same with `REF_DELTA`.
//! - `index_with_64_bit_offsets_is_read`: the pack is re-indexed so most
//!   offsets sit in the 64-bit offset table. Sharp still reads every object.
//! - `version_1_index_is_read`: the pack is re-indexed in index format 1.
//!   Sharp still reads every object.
//! - `loose_and_packed_copies_are_read_once`: an object held both loose and
//!   packed is yielded once. Loose objects added after the pack are read.
//! - `codec_round_trips_every_commit_tree_and_tag`: every tree, commit, and
//!   tag decodes into Sharp's types and encodes back to the same bytes. The
//!   set includes a multi-line `gpgsig` header, an `encoding` header, and a
//!   signed tag.
//!
//! Canonical doc: `crates/sharp/docs/git-interop.md`, section "The Git codec".

use sharp::git_canonical::{self, HashAlgo, ObjectKind};
use sharp::git_interop::{write_loose_object, GitObjectStore};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type ObjectMap = BTreeMap<String, (ObjectKind, Vec<u8>)>;

/// Run git in `dir` with a clean configuration. Panics on failure.
fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    git_with_input(dir, args, None)
}

fn git_with_input(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Vec<u8> {
    use std::io::Write as _;
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir))
        .env("GIT_AUTHOR_NAME", "Test Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "Test Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env("GIT_AUTHOR_DATE", "1735689600 -0500")
        .env("GIT_COMMITTER_DATE", "1735689600 +0130")
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(["-c", "gc.auto=0", "-c", "init.defaultBranch=main"])
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .expect("the git binary is required for these tests");
    if let Some(input) = input {
        child.stdin.take().unwrap().write_all(input).unwrap();
    }
    let out = child.wait_with_output().expect("git did not finish");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn git_str(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args))
        .unwrap()
        .trim()
        .to_string()
}

/// Build a repository whose history packs into many deltas.
///
/// It has 40 commits that grow one file, a subdirectory, an executable, a
/// symlink, a merge commit, an annotated tag, a commit with an `encoding`
/// header, and hand-built commit and tag objects that carry signatures.
fn build_history(root: &Path) -> PathBuf {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src/nested")).unwrap();
    git(&work, &["init", "-q"]);
    let mut body = String::new();
    for i in 0..40 {
        for j in 0..20 {
            body.push_str(&format!("fn f_{i}_{j}() -> u32 {{ {i} * {j} }}\n"));
        }
        std::fs::write(work.join("src/lib.rs"), &body).unwrap();
        std::fs::write(work.join("src/nested/notes.txt"), format!("rev {i}\n")).unwrap();
        git(&work, &["add", "-A"]);
        git(
            &work,
            &["commit", "-q", "-m", &format!("commit {i}\n\nbody {i}")],
        );
    }
    let script = work.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
    git(&work, &["add", "run.sh"]);
    git(&work, &["update-index", "--chmod=+x", "run.sh"]);
    std::os::unix::fs::symlink("src/lib.rs", work.join("link")).unwrap();
    git(&work, &["add", "link"]);
    git(&work, &["commit", "-q", "-m", "exec and link"]);

    git(&work, &["checkout", "-q", "-b", "side"]);
    std::fs::write(work.join("side.txt"), "side\n").unwrap();
    git(&work, &["add", "side.txt"]);
    git(&work, &["commit", "-q", "-m", "side"]);
    git(&work, &["checkout", "-q", "main"]);
    git(
        &work,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    git(&work, &["tag", "-a", "v1.0", "-m", "release one"]);

    std::fs::write(work.join("latin.txt"), "latin\n").unwrap();
    git(&work, &["add", "latin.txt"]);
    git(
        &work,
        &[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "-q",
            "-m",
            "encoded",
        ],
    );

    // A commit with a multi-line gpgsig header, and a tag whose message ends
    // in a signature block. git does not check the signatures here.
    let head = git_str(&work, &["rev-parse", "HEAD"]);
    let tree = git_str(&work, &["rev-parse", "HEAD^{tree}"]);
    let signed_commit = format!(
        "tree {tree}\nparent {head}\nauthor A U Thor <a@example.com> 1735689600 +0000\n\
         committer C O Mitter <c@example.com> 1735689601 -0700\n\
         gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n =abcd\n \
         -----END PGP SIGNATURE-----\n\nsigned commit\n"
    );
    let signed = git_str_with_input(
        &work,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        signed_commit.as_bytes(),
    );
    let signed_tag = format!(
        "object {signed}\ntype commit\ntag v1.1-signed\n\
         tagger T Agger <t@example.com> 1735689602 +0000\n\nsigned tag\n\
         -----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAd\n=efgh\n-----END PGP SIGNATURE-----\n"
    );
    let tag = git_str_with_input(
        &work,
        &["hash-object", "-t", "tag", "-w", "--stdin"],
        signed_tag.as_bytes(),
    );
    git(&work, &["update-ref", "refs/heads/signed", &signed]);
    git(&work, &["update-ref", "refs/tags/v1.1-signed", &tag]);
    work
}

fn git_str_with_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
    String::from_utf8(git_with_input(dir, args, Some(input)))
        .unwrap()
        .trim()
        .to_string()
}

/// Every object in a repository, as git reports it.
fn git_objects(git_dir: &Path) -> ObjectMap {
    let out = git(
        git_dir,
        &["cat-file", "--batch-all-objects", "--batch", "--unordered"],
    );
    let mut map = ObjectMap::new();
    let mut rest = out.as_slice();
    while !rest.is_empty() {
        let nl = rest.iter().position(|&b| b == b'\n').unwrap();
        let header = std::str::from_utf8(&rest[..nl]).unwrap().to_string();
        let mut parts = header.split(' ');
        let id = parts.next().unwrap().to_string();
        let kind = ObjectKind::from_str(parts.next().unwrap()).unwrap();
        let size: usize = parts.next().unwrap().parse().unwrap();
        let data = rest[nl + 1..nl + 1 + size].to_vec();
        rest = &rest[nl + 1 + size + 1..];
        map.insert(id, (kind, data));
    }
    map
}

/// Every object in a repository, as Sharp reads it.
fn sharp_objects(git_dir: &Path) -> ObjectMap {
    let store = GitObjectStore::open(git_dir).expect("open object store");
    let mut map = ObjectMap::new();
    for object in store.objects() {
        let object = object.expect("every object reads and verifies");
        let previous = map.insert(object.id.clone(), (object.kind, object.data));
        assert!(previous.is_none(), "object {} yielded twice", object.id);
    }
    map
}

/// Compare two object sets. A failure names the missing and extra ids, not
/// the whole payload dump.
fn assert_same_objects(actual: &ObjectMap, expected: &ObjectMap) {
    let missing: Vec<&String> = expected
        .keys()
        .filter(|k| !actual.contains_key(*k))
        .collect();
    let extra: Vec<&String> = actual
        .keys()
        .filter(|k| !expected.contains_key(*k))
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "Sharp read {} objects, git has {}. Missing {}: {:?}. Extra {}: {:?}",
        actual.len(),
        expected.len(),
        missing.len(),
        missing.iter().take(5).collect::<Vec<_>>(),
        extra.len(),
        extra.iter().take(5).collect::<Vec<_>>(),
    );
    for (id, (kind, data)) in expected {
        let (got_kind, got_data) = &actual[id];
        assert_eq!(got_kind, kind, "kind differs for {id}");
        assert!(got_data == data, "payload differs for {id}");
    }
}

fn pack_dir(work: &Path) -> PathBuf {
    work.join(".git/objects/pack")
}

fn single_pack(work: &Path) -> PathBuf {
    let packs: Vec<PathBuf> = std::fs::read_dir(pack_dir(work))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("pack"))
        .collect();
    assert_eq!(packs.len(), 1, "expected one pack, found {packs:?}");
    packs.into_iter().next().unwrap()
}

/// Count `(ofs_delta, ref_delta)` entries in a pack, read with gix-pack.
fn delta_counts(pack: &Path) -> (usize, usize) {
    let bundle = gix_pack::Bundle::at(pack, gix_hash::Kind::Sha1).unwrap();
    let mut ofs = 0;
    let mut refs = 0;
    for entry in bundle.index.iter() {
        match bundle.pack.entry(entry.pack_offset).unwrap().header {
            gix_pack::data::entry::Header::OfsDelta { .. } => ofs += 1,
            gix_pack::data::entry::Header::RefDelta { .. } => refs += 1,
            _ => {}
        }
    }
    (ofs, refs)
}

fn loose_count(work: &Path) -> usize {
    let out = git_str(work, &["count-objects", "-v"]);
    out.lines()
        .find_map(|l| l.strip_prefix("count: "))
        .unwrap()
        .parse()
        .unwrap()
}

/// Write every object Sharp read into a fresh bare repository, then check it
/// with `git fsck --strict` and compare the object set.
fn assert_writes_back(root: &Path, expected: &ObjectMap) {
    let out = root.join("written.git");
    std::fs::create_dir_all(&out).unwrap();
    git(&out, &["init", "-q", "--bare"]);
    for (id, (kind, data)) in expected {
        let written = write_loose_object(&out, *kind, data).expect("write loose object");
        assert_eq!(&written, id, "written id differs");
    }
    git(&out, &["fsck", "--full", "--strict", "--no-dangling"]);
    assert_same_objects(&git_objects(&out), expected);
}

#[test]
fn ofs_delta_pack_every_object_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let work = build_history(tmp.path());
    git(&work, &["gc", "-q", "--aggressive", "--prune=now"]);
    assert_eq!(loose_count(&work), 0, "gc must leave every object packed");
    let (ofs, refs) = delta_counts(&single_pack(&work));
    assert!(ofs >= 20, "expected many OFS_DELTA entries, got {ofs}");
    assert_eq!(refs, 0);

    let git_dir = work.join(".git");
    let expected = git_objects(&git_dir);
    assert!(
        expected.len() > 150,
        "history too small: {}",
        expected.len()
    );
    assert_same_objects(&sharp_objects(&git_dir), &expected);
    assert_writes_back(tmp.path(), &expected);
}

#[test]
fn ref_delta_pack_every_object_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let work = build_history(tmp.path());
    git(
        &work,
        &[
            "-c",
            "repack.useDeltaBaseOffset=false",
            "gc",
            "-q",
            "--aggressive",
            "--prune=now",
        ],
    );
    assert_eq!(loose_count(&work), 0, "gc must leave every object packed");
    let (ofs, refs) = delta_counts(&single_pack(&work));
    assert!(refs >= 20, "expected many REF_DELTA entries, got {refs}");
    assert_eq!(ofs, 0);

    let git_dir = work.join(".git");
    let expected = git_objects(&git_dir);
    assert_same_objects(&sharp_objects(&git_dir), &expected);
    assert_writes_back(tmp.path(), &expected);
}

#[test]
fn index_with_64_bit_offsets_is_read() {
    let tmp = tempfile::tempdir().unwrap();
    let work = build_history(tmp.path());
    git(&work, &["gc", "-q", "--aggressive", "--prune=now"]);
    let pack = single_pack(&work);
    let idx = pack.with_extension("idx");

    // Every object past offset 12 goes into the 64-bit offset table. Only
    // the first object, at offset 12, keeps a 32-bit offset.
    let big = tmp.path().join("big.idx");
    git(
        &work,
        &[
            "index-pack",
            "--index-version=2,12",
            "-o",
            big.to_str().unwrap(),
            pack.to_str().unwrap(),
        ],
    );
    std::fs::remove_file(&idx).unwrap();
    std::fs::copy(&big, &idx).unwrap();

    // A v2 index is a header, a fan-out table, then per object an id, a CRC,
    // and a 32-bit offset, then 8 bytes per large offset, then two trailers.
    let objects = gix_pack::index::File::at(&idx, gix_hash::Kind::Sha1)
        .unwrap()
        .num_objects() as u64;
    let fixed = 8 + 256 * 4 + objects * (20 + 4 + 4) + 20 + 20;
    let large = (std::fs::metadata(&idx).unwrap().len() - fixed) / 8;
    assert_eq!(large, objects - 1, "most offsets must be 64-bit");

    git(&work, &["verify-pack", idx.to_str().unwrap()]);
    let git_dir = work.join(".git");
    assert_same_objects(&sharp_objects(&git_dir), &git_objects(&git_dir));
}

#[test]
fn version_1_index_is_read() {
    let tmp = tempfile::tempdir().unwrap();
    let work = build_history(tmp.path());
    git(&work, &["gc", "-q", "--aggressive", "--prune=now"]);
    let pack = single_pack(&work);
    let idx = pack.with_extension("idx");
    let v1 = tmp.path().join("v1.idx");
    git(
        &work,
        &[
            "index-pack",
            "--index-version=1",
            "-o",
            v1.to_str().unwrap(),
            pack.to_str().unwrap(),
        ],
    );
    std::fs::remove_file(&idx).unwrap();
    std::fs::copy(&v1, &idx).unwrap();
    let index = gix_pack::index::File::at(&idx, gix_hash::Kind::Sha1).unwrap();
    assert_eq!(index.version(), gix_pack::index::Version::V1);

    let git_dir = work.join(".git");
    assert_same_objects(&sharp_objects(&git_dir), &git_objects(&git_dir));
}

#[test]
fn loose_and_packed_copies_are_read_once() {
    let tmp = tempfile::tempdir().unwrap();
    let work = build_history(tmp.path());
    git(&work, &["gc", "-q", "--aggressive", "--prune=now"]);
    let git_dir = work.join(".git");

    // Copy a packed object out as a loose object, too.
    let tree = git_str(&work, &["rev-parse", "HEAD^{tree}"]);
    let data = git(&work, &["cat-file", "tree", &tree]);
    assert_eq!(
        write_loose_object(&git_dir, ObjectKind::Tree, &data).unwrap(),
        tree
    );
    // And add objects that exist only loose.
    std::fs::write(work.join("after.txt"), "after the pack\n").unwrap();
    git(&work, &["add", "after.txt"]);
    git(&work, &["commit", "-q", "-m", "after"]);
    assert!(loose_count(&work) >= 4);

    assert_same_objects(&sharp_objects(&git_dir), &git_objects(&git_dir));
}

#[test]
fn codec_round_trips_every_commit_tree_and_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let work = build_history(tmp.path());
    let objects = git_objects(&work.join(".git"));
    let algo = HashAlgo::Sha1;
    let mut seen = BTreeMap::<&str, usize>::new();
    for (id, (kind, data)) in &objects {
        let encoded = match kind {
            ObjectKind::Tree => {
                let entries = git_canonical::decode_tree(data, algo).unwrap();
                git_canonical::encode_tree(&entries, algo).unwrap()
            }
            ObjectKind::Commit => {
                let commit = git_canonical::decode_commit(data, algo).unwrap();
                git_canonical::encode_commit(&commit, algo).unwrap()
            }
            ObjectKind::Tag => {
                let tag = git_canonical::decode_tag(data, algo).unwrap();
                git_canonical::encode_tag(&tag, algo).unwrap()
            }
            ObjectKind::Blob => continue,
        };
        assert_eq!(
            &encoded,
            data,
            "{} {id} does not round-trip:\n{}",
            kind.as_str(),
            String::from_utf8_lossy(data)
        );
        let hashed = git_canonical::hash_object(*kind, &encoded, algo).unwrap();
        assert_eq!(&git_canonical::id_hex(&hashed), id);
        *seen.entry(kind.as_str()).or_default() += 1;
    }
    assert!(seen["commit"] >= 44, "commits: {seen:?}");
    assert!(seen["tag"] >= 2, "tags: {seen:?}");

    // The hand-built objects keep their headers through Sharp's types.
    let signed = git_str(&work, &["rev-parse", "refs/heads/signed"]);
    let commit = git_canonical::decode_commit(&objects[&signed].1, algo).unwrap();
    let gpgsig = commit
        .extra_headers
        .iter()
        .find(|h| h.name == "gpgsig")
        .expect("gpgsig header");
    assert!(gpgsig
        .value
        .starts_with("-----BEGIN PGP SIGNATURE-----\n\n"));
    assert!(gpgsig.value.ends_with("-----END PGP SIGNATURE-----"));
    assert_eq!(commit.committer.timezone, "-0700");
    let tag_id = git_str(&work, &["rev-parse", "refs/tags/v1.1-signed"]);
    let tag = git_canonical::decode_tag(&objects[&tag_id].1, algo).unwrap();
    assert!(tag
        .message
        .starts_with("signed tag\n-----BEGIN PGP SIGNATURE-----"));
    let encoded_head = git_str(&work, &["rev-parse", "main"]);
    let encoded = git_canonical::decode_commit(&objects[&encoded_head].1, algo).unwrap();
    assert_eq!(encoded.extra_headers[0].name, "encoding");
    assert_eq!(encoded.extra_headers[0].value, "ISO-8859-1");
}
