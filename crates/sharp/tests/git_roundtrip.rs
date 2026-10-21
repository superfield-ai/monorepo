//! Clone then push keeps every git object id (`docs/git-interop.md`).
//!
//! Each pinned fixture is built with the `git` binary under a fixed identity
//! and fixed dates, so its tip ids never change (the `tips` pins prove it).
//! The fixture is cloned with `gitlib::clone_bare`, every branch and tag of
//! the clone is pushed to a fresh bare repository with `gitlib::push`, and
//! `compare` checks that the objects reachable from the fixture's branches
//! and tags exist in the destination under the same id with the same bytes.
//! The `git` binary is the oracle only. Sharp's code never calls it.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use sharp::gitlib;

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    git_in(dir, args, None)
}

fn git_in(dir: &Path, args: &[&str], stdin: Option<&[u8]>) -> Vec<u8> {
    use std::io::Write;
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00+0000")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00+0000")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("the git binary must be on PATH");
    if let Some(bytes) = stdin {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args))
        .unwrap()
        .trim()
        .to_string()
}

fn init(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
}

fn write(dir: &Path, rel: &str, bytes: &[u8]) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

fn commit_all(dir: &Path, msg: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", msg]);
}

/// A body big enough to delta well: `n` lines, line `edit` changed.
fn body(n: usize, edit: usize) -> Vec<u8> {
    (0..n)
        .map(|i| {
            if i == edit {
                "edited\n".to_string()
            } else {
                format!("line {i} of the shared body\n")
            }
        })
        .collect::<String>()
        .into_bytes()
}

/// Modes, the tree-sort quirk (`a.b` beside the directory `a`), a symlink.
fn linear(dir: &Path) {
    init(dir);
    write(dir, "a.b", b"dot\n");
    write(dir, "a/x", b"x\n");
    write(dir, "run.sh", b"#!/bin/sh\n");
    std::fs::set_permissions(
        dir.join("run.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink("a/x", dir.join("link")).unwrap();
    write(dir, "empty", b"");
    commit_all(dir, "one");
    write(dir, "a/x", b"x2\n");
    commit_all(dir, "two");
    git(dir, &["rm", "-q", "empty"]);
    commit_all(dir, "three");
}

/// Merge commits with two and three parents, and an unmerged side branch.
fn merges(dir: &Path) {
    init(dir);
    write(dir, "f", b"base\n");
    commit_all(dir, "base");
    for b in ["left", "right", "third"] {
        git(dir, &["checkout", "-q", "-b", b, "main"]);
        write(dir, &format!("{b}.txt"), b.as_bytes());
        commit_all(dir, b);
    }
    git(dir, &["checkout", "-q", "main"]);
    git(
        dir,
        &["merge", "-q", "--no-ff", "-m", "merge two", "left", "right"],
    );
    git(
        dir,
        &["merge", "-q", "--no-ff", "-m", "merge three", "third"],
    );
    git(dir, &["checkout", "-q", "-b", "side", "main~1"]);
    write(dir, "side", b"s\n");
    commit_all(dir, "side");
    git(dir, &["checkout", "-q", "main"]);
}

/// Lightweight and annotated tags, a tag of a tag, and a commit with a
/// `gpgsig` header written by hand (git does not verify it on write).
fn tags_and_signature(dir: &Path) {
    init(dir);
    write(dir, "f", b"1\n");
    commit_all(dir, "one");
    git(dir, &["tag", "light"]);
    git(dir, &["tag", "-a", "-m", "annotated", "v1"]);
    git(dir, &["tag", "-a", "-m", "tag of tag", "v1-meta", "v1"]);
    let tree = text(dir, &["rev-parse", "HEAD^{tree}"]);
    let parent = text(dir, &["rev-parse", "HEAD"]);
    let raw = format!(
        "tree {tree}\nparent {parent}\nauthor Fixture <fixture@example.invalid> 1767225600 +0000\n\
         committer Fixture <fixture@example.invalid> 1767225600 +0000\n\
         gpgsig -----BEGIN PGP SIGNATURE-----\n \n abcdef\n -----END PGP SIGNATURE-----\n\nsigned\n"
    );
    let id = text_in(
        dir,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        raw.as_bytes(),
    );
    git(dir, &["update-ref", "refs/heads/main", &id]);
}

fn text_in(dir: &Path, args: &[&str], stdin: &[u8]) -> String {
    String::from_utf8(git_in(dir, args, Some(stdin)))
        .unwrap()
        .trim()
        .to_string()
}

/// A gitlink, an LFS pointer, and the ref namespaces import must skip.
fn foreign_refs(dir: &Path) {
    init(dir);
    write(
        dir,
        ".gitmodules",
        b"[submodule \"dep\"]\n\tpath = dep\n\turl = https://example.invalid/dep\n",
    );
    write(
        dir,
        "big.bin",
        b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n",
    );
    commit_all(dir, "pointer");
    let commit = text(dir, &["rev-parse", "HEAD"]);
    git(
        dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{commit},dep"),
        ],
    );
    git(dir, &["commit", "-q", "-m", "gitlink"]);
    git(dir, &["notes", "add", "-m", "a note", "HEAD"]);
    let old = text(dir, &["rev-parse", "HEAD~1"]);
    let new = text(dir, &["rev-parse", "HEAD"]);
    git(dir, &["update-ref", &format!("refs/replace/{old}"), &new]);
    git(dir, &["update-ref", "refs/pull/7/head", "HEAD"]);
    git(dir, &["update-ref", "refs/pull/7/merge", "HEAD~1"]);
}

/// Long delta chains, repacked into OFS and REF deltas.
fn delta_packed(dir: &Path) {
    init(dir);
    for i in 0..30 {
        write(dir, "big.txt", &body(400, i));
        write(dir, &format!("copy{}.txt", i % 3), &body(400, i + 1));
        commit_all(dir, &format!("rev {i}"));
    }
    git(dir, &["gc", "-q", "--aggressive", "--prune=now"]);
}

/// Everything reachable from branches and tags: id to (type, bytes).
fn reachable(dir: &Path) -> BTreeMap<String, (String, Vec<u8>)> {
    let tips = git(
        dir,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/heads",
            "refs/tags",
        ],
    );
    let ids = git_in(dir, &["rev-list", "--objects", "--stdin"], Some(&tips));
    let ids: Vec<u8> = String::from_utf8(ids)
        .unwrap()
        .lines()
        .map(|l| l.split(' ').next().unwrap().to_string() + "\n")
        .collect::<String>()
        .into_bytes();
    // Tag objects named by refs are not walked as commits by rev-list, so add the tips.
    let all = [tips, ids].concat();
    let mut out = BTreeMap::new();
    for id in String::from_utf8(all).unwrap().lines() {
        if id.is_empty() || out.contains_key(id) {
            continue;
        }
        let kind = text(dir, &["cat-file", "-t", id]);
        let bytes = git(dir, &["cat-file", kind.as_str(), id]);
        out.insert(id.to_string(), (kind, bytes));
    }
    out
}

/// Every object reachable from `src`'s branches and tags is in `dst` with the
/// same id, type and bytes. With `same_refs`, `dst` also has the same branch
/// and tag tips (a clone keeps branches under `refs/remotes/origin`).
fn compare(src: &Path, dst: &Path, same_refs: bool) -> Result<usize, String> {
    let want = reachable(src);
    let got_ids: std::collections::BTreeSet<String> = String::from_utf8(git(
        dst,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    ))
    .unwrap()
    .lines()
    .map(str::to_string)
    .collect();
    for (id, (kind, bytes)) in &want {
        if !got_ids.contains(id) {
            return Err(format!(
                "object {id} ({kind}) is missing from the destination"
            ));
        }
        let out = Command::new("git")
            .current_dir(dst)
            .args(["cat-file", kind.as_str(), id])
            .output()
            .unwrap();
        if !out.status.success() || &out.stdout != bytes {
            return Err(format!("object {id} ({kind}) differs in the destination"));
        }
        let rehash = text_in(dst, &["hash-object", "-t", kind, "--stdin"], &out.stdout);
        if &rehash != id {
            return Err(format!(
                "object {id} ({kind}) hashes to {rehash} in the destination"
            ));
        }
    }
    let refs = |d: &Path| {
        text(
            d,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads",
                "refs/tags",
            ],
        )
    };
    if same_refs && refs(src) != refs(dst) {
        return Err(format!(
            "refs differ:\nsource:\n{}\ndestination:\n{}",
            refs(src),
            refs(dst)
        ));
    }
    Ok(want.len())
}

/// Clone `src` and push every branch and tag of the clone to a new bare repo.
fn roundtrip(src: &Path, work: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let clone = work.join("clone.git");
    let out = work.join("out.git");
    let (repo, _) = gitlib::clone_bare(&format!("file://{}", src.display()), &clone).unwrap();
    gitlib::init_bare(&out).unwrap();
    let url = format!("file://{}", out.display());
    let mut pushed = 0;
    // Branches come back under refs/remotes/origin, so push them as refs/heads.
    for (name, id) in gitlib::list_refs(&repo, "refs/remotes/origin/").unwrap() {
        if name.ends_with("/HEAD") {
            continue;
        }
        let branch = name.strip_prefix("refs/remotes/origin/").unwrap();
        gitlib::push(&repo, &url, &format!("refs/heads/{branch}"), id).unwrap();
        pushed += 1;
    }
    for (name, id) in gitlib::list_refs_direct(&repo, "refs/tags/").unwrap() {
        gitlib::push(&repo, &url, &name, id).unwrap();
        pushed += 1;
    }
    assert!(pushed > 0);
    (clone, out)
}

type Build = fn(&Path);

/// name, builder, pinned `main` tip.
const FIXTURES: &[(&str, Build, &str)] = &[
    ("linear", linear, "0d67efcdeb8ecec5e1731ae0461119ccb89a2a92"),
    ("merges", merges, "512d27b79e9b21497e121948fa6b725db38703ae"),
    (
        "tags_and_signature",
        tags_and_signature,
        "7542203fea6bbe086e4cbb5f4f5cd7e6775efb2d",
    ),
    (
        "foreign_refs",
        foreign_refs,
        "12d908dca1e1017e71350921f58db5e9d3b17c15",
    ),
    (
        "delta_packed",
        delta_packed,
        "9a6c35b08f9516c2dd059497911a16869bd3bf07",
    ),
];

fn build(name: &str, f: Build, work: &Path) -> std::path::PathBuf {
    let dir = work.join(format!("{name}-src"));
    f(&dir);
    dir
}

#[test]
fn fixtures_are_pinned() {
    let tmp = tempfile::tempdir().unwrap();
    for (name, f, pin) in FIXTURES {
        let dir = build(name, *f, tmp.path());
        assert_eq!(
            &text(&dir, &["rev-parse", "refs/heads/main"]),
            pin,
            "fixture {name} drifted"
        );
    }
}

#[test]
fn every_object_id_survives_clone_then_push() {
    let tmp = tempfile::tempdir().unwrap();
    for (name, f, _) in FIXTURES {
        let w = tmp.path().join(name);
        std::fs::create_dir_all(&w).unwrap();
        let src = build(name, *f, &w);
        let (clone, out) = roundtrip(&src, &w);
        let n = compare(&src, &clone, false).unwrap_or_else(|e| panic!("{name}: clone: {e}"));
        let m = compare(&src, &out, true).unwrap_or_else(|e| panic!("{name}: push: {e}"));
        assert_eq!(n, m);
        assert!(n >= 3, "{name}: only {n} objects compared");
        git(&out, &["fsck", "--strict", "--no-dangling"]);
    }
}

#[test]
fn clone_skips_notes_replace_and_pull_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let src = build("foreign_refs", foreign_refs, tmp.path());
    let before = text(&src, &["for-each-ref", "--format=%(refname)"]);
    for ns in ["refs/notes/", "refs/replace/", "refs/pull/"] {
        assert!(before.contains(ns), "the fixture must carry {ns}");
    }
    let (clone, _) = roundtrip(&src, tmp.path());
    let after = text(&clone, &["for-each-ref", "--format=%(refname)"]);
    for ns in ["refs/notes/", "refs/replace/", "refs/pull/"] {
        assert!(!after.contains(ns), "clone mirrored {ns}:\n{after}");
    }
}

#[test]
fn gitlinks_and_lfs_pointers_are_kept_as_plain_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let src = build("foreign_refs", foreign_refs, tmp.path());
    let (_, out) = roundtrip(&src, tmp.path());
    let tree = text(&out, &["ls-tree", "refs/heads/main"]);
    assert!(
        tree.lines()
            .any(|l| l.starts_with("160000 commit ") && l.ends_with("\tdep")),
        "{tree}"
    );
    let pointer = git(&out, &["cat-file", "blob", "refs/heads/main:big.bin"]);
    assert_eq!(
        pointer,
        git(&src, &["cat-file", "blob", "refs/heads/main:big.bin"])
    );
    assert!(pointer.starts_with(b"version https://git-lfs.github.com/spec/v1\n"));
}

/// The defeat run: flip one object in the clone and the comparison must fail.
#[test]
fn comparison_fails_when_one_object_is_corrupted() {
    let tmp = tempfile::tempdir().unwrap();
    let src = build("linear", linear, tmp.path());
    let (clone, _) = roundtrip(&src, tmp.path());
    assert!(compare(&src, &clone, false).is_ok());
    let blob = text(&src, &["rev-parse", "refs/heads/main:a/x"]);
    // Store different bytes under the same loose path.
    let path = clone.join("objects").join(&blob[..2]).join(&blob[2..]);
    let fake = text_in(&clone, &["hash-object", "-w", "--stdin"], b"corrupt\n");
    let fake_path = clone.join("objects").join(&fake[..2]).join(&fake[2..]);
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::copy(&fake_path, &path).unwrap();
    let err = compare(&src, &clone, false).unwrap_err();
    assert!(err.contains(&blob), "{err}");
}

/// Work made natively in Sharp leaves through the same push path.
/// Nothing here was imported: Sharp writes the blobs, tree and commits.
#[test]
fn a_commit_made_in_sharp_exports_and_passes_fsck() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = gitlib::init_bare(&tmp.path().join("native.git")).unwrap();
    let blob = gitlib::write_blob(&repo, b"made in sharp\n").unwrap();
    let nested = gitlib::write_blob(&repo, b"nested\n").unwrap();
    let tree = gitlib::edit_tree(
        &repo,
        None,
        &[
            ("a.txt".into(), "100644".into(), blob),
            ("dir/b.txt".into(), "100644".into(), nested),
        ],
        &[],
    )
    .unwrap();
    let first =
        gitlib::write_commit_at(&repo, tree, &[], "first in sharp\n", 1_800_000_000).unwrap();
    let blob2 = gitlib::write_blob(&repo, b"second\n").unwrap();
    let tree2 = gitlib::edit_tree(
        &repo,
        Some(tree),
        &[("a.txt".into(), "100644".into(), blob2)],
        &[],
    )
    .unwrap();
    let second =
        gitlib::write_commit_at(&repo, tree2, &[first], "second in sharp\n", 1_800_000_100)
            .unwrap();

    let out = tmp.path().join("out.git");
    gitlib::init_bare(&out).unwrap();
    let url = format!("file://{}", out.display());
    gitlib::push(&repo, &url, "refs/heads/main", second).unwrap();

    git(&out, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(
        text(&out, &["rev-parse", "refs/heads/main"]),
        second.to_hex()
    );
    assert_eq!(
        text(&out, &["log", "--format=%s", "refs/heads/main"]),
        "second in sharp\nfirst in sharp"
    );
    assert_eq!(text(&out, &["show", "main:a.txt"]), "second");
    assert_eq!(text(&out, &["show", "main:dir/b.txt"]), "nested");
}

/// Defeat run: a push whose tip is missing from the source must fail
/// and leave the destination without the ref.
#[test]
fn export_of_an_absent_commit_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = gitlib::init_bare(&tmp.path().join("native.git")).unwrap();
    let out = tmp.path().join("out.git");
    gitlib::init_bare(&out).unwrap();
    let url = format!("file://{}", out.display());
    let ghost = gitlib::ObjectId::from_hex(&"ab".repeat(20)).unwrap();
    assert!(gitlib::push(&repo, &url, "refs/heads/main", ghost).is_err());
    assert!(git(&out, &["for-each-ref"]).is_empty());
}
