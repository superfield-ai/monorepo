//! Whether two Rust sources compile to one program, for [`crate::forge::equal_by_meaning`].
//!
//! The answer lets a check be skipped, so the bar is proof, not likelihood. Both sources are cut into tokens
//! with the tree-sitter grammar. Equal tokens are still a doubt when something can see what was dropped: a macro
//! that is not one of std's, an attribute the compiler does not own, a doc comment, or a reader of its own
//! position. The lists below are allow lists for that reason. A name that is missing costs a rerun. A name that
//! is wrongly there costs a wrong green.

/// The largest source this module parses.
const MAX_BYTES: usize = crate::forge::MAX_SOURCE_BYTES;

/// `Ok(true)` when both compile to one program, `Ok(false)` when their tokens differ, `Err` with the doubt.
pub(crate) fn same_rust(old: &str, new: &str) -> Result<bool, String> {
    let (old, new) = (read(old)?, read(new)?);
    if !old
        .tokens
        .iter()
        .map(|t| &t.text)
        .eq(new.tokens.iter().map(|t| &t.text))
    {
        return Ok(false);
    }
    // One token list from here on. Only the spacing and the comments differ.
    if old.docs != new.docs {
        return Err("a doc comment changed, and it can hold a doc test or a macro's input".into());
    }
    for (i, (a, b)) in old.tokens.iter().zip(&new.tokens).enumerate() {
        if a.glued != b.glued && (a.in_macro || (i > 0 && spacing_counts(&old.tokens[i - 1], a))) {
            return Err(format!(
                "the spacing before `{}` changed, and it can count there",
                a.text
            ));
        }
    }
    match reader_of_source(&old.tokens) {
        Some(doubt) => Err(doubt),
        None => Ok(true),
    }
}

struct Token {
    text: String,
    /// Whether it touches the token before it.
    glued: bool,
    /// Whether a macro receives it.
    in_macro: bool,
}

struct Source {
    tokens: Vec<Token>,
    docs: Vec<String>,
}

/// Nodes compared as one text: their inner whitespace is content.
const WHOLE_NODES: [&str; 6] = [
    "string_literal",
    "raw_string_literal",
    "char_literal",
    "integer_literal",
    "float_literal",
    "shebang",
];

/// Nodes whose tokens a macro receives.
const MACRO_INPUTS: [&str; 2] = ["token_tree", "token_tree_pattern"];

/// The whitespace of the Rust reference. `char::is_whitespace` accepts more, such as a no-break space, which
/// the compiler refuses.
fn is_rust_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{b}'
            | '\u{c}'
            | '\r'
            | ' '
            | '\u{85}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Characters that reorder text on a screen. The compiler refuses them in a comment by default
/// (`text_direction_codepoint_in_comment`), so a comment with one is not trivia.
fn reorders_text(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Whether the space between these two decides how the compiler reads them: two pieces of an operator
/// (`a < -b` is not `a <-b`), or a lifetime's quote and its name.
fn spacing_counts(before: &Token, token: &Token) -> bool {
    let operator = |t: &Token| t.text.chars().all(|c| "!#$%&*+-./:<=>?@^|~".contains(c));
    before.text == "'" || (operator(before) && operator(token))
}

pub(crate) fn is_doc_comment(text: &str) -> bool {
    (text.starts_with("///") && !text.starts_with("////"))
        || text.starts_with("//!")
        || text.starts_with("/*!")
        || (text.starts_with("/**") && !text.starts_with("/***") && text != "/**/")
}

fn read(src: &str) -> Result<Source, String> {
    let no_parse = || "the source did not parse".to_string();
    if src.len() > MAX_BYTES {
        return Err("the source is too large".into());
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|_| no_parse())?;
    let tree = parser.parse(src, None).ok_or_else(no_parse)?;
    if tree.root_node().has_error() {
        return Err(no_parse());
    }

    let mut out = Source {
        tokens: Vec::new(),
        docs: Vec::new(),
    };
    // The end of the last token or comment, and how many macro inputs enclose the cursor.
    let (mut end, mut macro_depth) = (0usize, 0usize);
    let mut glued = false;
    let mut cursor = tree.walk();
    // A cursor and not recursion: a pushed file may nest deeper than the stack.
    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        let comment = matches!(kind, "line_comment" | "block_comment");
        let whole = comment || WHOLE_NODES.contains(&kind);
        if !whole && node.child_count() > 0 {
            if MACRO_INPUTS.contains(&kind) {
                macro_depth += 1;
            }
            cursor.goto_first_child();
            continue;
        }
        let (from, to) = (node.start_byte(), node.end_byte());
        // Text the grammar gives no node counts like any token.
        let gap = src.get(end..from).ok_or_else(no_parse)?;
        push_gap(&mut out.tokens, gap, macro_depth > 0, &mut glued);
        let text = src.get(from..to).ok_or_else(no_parse)?;
        if comment {
            if text.contains(reorders_text) {
                return Err("a comment holds a character that reorders text".into());
            }
            if is_doc_comment(text) {
                out.docs.push(text.trim_end().to_string());
            }
            glued = false;
        } else if !text.is_empty() {
            if kind == "shebang" && from != 0 {
                return Err("the shebang is not the first line".into());
            }
            out.tokens.push(Token {
                text: text.to_string(),
                glued,
                in_macro: macro_depth > 0,
            });
            glued = true;
        }
        end = end.max(to);
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
            if MACRO_INPUTS.contains(&cursor.node().kind()) {
                macro_depth = macro_depth.saturating_sub(1);
            }
        }
    }
    let tail = src.get(end..).ok_or_else(no_parse)?;
    push_gap(&mut out.tokens, tail, false, &mut glued);
    Ok(out)
}

/// Add the visible characters of `gap`, words whole and everything else one by one.
fn push_gap(tokens: &mut Vec<Token>, gap: &str, in_macro: bool, glued: &mut bool) {
    let mut in_word = false;
    for c in gap.chars() {
        if is_rust_space(c) {
            (*glued, in_word) = (false, false);
            continue;
        }
        let word = c == '_' || c.is_alphanumeric();
        match tokens.last_mut() {
            Some(last) if word && in_word => last.text.push(c),
            _ => tokens.push(Token {
                text: c.to_string(),
                glued: *glued,
                in_macro,
            }),
        }
        (*glued, in_word) = (true, word);
    }
}

/// Macros of std that do not read their caller's position or text. Left out on purpose: `line`, `column`,
/// `dbg`, `stringify` and the `include` family.
const STD_MACROS: [&str; 41] = [
    "assert",
    "assert_eq",
    "assert_ne",
    "cfg",
    "compile_error",
    "concat",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "env",
    "eprint",
    "eprintln",
    "file",
    "format",
    "format_args",
    "is_aarch64_feature_detected",
    "is_x86_feature_detected",
    "macro_rules",
    "matches",
    "module_path",
    "option_env",
    "panic",
    "print",
    "println",
    "thread_local",
    "todo",
    "try",
    "unimplemented",
    "unreachable",
    "vec",
    "write",
    "writeln",
    "addr_of",
    "addr_of_mut",
    "pin",
    "ready",
    "asm",
    "global_asm",
    "naked_asm",
    "offset_of",
    "const_format_args",
];

/// Attributes the compiler reads itself. Any other may be a macro, and a macro can see where its item sits.
const COMPILER_ATTRIBUTES: [&str; 48] = [
    "allow",
    "automatically_derived",
    "cfg",
    "cold",
    "crate_name",
    "crate_type",
    "default",
    "deny",
    "deprecated",
    "derive",
    "diagnostic",
    "doc",
    "expect",
    "export_name",
    "forbid",
    "global_allocator",
    "ignore",
    "inline",
    "instruction_set",
    "link",
    "link_name",
    "link_ordinal",
    "link_section",
    "macro_export",
    "macro_use",
    "must_use",
    "naked",
    "no_builtins",
    "no_implicit_prelude",
    "no_link",
    "no_main",
    "no_mangle",
    "no_std",
    "non_exhaustive",
    "panic_handler",
    "path",
    "proc_macro",
    "proc_macro_attribute",
    "proc_macro_derive",
    "recursion_limit",
    "repr",
    "should_panic",
    "target_feature",
    "test",
    "type_length_limit",
    "used",
    "warn",
    "windows_subsystem",
];

/// The derives of std.
const STD_DERIVES: [&str; 9] = [
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "Eq",
    "Hash",
    "Ord",
    "PartialEq",
    "PartialOrd",
];

/// Names that let a program see where its own text sits, or print it.
const POSITION_NAMES: [&str; 8] = [
    "Location",
    "track_caller",
    "Backtrace",
    "set_hook",
    "take_hook",
    "update_hook",
    "PanicInfo",
    "PanicHookInfo",
];

/// Keywords that stand before `!(` without naming a macro, as in `if !(a || b)`.
const KEYWORDS_BEFORE_NOT: [&str; 11] = [
    "break", "else", "if", "in", "let", "match", "move", "return", "while", "yield", "as",
];

/// The first thing in the file that can see its own spacing, lines or comments.
fn reader_of_source(tokens: &[Token]) -> Option<String> {
    let text = |i: usize| tokens.get(i).map(|t| t.text.as_str()).unwrap_or("");
    let is_name = |s: &str| s.starts_with(|c: char| c == '_' || c.is_alphabetic());
    // Macros this file defines. Their bodies are tokens of this file, so what they call is looked at too.
    let own: Vec<&str> = (0..tokens.len())
        .filter_map(|i| match (text(i), text(i + 1)) {
            // The grammar gives `macro_rules!` as one token outside a macro.
            ("macro_rules!", _) => Some(text(i + 1)),
            ("macro_rules", "!") => Some(text(i + 2)),
            _ => None,
        })
        .collect();
    for i in 0..tokens.len() {
        let name = text(i);
        if POSITION_NAMES.contains(&name) {
            return Some(format!(
                "the file names `{name}`, which can read a position"
            ));
        }
        if is_name(name) && text(i + 1) == "!" && !KEYWORDS_BEFORE_NOT.contains(&name) {
            let called = matches!(text(i + 2), "(" | "[" | "{") || name == "macro_rules";
            // `foo::vec!` is not std's `vec!`. A path has two colons, in one token or two.
            let from_std = !(i > 0 && text(i - 1).ends_with(':')) || std_path(tokens, i);
            let known = (from_std && STD_MACROS.contains(&name)) || own.contains(&name);
            if called && !known {
                return Some(format!(
                    "the macro `{name}!` can read its caller's position or text"
                ));
            }
        }
        if name == "#" {
            let open = if text(i + 1) == "!" { i + 2 } else { i + 1 };
            if text(open) == "[" {
                if let Some(doubt) = attribute(tokens, open + 1) {
                    return Some(doubt);
                }
            }
        }
    }
    None
}

/// Whether the path that ends in the name at `i` starts at std, core or alloc.
fn std_path(tokens: &[Token], i: usize) -> bool {
    let mut at = i;
    while at > 0 && tokens[at - 1].text.ends_with(':') {
        while at > 0 && tokens[at - 1].text.ends_with(':') {
            at -= 1;
        }
        if at == 0 {
            return false;
        }
        at -= 1;
    }
    matches!(tokens[at].text.as_str(), "std" | "core" | "alloc")
}

/// The doubt of one attribute, whose first token is at `at`.
fn attribute(tokens: &[Token], at: usize) -> Option<String> {
    let text = |i: usize| tokens.get(i).map(|t| t.text.as_str()).unwrap_or("");
    let name = text(at);
    let namespaced = text(at + 1).starts_with(':') && name != "diagnostic";
    if namespaced || !COMPILER_ATTRIBUTES.contains(&name) {
        return Some(format!(
            "the attribute `{name}` may be a macro that reads its item's text"
        ));
    }
    if name != "derive" {
        return None;
    }
    // The last name of each path in `derive(..)`. A path that is not std's own keeps its first name here.
    let mut i = at + 2;
    while !matches!(text(i), ")" | "]" | "") {
        let derive = text(i);
        if derive != "," && !STD_DERIVES.contains(&derive) {
            return Some(format!(
                "the derive `{derive}` is a macro that can read its item's text"
            ));
        }
        i += 1;
    }
    None
}
