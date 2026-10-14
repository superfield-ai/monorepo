// `flowd-xdg-default-paths`: flowd's same-user layout, resolved from the XDG
// variables and HOME passed in rather than read from the process.

use super::{FlowdLayout, XdgEnv};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

fn home_only() -> FlowdLayout {
    FlowdLayout::user(&XdgEnv {
        home: Some(OsStr::new("/home/u")),
        ..Default::default()
    })
    .expect("an absolute HOME resolves a user layout")
}

fn all_paths(layout: &FlowdLayout) -> Vec<&Path> {
    vec![
        &layout.config,
        &layout.policy,
        &layout.socket,
        &layout.run_root,
        &layout.cache_root,
        &layout.log_root,
        &layout.repos_root,
        &layout.context_root,
        &layout.durable_root,
    ]
    .into_iter()
    .map(PathBuf::as_path)
    .collect()
}

#[test]
fn with_only_home_every_path_is_under_home_at_the_xdg_spec_defaults() {
    let layout = home_only();
    assert_eq!(layout.config, PathBuf::from("/home/u/.config/flowd/config.yaml"));
    assert_eq!(layout.policy, PathBuf::from("/home/u/.config/flowd/policy.yaml"));
    assert_eq!(layout.cache_root, PathBuf::from("/home/u/.cache/flowd"));
    assert_eq!(layout.log_root, PathBuf::from("/home/u/.local/state/flowd/log"));
    assert_eq!(layout.repos_root, PathBuf::from("/home/u/.local/state/flowd/repos"));
    assert_eq!(
        layout.context_root,
        PathBuf::from("/home/u/.local/state/flowd/context")
    );
    assert_eq!(
        layout.durable_root,
        PathBuf::from("/home/u/.local/state/flowd/durable")
    );
    // No XDG_RUNTIME_DIR: the runtime tree falls back inside the state tree.
    assert_eq!(
        layout.socket,
        PathBuf::from("/home/u/.local/state/flowd/run/flowd.sock")
    );
    assert_eq!(layout.run_root, PathBuf::from("/home/u/.local/state/flowd/run/runs"));
    for path in all_paths(&layout) {
        assert!(path.starts_with("/home/u"), "{} left HOME", path.display());
    }
}

#[test]
fn each_xdg_variable_moves_only_its_own_paths() {
    let layout = FlowdLayout::user(&XdgEnv {
        config_home: Some(OsStr::new("/xc")),
        runtime_dir: Some(OsStr::new("/xr")),
        cache_home: Some(OsStr::new("/xk")),
        state_home: Some(OsStr::new("/xs")),
        home: Some(OsStr::new("/home/u")),
    })
    .unwrap();
    assert_eq!(layout.config, PathBuf::from("/xc/flowd/config.yaml"));
    assert_eq!(layout.policy, PathBuf::from("/xc/flowd/policy.yaml"));
    assert_eq!(layout.socket, PathBuf::from("/xr/flowd/flowd.sock"));
    assert_eq!(layout.run_root, PathBuf::from("/xr/flowd/runs"));
    assert_eq!(layout.cache_root, PathBuf::from("/xk/flowd"));
    assert_eq!(layout.log_root, PathBuf::from("/xs/flowd/log"));
    assert_eq!(layout.durable_root, PathBuf::from("/xs/flowd/durable"));

    let runtime_only = FlowdLayout::user(&XdgEnv {
        runtime_dir: Some(OsStr::new("/xr")),
        home: Some(OsStr::new("/home/u")),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(runtime_only.socket, PathBuf::from("/xr/flowd/flowd.sock"));
    assert_eq!(runtime_only.config, home_only().config);
    assert_eq!(runtime_only.cache_root, home_only().cache_root);
}

#[test]
fn relative_or_empty_xdg_values_are_ignored() {
    let layout = FlowdLayout::user(&XdgEnv {
        config_home: Some(OsStr::new("relative")),
        runtime_dir: Some(OsStr::new("")),
        cache_home: Some(OsStr::new("rel/cache")),
        state_home: Some(OsStr::new("")),
        home: Some(OsStr::new("/home/u")),
    })
    .unwrap();
    assert_eq!(layout, home_only());
}

#[test]
fn no_home_and_no_xdg_resolves_no_user_layout() {
    assert_eq!(FlowdLayout::user(&XdgEnv::default()), None);
    assert_eq!(
        FlowdLayout::user(&XdgEnv {
            home: Some(OsStr::new("relative/home")),
            ..Default::default()
        }),
        None
    );
}

#[test]
fn the_no_layout_refusal_names_the_cause_and_the_fix() {
    let why = super::NO_USER_LAYOUT_REFUSAL;
    assert!(why.contains("no HOME or XDG directories"), "{why}");
    assert!(why.contains("--config"), "{why}");
}

/// With no HOME the client socket stays unset rather than becoming the
/// protected install's socket.
#[test]
fn the_pure_resolution_default_socket_is_not_the_system_socket() {
    let config = super::resolve(&super::Overrides::default(), &super::Env::default(), None, None, None)
        .unwrap();
    assert_ne!(config.flowd_socket.value, FlowdLayout::system().socket);
}

#[test]
fn the_user_layout_shares_no_path_with_the_system_layout() {
    let system = FlowdLayout::system();
    let user = home_only();
    for (u, s) in all_paths(&user).into_iter().zip(all_paths(&system)) {
        assert_ne!(u, s);
    }
    assert!(system.socket.starts_with("/run/flowd"));
}
