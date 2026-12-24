//! `ctl-refuse-unconfined-run-step`: the real `workctl` binary, run as
//! `flow auto` on a one-step flow whose `run:` step has no `container:`, with
//! no flowd anywhere. Owner decision 3 of `docs/technical/control-flow-design.md`
//! (10 November 2026): such a step is refused outside the hidden
//! `--debug-no-sandbox`. The step would write a marker file, so the file's
//! absence is proof that nothing ran on the host.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::PathBuf;
use std::process::{Command, Output};

fn workctl() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak())
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
    marker: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        sweep_dead_scratch_dirs_a3c91e5d();
        let root = std::env::temp_dir().join(format!(
            "workctl-unconfined-run-step-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        let fx = Fixture {
            marker: root.join("MARKER"),
            db: root.join("repo.plan"),
            repo,
            root,
        };
        fx.setup(&[
            "vendor",
            "register",
            "echo",
            "--binary",
            "echo",
            "--args={prompt}",
            "--prompt-via",
            "arg",
            "--output",
            "text",
        ]);
        let flow = fx.root.join("bare.yaml");
        std::fs::write(
            &flow,
            format!(
                "name: bare\nsteps:\n  - id: write-marker\n    run: touch {}\n",
                fx.marker.display()
            ),
        )
        .expect("write flow yaml");
        fx.setup(&["flow", "register", "bare", "--file", flow.to_str().unwrap()]);
        fx
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(workctl());
        cmd.arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            // No flowd: a socket nothing listens on.
            .env("XDG_CONFIG_HOME", self.root.join("xdg-none"));
        cmd
    }

    fn setup(&self, args: &[&str]) {
        let out = self
            .command(args)
            .output()
            .expect("workctl must be runnable");
        assert!(
            out.status.success(),
            "workctl {:?} failed during setup:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn flow_auto(&self, extra: &[&str]) -> Output {
        let mut args = vec!["flow", "auto", "bare", "--vendor", "echo"];
        args.extend_from_slice(extra);
        self.command(&args)
            .output()
            .expect("workctl must be runnable")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(out: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn flow_auto_refuses_a_run_step_with_no_container_and_runs_nothing() {
    let fx = Fixture::new("refused");
    let out = fx.flow_auto(&[]);
    let all = text(&out);
    assert!(!out.status.success(), "must exit non-zero:\n{all}");
    assert!(all.contains("write-marker"), "must name the step:\n{all}");
    assert!(all.contains("container:"), "must say how to fix it:\n{all}");
    assert!(
        !fx.marker.exists(),
        "the refused step ran on the host:\n{all}"
    );
}

#[test]
fn flow_auto_with_the_debug_flag_runs_the_step_on_the_host() {
    let fx = Fixture::new("permitted");
    let out = fx.flow_auto(&["--debug-no-sandbox"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        fx.marker.exists(),
        "the permitted step did not run:\n{}",
        text(&out)
    );
}

#[test]
fn flow_auto_help_does_not_print_the_debug_flag() {
    let fx = Fixture::new("help");
    let out = fx.command(&["flow", "auto", "--help"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("debug-no-sandbox"),
        "{}",
        text(&out)
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_a3c91e5d() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
