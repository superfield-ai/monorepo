//! `mono`: Maintain the monorepo projection: members, ref, build
//! (`docs/git-backed-design.md` §11).
//!
//! A projection repository lists its members in `.sharp/mono.toml`:
//!
//! ```toml
//! [[member]]
//! name = "alpha"            # one path component; the subtree name in the view
//! source = "../alpha"       # a local path, or a URL (not supported yet)
//! ref = "refs/heads/main"   # optional, default HEAD
//! ```
//!
//! `members` lists them. `ref <member>` prints a member's ref and tip; `ref`
//! alone prints `refs/sharp/mono/main`. `build` writes each member's tip tree
//! under its name in a fresh root tree, commits it with the previous view as
//! parent, moves `refs/sharp/mono/main` by compare-and-swap and logs the move
//! (§8.1). Every member's objects directory is added to
//! `objects/info/alternates`, so the view shares every subtree by id and
//! copies nothing. `land` is not built yet and exits 64.
//!
//! Local-path members are used in place. URL members need `clone`, which is
//! not built yet (§16), so they exit 64 with a clear message.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, Repo};
use crate::ops;

/// The ref that holds the view commit (§4).
pub const MONO_REF: &str = "refs/sharp/mono/main";

/// Where the member list lives inside the projection repository.
pub const MONO_TOML: &str = ".sharp/mono.toml";

const ABOUT: &str = "Maintain the monorepo projection: members, ref, build (§11).";

/// How many times `build` retries a lost compare-and-swap on [`MONO_REF`].
const BUILD_RETRIES: usize = 8;

/// One `[[member]]` of `.sharp/mono.toml`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Member {
    pub name: String,
    pub source: String,
    #[serde(rename = "ref")]
    pub refname: String,
}

impl Member {
    /// Whether `source` is a remote URL rather than a local path.
    pub fn is_url(&self) -> bool {
        is_url(&self.source)
    }
}

/// `scheme://...`, `git@host:...` and `host:path` are URLs. Anything with a
/// leading `/`, `./` or `../`, or no `:` at all, is a local path.
pub fn is_url(source: &str) -> bool {
    if source.contains("://") {
        return true;
    }
    if source.starts_with('/') || source.starts_with("./") || source.starts_with("../") {
        return false;
    }
    match source.split_once(':') {
        Some((host, _)) => !host.is_empty() && !host.contains('/'),
        None => false,
    }
}

// ── TOML subset ─────────────────────────────────────────────────────────────

fn unquote(raw: &str) -> Result<String, SharpError> {
    let raw = raw.trim();
    let bad = || {
        SharpError::Usage(format!(
            "{MONO_TOML}: expected a quoted string, got {raw:?}"
        ))
    };
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    _ => return Err(bad()),
                }
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        Ok(raw[1..raw.len() - 1].to_string())
    } else {
        Err(bad())
    }
}

/// Parse the `[[member]]` tables of `.sharp/mono.toml`. Keys: `name`,
/// `source`, `ref` (default `HEAD`). Comments and blank lines are skipped.
/// Any other table or key is an error, so a typo cannot silently drop a
/// member. Names must be one path component and unique.
pub fn parse_mono_toml(text: &str) -> Result<Vec<Member>, SharpError> {
    #[derive(Default)]
    struct Partial {
        name: Option<String>,
        source: Option<String>,
        refname: Option<String>,
    }
    let usage = |line: usize, msg: String| SharpError::Usage(format!("{MONO_TOML}:{line}: {msg}"));
    let finish = |p: Partial, line: usize| -> Result<Member, SharpError> {
        let name = p
            .name
            .ok_or_else(|| usage(line, "member without a name".into()))?;
        let source = p
            .source
            .ok_or_else(|| usage(line, format!("member {name:?} without a source")))?;
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            return Err(usage(
                line,
                format!("member name {name:?} is not one path component"),
            ));
        }
        Ok(Member {
            name,
            source,
            refname: p.refname.unwrap_or_else(|| "HEAD".to_string()),
        })
    };

    let mut members = Vec::new();
    let mut current: Option<(Partial, usize)> = None;
    for (idx, raw) in text.lines().enumerate() {
        let line = idx + 1;
        let stripped = strip_comment(raw).trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped == "[[member]]" {
            if let Some((p, at)) = current.take() {
                members.push(finish(p, at)?);
            }
            current = Some((Partial::default(), line));
            continue;
        }
        if stripped.starts_with('[') {
            return Err(usage(line, format!("unknown table {stripped}")));
        }
        let (key, value) = stripped
            .split_once('=')
            .ok_or_else(|| usage(line, format!("expected key = value, got {stripped:?}")))?;
        let Some((p, _)) = current.as_mut() else {
            return Err(usage(line, "key outside a [[member]] table".into()));
        };
        let value = unquote(value).map_err(|e| usage(line, e.to_string()))?;
        match key.trim() {
            "name" => p.name = Some(value),
            "source" => p.source = Some(value),
            "ref" => p.refname = Some(value),
            other => return Err(usage(line, format!("unknown key {other:?}"))),
        }
    }
    if let Some((p, at)) = current.take() {
        members.push(finish(p, at)?);
    }
    let mut seen = BTreeSet::new();
    for m in &members {
        if !seen.insert(m.name.as_str()) {
            return Err(SharpError::Usage(format!(
                "{MONO_TOML}: member name {:?} appears twice",
                m.name
            )));
        }
    }
    Ok(members)
}

fn strip_comment(line: &str) -> &str {
    let mut in_str: Option<char> = None;
    for (i, c) in line.char_indices() {
        match (in_str, c) {
            (None, '#') => return &line[..i],
            (None, '"') | (None, '\'') => in_str = Some(c),
            (Some(q), c) if c == q => in_str = None,
            _ => {}
        }
    }
    line
}

// ── Loading members ─────────────────────────────────────────────────────────

/// Read `.sharp/mono.toml`: from the working directory when the file exists
/// there, otherwise from the tree `HEAD` names. A bare projection repository
/// commits the file.
pub fn load_members(repo: &Repo) -> Result<Vec<Member>, SharpError> {
    if let Some(wd) = gitlib::work_dir(repo) {
        let path = wd.join(MONO_TOML);
        if path.is_file() {
            return parse_mono_toml(&std::fs::read_to_string(path)?);
        }
    }
    if let Ok(tree) = gitlib::resolve_tree(repo, "HEAD") {
        if let Some(entry) = gitlib::tree_lookup(repo, tree, MONO_TOML)? {
            let bytes = gitlib::read_blob(repo, entry.id)?;
            return parse_mono_toml(&String::from_utf8_lossy(&bytes));
        }
    }
    Err(SharpError::Usage(format!(
        "{MONO_TOML} not found in the working directory or at HEAD"
    )))
}

/// The directory relative member paths resolve against: the working directory,
/// or the parent of a bare git directory.
fn base_dir(repo: &Repo) -> PathBuf {
    gitlib::work_dir(repo).unwrap_or_else(|| {
        repo.git_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| repo.git_dir().to_path_buf())
    })
}

/// Open a member's repository. A URL member is not supported until `clone`
/// lands (§16): exit 64.
pub fn open_member(repo: &Repo, member: &Member) -> Result<Repo, SharpError> {
    if member.is_url() {
        let target = repo
            .sharp_dir()
            .join("mono")
            .join(format!("{}.git", member.name));
        return Err(SharpError::NotImplemented(format!(
            "mono: member {:?} has URL source {:?}; cloning it bare under {} needs `sharp clone`, which is not built yet (§16). Use a local path for now.",
            member.name,
            member.source,
            target.display()
        )));
    }
    let path = base_dir(repo).join(&member.source);
    gitlib::open(Some(&path)).map_err(|e| {
        SharpError::Usage(format!(
            "mono: member {:?} at {}: {e}",
            member.name,
            path.display()
        ))
    })
}

/// A member's resolved tip.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MemberTip {
    pub name: String,
    #[serde(rename = "ref")]
    pub refname: String,
    pub commit: ObjectId,
    pub tree: ObjectId,
    pub source: String,
    /// The member's objects directory, which the view reaches through alternates.
    pub objects: PathBuf,
}

/// Resolve a member's ref to its commit and tree.
pub fn member_tip(repo: &Repo, member: &Member) -> Result<MemberTip, SharpError> {
    let mrepo = open_member(repo, member)?;
    let commit = gitlib::resolve_commit(&mrepo, &member.refname)
        .map_err(|e| SharpError::RefNotFound(format!("mono: member {:?}: {e}", member.name)))?;
    let tree = gitlib::read_commit(&mrepo, commit)?.tree;
    Ok(MemberTip {
        name: member.name.clone(),
        refname: member.refname.clone(),
        commit,
        tree,
        source: member.source.clone(),
        objects: {
            let dir = gitlib::objects_dir(&mrepo);
            std::fs::canonicalize(&dir).unwrap_or(dir)
        },
    })
}

// ── Alternates ──────────────────────────────────────────────────────────────

/// Add `dirs` to `objects/info/alternates`, skipping ones already listed.
/// Returns the directories added. Paths are written absolute.
pub fn add_alternates(repo: &Repo, dirs: &[PathBuf]) -> Result<Vec<PathBuf>, SharpError> {
    let own = std::fs::canonicalize(gitlib::objects_dir(repo))?;
    let path = own.join("info").join("alternates");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let mut known: BTreeSet<PathBuf> = lines
        .iter()
        .map(|l| {
            let p = Path::new(l);
            let p = if p.is_absolute() {
                p.to_path_buf()
            } else {
                own.join(p)
            };
            std::fs::canonicalize(&p).unwrap_or(p)
        })
        .collect();
    let mut added = Vec::new();
    for dir in dirs {
        let dir = std::fs::canonicalize(dir)?;
        if dir == own || !known.insert(dir.clone()) {
            continue;
        }
        lines.push(dir.to_string_lossy().into_owned());
        added.push(dir);
    }
    if !added.is_empty() {
        std::fs::create_dir_all(path.parent().expect("info dir"))?;
        let mut body = lines.join("\n");
        body.push('\n');
        std::fs::write(&path, body)?;
    }
    Ok(added)
}

// ── Build ───────────────────────────────────────────────────────────────────

/// What `build` did.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Built {
    #[serde(rename = "ref")]
    pub refname: String,
    pub commit: ObjectId,
    pub tree: ObjectId,
    pub parent: Option<ObjectId>,
    /// True when every member tip matched the previous view: nothing was
    /// written and the ref did not move.
    pub unchanged: bool,
    pub members: Vec<MemberTip>,
    pub alternates_added: Vec<PathBuf>,
}

fn view_message(tips: &[MemberTip]) -> String {
    let mut msg = format!("mono build: {} member(s)\n\n", tips.len());
    for t in tips {
        msg.push_str(&format!("Member: {} {} {}\n", t.name, t.refname, t.commit));
    }
    msg
}

/// Rebuild the view (§11): one subtree per member in a fresh root tree, a
/// commit with the previous view as parent, a compare-and-swap on
/// [`MONO_REF`], and one operation in the log.
pub fn build(repo: &Repo) -> Result<Built, SharpError> {
    let members = load_members(repo)?;
    if members.is_empty() {
        return Err(SharpError::Usage(format!(
            "{MONO_TOML} lists no [[member]]"
        )));
    }
    let mut tips = Vec::with_capacity(members.len());
    for m in &members {
        tips.push(member_tip(repo, m)?);
    }
    let dirs: Vec<PathBuf> = tips.iter().map(|t| t.objects.clone()).collect();
    let alternates_added = add_alternates(repo, &dirs)?;
    // The object database must see the alternates before it serves member
    // objects, and the tree editor writes only the new root.
    let repo = gitlib::reopen(repo)?;

    // A member whose tip is the empty tree would leave the view naming a tree
    // that exists in no object database: dangling to fsck, diffs and clones.
    if tips.iter().any(|t| t.tree == gitlib::empty_tree(&repo)) {
        gitlib::write_empty_tree(&repo)?;
    }
    let upserts: Vec<(String, String, ObjectId)> = tips
        .iter()
        .map(|t| (t.name.clone(), "040000".to_string(), t.tree))
        .collect();
    let tree = gitlib::edit_tree(&repo, None, &upserts, &[])?;

    // Two builds may race on the ref. A lost compare-and-swap re-reads the
    // tip: when the winner wrote the same tree, that build is this build.
    let mut last_err = None;
    for _ in 0..BUILD_RETRIES {
        let previous = gitlib::ref_target(&repo, MONO_REF)?;
        if let Some(prev) = previous {
            let prev_commit = gitlib::read_commit(&repo, prev)?;
            if prev_commit.tree == tree {
                return Ok(Built {
                    refname: MONO_REF.to_string(),
                    commit: prev,
                    tree,
                    parent: prev_commit.parents.first().copied(),
                    unchanged: true,
                    members: tips,
                    alternates_added,
                });
            }
        }
        let parents: Vec<ObjectId> = previous.into_iter().collect();
        let commit = gitlib::write_commit(&repo, tree, &parents, &view_message(&tips))?;
        match gitlib::update_ref_cas(&repo, MONO_REF, commit, previous, "mono build") {
            Ok(()) => {}
            Err(e @ SharpError::RefCasFailed { .. }) => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        }
        ops::record(
            &repo,
            "mono build",
            &[ops::RefMove {
                name: MONO_REF.to_string(),
                before: previous,
                after: Some(commit),
            }],
            None,
        )?;
        return Ok(Built {
            refname: MONO_REF.to_string(),
            commit,
            tree,
            parent: previous,
            unchanged: false,
            members: tips,
            alternates_added,
        });
    }
    Err(last_err.unwrap_or_else(|| SharpError::Git("mono build: no attempt made".into())))
}

// ── Verb ────────────────────────────────────────────────────────────────────

pub fn command() -> Command {
    Command::new("mono")
        .about(ABOUT)
        .subcommand_required(true)
        .subcommand(Command::new("members").about("List members from .sharp/mono.toml"))
        .subcommand(
            Command::new("ref")
                .about("Print a member's ref and tip, or refs/sharp/mono/main without a member")
                .arg(Arg::new("member").value_name("MEMBER")),
        )
        .subcommand(Command::new("build").about("Rebuild the view commit"))
        .subcommand(
            Command::new("land")
                .about("Split a changeset against the view by member and land each (not built)")
                .arg(Arg::new("branch").value_name("BRANCH")),
        )
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    match matches.subcommand() {
        Some(("members", _)) => {
            let members = load_members(repo)?;
            let list: Vec<Value> = members
                .iter()
                .map(|m| {
                    json!({
                        "name": m.name,
                        "source": m.source,
                        "ref": m.refname,
                        "kind": if m.is_url() { "url" } else { "local" },
                    })
                })
                .collect();
            Ok(json!({ "file": MONO_TOML, "members": list }))
        }
        Some(("ref", sub)) => match sub.get_one::<String>("member") {
            Some(name) => {
                let members = load_members(repo)?;
                let member = members.iter().find(|m| &m.name == name).ok_or_else(|| {
                    SharpError::Usage(format!("mono: no member named {name:?} in {MONO_TOML}"))
                })?;
                let tip = member_tip(repo, member)?;
                Ok(json!({
                    "member": tip.name,
                    "ref": tip.refname,
                    "commit": tip.commit,
                    "tree": tip.tree,
                    "source": tip.source,
                }))
            }
            None => {
                let commit = gitlib::ref_target(repo, MONO_REF)?;
                let tree = match commit {
                    Some(c) => Some(gitlib::read_commit(repo, c)?.tree),
                    None => None,
                };
                Ok(json!({ "ref": MONO_REF, "commit": commit, "tree": tree }))
            }
        },
        Some(("build", _)) => Ok(serde_json::to_value(build(repo)?)?),
        Some(("land", _)) => Err(SharpError::NotImplemented(
            "mono land: splitting a changeset by member and landing each through its own compare-and-swap (§11) is not built yet; land in each member repository with `sharp land` for now".into(),
        )),
        _ => Err(SharpError::Usage("mono: expected members, ref, build or land".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_subset_parses_members() {
        let text = r#"
# projection members
[[member]]
name = "alpha"   # trailing comment
source = "../alpha"
ref = "refs/heads/main"

[[member]]
name = 'beta'
source = "git@github.com:org/beta.git"
"#;
        let m = parse_mono_toml(text).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].name, "alpha");
        assert_eq!(m[0].source, "../alpha");
        assert_eq!(m[0].refname, "refs/heads/main");
        assert!(!m[0].is_url());
        assert_eq!(m[1].refname, "HEAD");
        assert!(m[1].is_url());
    }

    #[test]
    fn toml_subset_rejects_bad_input() {
        assert!(parse_mono_toml("[[member]]\nsource = \"x\"\n").is_err());
        assert!(parse_mono_toml("[[member]]\nname = \"a/b\"\nsource = \"x\"\n").is_err());
        assert!(parse_mono_toml(
            "[[member]]\nname = \"a\"\nsource = \"x\"\n[[member]]\nname = \"a\"\nsource = \"y\"\n"
        )
        .is_err());
        assert!(parse_mono_toml("[other]\nname = \"a\"\n").is_err());
        assert!(parse_mono_toml("name = \"a\"\n").is_err());
        assert!(
            parse_mono_toml("[[member]]\nname = \"a\"\nsource = \"x\"\ncolor = \"red\"\n").is_err()
        );
        assert!(parse_mono_toml("").unwrap().is_empty());
    }

    #[test]
    fn url_detection() {
        assert!(is_url("https://example.com/r.git"));
        assert!(is_url("git@github.com:org/r.git"));
        assert!(is_url("host:path"));
        assert!(!is_url("/abs/path"));
        assert!(!is_url("../rel"));
        assert!(!is_url("plain"));
        assert!(!is_url("dir/with:colon"));
    }

    #[test]
    fn build_shares_member_subtrees_and_rebuilds_on_advance() {
        let dir = tempfile::tempdir().unwrap();
        // Two bare member repositories with one commit each.
        let mut sources = Vec::new();
        for (name, body) in [("alpha", "A\n"), ("beta", "B\n")] {
            let p = dir.path().join(format!("{name}.git"));
            gix::init_bare(&p).unwrap();
            let r = gitlib::open(Some(&p)).unwrap();
            let b = gitlib::write_blob(&r, body.as_bytes()).unwrap();
            let t =
                gitlib::edit_tree(&r, None, &[("f.txt".into(), "100644".into(), b)], &[]).unwrap();
            let c = gitlib::write_commit(&r, t, &[], "init\n").unwrap();
            gitlib::update_ref_cas(&r, "refs/heads/main", c, None, "init").unwrap();
            sources.push((name, p, t));
        }
        // The projection repository is bare and commits .sharp/mono.toml.
        let vp = dir.path().join("view.git");
        gix::init_bare(&vp).unwrap();
        let view = gitlib::open(Some(&vp)).unwrap();
        let toml = sources
            .iter()
            .map(|(n, p, _)| {
                format!(
                    "[[member]]\nname = \"{n}\"\nsource = \"{}\"\nref = \"refs/heads/main\"\n",
                    p.display()
                )
            })
            .collect::<String>();
        let b = gitlib::write_blob(&view, toml.as_bytes()).unwrap();
        let t =
            gitlib::edit_tree(&view, None, &[(MONO_TOML.into(), "100644".into(), b)], &[]).unwrap();
        let c = gitlib::write_commit(&view, t, &[], "members\n").unwrap();
        gitlib::update_ref_cas(&view, "refs/heads/main", c, None, "init").unwrap();
        gitlib::update_ref_cas(&view, "HEAD", c, None, "init").ok();

        let first = build(&view).unwrap();
        assert!(!first.unchanged);
        assert_eq!(first.parent, None);
        assert_eq!(first.alternates_added.len(), 2);
        let view = gitlib::reopen(&view).unwrap();
        let top = gitlib::read_tree_shallow(&view, first.tree).unwrap();
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].path, "alpha");
        assert_eq!(top[0].id, sources[0].2);
        assert_eq!(top[1].id, sources[1].2);
        // A member blob is readable through alternates.
        let leaf = gitlib::tree_lookup(&view, first.tree, "beta/f.txt")
            .unwrap()
            .unwrap();
        assert_eq!(gitlib::read_blob(&view, leaf.id).unwrap(), b"B\n");

        // Rebuilding with no change writes nothing.
        let again = build(&view).unwrap();
        assert!(again.unchanged);
        assert_eq!(again.commit, first.commit);

        // Advance alpha; the rebuild has the first view as parent.
        let a = gitlib::open(Some(&sources[0].1)).unwrap();
        let b2 = gitlib::write_blob(&a, b"A2\n").unwrap();
        let t2 = gitlib::edit_tree(
            &a,
            Some(sources[0].2),
            &[("g.txt".into(), "100644".into(), b2)],
            &[],
        )
        .unwrap();
        let old = gitlib::ref_target(&a, "refs/heads/main").unwrap().unwrap();
        let c2 = gitlib::write_commit(&a, t2, &[old], "more\n").unwrap();
        gitlib::update_ref_cas(&a, "refs/heads/main", c2, Some(old), "advance").unwrap();
        let third = build(&view).unwrap();
        assert!(!third.unchanged);
        assert_eq!(third.parent, Some(first.commit));
        assert!(third.alternates_added.is_empty());
        let top = gitlib::read_tree_shallow(&view, third.tree).unwrap();
        assert_eq!(top[0].id, t2);
        assert_eq!(
            gitlib::ref_target(&view, MONO_REF).unwrap(),
            Some(third.commit)
        );
    }

    #[test]
    fn empty_tree_member_is_a_real_object_in_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let mp = dir.path().join("empty.git");
        gix::init_bare(&mp).unwrap();
        let m = gitlib::open(Some(&mp)).unwrap();
        let et = gitlib::empty_tree(&m);
        let c = gitlib::write_commit(&m, et, &[], "empty\n").unwrap();
        gitlib::update_ref_cas(&m, "refs/heads/main", c, None, "init").unwrap();

        let vp = dir.path().join("view.git");
        gix::init_bare(&vp).unwrap();
        let view = gitlib::open(Some(&vp)).unwrap();
        let toml = format!(
            "[[member]]\nname = \"empty\"\nsource = \"{}\"\nref = \"refs/heads/main\"\n",
            mp.display()
        );
        let b = gitlib::write_blob(&view, toml.as_bytes()).unwrap();
        let t =
            gitlib::edit_tree(&view, None, &[(MONO_TOML.into(), "100644".into(), b)], &[]).unwrap();
        let c = gitlib::write_commit(&view, t, &[], "members\n").unwrap();
        gitlib::update_ref_cas(&view, "refs/heads/main", c, None, "init").unwrap();

        let built = build(&view).unwrap();
        let view = gitlib::reopen(&view).unwrap();
        let top = gitlib::read_tree_shallow(&view, built.tree).unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].id, et);
        // The empty tree is on disk in the view, so a diff over the view
        // (what `sharp log` does) can descend into the member.
        assert!(vp
            .join("objects/4b/825dc642cb6eb9a060e54bf8d69288fbee4904")
            .is_file());
        let changes = gitlib::diff_trees(&view, gitlib::empty_tree(&view), built.tree).unwrap();
        assert!(changes.is_empty());
    }
}
