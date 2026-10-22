use super::*;
use serde_json::json;

fn ctx() -> Value {
    json!({
        "matrix": {"os": "linux", "n": 3, "list": ["a", "b"]},
        "ok": true,
        "name": "Ada"
    })
}

fn ev(s: &str) -> Value {
    evaluate(s, &ctx()).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn err(s: &str) -> ExprError {
    evaluate(s, &ctx()).unwrap_err()
}

/// Golden grammar table: source text, then the AST printed back fully
/// parenthesised. Pins precedence and associativity.
#[test]
fn golden_ast_shapes() {
    fn show(e: &Expr) -> String {
        match &e.kind {
            ExprKind::Null => "null".into(),
            ExprKind::Bool(b) => b.to_string(),
            ExprKind::Number(n) => n.to_string(),
            ExprKind::Str(s) => format!("'{s}'"),
            ExprKind::Ident(i) => i.clone(),
            ExprKind::Field(b, f) => format!("{}.{f}", show(b)),
            ExprKind::Index(b, i) => format!("{}[{}]", show(b), show(i)),
            ExprKind::Not(i) => format!("(! {})", show(i)),
            ExprKind::Bin(op, l, r) => format!("({op:?} {} {})", show(l), show(r)),
            ExprKind::Call(n, a) => {
                format!("{n}({})", a.iter().map(show).collect::<Vec<_>>().join(", "))
            }
        }
    }
    let table = [
        ("a || b && c", "(Or a (And b c))"),
        ("a && b || c", "(Or (And a b) c)"),
        ("!a == b", "(Eq (! a) b)"),
        ("a == b && c != d", "(And (Eq a b) (Ne c d))"),
        ("a < 1 == true", "(Eq (Lt a 1) true)"),
        ("a.b['c'][0]", "a.b['c'][0]"),
        ("!(a || b)", "(! (Or a b))"),
        ("'it''s'", "'it's'"),
        ("contains(a.b, 'x')", "contains(a.b, 'x')"),
        ("format('{0}', a, 2)", "format('{0}', a, 2)"),
        ("a == null", "(Eq a null)"),
    ];
    for (src, want) in table {
        // The golden table is about shape, so type errors are not the point
        // here: parse without the static check by using untyped idents.
        let got = show(&parse_expr(src).unwrap_or_else(|e| panic!("{src}: {e}")));
        assert_eq!(got, want, "{src}");
    }
}

#[test]
fn evaluates_the_subset() {
    assert_eq!(ev("matrix.os == 'linux'"), json!(true));
    assert_eq!(ev("matrix['os'] != 'linux'"), json!(false));
    assert_eq!(ev("matrix.list[1]"), json!("b"));
    assert_eq!(ev("matrix.n >= 3 && ok"), json!(true));
    assert_eq!(ev("matrix.n < 3 || !ok"), json!(false));
    assert_eq!(ev("missing.deep == null"), json!(true));
    assert_eq!(ev("contains(name, 'd')"), json!(true));
    assert_eq!(ev("startsWith(name, 'A')"), json!(true));
    assert_eq!(ev("endsWith(name, 'x')"), json!(false));
    assert_eq!(ev("format('{0}-{1}-{{', name, matrix.n)"), json!("Ada-3-{"));
}

#[test]
fn wrong_types_error_with_real_positions() {
    // Static: the literal is the offending operand, at byte 1.
    let e = err("!'x'");
    assert_eq!((e.offset, e.line, e.column), (1, 1, 2), "{e}");
    assert!(e.message.contains("boolean") && e.message.contains("string"));

    let e = err("ok && 1 < 'a'");
    assert_eq!(e.offset, 10, "{e}");

    let e = err("contains(name, 5)");
    assert_eq!(e.offset, 15, "{e}");

    let e = err("1 == 'a'");
    assert_eq!(e.offset, 5, "{e}");

    // Dynamic: the type is only known once the context is read.
    let e = err("ok && matrix.os");
    assert_eq!((e.offset, e.column), (6, 7), "{e}");
    let e = err("matrix.os < 4");
    assert_eq!(e.offset, 0, "{e}");

    // Syntax errors carry positions too.
    let e = err("ok && ");
    assert_eq!(e.offset, 6, "{e}");
    let e = err("ok # 1");
    assert_eq!(e.offset, 3, "{e}");
    let e = err("nope(1)");
    assert_eq!(e.offset, 0, "{e}");
}

#[test]
fn positions_count_lines_and_are_against_the_whole_template() {
    let t = "echo hi\necho ${{ ok && 'x' }}";
    let e = parse_template(t).unwrap_err();
    assert_eq!(&t[e.offset..e.offset + 3], "'x'");
    assert_eq!((e.line, e.column), (2, 16), "{e}");

    // A runtime error inside a template is also positioned in the template.
    let t = "a ${{ ok }} b ${{ !matrix.os }}";
    let tpl = parse_template(t).unwrap();
    let e = tpl.render(&ctx()).unwrap_err();
    assert_eq!(&t[e.offset..e.offset + 9], "matrix.os");
}

#[test]
fn template_renders_text_and_values() {
    let t = parse_template("v=${{ matrix.n }} on ${{ matrix.os }}!").unwrap();
    assert_eq!(t.render(&ctx()).unwrap(), "v=3 on linux!");
    assert!(parse_template("${{ ok ").is_err());
    assert_eq!(parse_template("plain").unwrap().parts.len(), 1);
}

/// The values never appear in the command text. They travel as environment.
#[test]
fn bound_values_ride_in_the_environment_not_the_command() {
    let c = json!({"x": "$(touch /tmp/should-not-exist); rm -rf /"});
    let t = parse_template("echo ${{ x }} done").unwrap();
    let b = bind_for_shell(&t, &c).unwrap();
    assert_eq!(b.command, "echo \"${FORGE_EXPR_0}\" done");
    assert_eq!(
        b.env,
        vec![(
            "FORGE_EXPR_0".into(),
            "$(touch /tmp/should-not-exist); rm -rf /".into()
        )]
    );
    assert!(!b.command.contains("touch") && !b.command.contains("rm -rf"));
}

/// The injection attempt, run for real: the shell is the thing under test,
/// the marker lives in a private temp dir, and it must stay absent.
#[test]
fn injection_through_a_bound_value_does_not_execute() {
    let dir = std::env::temp_dir().join(format!("tegi{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("m");
    let hostile = [
        format!("$(touch {})", marker.display()),
        format!("`touch {}`", marker.display()),
        format!("x; touch {}", marker.display()),
        format!("x\" ; touch {} ; \"", marker.display()),
        format!("x' ; touch {} ; '", marker.display()),
    ];
    for h in hostile {
        let t = parse_template("printf %s ${{ x }} > out.txt").unwrap();
        let b = bind_for_shell(&t, &json!({"x": h})).unwrap();
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(&b.command).current_dir(&dir);
        for (k, v) in &b.env {
            cmd.env(k, v);
        }
        assert!(cmd.status().unwrap().success());
        assert!(!marker.exists(), "value executed: {h}");
        // The value arrived intact, as data.
        assert_eq!(std::fs::read_to_string(dir.join("out.txt")).unwrap(), h);
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Evaluation of a hostile value is plain data handling too.
#[test]
fn evaluating_a_hostile_value_runs_nothing() {
    let dir = std::env::temp_dir().join(format!("tegv{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("m");
    let c = json!({"x": format!("$(touch {})", marker.display())});
    assert_eq!(evaluate("startsWith(x, '$(')", &c).unwrap(), json!(true));
    assert!(parse_template("${{ x }}").unwrap().render(&c).is_ok());
    assert!(!marker.exists());
    std::fs::remove_dir_all(&dir).ok();
}
