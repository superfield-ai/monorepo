//! `write-changeset`: build a commit from a parent and changed files, with a
//! footprint note (`docs/git-backed-design.md` §5).
//!
//! Steps, exactly as §5 lists them:
//! 1. write each file's bytes as a blob;
//! 2. edit the parent's tree: upserts and deletes, then write the new tree;
//! 3. write a commit with trailers `Change:`, `Agent:`, `Model:`, `Harness:`,
//!    `Episode:`;
//! 4. diff parent tree against new tree for the write set; the read set comes
//!    from the open task (§9);
//! 5. write the footprint note `{writes, reads, resources}` under
//!    `refs/notes/sharp/footprint`, resources from `.sharp/resources.toml`;
//! 6. return the commit id. `--branch` moves a branch by compare-and-swap and
//!    logs the move (§8.1).
//!
//! Files arrive as `--add <path>=<local-file>` or as a JSON spec on stdin
//! with `--json`: `{"files":[{"path","mode"?,"content"?|"base64"?}],"deletes":[]}`.

use std::io::Read;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ChangeKind, ObjectId, Repo};
use crate::ops::{self, RefMove};
use crate::readverbs::base64_decode;
use crate::task;

/// The notes ref that holds footprints (§4).
pub const FOOTPRINT_NOTES: &str = "refs/notes/sharp/footprint";

/// The footprint of a changeset (§5, §12).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Footprint {
    pub writes: Vec<String>,
    pub reads: Vec<String>,
    pub resources: Vec<String>,
}

/// One file to add or replace.
#[derive(Debug, Clone)]
pub struct FileInput {
    pub path: String,
    pub mode: String,
    pub bytes: Vec<u8>,
}

/// Provenance trailers (§5).
#[derive(Debug, Clone, Default)]
pub struct Provenance {
    pub change: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
    pub episode: Option<String>,
}

/// What `write_changeset` produced.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Written {
    pub commit: ObjectId,
    pub tree: ObjectId,
    pub parent: ObjectId,
    pub change: String,
    pub footprint: Footprint,
}

pub fn command() -> Command {
    Command::new("write-changeset")
        .about("Build a commit from a parent and changed files, with a footprint note (§5)")
        .arg(Arg::new("parent").long("parent").short('p').required(true).value_name("REV").help("Parent commit"))
        .arg(
            Arg::new("add")
                .long("add")
                .action(ArgAction::Append)
                .value_name("PATH=FILE")
                .help("Add or replace PATH with the bytes of local FILE (mode from its executable bit)"),
        )
        .arg(Arg::new("delete").long("delete").action(ArgAction::Append).value_name("PATH").help("Delete PATH"))
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Read {files:[{path,mode?,content?|base64?}],deletes:[]} from stdin"),
        )
        .arg(Arg::new("message").long("message").short('m').required(true).help("Commit message"))
        .arg(Arg::new("change").long("change").value_name("ID").help("Change id; generated when absent"))
        .arg(Arg::new("agent").long("agent"))
        .arg(Arg::new("model").long("model"))
        .arg(Arg::new("harness").long("harness"))
        .arg(Arg::new("episode").long("episode").value_name("ID"))
        .arg(
            Arg::new("branch")
                .long("branch")
                .value_name("NAME")
                .help("Move this branch to the new commit by compare-and-swap against the parent; exit 3 when it is elsewhere"),
        )
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let parent_spec = matches.get_one::<String>("parent").expect("required");
    let parent = gitlib::resolve_commit(repo, parent_spec)?;
    let message = matches.get_one::<String>("message").expect("required");

    let mut files = Vec::new();
    let mut deletes: Vec<String> = matches
        .get_many::<String>("delete")
        .map(|v| v.map(|s| s.trim_matches('/').to_string()).collect())
        .unwrap_or_default();
    for spec in matches.get_many::<String>("add").into_iter().flatten() {
        let (path, file) = split_add_spec(spec)?;
        let bytes = std::fs::read(file)
            .map_err(|e| SharpError::Usage(format!("--add {spec:?}: cannot read {file:?}: {e}")))?;
        let mode = if is_executable(file) {
            "100755"
        } else {
            "100644"
        };
        files.push(FileInput {
            path: path.trim_matches('/').to_string(),
            mode: mode.to_string(),
            bytes,
        });
    }
    if matches.get_flag("json") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        let (more_files, more_deletes) = parse_json_spec(&text)?;
        files.extend(more_files);
        deletes.extend(more_deletes);
    }
    if files.is_empty() && deletes.is_empty() {
        return Err(SharpError::Usage(
            "nothing to change: give --add, --delete or --json".into(),
        ));
    }

    let open_task = task::load_current(repo)?;
    let prov = Provenance {
        change: matches
            .get_one::<String>("change")
            .cloned()
            .or_else(|| open_task.as_ref().and_then(|t| t.change.clone())),
        agent: matches
            .get_one::<String>("agent")
            .cloned()
            .or_else(|| open_task.as_ref().and_then(|t| t.agent.clone())),
        model: matches
            .get_one::<String>("model")
            .cloned()
            .or_else(|| open_task.as_ref().and_then(|t| t.model.clone())),
        harness: matches
            .get_one::<String>("harness")
            .cloned()
            .or_else(|| open_task.as_ref().and_then(|t| t.harness.clone())),
        episode: matches
            .get_one::<String>("episode")
            .cloned()
            .or_else(|| open_task.as_ref().map(|t| t.episode.clone())),
    };
    let reads = open_task
        .as_ref()
        .map(|t| t.reads.clone())
        .unwrap_or_default();

    let written = write_changeset(repo, parent, &files, &deletes, message, &prov, reads)?;

    let mut branch_json = Value::Null;
    if let Some(branch) = matches.get_one::<String>("branch") {
        let refname = if branch.starts_with("refs/") {
            branch.clone()
        } else {
            format!("refs/heads/{branch}")
        };
        // The branch must be absent or at the parent. Expecting the parent
        // itself in the compare-and-swap, rather than whatever was observed a
        // moment ago, makes the one transaction both the fast-forward guard
        // and the race guard: a branch that is elsewhere, or that another
        // process moved first, fails with exit 3 and names the observed id.
        let before = gitlib::ref_target(repo, &refname)?.map(|_| parent);
        gitlib::update_ref_cas(
            repo,
            &refname,
            written.commit,
            before,
            &format!("write-changeset {}", written.change),
        )?;
        ops::record(
            repo,
            "write-changeset",
            &[RefMove {
                name: refname.clone(),
                before,
                after: Some(written.commit),
            }],
            prov.episode.as_deref(),
        )?;
        branch_json = json!({ "name": refname, "before": before, "after": written.commit });
    }

    Ok(json!({
        "commit": written.commit,
        "tree": written.tree,
        "parent": written.parent,
        "change": written.change,
        "episode": prov.episode,
        "footprint": written.footprint,
        "note": FOOTPRINT_NOTES,
        "branch": branch_json,
    }))
}

/// The library entry point behind the verb. Moves no ref.
pub fn write_changeset(
    repo: &Repo,
    parent: ObjectId,
    files: &[FileInput],
    deletes: &[String],
    message: &str,
    prov: &Provenance,
    reads: Vec<String>,
) -> Result<Written, SharpError> {
    let parent_commit = gitlib::read_commit(repo, parent)?;

    // Refuse bad paths before any object is written, so a `..`, `.git` or
    // empty component never leaves dangling blobs and trees behind.
    for path in files
        .iter()
        .map(|f| f.path.as_str())
        .chain(deletes.iter().map(String::as_str))
    {
        validate_path(path)?;
    }

    // 1. blobs
    let mut upserts = Vec::with_capacity(files.len());
    for f in files {
        let id = gitlib::write_blob(repo, &f.bytes)?;
        upserts.push((f.path.clone(), f.mode.clone(), id));
    }

    // 2. tree
    let tree = gitlib::edit_tree(repo, Some(parent_commit.tree), &upserts, deletes)?;
    if tree == parent_commit.tree {
        return Err(SharpError::Refused(
            "the changeset leaves the tree unchanged".into(),
        ));
    }

    // 3. commit with trailers
    let change = prov.change.clone().unwrap_or_else(new_change_id);
    let mut trailers = vec![("Change", change.clone())];
    for (key, value) in [
        ("Agent", &prov.agent),
        ("Model", &prov.model),
        ("Harness", &prov.harness),
        ("Episode", &prov.episode),
    ] {
        if let Some(v) = value {
            trailers.push((key, v.clone()));
        }
    }
    let mut full = message.trim_end().to_string();
    full.push_str("\n\n");
    for (k, v) in &trailers {
        full.push_str(k);
        full.push_str(": ");
        full.push_str(v.trim());
        full.push('\n');
    }
    let commit = gitlib::write_commit(repo, tree, &[parent], &full)?;

    // 4. footprint: writes from the diff, reads from the task
    let writes = changed_paths(repo, parent_commit.tree, tree)?;
    let mut reads = reads;
    reads.sort();
    reads.dedup();

    // 5. resources from .sharp/resources.toml in the new tree
    let rules = match gitlib::tree_lookup(repo, tree, ".sharp/resources.toml")? {
        Some(e) if e.mode != "040000" => {
            parse_resources_toml(&String::from_utf8_lossy(&gitlib::read_blob(repo, e.id)?))
        }
        _ => Vec::new(),
    };
    let mut resources: Vec<String> = Vec::new();
    for (name, patterns) in &rules {
        let touched = writes
            .iter()
            .chain(reads.iter())
            .any(|p| patterns.iter().any(|pat| glob_match(pat, p)));
        if touched {
            resources.push(name.clone());
        }
    }
    resources.sort();
    resources.dedup();
    let footprint = Footprint {
        writes,
        reads,
        resources,
    };
    gitlib::notes_set(
        repo,
        FOOTPRINT_NOTES,
        commit,
        &serde_json::to_vec(&footprint)?,
    )?;

    Ok(Written {
        commit,
        tree,
        parent,
        change,
        footprint,
    })
}

/// The footprint of any commit: its note when `write-changeset` wrote one,
/// else the tree diff against its first parent (or the empty tree), so a
/// commit made outside Sharp still has a write set. `land`, `admit` and
/// fission read footprints through this and nothing else (§2.5).
pub fn footprint_of(repo: &Repo, commit: ObjectId) -> Result<Footprint, SharpError> {
    let c = gitlib::read_commit(repo, commit)?;
    let parent_tree = match c.parents.first() {
        Some(p) => gitlib::read_commit(repo, *p)?.tree,
        None => gitlib::empty_tree(repo),
    };
    let writes = changed_paths(repo, parent_tree, c.tree)?;
    let note = gitlib::notes_get(repo, FOOTPRINT_NOTES, commit)?
        .and_then(|bytes| serde_json::from_slice::<Footprint>(&bytes).ok());
    let mut fp = note.unwrap_or_default();
    // The tree is the record. A note adds what the tree cannot say, and it never hides a write: the incremental
    // gate (§7) skips on this set.
    fp.writes.extend(writes);
    fp.writes.sort();
    fp.writes.dedup();
    Ok(fp)
}

/// Every leaf path that differs between two trees, with the source of a
/// rename included, sorted and deduplicated.
pub fn changed_paths(repo: &Repo, a: ObjectId, b: ObjectId) -> Result<Vec<String>, SharpError> {
    let mut paths = Vec::new();
    for c in gitlib::diff_trees(repo, a, b)? {
        if let ChangeKind::Renamed { from } = &c.kind {
            paths.push(from.clone());
        }
        paths.push(c.path);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn new_change_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// A tree path Sharp will accept: non-empty, `/`-separated, with no empty,
/// `.`, `..` or `.git` component. Checked before any object is written.
pub fn validate_path(path: &str) -> Result<(), SharpError> {
    if path.is_empty() {
        return Err(SharpError::Usage("a file has an empty path".into()));
    }
    for comp in path.split('/') {
        let bad = match comp {
            "" => "an empty component",
            "." | ".." => "a '.' or '..' component",
            c if c.eq_ignore_ascii_case(".git") => "a '.git' component",
            _ => continue,
        };
        return Err(SharpError::Usage(format!("path {path:?} has {bad}")));
    }
    Ok(())
}

/// Split `PATH=FILE`. The first `=` whose right side names an existing file
/// wins, so either side may itself contain `=`.
fn split_add_spec(spec: &str) -> Result<(&str, &str), SharpError> {
    let mut first = None;
    for (i, _) in spec.match_indices('=') {
        let (path, file) = (&spec[..i], &spec[i + 1..]);
        if first.is_none() {
            first = Some((path, file));
        }
        if std::path::Path::new(file).is_file() {
            return Ok((path, file));
        }
    }
    first.ok_or_else(|| SharpError::Usage(format!("--add wants PATH=FILE, got {spec:?}")))
}

fn is_executable(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Parse the `--json` spec.
pub fn parse_json_spec(text: &str) -> Result<(Vec<FileInput>, Vec<String>), SharpError> {
    let v: Value = serde_json::from_str(text)?;
    let mut files = Vec::new();
    for f in v
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let path = f
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| SharpError::Usage("files[].path missing".into()))?
            .trim_matches('/')
            .to_string();
        let mode = f
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("100644")
            .to_string();
        let bytes = if let Some(s) = f.get("content").and_then(Value::as_str) {
            s.as_bytes().to_vec()
        } else if let Some(b) = f.get("base64").and_then(Value::as_str) {
            base64_decode(b)?
        } else {
            return Err(SharpError::Usage(format!(
                "files[] entry {path} needs content or base64"
            )));
        };
        files.push(FileInput { path, mode, bytes });
    }
    let deletes = v
        .get("deletes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim_matches('/').to_string())
        .collect();
    Ok((files, deletes))
}

/// A tiny TOML subset for `.sharp/resources.toml`. The schema of
/// `docs/git-backed-design.md` §6.2 item 7 is a list of `[[resource]]` tables
/// with `name = "<string>"` and `paths = ["<glob>", ...]`. The older shape,
/// `name = "glob"` or `name = ["glob", ...]` under `[resources]` or at the
/// top level, still reads. Comments and other tables are ignored.
pub fn parse_resources_toml(text: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut in_resources = true;
    let mut in_resource_table = false;
    let mut pending: Option<(Option<String>, Vec<String>)> = None;
    let flush = |pending: &mut Option<(Option<String>, Vec<String>)>,
                 out: &mut Vec<(String, Vec<String>)>| {
        if let Some((Some(name), paths)) = pending.take() {
            if !paths.is_empty() {
                out.push((name, paths));
            }
        }
    };
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let table = line.trim_matches(|c| c == '[' || c == ']').trim();
            flush(&mut pending, &mut out);
            in_resource_table = line.starts_with("[[") && table == "resource";
            if in_resource_table {
                pending = Some((None, Vec::new()));
            }
            in_resources = table == "resources";
            continue;
        }
        if !in_resources && !in_resource_table {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"').to_string();
        let value = value.trim();
        let patterns: Vec<String> =
            if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                inner
                    .split(',')
                    .map(|s| s.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                vec![value.trim_matches(|c| c == '"' || c == '\'').to_string()]
            };
        if in_resource_table {
            if let Some(p) = pending.as_mut() {
                match key.as_str() {
                    "name" => p.0 = patterns.first().cloned(),
                    "paths" => p.1 = patterns,
                    _ => {}
                }
            }
            continue;
        }
        if !key.is_empty() && !patterns.is_empty() {
            out.push((key, patterns));
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Glob match over `/`-separated paths: `*` matches within a segment, `**`
/// matches across segments, `?` matches one character.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn segs(s: &str) -> Vec<&str> {
        s.split('/').filter(|s| !s.is_empty()).collect()
    }
    fn seg_match(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => seg_match(&p[1..], s) || (!s.is_empty() && seg_match(p, &s[1..])),
            (Some(b'?'), Some(_)) => seg_match(&p[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => seg_match(&p[1..], &s[1..]),
            _ => false,
        }
    }
    fn walk(p: &[&str], s: &[&str]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(&"**") => (0..=s.len()).any(|i| walk(&p[1..], &s[i..])),
            Some(seg) => {
                !s.is_empty()
                    && seg_match(seg.as_bytes(), s[0].as_bytes())
                    && walk(&p[1..], &s[1..])
            }
        }
    }
    walk(&segs(pattern), &segs(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("migrations/*", "migrations/0001.sql"));
        assert!(!glob_match("migrations/*", "migrations/a/0001.sql"));
        assert!(glob_match("migrations/**", "migrations/a/0001.sql"));
        assert!(glob_match("**/*.proto", "a/b/c.proto"));
        assert!(glob_match("*.toml", "Cargo.toml"));
        assert!(!glob_match("*.toml", "x/Cargo.toml"));
        assert!(glob_match("db/schema.sql", "db/schema.sql"));
    }

    #[test]
    fn resources_toml_subset() {
        let text = "# comment\n[resources]\nschema = [\"db/schema.sql\", \"migrations/*\"]\nproto = \"**/*.proto\"\n[other]\nx = \"y\"\n";
        let rules = parse_resources_toml(text);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].0, "schema");
        assert_eq!(rules[0].1, vec!["db/schema.sql", "migrations/*"]);
        assert_eq!(rules[1].1, vec!["**/*.proto"]);
    }

    #[test]
    fn resources_toml_resource_tables() {
        // The §6.2 item 7 schema: `[[resource]]` with `name` and `paths`.
        let text = "[[resource]]\nname = \"schema\"\npaths = [\"migrations/*.sql\"]\n\n[[resource]]\nname = \"proto\"\npaths = [\"**/*.proto\", \"api/*.json\"]\n";
        let rules = parse_resources_toml(text);
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[0],
            ("schema".to_string(), vec!["migrations/*.sql".to_string()])
        );
        assert_eq!(rules[1].0, "proto");
        assert_eq!(rules[1].1, vec!["**/*.proto", "api/*.json"]);
    }

    #[test]
    fn paths_and_add_specs() {
        assert!(validate_path("a/b c/d.txt").is_ok());
        assert!(validate_path("").is_err());
        assert!(validate_path("a//b").is_err());
        assert!(validate_path("../x").is_err());
        assert!(validate_path("a/./b").is_err());
        assert!(validate_path(".GIT/config").is_err());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f=1");
        std::fs::write(&file, b"x").unwrap();
        let spec = format!("k=v.txt={}", file.display());
        let (p, f) = split_add_spec(&spec).unwrap();
        assert_eq!(p, "k=v.txt");
        assert_eq!(f, file.to_str().unwrap());
        assert_eq!(split_add_spec("a=/no/such").unwrap(), ("a", "/no/such"));
        assert!(split_add_spec("nope").is_err());
    }

    #[test]
    fn json_spec() {
        let (files, deletes) =
            parse_json_spec(r#"{"files":[{"path":"a.txt","content":"hi"},{"path":"b","mode":"100755","base64":"Zm8="}],"deletes":["c"]}"#)
                .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].bytes, b"hi");
        assert_eq!(files[1].mode, "100755");
        assert_eq!(files[1].bytes, b"fo");
        assert_eq!(deletes, vec!["c"]);
    }
}
