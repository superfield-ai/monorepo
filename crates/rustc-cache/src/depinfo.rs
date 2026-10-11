//! Reading the dep-info file rustc writes: the input files a compilation
//! read, and the environment variables it used. This is what makes a key
//! complete without guessing — rustc itself lists what it read.

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DepInfo {
    pub inputs: Vec<String>,
    /// `NAME=value` (or `NAME` when unset), sorted.
    pub env: Vec<String>,
}

/// Parse the Makefile-style `.d` file: `target: dep dep ...`, a blank line,
/// then one `dep:` line per input, plus `# env-dep:NAME=VALUE` comments.
pub fn parse(text: &str) -> DepInfo {
    let mut info = DepInfo::default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# env-dep:") {
            info.env.push(rest.to_string());
            continue;
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        // Only the first rule lists every input; the `dep:` lines after it
        // repeat them as empty targets.
        if info.inputs.is_empty() {
            if let Some((_target, deps)) = line.split_once(": ") {
                info.inputs = split_escaped(deps);
            }
        }
    }
    info.env.sort();
    info.inputs.sort();
    info.inputs.dedup();
    info
}

fn split_escaped(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            ' ' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_and_environment_are_read_and_sorted() {
        let text = "foo-1.d: src/lib.rs src/a\\ b.rs src/gen.rs\n\nsrc/lib.rs:\nsrc/a\\ b.rs:\nsrc/gen.rs:\n\n# env-dep:ZED=1\n# env-dep:ALPHA=two\n";
        let d = parse(text);
        assert_eq!(d.inputs, vec!["src/a b.rs", "src/gen.rs", "src/lib.rs"]);
        assert_eq!(d.env, vec!["ALPHA=two", "ZED=1"]);
    }

    #[test]
    fn checksum_and_other_comments_are_ignored() {
        let d = parse("x.d: a.rs\n\na.rs:\n# checksum:blake3=abc size=1\n");
        assert_eq!(d.inputs, vec!["a.rs"]);
        assert!(d.env.is_empty());
    }
}
