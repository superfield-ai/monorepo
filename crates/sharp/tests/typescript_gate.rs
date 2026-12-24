//! TypeScript has a merge gate, or a named refusal (`sharp-forge-typescript-gate`).
//!
//! The compiler is real: the `typescript` package that `ts-bridge/bun.lock` pins. A gate asks for the program
//! `tsc`, and [`Tsc`] starts the pinned one under that name. A missing package fails the test by name.

#[path = "support/pushed.rs"]
mod pushed;

use std::path::PathBuf;

use pushed::{Pushed, MAIN};
use sharp::cargo_check::{CheckFuture, CheckRequest, CheckRunner, HostCheck};
use sharp::forge::{
    self, CandidateMember, CandidateReport, CandidateRequest, ForgeError, ForgeUnsupported,
    MemberOutcome, SourceLanguage,
};

/// [`HostCheck`], with `tsc` resolved to the pinned compiler.
#[derive(Debug)]
struct Tsc;

impl CheckRunner for Tsc {
    fn run<'a>(&'a self, req: &'a CheckRequest) -> CheckFuture<'a> {
        Box::pin(async move {
            let mut req = req.clone();
            if let Some(argv) = req.command.as_mut().filter(|a| a[0] == "tsc") {
                let tsc = PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                    .join("ts-bridge/node_modules/typescript/lib/tsc.js");
                assert!(tsc.exists(), "run `bun install` in crates/sharp/ts-bridge");
                argv.splice(0..1, ["bun".to_string(), tsc.display().to_string()]);
            }
            HostCheck.run(&req).await
        })
    }
}

const TSCONFIG: &str = r#"{"compilerOptions":{"strict":true,"noEmit":true,"types":[],"lib":["es2020"]},"include":["src"]}"#;
const WIDTH: &str = "export function width(): number {\n  return 1;\n}\n";
const USE: &str = "export const n: number = 1;\n";

fn ready(files: &[(&str, &str)]) -> Pushed {
    let p = Pushed::new(files);
    forge::prepare_plain_push(&p.bare()).unwrap();
    p
}

fn compose(p: &Pushed, branches: &[&str]) -> CandidateReport {
    let request = CandidateRequest {
        repo: p.bare(),
        trunk_ref: MAIN.into(),
        trunk_oid: p.tip(MAIN).unwrap(),
        members: branches
            .iter()
            .map(|b| CandidateMember {
                ticket: b.to_string(),
                branch_ref: format!("refs/heads/{b}"),
                head_oid: p.tip(&format!("refs/heads/{b}")).unwrap(),
            })
            .collect(),
    };
    forge::compose_candidate(&request, &Tsc).unwrap()
}

/// One branch changes a signature and the other calls the old one. Both merge by text.
fn push_the_type_error(p: &Pushed) {
    let scaled = "export function width(scale: number): number {\n  return scale;\n}\n";
    p.branch("change", "main", &[("src/width.ts", scaled)]);
    let call = "import { width } from \"./width\";\nexport const n: number = width();\n";
    p.branch("caller", "main", &[("src/use.ts", call)]);
}

fn assert_caller_is_the_question(r: &CandidateReport) {
    assert_eq!(r.members[0].1, MemberOutcome::Merged, "{r:?}");
    let MemberOutcome::Question { terms } = &r.members[1].1 else {
        panic!("tsc let a type error through: {r:?}")
    };
    assert_eq!(terms[0].path, "src/use.ts");
    assert_eq!(terms[0].classification, "gate");
    assert!(
        terms[0].detail.as_ref().unwrap().contains("TS2554"),
        "{terms:?}"
    );
    assert!(r.gated);
}

#[test]
fn a_type_error_two_branches_make_together_is_a_question() {
    let p = ready(&[
        ("tsconfig.json", TSCONFIG),
        ("src/width.ts", WIDTH),
        ("src/use.ts", USE),
    ]);
    push_the_type_error(&p);
    assert_caller_is_the_question(&compose(&p, &["change", "caller"]));
    let main = p.tip(MAIN).unwrap();
    let gate = forge::require_compile_gate(&p.bare(), &main, &main, SourceLanguage::TypeScript);
    assert_eq!(gate.unwrap(), ["tsc", "--noEmit"]);
}

#[test]
fn a_tree_the_gate_cannot_prove_is_a_named_refusal() {
    let why = |files: &[(&str, &str)], language| {
        let p = ready(files);
        let main = p.tip(MAIN).unwrap();
        match forge::require_compile_gate(&p.bare(), &main, &main, language).unwrap_err() {
            ForgeError::Unsupported(ForgeUnsupported::NoCompileGate(why)) => why,
            other => panic!("{other}"),
        }
    };
    let ts = SourceLanguage::TypeScript;
    let nested = why(
        &[("web/tsconfig.json", TSCONFIG), ("web/src/a.ts", USE)],
        ts,
    );
    assert!(nested.contains("no tsconfig.json at its root"), "{nested}");
    let solution = r#"{"files":[],"references":[{"path":"./web"}]}"#;
    let split = why(
        &[("tsconfig.json", solution), ("web/tsconfig.json", TSCONFIG)],
        ts,
    );
    assert!(split.contains("project references"), "{split}");
    let mixed = why(
        &[("Cargo.toml", "[workspace]\n"), ("tsconfig.json", TSCONFIG)],
        ts,
    );
    assert!(
        mixed.contains("cargo check") && mixed.contains(".sharp/policy.toml"),
        "{mixed}"
    );
    let policy = "[gate]\ncommand = \"true\"\n";
    let own = why(
        &[("tsconfig.json", TSCONFIG), (".sharp/policy.toml", policy)],
        ts,
    );
    assert!(own.contains("policy"), "{own}");
    let other = why(&[("a.py", "x = 1\n")], SourceLanguage::Other);
    assert!(other.contains("no compiler"), "{other}");
}
