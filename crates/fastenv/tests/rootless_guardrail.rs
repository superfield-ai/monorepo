// rootless_guardrail.rs — the source scan that keeps privileged calls out of
// fastenv core.
//
// Canonical docs:
//   - crates/fastenv/docs/prd.md section 0.1 (RL-2 amended, RL-3, RL-4, N-1)
//     and section 0.2 (privileged features, redesign-pending)
//   - crates/fastenv/docs/redesign-architecture.md section 3
//
// It walks every .rs file under crates/fastenv/src, so a new file is covered
// without an edit here. Optional `fastenv-ext-*` crates live outside that
// tree and are not scanned (prd.md RL-9). Comments are ignored. Three rules:
//
//   1. Only the fastenv-ns launcher (src/ns/, src/bin/fastenv-ns.rs) calls
//      mount, umount, setns, unshare, pivot_root, mknod, or names a CLONE_NEW
//      flag. src/rootless_guardrail.rs is exempt: its probes make those calls
//      on purpose, under the kill filter, as defeat runs.
//   2. No file runs sudo, tc, ip, or crun. A privileged feature that prd.md
//      section 0.2 lists as redesign-pending keeps a named entry in
//      `PENDING`. An entry with no matching call fails too, so the list only
//      shrinks.
//   3. No non-test code reads its capability sets (CapEff, CapPrm, CapAmb,
//      CapInh, CapBnd, capget) to gate behavior.
//
// The seccomp run of the unit suite lives in src/rootless_guardrail.rs.
//
// Defeat runs: the `*_is_caught` tests feed the scanner a planted call. By
// hand, add `unsafe { libc::mount(..) }` to src/fork.rs and
// `scan_finds_no_namespace_call_outside_fastenv_ns` fails, naming the line.

use std::path::{Path, PathBuf};

/// Calls that only fastenv-ns may make, matched as a whole word before `(`.
const NAMESPACE_FNS: &[&str] = &[
    "mount",
    "umount",
    "umount2",
    "unmount",
    "setns",
    "unshare",
    "pivot_root",
    "mknod",
    "mknodat",
    "fsopen",
    "fsmount",
    "fsconfig",
    "fspick",
    "move_mount",
    "open_tree",
    "mount_setattr",
];

/// Names that only a namespace or mount call needs, matched as a prefix of a
/// whole identifier path.
const NAMESPACE_NAMES: &[&str] = &[
    "CLONE_NEW",
    "SYS_mount",
    "SYS_umount",
    "SYS_setns",
    "SYS_unshare",
    "SYS_pivot_root",
    "SYS_mknod",
    "SYS_fsopen",
    "SYS_fsmount",
    "SYS_move_mount",
    "SYS_open_tree",
    "rustix::mount",
    "MountFlags",
];

/// Files allowed to make namespace calls (rule 1).
const NAMESPACE_OWNERS: &[&str] = &["src/ns/", "src/bin/fastenv-ns.rs"];

/// The guardrail's own probes (rule 1 exemption).
const GUARDRAIL_PROBES: &str = "src/rootless_guardrail.rs";

/// Programs fastenv never runs (prd.md N-1, RL-4).
const PRIVILEGED_TOOLS: &[&str] = &["sudo", "tc", "ip", "crun"];

/// Redesign-pending privileged features (prd.md section 0.2) that still run a
/// privileged tool: (file, tool, row of section 0.2). Remove an entry when
/// its feature is rebuilt, moved to `fastenv-ext-*`, or removed.
const PENDING: &[(&str, &str, &str)] = &[
    ("src/container_runtime.rs", "crun", "crun exec"),
    ("src/doctor.rs", "crun", "crun exec"),
    ("src/main.rs", "crun", "crun exec (doctor --crun-path)"),
    ("src/guest_harness.rs", "crun", "Firecracker project VM"),
    ("src/bench.rs", "crun", "Firecracker project VM"),
    ("src/host_ebpf.rs", "tc", "eBPF, host and guest"),
];

/// Names that read a capability set.
const CAP_READS: &[&str] = &["CapEff", "CapPrm", "CapAmb", "CapInh", "CapBnd", "capget"];

/// Generated seccomp allow-list data, moved from melt-runtime by fastenv-launcher-from-melt. Each string
/// literal there is a syscall name the filter lets a job make, such as "capget": data, never a call fastenv
/// makes. The capability scan skips the string literals of these files only. An identifier in them, such as a
/// planted `capget(..)` call, is still caught (`a_capget_call_in_filter_data_is_still_caught`).
const SECCOMP_FILTER_DATA: &[&str] = &["src/launcher/seccomp_profile.rs"];

// ── Lexer ────────────────────────────────────────────────────────────────

/// A source file with comments blanked and string contents lifted out.
struct Lexed {
    /// The code, same length and lines as the source. Comments and the
    /// contents of string literals are spaces; the quotes stay.
    code: String,
    /// Each string literal: byte offset of its opening quote in `code`, and
    /// its contents.
    strings: Vec<(usize, String)>,
}

fn lex(src: &str) -> Lexed {
    let b = src.as_bytes();
    let mut code = Vec::with_capacity(b.len());
    let mut strings = Vec::new();
    let blank = |c: u8| if c == b'\n' { b'\n' } else { b' ' };
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        // Line comment.
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                code.push(b' ');
                i += 1;
            }
            continue;
        }
        // Block comment, nested.
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    code.extend_from_slice(b"  ");
                    i += 2;
                } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    code.extend_from_slice(b"  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    code.push(blank(b[i]));
                    i += 1;
                }
            }
            continue;
        }
        // Raw string: r"..", r#".."#, br#".."#.
        let ident_before = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        let raw_at = if c == b'r' {
            Some(i + 1)
        } else if c == b'b' && b.get(i + 1) == Some(&b'r') {
            Some(i + 2)
        } else {
            None
        };
        if let (false, Some(mut j)) = (ident_before, raw_at) {
            let mut hashes = 0;
            while b.get(j) == Some(&b'#') {
                hashes += 1;
                j += 1;
            }
            if b.get(j) == Some(&b'"') {
                code.extend(std::iter::repeat_n(b' ', j - i));
                let open = code.len();
                code.push(b'"');
                let start = j + 1;
                let mut k = start;
                let close = loop {
                    if k >= b.len() {
                        break b.len();
                    }
                    if b[k] == b'"'
                        && b[k + 1..]
                            .iter()
                            .take(hashes)
                            .filter(|&&h| h == b'#')
                            .count()
                            == hashes
                    {
                        break k;
                    }
                    k += 1;
                };
                strings.push((open, src[start..close].to_owned()));
                code.extend(b[start..close].iter().map(|&x| blank(x)));
                let end = (close + 1 + hashes).min(b.len());
                code.extend(std::iter::repeat_n(b' ', end - close));
                i = end;
                continue;
            }
        }
        // Plain string (and b"..").
        if c == b'"' {
            let open = code.len();
            code.push(b'"');
            let start = i + 1;
            let mut k = start;
            while k < b.len() && b[k] != b'"' {
                k += if b[k] == b'\\' { 2 } else { 1 };
            }
            let close = k.min(b.len());
            strings.push((open, src[start..close].to_owned()));
            code.extend(b[start..close].iter().map(|&x| blank(x)));
            if close < b.len() {
                code.push(b'"');
            }
            i = close + 1;
            continue;
        }
        // Char literal, not a lifetime: 'x', '\n', '\'', '"'.
        if c == b'\'' {
            let len = if b.get(i + 1) == Some(&b'\\') {
                // Skip the escaped char, so '\'' ends at its last quote.
                b.get(i + 3..)
                    .and_then(|r| r.iter().position(|&x| x == b'\''))
                    .map(|p| p + 4)
            } else if b.get(i + 2) == Some(&b'\'') {
                Some(3)
            } else {
                None
            };
            if let Some(len) = len {
                code.push(b'\'');
                code.extend(std::iter::repeat_n(b' ', len - 2));
                code.push(b'\'');
                i += len;
                continue;
            }
        }
        code.push(c);
        i += 1;
    }
    Lexed {
        code: String::from_utf8(code).expect("lexer keeps utf-8 boundaries"),
        strings,
    }
}

fn line_of(code: &str, at: usize) -> usize {
    code[..at].matches('\n').count() + 1
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Byte offsets where `word` appears in `code` as a whole identifier.
fn word_at(code: &str, word: &str) -> Vec<usize> {
    let b = code.as_bytes();
    code.match_indices(word)
        .map(|(at, _)| at)
        .filter(|&at| at == 0 || !is_ident(b[at - 1]))
        .filter(|&at| b.get(at + word.len()).is_none_or(|&c| !is_ident(c)))
        .collect()
}

/// Byte offsets where `prefix` starts an identifier path (`CLONE_NEW` in
/// `CLONE_NEWUSER`, `rustix::mount` in `rustix::mount::mount`).
fn prefix_at(code: &str, prefix: &str) -> Vec<usize> {
    let b = code.as_bytes();
    code.match_indices(prefix)
        .map(|(at, _)| at)
        .filter(|&at| at == 0 || !is_ident(b[at - 1]))
        .collect()
}

// ── Rules ────────────────────────────────────────────────────────────────

/// Rule 1: namespace calls and names, as (line, what).
fn namespace_hits(src: &str) -> Vec<(usize, String)> {
    let lx = lex(src);
    let code = &lx.code;
    let mut hits = Vec::new();
    for f in NAMESPACE_FNS {
        for at in word_at(code, f) {
            let rest = code[at + f.len()..].trim_start();
            if rest.starts_with('(') {
                hits.push((line_of(code, at), format!("{f}(..)")));
            }
        }
    }
    for n in NAMESPACE_NAMES {
        for at in prefix_at(code, n) {
            hits.push((line_of(code, at), (*n).to_owned()));
        }
    }
    hits.sort();
    hits.dedup();
    hits
}

/// The program a string literal names, if it is one of `PRIVILEGED_TOOLS`:
/// the bare name, an absolute path to it, or a command line that starts
/// with it.
fn tool_named(lit: &str) -> Option<&'static str> {
    let first = lit.split_whitespace().next()?;
    let base = first.rsplit('/').next().unwrap_or(first);
    let tool = PRIVILEGED_TOOLS.iter().find(|t| **t == base)?;
    let bare = lit == *tool;
    let path = first.starts_with('/') && first.ends_with(&format!("/{tool}"));
    let cmdline = first == *tool && lit.len() > tool.len();
    (bare || path || cmdline).then_some(tool)
}

/// Rule 2: privileged tools run, as (line, tool). A bare name counts only as
/// the program of `Command::new`; `"crun"` as a label does not run it.
fn tool_hits(src: &str) -> Vec<(usize, &'static str)> {
    let lx = lex(src);
    let mut hits = Vec::new();
    for (at, lit) in &lx.strings {
        let Some(tool) = tool_named(lit) else {
            continue;
        };
        let before = lx.code[..*at].trim_end();
        let spawned = before.ends_with("Command::new(");
        if lit != tool || spawned {
            hits.push((line_of(&lx.code, *at), tool));
        }
    }
    hits
}

/// Byte ranges of `#[cfg(test)]` items: the attribute through the matching
/// close brace of the item it gates.
fn test_ranges(code: &str) -> Vec<(usize, usize)> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    for (at, _) in code.match_indices("#[cfg(test)]") {
        let Some(open) = code[at..].find('{').map(|o| at + o) else {
            continue;
        };
        let mut depth = 0;
        let mut end = b.len();
        for (k, &c) in b.iter().enumerate().skip(open) {
            match c {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = k + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push((at, end));
    }
    out
}

/// Rule 3: capability reads in non-test code, as (line, name). Names are
/// matched in code and in string literals (`"CapEff:"`).
fn cap_hits(src: &str) -> Vec<(usize, String)> {
    cap_hits_with(src, true)
}

/// The capability reads of `src`. With `strings` false, string literals are not read (filter data).
fn cap_hits_with(src: &str, strings: bool) -> Vec<(usize, String)> {
    let lx = lex(src);
    let tests = test_ranges(&lx.code);
    let in_test = |at: usize| tests.iter().any(|&(s, e)| s <= at && at < e);
    let mut hits = Vec::new();
    for name in CAP_READS {
        for at in word_at(&lx.code, name) {
            if !in_test(at) {
                hits.push((line_of(&lx.code, at), (*name).to_owned()));
            }
        }
        for (at, lit) in &lx.strings {
            if strings && lit.contains(name) && !in_test(*at) {
                hits.push((line_of(&lx.code, *at), (*name).to_owned()));
            }
        }
    }
    hits
}

// ── The tree ─────────────────────────────────────────────────────────────

fn crate_root() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

/// Every .rs file under src, as (path relative to the crate, contents).
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).expect("read src dir") {
            let p = e.expect("dir entry").path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let root = crate_root();
    let mut files = Vec::new();
    walk(&root.join("src"), &mut files);
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let src = std::fs::read_to_string(&p).expect("read source");
            (rel, src)
        })
        .collect()
}

// ── The guardrail on the tree ────────────────────────────────────────────

#[test]
fn the_scan_covers_core_and_skips_fastenv_ext_crates() {
    let files = sources();
    let names: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    assert!(names.len() > 30, "scan saw only {} files", names.len());
    for must in ["src/lib.rs", "src/exec.rs", "src/grant.rs", "src/ns/mod.rs"] {
        assert!(names.contains(&must), "scan missed {must}");
    }
    assert!(names.iter().all(|p| p.starts_with("src/")));
    assert!(names.iter().all(|p| !p.contains("fastenv-ext-")));
}

#[test]
fn scan_finds_no_namespace_call_outside_fastenv_ns() {
    let mut bad = Vec::new();
    let mut owners_hit = false;
    for (path, src) in sources() {
        let hits = namespace_hits(&src);
        if NAMESPACE_OWNERS.iter().any(|o| path.starts_with(o)) {
            owners_hit |= !hits.is_empty();
            continue;
        }
        if path == GUARDRAIL_PROBES {
            continue;
        }
        bad.extend(hits.into_iter().map(|(l, w)| format!("{path}:{l}: {w}")));
    }
    assert!(
        bad.is_empty(),
        "only fastenv-ns (src/ns/, src/bin/fastenv-ns.rs) may make namespace \
         or mount calls (prd.md RL-2, RL-3):\n{}",
        bad.join("\n")
    );
    // The scanner must still see the launcher's own calls, or it sees nothing.
    assert!(
        owners_hit,
        "the scan found no namespace call even in fastenv-ns"
    );
}

#[test]
fn scan_finds_no_privileged_tool_outside_the_pending_list() {
    let mut bad = Vec::new();
    let mut used = vec![false; PENDING.len()];
    for (path, src) in sources() {
        for (line, tool) in tool_hits(&src) {
            match PENDING
                .iter()
                .position(|(f, t, _)| *f == path && *t == tool)
            {
                Some(k) => used[k] = true,
                None => bad.push(format!("{path}:{line}: runs {tool}")),
            }
        }
    }
    assert!(
        bad.is_empty(),
        "fastenv never runs sudo, tc, ip, or crun (prd.md N-1, RL-4). Only a \
         redesign-pending feature of prd.md section 0.2 may, by a PENDING entry:\n{}",
        bad.join("\n")
    );
    let stale: Vec<String> = PENDING
        .iter()
        .zip(&used)
        .filter(|(_, u)| !**u)
        .map(|((f, t, row), _)| format!("{f} ({t}, {row})"))
        .collect();
    assert!(
        stale.is_empty(),
        "PENDING entries with no matching call; remove them so the list only \
         shrinks:\n{}",
        stale.join("\n")
    );
}

#[test]
fn scan_finds_no_capability_read_in_non_test_code() {
    let mut bad = Vec::new();
    let mut data_needs_exemption = vec![false; SECCOMP_FILTER_DATA.len()];
    for (path, src) in sources() {
        let filter_data = SECCOMP_FILTER_DATA.iter().position(|f| *f == path);
        if let Some(k) = filter_data {
            data_needs_exemption[k] = !cap_hits(&src).is_empty();
        }
        bad.extend(
            cap_hits_with(&src, filter_data.is_none())
                .into_iter()
                .map(|(l, n)| format!("{path}:{l}: reads {n}")),
        );
    }
    let stale: Vec<&str> = SECCOMP_FILTER_DATA
        .iter()
        .zip(&data_needs_exemption)
        .filter(|(_, needed)| !**needed)
        .map(|(f, _)| *f)
        .collect();
    assert!(
        stale.is_empty(),
        "SECCOMP_FILTER_DATA entries that are gone or name no capability call; remove them:\n{}",
        stale.join("\n")
    );
    assert!(
        bad.is_empty(),
        "fastenv never reads its capability sets to gate behavior (prd.md RL-2):\n{}",
        bad.join("\n")
    );
}

// ── Defeat runs: planted calls are caught ────────────────────────────────

#[test]
fn a_planted_mount_call_is_caught() {
    let src = "fn f() {\n    let r = unsafe { libc::mount(a, b, c, 0, d) };\n}\n";
    assert_eq!(namespace_hits(src), vec![(2, "mount(..)".to_owned())]);
}

#[test]
fn a_planted_setns_unshare_or_clone_new_is_caught() {
    let src = "fn f() {\n    nix::sched::setns(fd, x);\n    libc::unshare(libc::CLONE_NEWUSER);\n    rustix::mount::mount_bind(a, b);\n}\n";
    let hits = namespace_hits(src);
    let found: Vec<&str> = hits.iter().map(|(_, w)| w.as_str()).collect();
    assert!(found.contains(&"setns(..)"), "{hits:?}");
    assert!(found.contains(&"unshare(..)"), "{hits:?}");
    assert!(found.contains(&"CLONE_NEW"), "{hits:?}");
    assert!(found.contains(&"rustix::mount"), "{hits:?}");
}

#[test]
fn namespace_words_in_comments_strings_and_longer_names_are_not_calls() {
    let src = r##"
// mount(2) is fastenv-ns only; unshare(CLONE_NEWNS) too.
/* setns( */
fn f() {
    let s = "mount(";
    let r = r#"umount2( CLONE_NEWUSER"#;
    let c = '"';
    remount(x);
    mount_path(y);
    self.unmounted(z);
}
"##;
    assert_eq!(namespace_hits(src), vec![]);
}

#[test]
fn a_planted_privileged_tool_is_caught() {
    let src = r#"
fn f() {
    Command::new("sudo").arg("ip").status();
    Command::new( "tc" ).status();
    let p = PathBuf::from("/usr/sbin/ip");
    let c = "crun run --bundle x";
}
"#;
    let tools: Vec<&str> = tool_hits(src).into_iter().map(|(_, t)| t).collect();
    assert_eq!(tools, vec!["sudo", "tc", "ip", "crun"]);
}

#[test]
fn a_tool_name_as_a_label_or_a_word_is_not_a_run() {
    let src = r#"
fn f() {
    let backend = "crun";
    if parts[0] != "tc" {}
    let k = "ip address";
    let m = "tcp";
    // Command::new("sudo")
}
"#;
    // "ip address" starts with the tool, so it counts: a command line.
    let tools: Vec<&str> = tool_hits(src).into_iter().map(|(_, t)| t).collect();
    assert_eq!(tools, vec!["ip"]);
}

#[test]
fn a_capget_call_in_filter_data_is_still_caught() {
    let src = r#"
pub(crate) const ALLOW: &[(&str, i64)] = &[("capget", 125), ("capset", 126)];
fn gate() -> bool {
    unsafe { capget(&mut h, &mut d) } == 0
}
"#;
    assert_eq!(cap_hits_with(src, false), vec![(4, "capget".to_owned())]);
    assert_eq!(
        cap_hits(src).len(),
        2,
        "without the exemption the data is a hit too"
    );
}

#[test]
fn a_planted_capability_read_is_caught_outside_tests_only() {
    let src = r#"
fn gate() -> bool {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    s.lines().any(|l| l.starts_with("CapEff:"))
}
#[cfg(test)]
mod tests {
    fn cap_eff() { let _ = "CapEff:"; }
}
"#;
    assert_eq!(cap_hits(src), vec![(4, "CapEff".to_owned())]);
}
