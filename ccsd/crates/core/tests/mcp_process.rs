//! The shipped `ccsd-mcp` binary (ADR 0016): off by default, its own UID, one
//! JSON-RPC line per message on stdio. Core is not started here: the in-crate
//! tests (`src/mcp_tests.rs`) serve the tools against a fixture runtime over a
//! real socket. This test proves the process rules only.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

static BIN: std::sync::LazyLock<&str> =
    std::sync::LazyLock::new(|| &*std::env::var("CARGO_BIN_EXE_ccsd-mcp").unwrap().leak());

fn me() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn run(args: &[&str], stdin: &str) -> (Option<i32>, String, String) {
    let mut c = Command::new(*BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let (mut out, mut err) = (String::new(), String::new());
    c.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    (c.wait().unwrap().code(), out, err)
}

#[test]
fn it_is_off_unless_the_flag_is_given() {
    let uid = me().to_string();
    let (code, out, err) = run(
        &["--core-socket", "/nonexistent/s", "--mcp-uid", &uid],
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    );
    assert_eq!(code, Some(2));
    assert!(out.is_empty(), "it answered while off: {out}");
    assert!(err.contains("--enable-mcp"), "{err}");
}

#[test]
fn it_refuses_to_run_as_any_uid_but_its_own() {
    let other = (me() + 1).to_string();
    let (code, out, err) = run(
        &[
            "--enable-mcp",
            "--core-socket",
            "/nonexistent/s",
            "--mcp-uid",
            &other,
        ],
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    );
    assert_eq!(code, Some(2));
    assert!(out.is_empty());
    assert!(err.contains("--mcp-uid"), "{err}");
}

#[test]
fn enabled_under_its_uid_it_serves_lines_and_reports_an_unreachable_core() {
    let uid = me().to_string();
    let script = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"inspect_lease","arguments":{}}}"#,
    ]
    .join("\n");
    let (code, out, _) = run(
        &[
            "--enable-mcp",
            "--core-socket",
            "/nonexistent/s",
            "--mcp-uid",
            &uid,
        ],
        &script,
    );
    assert_eq!(code, Some(0));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].contains("ccsd-mcp"));
    assert!(lines[1].contains("not reachable"));
    assert!(lines[1].contains("\"isError\":true"));
}
