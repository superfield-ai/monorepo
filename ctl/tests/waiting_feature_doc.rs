//! `forgectl-waiting-state-followups`: the two rules a person has to know
//! while a feature waits on its checklist. The repository's `AGENTS.md` says
//! its build dir stays, and ctl's release notes say all hosts upgrade together.

use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn the_root_agents_file_states_that_the_build_dir_waits_for_the_last_tick() {
    let agents = read("../AGENTS.md");
    let rule = agents
        .lines()
        .find(|line| line.contains("build-output register"))
        .expect("the build dir step");
    // Since `single-feature-landing-uses-merge-feature-no-push` the landing frees the dir, and
    // release frees only a dir that nothing has open: a feature with an open criterion keeps it.
    assert!(
        rule.contains(
            "`forgectl build-output release` frees only merged or abandoned features' dirs \
             that nothing has open, never by age."
        ),
        "{rule}"
    );
}

#[test]
fn the_release_notes_say_all_hosts_must_upgrade_together() {
    assert!(read("CHANGELOG.md").contains("**All hosts must upgrade together.**"));
    assert!(read("AGENTS.md").contains("### Release notes"));
}
