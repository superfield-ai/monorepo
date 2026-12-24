//! Three-way merge of a file as a sequence of lines or of Rust tokens, with
//! the output spliced by byte span so one side's formatting survives.
//!
//! This is the structural rung of the CLI path's ladder
//! (`docs/whitepaper.md`, "The merge paths as built") for the
//! taxonomy rows git flags although the edits are independent
//! (`docs/merge-conflict-taxonomy.md` A1, A3, A5 to A10, D1, D4): adjacent
//! edits, a reformat beside a value change, a trailing newline, CRLF
//! normalisation, identical deletions with a neighbouring edit, a rename plus
//! an edit inside the renamed file.
//!
//! How it works. Each side's edits against the base are computed as hunks
//! over the sequence (lines first, then Rust tokens from tree-sitter). Hunks
//! both sides made identically count once. Two hunks that touch the same
//! sequence range are a conflict, with one exception: a pure deletion one side
//! made inside a hunk of the other, where the other side also dropped those
//! items, is subsumed. If nothing conflicts, the side with more hunks is the
//! host: its text is kept and the other side's hunks are spliced into it at
//! the byte spans of the corresponding items. Nothing is reformatted.
//!
//! Nothing here reads the repository. `projection_git.rs` feeds it blobs.

use std::collections::BTreeSet;
use std::ops::Range;

use tree_sitter::{Node, Parser};

use crate::ast_equivalence::ATOMIC_NODE_TYPES;

/// One item of a sequence: its equality key and where it sits in the source.
#[derive(Debug, Clone)]
pub struct Item {
    /// Equality key: the line itself, or `kind:text` for a token.
    pub key: String,
    /// The tree-sitter node kind for a token, `line` for a line.
    pub kind: String,
    pub span: Range<usize>,
}

impl Item {
    fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.span.clone()]
    }
}

/// `base[bs..be)` becomes `derived[ds..de)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub bs: usize,
    pub be: usize,
    pub ds: usize,
    pub de: usize,
}

impl Edit {
    fn is_insertion(&self) -> bool {
        self.bs == self.be
    }
    fn is_deletion(&self) -> bool {
        self.ds == self.de
    }
}

/// The granularity a merge runs at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Lines,
    RustTokens,
}

/// Largest `n * m` the LCS table may reach after the common prefix and
/// suffix are stripped. Above it the merge declines rather than grows.
const MAX_TABLE: usize = 16_000_000;

// ── Sequences ───────────────────────────────────────────────────────────────

/// Lines with their terminators. A final line without a terminator is a
/// distinct item from the same text with one.
pub fn lines(src: &str) -> Vec<Item> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = src.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            out.push(Item {
                key: src[start..=i].to_string(),
                kind: "line".into(),
                span: start..i + 1,
            });
            start = i + 1;
        }
    }
    if start < src.len() {
        out.push(Item {
            key: src[start..].to_string(),
            kind: "line".into(),
            span: start..src.len(),
        });
    }
    out
}

/// The leaf tokens of a Rust source with byte spans, or `None` when the
/// parse has errors. Mirrors `ast_equivalence::tokenize` in what counts as a
/// token (atomic literals and comments stay whole).
pub fn rust_tokens(src: &str) -> Option<Vec<Item>> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(src, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut out = Vec::new();
    collect(tree.root_node(), src, &mut out);
    Some(out)
}

fn collect(node: Node, src: &str, out: &mut Vec<Item>) {
    let kind = node.kind();
    if node.child_count() == 0 || ATOMIC_NODE_TYPES.contains(&kind) {
        let span = node.byte_range();
        if span.is_empty() {
            return;
        }
        let text = &src[span.clone()];
        out.push(Item {
            key: format!("{kind}:{text}"),
            kind: kind.to_string(),
            span,
        });
        return;
    }
    for i in 0..node.child_count() as u32 {
        if let Some(child) = node.child(i) {
            collect(child, src, out);
        }
    }
}

/// Token kinds that name a symbol in tree-sitter's Rust grammar.
pub fn is_ident_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier" | "field_identifier" | "type_identifier" | "shorthand_field_identifier"
    )
}

/// The symbol renames a side made, read off its token edits: every edit that
/// swaps one identifier for another, kept when the old name occurs nowhere in
/// the side's version of any file in `pairs` (so it was renamed everywhere,
/// not added beside). `pairs` holds `(old source, new source)` per changed
/// Rust file.
pub fn detect_renames(pairs: &[(String, String)]) -> Vec<(String, String)> {
    use std::collections::BTreeMap;
    let mut cands: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut present: BTreeSet<String> = BTreeSet::new();
    for (old, new) in pairs {
        let (Some(ot), Some(nt)) = (rust_tokens(old), rust_tokens(new)) else {
            continue;
        };
        for it in &nt {
            if is_ident_kind(&it.kind) {
                present.insert(new[it.span.clone()].to_string());
            }
        }
        let Some(edits) = diff(&ot, &nt) else {
            continue;
        };
        for e in edits {
            if e.be - e.bs != 1 || e.de - e.ds != 1 {
                continue;
            }
            let (o, n) = (&ot[e.bs], &nt[e.ds]);
            if !is_ident_kind(&o.kind) || !is_ident_kind(&n.kind) {
                continue;
            }
            let (on, nn) = (
                old[o.span.clone()].to_string(),
                new[n.span.clone()].to_string(),
            );
            if on != nn {
                cands.entry(on).or_default().insert(nn);
            }
        }
    }
    cands
        .into_iter()
        .filter(|(old, news)| news.len() == 1 && !present.contains(old))
        .map(|(old, news)| (old, news.into_iter().next().unwrap_or_default()))
        .collect()
}

/// Apply symbol renames to a Rust source by token, leaving strings and
/// comments alone. `None` when the source does not parse; `Some(src)`
/// unchanged when nothing matched.
pub fn rename_identifiers(src: &str, renames: &[(String, String)]) -> Option<String> {
    let tokens = rust_tokens(src)?;
    let mut out = src.to_string();
    for it in tokens.iter().rev() {
        if !is_ident_kind(&it.kind) {
            continue;
        }
        let text = &src[it.span.clone()];
        if let Some((_, new)) = renames.iter().find(|(old, _)| old == text) {
            out.replace_range(it.span.clone(), new);
        }
    }
    Some(out)
}

// ── Diff ────────────────────────────────────────────────────────────────────

/// The edits that turn `base` into `derived`, as maximal runs of non-equal
/// steps on a longest common subsequence. `None` when the inputs are too
/// large to table.
pub fn diff(base: &[Item], derived: &[Item]) -> Option<Vec<Edit>> {
    let n = base.len();
    let m = derived.len();
    let mut pre = 0usize;
    while pre < n && pre < m && base[pre].key == derived[pre].key {
        pre += 1;
    }
    let mut suf = 0usize;
    while suf < n - pre && suf < m - pre && base[n - 1 - suf].key == derived[m - 1 - suf].key {
        suf += 1;
    }
    let bn = n - pre - suf;
    let dn = m - pre - suf;
    let mut edits = Vec::new();
    if bn == 0 && dn == 0 {
        return Some(edits);
    }
    if bn == 0 || dn == 0 {
        edits.push(Edit {
            bs: pre,
            be: pre + bn,
            ds: pre,
            de: pre + dn,
        });
        return Some(edits);
    }
    if bn.checked_mul(dn)? > MAX_TABLE {
        return None;
    }
    let b = &base[pre..pre + bn];
    let d = &derived[pre..pre + dn];
    // l[i][j] = LCS length of b[i..] and d[j..].
    let w = dn + 1;
    let mut l = vec![0u32; (bn + 1) * w];
    for i in (0..bn).rev() {
        for j in (0..dn).rev() {
            l[i * w + j] = if b[i].key == d[j].key {
                l[(i + 1) * w + j + 1] + 1
            } else {
                l[(i + 1) * w + j].max(l[i * w + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0usize, 0usize);
    let mut open: Option<Edit> = None;
    while i < bn || j < dn {
        let equal = i < bn && j < dn && b[i].key == d[j].key;
        if equal {
            if let Some(e) = open.take() {
                edits.push(e);
            }
            i += 1;
            j += 1;
            continue;
        }
        let take_base = j >= dn || (i < bn && l[(i + 1) * w + j] >= l[i * w + j + 1]);
        let e = open.get_or_insert(Edit {
            bs: pre + i,
            be: pre + i,
            ds: pre + j,
            de: pre + j,
        });
        if take_base {
            i += 1;
            e.be = pre + i;
        } else {
            j += 1;
            e.de = pre + j;
        }
    }
    if let Some(e) = open {
        edits.push(e);
    }
    Some(edits)
}

// ── Comments ────────────────────────────────────────────────────────────────

/// A Rust source as its code tokens and the plain comments between them.
/// `gaps[i]` holds the comments before `code[i]`, and the last gap ends the file.
struct Cut {
    code: Vec<Item>,
    gaps: Vec<Vec<Item>>,
}

fn cut(src: &str) -> Option<Cut> {
    let (mut code, mut gaps) = (Vec::new(), vec![Vec::new()]);
    for mut item in rust_tokens(src)? {
        // The grammar puts the line end inside a doc comment's node.
        item.span.end = item.span.start + item.text(src).trim_end().len();
        item.key = format!("{}:{}", item.kind, item.text(src));
        if crate::ast_equivalence::is_plain_comment(&item.kind, item.text(src)) {
            gaps.last_mut()?.push(item);
        } else {
            code.push(item);
            gaps.push(Vec::new());
        }
    }
    Some(Cut { code, gaps })
}

fn keys(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.key.as_str()).collect()
}

/// Whether only spaces stand between `at` and the start of its line.
fn starts_line(src: &str, at: usize) -> bool {
    let before = src[..at].trim_end_matches([' ', '\t']);
    before.is_empty() || before.ends_with('\n')
}

/// The gaps of `host` where the comments of the base gap `gap` can sit now.
fn landing_gaps(edits: &[Edit], gap: usize) -> std::ops::RangeInclusive<usize> {
    let mut shift = (0usize, 0usize);
    for e in edits {
        if e.bs <= gap && gap <= e.be {
            return e.ds..=e.de;
        }
        if e.be < gap {
            shift = (e.be, e.de);
        }
    }
    let at = shift.1 + (gap - shift.0);
    at..=at
}

/// Apply the comment edits of `trivia` to `host` (taxonomy A7). `trivia` has the
/// code tokens of `base`, and `host` changed the code. `None` when one comment
/// edit has no sure place in `host`, or when `host` edited that comment too. The
/// result is parsed again: it has the code of `host` and every comment.
pub fn splice_comments(base: &str, trivia: &str, host: &str) -> Option<String> {
    let (b, t, h) = (cut(base)?, cut(trivia)?, cut(host)?);
    if keys(&b.code) != keys(&t.code) {
        return None;
    }
    let edits = diff(&b.code, &h.code)?;
    let mut want: Vec<Vec<&str>> = h.gaps.iter().map(|g| keys(g)).collect();
    let mut used = BTreeSet::new();
    let mut splices: Vec<(Range<usize>, String)> = Vec::new();
    for (gap, (old, new)) in b.gaps.iter().zip(&t.gaps).enumerate() {
        let (old_keys, new_keys) = (keys(old), keys(new));
        if old_keys == new_keys {
            continue;
        }
        let mut places = landing_gaps(&edits, gap);
        let at = if old.is_empty() {
            // A new comment belongs to both of its neighbours, so both must still be there.
            (places.start() == places.end()).then_some(*places.start())?
        } else {
            let holds = |g: &usize| keys(&h.gaps[*g]) == old_keys;
            let first = places.find(holds)?;
            if places.any(|g| holds(&g)) {
                return None;
            }
            first
        };
        if !used.insert(at) {
            return None;
        }
        let there = &h.gaps[at];
        if old.is_empty() && !there.is_empty() {
            if keys(there) == new_keys {
                continue; // Both sides added it.
            }
            return None;
        }
        let next = |c: &Cut, src: &str, g: usize| c.code.get(g).map_or(src.len(), |i| i.span.start);
        splices.push(match (there.first(), new.first()) {
            (Some(first), Some(from)) => (
                first.span.start..there.last()?.span.end,
                trivia[from.span.start..new.last()?.span.end].to_string(),
            ),
            (Some(first), None) => {
                let (start, end) = (first.span.start, there.last()?.span.end);
                if starts_line(host, start) {
                    (start..next(&h, host, at), String::new())
                } else {
                    let start = host[..start].trim_end_matches([' ', '\t']).len();
                    (start..end, String::new())
                }
            }
            (None, Some(from)) if starts_line(trivia, from.span.start) => {
                let to = next(&h, host, at);
                let text = &trivia[from.span.start..next(&t, trivia, gap)];
                let line_end = if starts_line(host, to) { "" } else { "\n" };
                (to..to, format!("{line_end}{text}"))
            }
            (None, Some(_)) => {
                // It trails a token on the token's own line.
                let end_before = |c: &Cut, g: usize| Some(c.code[g.checked_sub(1)?].span.end);
                let to = end_before(&h, at)?;
                let text = &trivia[end_before(&t, gap)?..new.last()?.span.end];
                (to..to, text.to_string())
            }
            (None, None) => return None,
        });
        want[at] = new_keys;
    }
    let mut out = host.to_string();
    splices.sort_by_key(|(range, _)| range.start);
    for (range, text) in splices.iter().rev() {
        out.replace_range(range.clone(), text);
    }
    let check = cut(&out)?;
    let kept = keys(&check.code) == keys(&h.code)
        && check.gaps.iter().map(|g| keys(g)).eq(want.iter().cloned());
    kept.then_some(out)
}

// ── Merge ───────────────────────────────────────────────────────────────────

/// Merge `a` and `b` over `base` at `level`. `Some(text)` when every edit of
/// one side can be spliced into the other without touching the same items.
pub fn merge(base: &str, a: &str, b: &str, level: Level) -> Option<String> {
    let (bi, ai, bbi) = match level {
        Level::Lines => (lines(base), lines(a), lines(b)),
        Level::RustTokens => (rust_tokens(base)?, rust_tokens(a)?, rust_tokens(b)?),
    };
    let ea = diff(&bi, &ai)?;
    let eb = diff(&bi, &bbi)?;
    // Which edits still need applying from each side: the ones the other
    // side did not make identically or subsume.
    let (keep_a, keep_b) = reconcile(&bi, &ai, &bbi, &ea, &eb, level)?;
    let pending_a = keep_a.iter().filter(|k| **k).count();
    let pending_b = keep_b.iter().filter(|k| **k).count();
    // The host keeps its text (which already holds every edit it made); the
    // guest's pending edits are spliced in. Mapping goes through the host's
    // full edit list, since its text reflects all of them. A side with
    // nothing pending that still differs from the base is a reformat: it
    // hosts, so its formatting survives.
    let a_hosts = match (pending_a, pending_b) {
        (0, 0) => true,
        (0, _) => a != base,
        (_, 0) => b == base,
        _ => pending_a >= pending_b,
    };
    let (host_src, host, host_edits, guest_src, guest, guest_edits, guest_is_a) = if a_hosts {
        (
            a,
            &ai,
            &ea,
            b,
            &bbi,
            eb.iter()
                .zip(&keep_b)
                .filter(|(_, k)| **k)
                .map(|(e, _)| e)
                .collect::<Vec<_>>(),
            false,
        )
    } else {
        (
            b,
            &bbi,
            &eb,
            a,
            &ai,
            ea.iter()
                .zip(&keep_a)
                .filter(|(_, k)| **k)
                .map(|(e, _)| e)
                .collect::<Vec<_>>(),
            true,
        )
    };
    // Items the host inserted, used to drop a `use` line both sides added.
    let host_added: BTreeSet<&str> = if level == Level::Lines {
        host_edits
            .iter()
            .flat_map(|e| host[e.ds..e.de].iter())
            .map(|it| it.key.trim())
            .collect()
    } else {
        BTreeSet::new()
    };
    let mut out = host_src.to_string();
    let mut plan: Vec<(usize, usize, Edit)> = Vec::new();
    for e in guest_edits {
        let (ms, me) = if e.is_insertion() {
            let p = map_index(host_edits, e.bs, Role::Insert { guest_is_a });
            (p, p)
        } else {
            (
                map_index(host_edits, e.bs, Role::Start),
                map_index(host_edits, e.be, Role::End),
            )
        };
        if ms > me || me > host.len() {
            return None;
        }
        plan.push((ms, me, e.clone()));
    }
    plan.sort_by_key(|x| std::cmp::Reverse((x.0, x.1)));
    for (ms, me, e) in plan {
        let kept: Vec<&Item> = guest[e.ds..e.de]
            .iter()
            .filter(|it| {
                !(level == Level::Lines
                    && is_use_line(&it.key)
                    && host_added.contains(it.key.trim()))
            })
            .collect();
        let tokens: String = match level {
            Level::Lines => kept.iter().map(|it| it.text(guest_src)).collect(),
            Level::RustTokens => match (kept.first(), kept.last()) {
                (Some(f), Some(l)) => guest_src[f.span.start..l.span.end].to_string(),
                _ => String::new(),
            },
        };
        if ms < me {
            // Replacement or deletion of host[ms..me).
            let (from, to) = if tokens.is_empty() {
                let from = if ms > 0 && level == Level::RustTokens {
                    host[ms - 1].span.end
                } else {
                    host[ms].span.start
                };
                (from, host[me - 1].span.end)
            } else {
                (host[ms].span.start, host[me - 1].span.end)
            };
            out.replace_range(from..to, &tokens);
            continue;
        }
        if tokens.is_empty() {
            continue;
        }
        // Insertion before host[ms], or at the end.
        let lead = match (level, kept.first()) {
            (Level::RustTokens, Some(f)) if e.ds > 0 => {
                &guest_src[guest[e.ds - 1].span.end..f.span.start]
            }
            _ => "",
        };
        let trail = match (level, kept.last()) {
            (Level::RustTokens, Some(l)) if e.de < guest.len() => {
                &guest_src[l.span.end..guest[e.de].span.start]
            }
            _ => "",
        };
        if ms == host.len() {
            let at = host.last().map(|it| it.span.end).unwrap_or(0);
            let sep = if level == Level::Lines && !out[..at].ends_with('\n') && at > 0 {
                "\n"
            } else {
                lead
            };
            out.insert_str(at, &format!("{sep}{tokens}"));
        } else if !trail.is_empty() || lead.is_empty() || ms == 0 {
            out.insert_str(host[ms].span.start, &format!("{tokens}{trail}"));
        } else {
            out.insert_str(host[ms - 1].span.end, &format!("{lead}{tokens}"));
        }
    }
    Some(out)
}

/// Drop every repeat of an identical `use ...;` line, keeping the first.
/// Two sides that each add the same import leave a file no Rust compiler
/// accepts (taxonomy B13). `None` when nothing repeats.
pub fn dedup_use_lines(text: &str) -> Option<String> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut out = String::with_capacity(text.len());
    let mut dropped = false;
    for it in lines(text) {
        let line = &text[it.span.clone()];
        if is_use_line(line) && !seen.insert(line.trim()) {
            dropped = true;
            continue;
        }
        out.push_str(line);
    }
    dropped.then_some(out)
}

fn is_use_line(line: &str) -> bool {
    let t = line.trim();
    (t.starts_with("use ") || t.starts_with("pub use ")) && t.ends_with(';')
}

/// For each side, which of its edits the other side still lacks: an edit both
/// sides made identically, or a pure deletion the other side subsumed, is
/// marked done on both. Refuses when any two edits touch the same range.
/// Two insertions at one point are a conflict for tokens; for lines they
/// concatenate, `a` first.
fn reconcile(
    base: &[Item],
    a: &[Item],
    b: &[Item],
    ea: &[Edit],
    eb: &[Edit],
    level: Level,
) -> Option<(Vec<bool>, Vec<bool>)> {
    let same = |x: &Edit, y: &Edit| {
        x.bs == y.bs
            && x.be == y.be
            && x.de - x.ds == y.de - y.ds
            && a[x.ds..x.de]
                .iter()
                .zip(b[y.ds..y.de].iter())
                .all(|(p, q)| p.key == q.key)
    };
    let mut keep_a = vec![true; ea.len()];
    let mut keep_b = vec![true; eb.len()];
    for (i, x) in ea.iter().enumerate() {
        for (j, y) in eb.iter().enumerate() {
            if same(x, y) {
                keep_a[i] = false;
                keep_b[j] = false;
                continue;
            }
            if !overlap(x, y) {
                continue;
            }
            if x.is_insertion() && y.is_insertion() && level == Level::Lines {
                continue;
            }
            if subsumed(base, y, x, &a[x.ds..x.de]) {
                keep_b[j] = false;
                continue;
            }
            if subsumed(base, x, y, &b[y.ds..y.de]) {
                keep_a[i] = false;
                continue;
            }
            return None;
        }
    }
    Some((keep_a, keep_b))
}

/// Two edits touch the same base items. An insertion point strictly inside
/// the other's range counts; a point on its boundary does not.
fn overlap(x: &Edit, y: &Edit) -> bool {
    match (x.is_insertion(), y.is_insertion()) {
        (true, true) => x.bs == y.bs,
        (true, false) => y.bs < x.bs && x.bs < y.be,
        (false, true) => x.bs < y.bs && y.bs < x.be,
        (false, false) => x.bs < y.be && y.bs < x.be,
    }
}

/// `del` is a pure deletion inside `other`'s range, and `other`'s replacement
/// holds none of the deleted items: the other side dropped them too.
fn subsumed(base: &[Item], del: &Edit, other: &Edit, other_repl: &[Item]) -> bool {
    if !del.is_deletion() || del.is_insertion() {
        return false;
    }
    if !(other.bs <= del.bs && del.be <= other.be) {
        return false;
    }
    let dropped: BTreeSet<&str> = base[del.bs..del.be]
        .iter()
        .map(|it| it.key.as_str())
        .collect();
    !other_repl
        .iter()
        .any(|it| dropped.contains(it.key.as_str()))
}

/// What a mapped base position is for: a guest insertion point, or the
/// start or end of a guest range.
#[derive(Clone, Copy)]
enum Role {
    Insert { guest_is_a: bool },
    Start,
    End,
}

/// The host index that base position `p` (0..=len) corresponds to, given
/// the host's edits. A host insertion at `p` sits before base item `p`: a
/// guest range starting there begins after it, one ending there stops
/// before it, and a guest insertion there goes first when the guest is `a`.
fn map_index(host_edits: &[Edit], p: usize, role: Role) -> usize {
    let mut delta: isize = 0;
    for e in host_edits {
        if e.be < p || (e.be == p && e.bs < p) {
            delta += (e.de as isize - e.ds as isize) - (e.be as isize - e.bs as isize);
            continue;
        }
        if e.is_insertion() && e.bs == p {
            return match role {
                Role::Insert { guest_is_a } => {
                    if guest_is_a {
                        e.ds
                    } else {
                        e.de
                    }
                }
                Role::Start => e.de,
                Role::End => e.ds,
            };
        }
        if e.bs == p {
            return e.ds;
        }
        if e.be == p {
            return e.de;
        }
        if e.bs < p && p < e.be {
            // Overlap; reconcile() excluded this.
            return usize::MAX;
        }
        break;
    }
    (p as isize + delta) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_lines_merge() {
        let base = "fn tax(p: u32) -> u32 { p / 10 }\nfn tip(p: u32) -> u32 { p / 5 }\n";
        let a = "fn tax(p: u32) -> u32 { p * 8 / 100 }\nfn tip(p: u32) -> u32 { p / 5 }\n";
        let b = "fn tax(p: u32) -> u32 { p / 10 }\nfn tip(p: u32) -> u32 { p * 18 / 100 }\n";
        let m = merge(base, a, b, Level::Lines).unwrap();
        assert_eq!(
            m,
            "fn tax(p: u32) -> u32 { p * 8 / 100 }\nfn tip(p: u32) -> u32 { p * 18 / 100 }\n"
        );
    }

    #[test]
    fn same_anchor_insertions_concatenate_for_lines() {
        let base = "1\n2\n";
        let a = "1\nA\n2\n";
        let b = "1\nB\n2\n";
        assert_eq!(merge(base, a, b, Level::Lines).unwrap(), "1\nA\nB\n2\n");
    }

    #[test]
    fn same_line_edit_conflicts() {
        assert!(merge("x = 1\n", "x = 2\n", "x = 3\n", Level::Lines).is_none());
        assert!(merge("let x = 1;", "let x = 2;", "let x = 3;", Level::RustTokens).is_none());
    }

    #[test]
    fn identical_deletion_beside_an_edit() {
        let base = "fn t() {\n    let l = 0;\n    let _ = l;\n    let s = 1;\n    s\n}\n";
        let a = "fn t() {\n    let s = 2;\n    s\n}\n";
        let b = "fn t() {\n    let s = 1;\n    s\n}\n";
        assert_eq!(merge(base, a, b, Level::Lines).unwrap(), a);
    }

    #[test]
    fn token_edit_lands_in_reformatted_text() {
        let base = "pub fn scale(x: u32) -> u32 {\r\n    let k = 2;\r\n    x * k\r\n}\r\n";
        let a = "pub fn scale(x: u32) -> u32 {\n    let k = 2;\n    x * k\n}\n";
        let b = "pub fn scale(x: u32) -> u32 {\r\n    let k = 3;\r\n    x * k\r\n}\r\n";
        assert!(merge(base, a, b, Level::Lines).is_none());
        assert_eq!(
            merge(base, a, b, Level::RustTokens).unwrap(),
            "pub fn scale(x: u32) -> u32 {\n    let k = 3;\n    x * k\n}\n"
        );
    }

    #[test]
    fn token_insertion_keeps_neighbours() {
        let base = "fn p(s: &str) -> Option<i64> {\n    s.trim().parse().ok()\n}\n";
        let a = "fn p(input: &str) -> Option<i64> {\n    input.trim().parse().ok()\n}\n";
        let b = "fn p(s: &str) -> Option<i64> {\n    s.trim().trim_start_matches('+').parse().ok()\n}\n";
        assert_eq!(
            merge(base, a, b, Level::RustTokens).unwrap(),
            "fn p(input: &str) -> Option<i64> {\n    input.trim().trim_start_matches('+').parse().ok()\n}\n"
        );
    }

    #[test]
    fn duplicate_use_line_kept_once() {
        let base = "use std::fmt::Write as _;\n\nfn r() {}\n";
        let a =
            "use std::collections::HashMap;\nuse std::fmt::Write as _;\n\nfn r() {}\n\nfn c() {}\n";
        let b =
            "use std::fmt::Write as _;\nuse std::collections::HashMap;\n\nfn f() {}\n\nfn r() {}\n";
        let m = merge(base, a, b, Level::Lines).unwrap();
        assert_eq!(m.matches("use std::collections::HashMap;").count(), 1);
        assert!(m.contains("fn c()") && m.contains("fn f()"));
    }

    #[test]
    fn trailing_newline_beside_an_edit() {
        let base = "fn l() -> u32 {\n    10\n}";
        let a = "fn l() -> u32 {\n    10\n}\n";
        let b = "fn l() -> u32 {\n    20\n}";
        assert_eq!(
            merge(base, a, b, Level::Lines).unwrap(),
            "fn l() -> u32 {\n    20\n}\n"
        );
    }

    #[test]
    fn wrap_beside_value_change() {
        let base = "pub fn h(i: Option<&str>) -> usize {\n    let d = i.unwrap_or(\"\");\n    let n = d.len();\n    n * 2\n}\n";
        let a = "pub fn h(i: Option<&str>) -> usize {\n    if let Some(d) = i {\n        let n = d.len();\n        return n * 2;\n    }\n    0\n}\n";
        let b = "pub fn h(i: Option<&str>) -> usize {\n    let d = i.unwrap_or(\"\");\n    let n = d.len();\n    n * 3\n}\n";
        let m = merge(base, a, b, Level::RustTokens).unwrap();
        assert!(m.contains("if let Some(d) = i"), "{m}");
        assert!(m.contains("return n * 3;"), "{m}");
    }
}
