//! `melt native-default-gate` through the real binary. Pure computation: no container, no network, never skips.
//! Advisory evidence. The gate refuses today and changes no default.

use std::process::Command;

fn gate(args: &[&str]) -> (i32, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_melt"))
        .arg("native-default-gate")
        .args(args)
        .output()
        .unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
    )
}

#[test]
fn the_gate_refuses_today_names_the_consumers_and_the_open_owner_decision() {
    let (code, out) = gate(&[]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("REFUSED"), "{out}");
    assert!(out.contains("owner decision"), "{out}");
    for id in [
        "testpg",
        "testmail",
        "melt-deploy-apps",
        "platform-task-executor",
    ] {
        assert!(out.contains(&format!("refused: {id}:")), "{id}: {out}");
    }
    assert!(out.contains("legacy launcher"), "{out}");
}

#[test]
fn defeat_run_a_moved_cutover_base_does_not_make_the_gate_accept() {
    let (code, out) = gate(&["--base", "feedface"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("cutover base feedface"), "{out}");
}

#[test]
fn a_bad_argument_is_a_usage_error() {
    let (code, _) = gate(&["--accept"]);
    assert_eq!(code, 2);
}
