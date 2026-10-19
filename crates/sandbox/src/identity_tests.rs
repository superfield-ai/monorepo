//! `secret-identity-delivery` sandbox tests. Fake ids and temp dirs only.

use super::identity::*;
use super::*;

fn config() -> SandboxConfig {
    SandboxConfig {
        image: "img".into(),
        ..SandboxConfig::default()
    }
}

#[test]
fn profile_identity_beats_the_worktree_owner() {
    let dir = std::env::temp_dir().join(format!("forge-identity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (owner_uid, owner_gid) = owner_of_path(&dir).unwrap();
    let (uid, gid) = (owner_uid + 4242, owner_gid + 4243);
    let mut c = config();
    set_container_identity(&mut c, uid, gid);
    let argv = docker_argv(&c, &dir, &[]).unwrap();
    let users: Vec<_> = argv
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--user")
        .collect();
    assert_eq!(users.len(), 1, "{argv:?}");
    assert_eq!(argv[users[0].0 + 1], format!("{uid}:{gid}"));
    assert!(!argv.contains(&format!("{owner_uid}:{owner_gid}")));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn setting_identity_replaces_every_earlier_user_flag() {
    let mut c = config();
    c.docker_args = vec![
        "--user".into(),
        "0:0".into(),
        "-u".into(),
        "1:1".into(),
        "--user=2:2".into(),
        "--rm".into(),
    ];
    set_container_identity(&mut c, 7, 8);
    assert_eq!(c.docker_args, vec!["--rm", "--user", "7:8"]);
}

#[test]
fn secret_mount_is_read_only_at_run_secrets() {
    let args = secret_mount_args(Path::new("/x/y"));
    assert_eq!(args, vec!["-v", "/x/y:/run/secrets:ro"]);
}

#[test]
fn builders_with_the_socket_env_or_secret_mount_are_flagged() {
    assert_eq!(builder_credential_violation(&config(), &[]), None);
    let mut c = config();
    c.docker_args = vec![
        "-v".into(),
        "/var/run/docker.sock:/var/run/docker.sock".into(),
    ];
    assert!(builder_credential_violation(&c, &[])
        .unwrap()
        .contains("docker socket"));
    let mut c = config();
    c.docker_args = secret_mount_args(Path::new("/s"));
    assert!(builder_credential_violation(&c, &[])
        .unwrap()
        .contains("secret mount"));
    let mut c = config();
    c.docker_args = vec!["--env-file".into(), "/e".into()];
    assert!(builder_credential_violation(&c, &[]).is_some());
    assert!(builder_credential_violation(&config(), &[("K".into(), "v".into())]).is_some());
    let mut c = config();
    c.env = vec!["TOKEN".into()];
    assert!(builder_credential_violation(&c, &[]).is_some());
}
