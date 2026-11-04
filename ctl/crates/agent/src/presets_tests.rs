//! `codex-native-profile-disables-plugin-fetch`: every codex argv forge-agent builds carries
//! `-c features.plugins=false`, run against a scripted codex stand-in (never a real codex).
//!
//! The stand-in prints its argv one per line. Like codex 0.166, when the override is missing it starts a
//! detached background "plugin fetch" that outlives it as an orphan. The leak report then scans `/proc` for any
//! process naming the turn's token, the same scan `crates/fastenv/tests/wire_vendor_cli.rs` uses.
//!
//! Defeat run: make `harness_required_args("codex")` return `&[]` and drop the override from the `codex` preset.
//! Both tests then fail: the flag is missing from the command line and the leak report names the orphan.

use super::*;
use crate::{invoke, render_args, InvokeOptions};
use forge_core::RegisteredVendor;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A fresh scratch dir for one test, under the system temp dir the other forge-agent tests use.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("forge-agent-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A codex stand-in: prints its argv, and without the override starts an orphan named by `token`.
fn stand_in(dir: &Path, token: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("codex");
    let script = format!(
        "#!/bin/sh\n\
         case \" $* \" in\n\
           *\" -c features.plugins=false \"*) ;;\n\
           *) ( sh -c 'sleep 30; :' {token} </dev/null >/dev/null 2>&1 & ) ;;\n\
         esac\n\
         printf '%s\\n' \"$@\"\n"
    );
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn codex_vendor(bin: &Path, args: Vec<String>) -> RegisteredVendor {
    let p = find("codex").unwrap();
    RegisteredVendor {
        id: "codex-local".to_string(),
        binary: bin.display().to_string(),
        args,
        prompt_delivery: p.prompt_delivery,
        output: p.output(),
        error_field: p.error_field(),
        usage_tokens_field: None,
        usage_cost_field: p.usage_cost_field(),
        harness: Some("codex".to_string()),
        login: None,
        resume_flag: None,
        created_at: 0,
        updated_at: 0,
    }
}

/// Every live process, other than this one, whose command line names `token`.
fn procs_mentioning(token: &str) -> Vec<u32> {
    let me = std::process::id();
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let named = std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| String::from_utf8_lossy(&b).contains(token))
            .unwrap_or(false);
        let live = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit_once(')')
                    .and_then(|(_, r)| r.trim_start().chars().next())
            })
            .is_some_and(|c| c != 'Z' && c != 'X');
        if named && live {
            out.push(pid);
        }
    }
    out
}

/// No process of the turn may remain. A short grace lets a detached child get far enough to be seen. Whatever is
/// found is killed by exact pid, so a failing run leaves nothing behind.
fn leak_report(token: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let left = procs_mentioning(token);
        if !left.is_empty() {
            for p in &left {
                // SAFETY: an exact pid this test found by its own token.
                unsafe { libc_kill(*p as i32, 9) };
            }
            return Err(format!("orphaned child of the codex turn: {left:?}"));
        }
        if Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

/// The override is on the command line as one consecutive `-c features.plugins=false` pair.
fn has_override(argv: &[String]) -> bool {
    argv.windows(2)
        .any(|w| w[0] == "-c" && w[1] == "features.plugins=false")
}

fn run_turn(name: &str, args: Vec<String>, sandbox: Option<Vec<String>>) -> Vec<String> {
    let dir = scratch(name);
    let token = format!("forge-codex-plugin-fetch-{name}-{}", std::process::id());
    let bin = stand_in(&dir, &token);
    let v = codex_vendor(&bin, args);
    let opts = InvokeOptions {
        timeout: Duration::from_secs(30),
        cwd: Some(dir.clone()),
        sandbox,
    };
    let run = invoke(&v, "do the thing", &opts).expect("the stand-in turn runs");
    let argv: Vec<String> = run.reply.lines().map(str::to_string).collect();
    let leak = leak_report(&token);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        has_override(&argv),
        "codex ran without -c features.plugins=false: {argv:?}"
    );
    leak.expect("no orphaned child after the codex turn");
    argv
}

#[test]
fn the_codex_preset_turn_disables_the_plugin_fetch_and_leaves_no_orphan() {
    let argv = run_turn("preset", find("codex").unwrap().args(), None);
    assert_eq!(argv[0], "exec");
    assert_eq!(
        argv.iter()
            .filter(|a| *a == "features.plugins=false")
            .count(),
        1,
        "the override is not doubled: {argv:?}"
    );
}

/// A codex registration that does not list the override, run the way the native keyless profile runs a turn:
/// under a wrapper that splices the vendor in at `{cmd}`. The override is still on the command line.
#[test]
fn a_codex_registration_without_the_override_gets_it_under_a_wrapper() {
    assert!(native_keyless_profile("codex").is_some());
    let wrapper = vec![
        "/usr/bin/env".to_string(),
        forge_sandbox::CMD_PLACEHOLDER.to_string(),
    ];
    let argv = run_turn(
        "manual",
        vec!["exec".to_string(), "--skip-git-repo-check".to_string()],
        Some(wrapper),
    );
    assert_eq!(&argv[..3], ["exec", "-c", "features.plugins=false"]);
}

#[test]
fn harness_args_adds_the_codex_override_once_and_leaves_other_harnesses_alone() {
    let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    assert_eq!(
        harness_args("codex", s(&["exec", "--json"])),
        s(&["exec", "-c", "features.plugins=false", "--json"])
    );
    assert_eq!(
        harness_args("codex", s(&["{prompt}"])),
        s(&["-c", "features.plugins=false", "{prompt}"])
    );
    let preset = find("codex").unwrap().args();
    assert_eq!(harness_args("codex", preset.clone()), preset);
    assert_eq!(harness_args("claude", s(&["-p"])), s(&["-p"]));
    let mut v = codex_vendor(Path::new("codex"), s(&["exec"]));
    assert!(has_override(&render_args(&v, "p")));
    v.harness = None;
    v.id = "opencode".to_string();
    assert_eq!(render_args(&v, "p"), s(&["exec"]));
}
