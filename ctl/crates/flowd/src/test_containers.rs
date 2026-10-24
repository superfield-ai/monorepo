//! Test-only helper: every container a flowd unit test starts goes through
//! [`TestContainers`]. It stamps the container with the test run label and
//! `--rm`, and removes everything under that label when it drops, pass or
//! fail. A container still present after the removal fails the test by name
//! (`ctl-test-container-cleanup`).

use std::process::Command;

/// The label every test-started container carries. The value is unique per
/// [`TestContainers`], so one test's check never sees another test's
/// containers.
pub(crate) const TEST_RUN_LABEL_KEY: &str = "flowd.test-run";

/// Ids of containers (running or not) that carry `label` (`key=value`).
fn containers_labelled(label: &str) -> Vec<String> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--no-trunc",
            "--filter",
            &format!("label={label}"),
        ])
        .output()
        .expect("docker ps");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// `Err` names every container still carrying `label`.
fn assert_none_left(label: &str) -> Result<(), String> {
    let left = containers_labelled(label);
    if left.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "test containers leaked past their test, still labelled {label}: {left:?}"
        ))
    }
}

/// A drop guard for one test's containers.
pub(crate) struct TestContainers {
    label: String,
}

impl TestContainers {
    pub(crate) fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        TestContainers {
            label: format!("{TEST_RUN_LABEL_KEY}={tag}-{}-{nanos}", std::process::id()),
        }
    }

    /// `docker run -d --rm alpine:3 sleep 300` with the test run label and
    /// `labels` (each `key=value`); returns the full container id.
    pub(crate) fn sleeper(&self, labels: &[&str]) -> String {
        let mut args = vec!["run", "-d", "--rm", "--label", self.label.as_str()];
        for label in labels {
            args.push("--label");
            args.push(label);
        }
        args.extend(["alpine:3", "sleep", "300"]);
        let output = Command::new("docker")
            .args(&args)
            .output()
            .expect("docker run");
        assert!(output.status.success(), "{:?}", output);
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Removes everything under the label, then checks none is left.
    fn sweep(&self) -> Result<(), String> {
        for id in containers_labelled(&self.label) {
            let _ = Command::new("docker")
                .args(["rm", "-f", "-v", &id])
                .output();
        }
        assert_none_left(&self.label)
    }
}

impl Drop for TestContainers {
    fn drop(&mut self) {
        let swept = self.sweep();
        // A panic already unwinding owns the failure: panicking again here
        // would abort. The sweep above still ran.
        if !std::thread::panicking() {
            if let Err(message) = swept {
                panic!("{message}");
            }
        }
    }
}

/// Like [`TestContainers`]' check, for a docker-api test's run label.
pub(crate) fn leaks_under(label: &str) -> Result<(), String> {
    assert_none_left(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> bool {
        let ok = forge_sandbox::docker_available()
            && Command::new("docker")
                .args(["image", "inspect", "alpine:3"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        if !ok {
            forge_test_skip::skipping!("no docker, or no alpine:3, on this host");
        }
        ok
    }

    fn exists(id: &str) -> bool {
        !String::from_utf8_lossy(
            &Command::new("docker")
                .args(["ps", "-aq", "--filter", &format!("id={id}")])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .is_empty()
    }

    /// The guard removes its containers when the test body panics.
    #[test]
    fn the_guard_removes_a_sleeper_when_the_test_panics() {
        if !ready() {
            return;
        }
        let id = std::sync::Mutex::new(String::new());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let scope = TestContainers::new("guard-panics");
            *id.lock().unwrap() = scope.sleeper(&[]);
            panic!("the test fails before any cleanup of its own");
        }));
        assert!(result.is_err());
        let id = id.lock().unwrap().clone();
        assert!(!id.is_empty());
        assert!(!exists(&id), "container {id} survived a failed test");
    }

    /// The guard removes its containers when the test passes.
    #[test]
    fn the_guard_removes_a_sleeper_when_the_test_passes() {
        if !ready() {
            return;
        }
        let scope = TestContainers::new("guard-passes");
        let label = scope.label.clone();
        let id = scope.sleeper(&[]);
        assert!(exists(&id));
        drop(scope);
        assert!(!exists(&id));
        assert_eq!(assert_none_left(&label), Ok(()));
    }

    /// The leak check names the container a test left behind.
    #[test]
    fn the_leak_check_fails_by_name_for_a_labelled_container_still_present() {
        if !ready() {
            return;
        }
        let label = format!("{TEST_RUN_LABEL_KEY}=leak-check-{}", std::process::id());
        let out = Command::new("docker")
            .args([
                "run", "-d", "--rm", "--label", &label, "alpine:3", "sleep", "300",
            ])
            .output()
            .unwrap();
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let verdict = assert_none_left(&label);
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &id])
            .output();
        let message = verdict.expect_err("a labelled container is still present");
        assert!(message.contains(&id), "{message}");
        assert!(message.contains(&label), "{message}");
        assert_eq!(assert_none_left(&label), Ok(()));
    }
}
