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
        host_credential_files: Vec::new(),
        container_env: Vec::new(),
        source_note: String::new(),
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

/// `no-root-assumptions`: the login HOME is the same private tmpfs every
/// container gets, owned by the uid the process runs as, and no `HOME=/tmp`.
#[test]
fn the_login_home_is_a_tmpfs_owned_by_the_container_uid() {
    let home = fake_home("owned", (NOW + 3600) * 1000);
    let cfg = apply_login_profile(&config(), &profile(), &home, &no_env, NOW).unwrap();
    let wt = scratch("owned-wt");
    let argv = docker_argv(&cfg, &wt, &[]).unwrap();
    let (uid, gid) = crate::owner_of_path(&wt).unwrap();
    let want = format!("{LOGIN_HOME}:rw,exec,mode=0700,uid={uid},gid={gid}");
    assert!(
        argv.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == want),
        "no owned login HOME {want} in {argv:?}"
    );
    assert!(!argv.iter().any(|a| a == "HOME=/tmp"), "{argv:?}");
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
        forge_test_skip::skipping!("no docker on this host");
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
        forge_test_skip::skipping!("alpine:3 is not present locally");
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

fn plan() -> egress::EgressPlan {
    egress::EgressPlan {
        policy_digest: "abc123".into(),
        proxy: "172.30.0.2:3128".parse().unwrap(),
        dns: "172.30.0.3".parse().unwrap(),
    }
}

fn confined_config() -> SandboxConfig {
    let mut cfg = config();
    cfg.network = "forge-egress".into();
    cfg
}

fn hosts(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn a_matching_plan_yields_proxy_env_dns_and_credential_mounts() {
    let home = fake_home("conf-ok", (NOW + 3600) * 1000);
    // Same set after trimming and lowercasing.
    let cfg = apply_login_profile_confined(
        &confined_config(),
        &profile(),
        &home,
        &no_env,
        NOW,
        Some(&plan()),
        &hosts(&["  API.Fake.Example "]),
    )
    .unwrap();
    let wt = scratch("conf-ok-wt");
    let argv = docker_argv(&cfg, &wt, &[]).unwrap().join(" ");
    assert!(
        argv.contains("HTTPS_PROXY=http://172.30.0.2:3128"),
        "{argv}"
    );
    assert!(argv.contains("--dns=172.30.0.3"), "{argv}");
    assert!(argv.contains("forge.egress-policy=abc123"), "{argv}");
    assert!(
        argv.contains(&format!(
            "-v {}:{}/.fake/creds.json:ro",
            home.join(".fake/creds.json").display(),
            LOGIN_HOME
        )),
        "{argv}"
    );
    assert!(
        argv.contains("forge.egress-allow=api.fake.example"),
        "{argv}"
    );
}

#[test]
fn a_plan_allowing_an_extra_host_is_refused() {
    let home = fake_home("conf-broad", (NOW + 3600) * 1000);
    let err = apply_login_profile_confined(
        &confined_config(),
        &profile(),
        &home,
        &no_env,
        NOW,
        Some(&plan()),
        &hosts(&["api.fake.example", "evil.example"]),
    )
    .unwrap_err();
    assert!(err.contains("evil.example"), "{err}");
}

#[test]
fn a_plan_missing_a_declared_host_is_refused() {
    let home = fake_home("conf-narrow", (NOW + 3600) * 1000);
    let err = apply_login_profile_confined(
        &confined_config(),
        &profile(),
        &home,
        &no_env,
        NOW,
        Some(&plan()),
        &hosts(&[]),
    )
    .unwrap_err();
    assert!(err.contains("api.fake.example"), "{err}");
}

#[test]
fn a_user_defined_network_without_a_plan_is_refused() {
    let home = fake_home("conf-noplan", (NOW + 3600) * 1000);
    let err = apply_login_profile_confined(
        &confined_config(),
        &profile(),
        &home,
        &no_env,
        NOW,
        None,
        &hosts(&["api.fake.example"]),
    )
    .unwrap_err();
    assert!(err.contains("egress_enforcement"), "{err}");
}

#[test]
fn open_networks_keep_the_existing_refusal_even_with_a_plan() {
    let home = fake_home("conf-open", (NOW + 3600) * 1000);
    for net in ["host", "bridge", "default"] {
        let mut cfg = config();
        cfg.network = net.into();
        let err = apply_login_profile_confined(
            &cfg,
            &profile(),
            &home,
            &no_env,
            NOW,
            Some(&plan()),
            &hosts(&["api.fake.example"]),
        )
        .unwrap_err();
        assert!(err.contains("limits egress to"), "{net}: {err}");
    }
}

/// Needs a live proxy plus a real docker network and firewall rules, which
/// the hermetic gate must never create.
#[test]
#[ignore = "needs a live policy proxy, a docker network and firewall rules; run by hand on a disposable host"]
fn a_confined_fake_cli_reaches_the_proxy_but_not_a_direct_ip() {}

/// `workctl-credential-config`: a profile whose host file was resolved to an
/// absolute path mounts exactly that file at the mount path, tells the agent
/// where it is, and never looks under the host HOME.
#[test]
fn a_resolved_host_file_is_mounted_and_the_agent_is_told_where() {
    let elsewhere = scratch("resolved-src");
    std::fs::write(
        elsewhere.join("login.json"),
        format!(r#"{{"oauth":{{"expiresAt":{}}}}}"#, (NOW + 3600) * 1000),
    )
    .unwrap();
    let empty_home = scratch("resolved-home");
    let mut p = profile();
    p.host_credential_files = vec![elsewhere.join("login.json")];
    p.container_env = vec![("FAKE_CONFIG_DIR".into(), format!("{}/.fake", LOGIN_HOME))];
    p.source_note =
        "source kind file chosen by credentials.fakecli in /cfg/workctl/config.yaml".into();

    let cfg = apply_login_profile(&config(), &p, &empty_home, &no_env, NOW).unwrap();
    let joined = cfg.docker_args.join(" ");
    let want = format!(
        "-v {}:{}/.fake/creds.json:ro",
        elsewhere.join("login.json").display(),
        LOGIN_HOME
    );
    assert!(joined.contains(&want), "got: {joined}");
    assert!(
        !joined.contains(&empty_home.display().to_string()),
        "the host HOME must not be consulted once a file is resolved: {joined}"
    );
    assert!(
        joined.contains(&format!("-e FAKE_CONFIG_DIR={}/.fake", LOGIN_HOME)),
        "got: {joined}"
    );

    // Missing: the refusal names the file, how it was chosen, and the hint.
    std::fs::remove_file(elsewhere.join("login.json")).unwrap();
    let err = check_login(&p, &empty_home, NOW).unwrap_err();
    assert!(err.contains("login not found"), "{err}");
    assert!(
        err.contains(&elsewhere.join("login.json").display().to_string()),
        "{err}"
    );
    assert!(
        err.contains("credentials.fakecli in /cfg/workctl/config.yaml"),
        "{err}"
    );
    assert!(err.contains("fakecli login"), "{err}");
    let _ = std::fs::remove_dir_all(&elsewhere);
    let _ = std::fs::remove_dir_all(&empty_home);
}

/// `no-root-assumptions`: the login profile owns HOME and its tmpfs mounts, so
/// an operator who names either one is refused before anything runs.
#[test]
fn a_login_profile_refuses_an_operator_home_or_tmpfs() {
    let home = fake_home("operator-home", (NOW + 3600) * 1000);
    for extra in [
        vec!["-e".to_string(), "HOME=/work/home".to_string()],
        vec!["--tmpfs".to_string(), "/scratch:rw".to_string()],
    ] {
        let mut cfg = config();
        cfg.docker_args = extra.clone();
        let err = apply_login_profile(&cfg, &profile(), &home, &no_env, NOW).unwrap_err();
        assert!(
            err.contains("owns HOME and its tmpfs mounts"),
            "{extra:?}: {err}"
        );
    }
}

/// `workctl-vendor-login-profiles`: two logins of one harness, each on its own
/// host file. Each argv mounts only its own file, and both containers tell
/// the CLI the same fixed config dir, so the file it reads is the mounted one.
#[test]
fn two_logins_mount_only_their_own_file_under_one_fixed_config_dir() {
    let home = fake_home("two-logins", (NOW + 3600) * 1000);
    let login = |tag: &str| {
        let dir = scratch(tag);
        let file = dir.join("credentials.json");
        std::fs::write(
            &file,
            format!(r#"{{"oauth":{{"expiresAt":{}}}}}"#, (NOW + 3600) * 1000),
        )
        .unwrap();
        AuthProfile {
            vendor: tag.into(),
            credential_paths: vec![".claude/.credentials.json".into()],
            api_key_env: vec!["ANTHROPIC_API_KEY".into()],
            egress_hosts: vec!["api.fake.example".into()],
            expiry_json_path: vec!["oauth".into(), "expiresAt".into()],
            login_hint: "Run `claude` on the host.".into(),
            host_credential_files: vec![file],
            container_env: vec![("CLAUDE_CONFIG_DIR".into(), format!("{LOGIN_HOME}/.claude"))],
            source_note: String::new(),
        }
    };
    let wt = scratch("two-logins-wt");
    let argv_for = |profile: &AuthProfile| {
        let cfg = apply_login_profile(&config(), profile, &home, &no_env, NOW).unwrap();
        docker_argv(&cfg, &wt, &[]).unwrap()
    };
    let sd = argv_for(&login("claude-sd"));
    let lg = argv_for(&login("claude-lg"));

    let mounts = |argv: &[String]| -> Vec<String> {
        argv.windows(2)
            .filter(|w| w[0] == "-v" && w[1].ends_with(":ro"))
            .map(|w| w[1].clone())
            .collect()
    };
    let (sd_mounts, lg_mounts) = (mounts(&sd), mounts(&lg));
    assert_eq!(sd_mounts.len(), 1, "{sd:?}");
    assert_eq!(lg_mounts.len(), 1, "{lg:?}");
    assert_ne!(
        sd_mounts[0], lg_mounts[0],
        "the two logins must mount different host files"
    );
    assert!(sd_mounts[0].contains("claude-sd"), "{sd_mounts:?}");
    assert!(lg_mounts[0].contains("claude-lg"), "{lg_mounts:?}");

    let config_dir = |argv: &[String]| -> Vec<String> {
        argv.windows(2)
            .filter(|w| w[0] == "-e" && w[1].starts_with("CLAUDE_CONFIG_DIR="))
            .map(|w| w[1].clone())
            .collect()
    };
    assert_eq!(
        config_dir(&sd),
        vec![format!("CLAUDE_CONFIG_DIR={LOGIN_HOME}/.claude")]
    );
    assert_eq!(config_dir(&sd), config_dir(&lg));
}
