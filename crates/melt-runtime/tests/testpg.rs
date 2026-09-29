use melt_runtime::testpg::{start_or_skip, sweep_orphans, LABEL};
use std::process::Command;

fn count_labelled() -> usize {
    let out = Command::new("docker")
        .args(["ps", "-aq", "--filter", &format!("label={LABEL}")])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .count()
}

#[test]
fn starts_answers_and_cleans_up() {
    let before = count_labelled();
    let Some(pg) = start_or_skip() else { return };
    assert_eq!(pg.psql("select 1+1").unwrap(), "2");
    assert!(pg.port > 1024);
    assert_eq!(count_labelled(), before + 1);
    drop(pg);
    assert_eq!(
        count_labelled(),
        before,
        "container must be gone after drop"
    );
    let _ = sweep_orphans;
}
