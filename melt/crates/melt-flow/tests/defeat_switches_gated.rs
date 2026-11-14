//! No release build exports a defeat switch (MELT-N-9). `FlowHandler::defeat_adopt_for_test`,
//! `FlowHandler::defeat_run_check_for_test` and `InferencePromptPort::without_adopt_for_test` are compiled only
//! under `cfg(test)` or the `defeat` feature. This reads the sources and requires the gate on each, and on every
//! other `pub fn` named `*_for_test`.

const GATE: &str = r#"#[cfg(any(test, feature = "defeat"))]"#;

fn gated(source: &str, fn_name: &str) -> bool {
    let lines: Vec<&str> = source.lines().collect();
    let Some(at) = lines
        .iter()
        .position(|l| l.trim_start().starts_with(&format!("pub fn {fn_name}(")))
    else {
        panic!("{fn_name} is gone: update this test");
    };
    for l in lines[..at].iter().rev() {
        let t = l.trim();
        if t.starts_with("///") {
            continue;
        }
        if t == GATE {
            return true;
        }
        if t.starts_with("#[") {
            continue;
        }
        break;
    }
    false
}

fn for_test_fns(source: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(|l| {
            let t = l.trim_start().strip_prefix("pub fn ")?;
            let name = t.split('(').next()?;
            name.ends_with("_for_test").then(|| name.to_string())
        })
        .collect()
}

#[test]
fn every_defeat_switch_is_compiled_only_under_test_or_the_defeat_feature() {
    let host = include_str!("../src/host.rs");
    let port = include_str!("../src/prompt_port.rs");
    for name in ["defeat_adopt_for_test", "defeat_run_check_for_test"] {
        assert!(
            gated(host, name),
            "{name} is public in a release build: it needs {GATE}"
        );
    }
    assert!(
        gated(port, "without_adopt_for_test"),
        "without_adopt_for_test is public in a release build: it needs {GATE}"
    );
}

#[test]
fn no_other_for_test_function_is_public_without_the_gate() {
    for (file, source) in [
        ("host.rs", include_str!("../src/host.rs")),
        ("prompt_port.rs", include_str!("../src/prompt_port.rs")),
    ] {
        for name in for_test_fns(source) {
            assert!(gated(source, &name), "{file}: {name} needs {GATE}");
        }
    }
}
