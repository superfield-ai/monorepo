//! `sandboxed-cli-login`: fake vendor CLI, fake credential file. Nothing here
//! reads the real host HOME.

use super::*;
use std::path::PathBuf;

const NOW: u64 = 1_800_000_000;

fn profile() -> AuthProfile {
    AuthProfile {
        vendor: "fakecli".into(),
        credential_paths: vec![".fake/creds.json".into()],
        api_key_env: vec!["FAKE_API_KEY".into()],
        egress_hosts: vec!["api.fake.example".into()],
        expiry_json_path: vec!["oauth".into(), "expiresAt".into()],
        login_hint: "Run `fakecli login` on the host.".into(),
    }
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("forge-login-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_home(tag: &str, expires_ms: u64) -> PathBuf {
    let home = scratch(tag);
    std::fs::create_dir_all(home.join(".fake")).unwrap();
    std::fs::write(
        home.join(".fake/creds.json"),
        format!(r#"{{"oauth":{{"expiresAt":{}}}}}"#, expires_ms),
    )
    .unwrap();
    // A neighbour that must stay invisible.
    std::fs::write(home.join(".fake/other-secret"), "neighbour").unwrap();
    home
}

fn no_env(_: &str) -> Option<String> {
    None
}

fn config() -> SandboxConfig {
    SandboxConfig {
        image: "alpine:3".into(),
        ..SandboxConfig::default()
    }
}

#[test]
fn credentials_are_mounted_read_only_into_a_private_home() {
    let home = fake_home("mount", (NOW + 3600) * 1000);
    let cfg = apply_login_profile(&config(), &profile(), &home, &no_env, NOW).unwrap();
    let wt = scratch("mount-wt");
    let argv = docker_argv(&cfg, &wt, &[]).unwrap().join(" ");
    let want = format!(
        "-v {}:{}/.fake/creds.json:ro",
        home.join(".fake/creds.json").display(),
        LOGIN_HOME
    );
    assert!(argv.contains(&want), "{}", argv);
    assert!(argv.contains(&format!("HOME={}", LOGIN_HOME)), "{}", argv);
    assert!(argv.contains("--tmpfs"), "{}", argv);
    assert!(!argv.contains("other-secret"), "{}", argv);
    assert!(
        !argv.contains(&format!("-v {}:", home.display())),
        "whole HOME mounted"
    );
    assert!(
        argv.contains("forge.egress-allow=api.fake.example"),
        "{}",
        argv
    );
}

#[test]
fn an_api_key_in_the_environment_is_refused() {
    let home = fake_home("key-env", (NOW + 3600) * 1000);
    let env = |n: &str| (n == "FAKE_API_KEY").then(|| "sk-fake".to_string());
    let err = apply_login_profile(&config(), &profile(), &home, &env, NOW).unwrap_err();
    assert!(err.contains("FAKE_API_KEY"), "{}", err);
}

#[test]
fn an_api_key_in_the_forward_list_or_args_is_refused() {
    let home = fake_home("key-fwd", (NOW + 3600) * 1000);
    let mut cfg = config();
    cfg.env = vec!["FAKE_API_KEY".into()];
    assert!(apply_login_profile(&cfg, &profile(), &home, &no_env, NOW).is_err());
    let mut cfg = config();
    cfg.docker_args = vec!["-e".into(), "FAKE_API_KEY=x".into()];
    assert!(apply_login_profile(&cfg, &profile(), &home, &no_env, NOW).is_err());
    let mut cfg = config();
    cfg.docker_args = vec!["--env-file=/x".into()];
    assert!(apply_login_profile(&cfg, &profile(), &home, &no_env, NOW).is_err());
}

#[test]
fn an_open_network_is_refused_with_a_declared_egress_list() {
    let home = fake_home("net", (NOW + 3600) * 1000);
    for net in ["host", "bridge"] {
        let mut cfg = config();
        cfg.network = net.into();
        let err = apply_login_profile(&cfg, &profile(), &home, &no_env, NOW).unwrap_err();
        assert!(err.contains("egress"), "{}", err);
    }
    let mut cfg = config();
    cfg.network = "forge-egress".into();
    assert!(apply_login_profile(&cfg, &profile(), &home, &no_env, NOW).is_ok());
}

#[test]
fn a_missing_login_fails_with_an_actionable_message() {
    let home = scratch("missing");
    let err = apply_login_profile(&config(), &profile(), &home, &no_env, NOW).unwrap_err();
    assert!(err.contains("missing"), "{}", err);
    assert!(err.contains("fakecli login"), "{}", err);
}

#[test]
fn an_expired_login_fails_with_an_actionable_message() {
    let home = fake_home("expired", (NOW - 10) * 1000);
    let err = apply_login_profile(&config(), &profile(), &home, &no_env, NOW).unwrap_err();
    assert!(err.contains("expired"), "{}", err);
    assert!(err.contains("fakecli login"), "{}", err);
}

#[test]
fn credential_paths_cannot_escape_home() {
    let home = fake_home("escape", (NOW + 3600) * 1000);
    for bad in ["../etc/passwd", "/etc/passwd", ""] {
        let mut p = profile();
        p.credential_paths = vec![bad.into()];
        assert!(check_login(&p, &home, NOW).is_err(), "{:?}", bad);
    }
}

/// Real container: the fake CLI reads its credential and nothing else, cannot
/// modify the credential, and never sees an API key.
#[test]
fn a_confined_fake_cli_reads_only_its_credential_and_cannot_write_it() {
    if !docker_available() || !program_answers_version("docker") {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let have = Command::new("docker")
        .args(["image", "inspect", "alpine:3"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !have {
        eprintln!("skipping: alpine:3 is not present locally");
        return;
    }
    let home = fake_home("real", (NOW + 3600) * 1000);
    let wt = scratch("real-wt");
    let outside = scratch("real-outside");
    std::fs::write(outside.join("host-file"), "host secret").unwrap();
    let cfg = apply_login_profile(&config(), &profile(), &home, &no_env, NOW).unwrap();
    let volumes = [format!("{}:{}", wt.display(), wt.display())];
    let script = format!(
        "cat $HOME/.fake/creds.json >/dev/null || echo READ_FAILED; \
         (echo tampered > $HOME/.fake/creds.json) 2>/dev/null && echo WROTE_CRED; \
         (rm $HOME/.fake/creds.json) 2>/dev/null && echo REMOVED_CRED; \
         cat $HOME/.fake/other-secret 2>/dev/null && echo SAW_NEIGHBOUR; \
         cat {}/host-file 2>/dev/null && echo SAW_HOST_FILE; \
         test -z \"$FAKE_API_KEY\" || echo HAS_KEY; \
         echo ok > $HOME/.fake/scratch-write || echo NO_SCRATCH",
        outside.display()
    );
    let (program, args) = confine(&cfg, &wt, &volumes, "sh", &["-c".to_string(), script]).unwrap();
    let out = Command::new(program)
        .args(args)
        .env("FAKE_API_KEY", "sk-should-not-leak")
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    for bad in [
        "READ_FAILED",
        "WROTE_CRED",
        "REMOVED_CRED",
        "SAW_NEIGHBOUR",
        "SAW_HOST_FILE",
        "HAS_KEY",
        "NO_SCRATCH",
        "neighbour",
        "host secret",
    ] {
        assert!(!text.contains(bad), "{} in: {}", bad, text);
    }
    let on_host = std::fs::read_to_string(home.join(".fake/creds.json")).unwrap();
    assert!(
        on_host.contains("expiresAt"),
        "host credential changed: {}",
        on_host
    );
}
