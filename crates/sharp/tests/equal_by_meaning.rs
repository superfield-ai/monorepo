//! "Do these two sources differ by meaning at all?" (`sharp-forge-equal-by-meaning`, taxonomy A7).
//!
//! An `Equal` lets CI skip a check, so this file spends most of its cases on what must not be `Equal`. The last
//! test asks the compiler itself: every pair called equal gives the same program output.

#[path = "support/pushed.rs"]
mod pushed;

use sharp::forge::{self, equal_by_meaning, Equivalence, ForgeUnsupported, SourceLanguage};

fn ask(old: &str, new: &str) -> Result<Equivalence, ForgeUnsupported> {
    let there = equal_by_meaning(SourceLanguage::Rust, old, new);
    let back = equal_by_meaning(SourceLanguage::Rust, new, old);
    assert_eq!(
        there.is_ok(),
        back.is_ok(),
        "one direction only: {old} / {new}"
    );
    if let (Ok(a), Ok(b)) = (&there, &back) {
        assert_eq!(a, b);
    }
    there
}

const BASE: &str =
    "use std::fmt;\n\n/// Adds.\npub fn add(a: u32, b: u32) -> u32 {\n    // carry\n    a + b\n}\n";

#[test]
fn whitespace_and_plain_comments_do_not_count() {
    for new in [
        BASE.replace("// carry", "// the carry is dropped"),
        BASE.replace("    // carry\n", ""),
        BASE.replace("a + b", "a /* left */ + b // right"),
        BASE.replace("    a + b", "\ta  +\n\t\tb"),
        BASE.replace('\n', "\r\n"),
        format!("// header\n//// four slashes\n/*** three stars */\n{BASE}"),
    ] {
        assert_eq!(ask(BASE, &new), Ok(Equivalence::Equal), "{new}");
    }
    let std_only = "#[derive(Debug, Clone)]\nstruct A;\n#[test]\nfn t() { assert_eq!(vec![1], std::vec![1]); }\n";
    let moved = format!("// one\n// two\n{std_only}");
    assert_eq!(ask(std_only, &moved), Ok(Equivalence::Equal));
}

#[test]
fn a_changed_token_is_different() {
    for (old, new) in [
        ("a + b", "a - b"),
        ("pub fn", "fn"),
        ("u32 {", "u64 {"),
        ("    a + b", "    (a + b)"),
        ("    // carry\n    a + b", "    // carry a + b\n    a"),
    ] {
        let new = BASE.replace(old, new);
        assert_eq!(ask(BASE, &new), Ok(Equivalence::Different), "{new}");
    }
    for (old, new) in [
        ("fn f() -> (u8,) { (1,) }", "fn f() -> (u8,) { (1) }"),
        ("fn f() { g(\"a b\") }", "fn f() { g(\"a  b\") }"),
        ("fn f() { g(\"// a\") }", "fn f() { g(\"// b\") }"),
        ("fn f() { g(r#\"a\n b\"#) }", "fn f() { g(r#\"a\nb\"#) }"),
        ("fn f() { g(' ') }", "fn f() { g('\t') }"),
    ] {
        assert_eq!(ask(old, new), Ok(Equivalence::Different), "{new}");
    }
}

fn doubted(old: &str, new: &str) {
    assert!(
        matches!(ask(old, new), Err(ForgeUnsupported::EquivalenceUnknown(_))),
        "not doubted: {:?}\n--- old\n{old}\n--- new\n{new}",
        ask(old, new)
    );
}

#[test]
fn a_doc_comment_that_changed_is_a_doubt() {
    doubted(BASE, &BASE.replace("/// Adds.", "/// Adds two."));
    doubted(BASE, &BASE.replace("/// Adds.", "// Adds."));
    doubted(BASE, &BASE.replace("/// Adds.", "/** Adds. */"));
    doubted("//! a\nfn f() {}", "//! b\nfn f() {}");
}

/// A comment moves every line under it, so whatever can read a line is a doubt.
#[test]
fn a_file_that_can_read_its_own_text_is_a_doubt() {
    for src in [
        "fn f() -> u32 { line!() }",
        "fn f() -> u32 { std::line!() }",
        "fn f() -> u32 { dbg!(1) }",
        "fn f() -> &'static str { stringify!(a + b) }",
        "fn f() -> &'static str { include_str!(\"a.rs\") }",
        "fn f() -> u32 { std::panic::Location::caller().line() }",
        "#[track_caller]\nfn f() {}",
        "fn f() { std::panic::set_hook(Box::new(|_| {})); }",
        // A macro this file does not define.
        "fn f() { tracing::info!(\"x\"); }",
        "fn f() { my_macro!(x); }",
        "fn f() { other::vec![1]; }",
        "my_items! { a b }",
        "fn f() { println!(\"{}\", my_macro!(x)); }",
        "macro_rules! m { () => { line!() } }\nfn f() -> u32 { m!() }",
        // Attributes and derives that are macros.
        "#[tokio::test]\nasync fn f() {}",
        "#[derive(Debug, Serialize)]\nstruct A;",
        "#[derive(serde::Serialize)]\nstruct A;",
        "#[cfg_attr(test, derive(Serialize))]\nstruct A;",
        "#[my_attribute]\nfn f() {}",
        "#![my_attribute]\nfn f() {}",
    ] {
        doubted(src, &format!("// moved\n{src}"));
    }
    // A macro this file defines, whose body reads nothing, is no doubt. Nor is `!` as "not".
    for src in [
        "macro_rules! twice { ($e:expr) => { $e + $e } }\nfn f() -> u32 { twice!(1) }",
        "fn f(a: bool) -> bool { if !(a) { return !(a); } a != (true) }",
        "fn f(line: u32, column: u32) -> u32 { line + column }",
    ] {
        assert_eq!(
            ask(src, &format!("// moved\n{src}")),
            Ok(Equivalence::Equal),
            "{src}"
        );
    }
}

#[test]
fn spacing_the_compiler_reads_is_a_doubt() {
    doubted(
        "fn f(a: i8, b: i8) -> bool { a < -b }",
        "fn f(a: i8, b: i8) -> bool { a <-b }",
    );
    doubted("fn f(a: &u8) { g(& &a) }", "fn f(a: &u8) { g(&&a) }");
    doubted("fn f<'a>(x: &'a u8) {}", "fn f<'a>(x: &' a u8) {}");
    // A macro receives the spacing of its input.
    let own = "macro_rules! m { ($($t:tt)*) => { 1 } }\n";
    doubted(
        &format!("{own}fn f() {{ m!(a - b) }}"),
        &format!("{own}fn f() {{ m!(a -b) }}"),
    );
}

#[test]
fn text_the_compiler_refuses_is_never_equal() {
    let equal = Ok(Equivalence::Equal);
    // A no-break space is no whitespace in Rust.
    assert_ne!(ask(BASE, &BASE.replace("a + b", "a\u{a0}+ b")), equal);
    // A bidirectional override in a comment is an error by default.
    assert_ne!(
        ask(BASE, &BASE.replace("// carry", "// \u{202e}carry")),
        equal
    );
    assert_ne!(
        ask(BASE, &BASE.replace("    a + b\n}", "    a + b\n")),
        equal
    );
    let script = "#!/usr/bin/env run\nfn main() {}\n";
    assert_ne!(ask(script, &format!("\n{script}")), equal);
}

#[test]
fn every_other_language_and_every_large_file_is_refused() {
    let e = equal_by_meaning(SourceLanguage::TypeScript, "a // x", "a // y");
    assert_eq!(e, Err(ForgeUnsupported::EquivalenceRustOnly));
    let e = equal_by_meaning(SourceLanguage::Other, "a", "b");
    assert_eq!(e, Err(ForgeUnsupported::EquivalenceRustOnly));
    let big = format!("{BASE}// {}\n", "x".repeat(sharp::forge::MAX_SOURCE_BYTES));
    doubted(BASE, &big);
    // The same bytes are equal in any language.
    let same = equal_by_meaning(SourceLanguage::Other, "a", "a");
    assert_eq!(same, Ok(Equivalence::Equal));
}

/// A pushed file may nest as deep as its author likes. It must not take the server's stack.
#[test]
fn a_deeply_nested_source_does_not_overflow() {
    let deep = |n: usize| format!("fn f() -> u8 {{ {}1{} }}", "(".repeat(n), ")".repeat(n));
    let _ = ask(&deep(20_000), &format!("// x\n{}", deep(20_000)));
}

/// The compiler is the judge: a pair called equal builds programs that print the same.
#[test]
fn rustc_agrees_with_every_equal() {
    let dir = tempfile::tempdir().unwrap();
    let program = "#[derive(Debug, Clone, PartialEq)]\nstruct P { x: i32, y: (i32,) }\n\
        macro_rules! sum { ($($e:expr),*) => { 0 $(+ $e)* } }\n\
        fn main() {\n    let p = P { x: sum!(1, 2), y: (4,) };\n    if !(p.x < -1) {\n        println!(\"{:?} {}\", p.clone(), format!(\"{}\", 1 - -1));\n    }\n}\n";
    let variants = [
        program.to_string(),
        format!("// a\n/* b\n c */\n{program}"),
        program.replace("    ", "\t\t").replace("{ x", "{\n\n x"),
        program.replace("let p", "/* why */ let /* p */ p"),
    ];
    let run = |i: usize, src: &str| {
        let (file, bin) = (
            dir.path().join(format!("p{i}.rs")),
            dir.path().join(format!("p{i}")),
        );
        std::fs::write(&file, src).unwrap();
        let built = std::process::Command::new("rustc")
            .arg(&file)
            .arg("-o")
            .arg(&bin)
            .output()
            .expect("rustc must be on PATH");
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        String::from_utf8(std::process::Command::new(&bin).output().unwrap().stdout).unwrap()
    };
    let expected = run(0, program);
    assert!(!expected.is_empty());
    for (i, v) in variants.iter().enumerate().skip(1) {
        assert_eq!(ask(program, v), Ok(Equivalence::Equal), "{v}");
        assert_eq!(run(i, v), expected);
    }
}

// ── The merge ladder treats a comment the same way (taxonomy A7) ────────────

#[test]
fn a_comment_edit_beside_a_code_edit_merges_with_both_sides() {
    let base = "// total\npub fn total(x: u32) -> u32 {\n    x\n}\n";
    let p = pushed::Pushed::new(&[("a.rs", base)]);
    forge::prepare_plain_push(&p.bare()).unwrap();
    p.branch(
        "words",
        "main",
        &[("a.rs", &base.replace("// total", "// total with tax"))],
    );
    p.branch(
        "code",
        "main",
        &[("a.rs", &base.replace("(x: u32)", "(x: u32, y: u32)"))],
    );
    p.branch(
        "other",
        "main",
        &[("a.rs", &base.replace("// total", "// sum"))],
    );
    let compose = |branches: &[&str]| {
        let request = forge::CandidateRequest {
            repo: p.bare(),
            trunk_ref: pushed::MAIN.into(),
            trunk_oid: p.tip(pushed::MAIN).unwrap(),
            members: branches
                .iter()
                .map(|b| forge::CandidateMember {
                    ticket: b.to_string(),
                    branch_ref: format!("refs/heads/{b}"),
                    head_oid: p.tip(&format!("refs/heads/{b}")).unwrap(),
                })
                .collect(),
        };
        forge::compose_candidate(&request, &sharp::cargo_check::HostCheck).unwrap()
    };
    let both = base
        .replace("// total", "// total with tax")
        .replace("(x: u32)", "(x: u32, y: u32)");
    for order in [["words", "code"], ["code", "words"]] {
        let c = compose(&order).candidate_oid.expect("both merge");
        assert_eq!(p.show(&c, "a.rs"), both);
    }
    // Two texts for one comment: a person's words are not dropped in silence.
    let r = compose(&["words", "other"]);
    assert!(matches!(
        r.members[1].1,
        forge::MemberOutcome::Question { .. }
    ));
}

/// The rung itself, where the comment touches the changed token and a line or token merge declines.
#[test]
fn a_comment_edit_touching_the_changed_token_keeps_both_sides() {
    let merged =
        |base: &str, words: &str, code: &str| sharp::textmerge::splice_comments(base, words, code);
    let base = "// old\nfn f() {\n    g(1); // one\n}\n";
    let code = "// old\npub fn f() {\n    g(2); // one\n}\n";
    let words = base.replace("old", "new").replace("// one", "// first");
    let both = code.replace("old", "new").replace("// one", "// first");
    assert_eq!(merged(base, &words, code), Some(both));
    let gone = base.replace(" // one", "");
    assert_eq!(merged(base, &gone, code), Some(code.replace(" // one", "")));
    // The code side rewrote or removed the same comment: nobody's words are dropped in silence.
    for other in [code.replace("old", "other"), code.replace("// old\n", "")] {
        assert_eq!(merged(base, &words, &other), None, "{other}");
    }
}
