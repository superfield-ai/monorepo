// The shared launcher rule in `support/launcher.rs`: FASTENV_THROWAWAY_NS wins, then FASTENV_HOST_GRANT=1
// selects the installed launcher, else the workspace build.

#[path = "support/launcher.rs"]
mod launcher_rule;

use fastenv::grant::GRANT_PATH;
use fastenv::throwaway::Launcher;
use std::ffi::OsString;
use std::path::PathBuf;

fn pick(grant: Option<&str>, ns: Option<&str>) -> Launcher {
    launcher_rule::choose(
        grant.map(OsString::from),
        ns.map(OsString::from),
        PathBuf::from("/w"),
        PathBuf::from("/t"),
    )
}

#[test]
fn the_host_grant_selects_the_installed_launcher() {
    match pick(Some("1"), None) {
        Launcher::Named(p) => assert_eq!(p, PathBuf::from(GRANT_PATH)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_named_launcher_wins_over_the_host_grant() {
    match pick(Some("1"), Some("/n/ns")) {
        Launcher::Named(p) => assert_eq!(p, PathBuf::from("/n/ns")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn with_neither_the_workspace_build_is_used() {
    for grant in [None, Some("0"), Some("")] {
        assert!(
            matches!(pick(grant, None), Launcher::Workspace { .. }),
            "{grant:?}"
        );
    }
}
