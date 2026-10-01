//! Path globs a group owns: matching one against a path, and asking whether
//! two of them can claim the same path.
//!
//! The dialect is small on purpose. `*` and `?` stay inside one path
//! segment, `**` as a whole segment spans any number of segments, and every
//! other character is literal. A glob also covers everything beneath a
//! directory it matches, the same way a touchpoint does
//! ([`crate::dag::touchpoint_covers`]), so `crates/core` and `crates/core/**`
//! own the same files.

fn segments(text: &str) -> Vec<&str> {
    text.trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect()
}

fn has_wildcard(segment: &str) -> bool {
    segment.contains('*') || segment.contains('?')
}

/// One segment against one pattern segment (`*` and `?` only).
fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) && p[pi] != '*' {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn exact(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| exact(rest, &path[skip..])),
        Some((seg, rest)) => match path.split_first() {
            Some((first, tail)) => segment_matches(seg, first) && exact(rest, tail),
            None => false,
        },
    }
}

/// Whether `glob` owns `path`: it matches the path itself or any directory
/// above it.
pub fn glob_covers(glob: &str, path: &str) -> bool {
    let pattern = segments(glob);
    let target = segments(path);
    if pattern.is_empty() {
        return false;
    }
    (1..=target.len()).any(|n| exact(&pattern, &target[..n]))
}

/// Whether some path could be owned by both globs.
///
/// Conservative where it cannot tell: two segments that both hold wildcards
/// are assumed to meet. A glob that runs out of segments first is a
/// directory above the other, so they overlap.
pub fn globs_overlap(a: &str, b: &str) -> bool {
    let (a, b) = (segments(a), segments(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    overlap(&a, &b)
}

fn overlap(a: &[&str], b: &[&str]) -> bool {
    match (a.split_first(), b.split_first()) {
        (None, _) | (_, None) => true,
        (Some((&"**", ra)), Some((_, rb))) => {
            // `**` eats this segment of b, or nothing at all.
            overlap(a, rb) || overlap(ra, b)
        }
        (Some((_, ra)), Some((&"**", rb))) => overlap(ra, b) || overlap(a, rb),
        (Some((x, ra)), Some((y, rb))) => {
            let meet = match (has_wildcard(x), has_wildcard(y)) {
                (false, false) => x == y,
                (true, false) => segment_matches(x, y),
                (false, true) => segment_matches(y, x),
                (true, true) => true,
            };
            meet && overlap(ra, rb)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_literal_directories_and_files() {
        assert!(glob_covers("crates/core", "crates/core/src/dag.rs"));
        assert!(glob_covers("crates/core/", "crates/core"));
        assert!(!glob_covers("crates/core", "crates/core-extra/lib.rs"));
        assert!(!glob_covers("crates/core/src", "crates/core"));
    }

    #[test]
    fn star_stays_in_one_segment_and_double_star_spans() {
        assert!(glob_covers("crates/*/src", "crates/flow/src/a.rs"));
        assert!(!glob_covers("crates/*", "other/flow"));
        assert!(glob_covers("src/*.rs", "src/lib.rs"));
        assert!(!glob_covers("src/*.rs", "src/cmd/plan.rs"));
        assert!(glob_covers("**/tests", "crates/core/tests/a.rs"));
        assert!(glob_covers("docs/**/*.md", "docs/a/b/c.md"));
        assert!(glob_covers("a/b?/c", "a/bx/c/d"));
        assert!(!glob_covers("a/b?/c", "a/bxx/c"));
    }

    #[test]
    fn overlap_finds_nesting_and_wildcard_meets() {
        assert!(globs_overlap("crates/core", "crates/core/src"));
        assert!(globs_overlap("crates/**", "crates/flow/src"));
        assert!(globs_overlap("crates/*/src", "crates/core/**"));
        assert!(globs_overlap("src/*.rs", "src/lib.rs"));
        assert!(!globs_overlap("crates/core", "crates/flow"));
        assert!(!globs_overlap("crates/core-extra", "crates/core"));
        assert!(!globs_overlap("src/*.rs", "docs/**"));
        assert!(!globs_overlap("", "docs"));
    }
}
