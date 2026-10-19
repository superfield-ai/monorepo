//! Deterministic runtime names and per-attempt labels
//! (`runtime-name-reconcile`; spec:
//! `docs/code-reivew/20260917-134455-astra/02-durability-lifecycle-and-evidence.md`,
//! "Persist deterministic runtime names before create/start, label
//! resources by attempt, and reconcile those names on restart").
//!
//! Every container an attempt runs in is created `--name <runtime name>`
//! where the name is a pure function of (instance id, attempt id)
//! ([`runtime_name`]), and the name is persisted on the attempt record
//! ([`forge_flowd_protocol::AttemptRecord::runtime_name`]) *before* the
//! first `docker run`. After a crash the restarting daemon therefore asks
//! Docker about that exact name ([`inspect_container`]) instead of
//! guessing from labels, and can tell "still running" from "exited" from
//! "never existed" — which is what lets it adopt, settle, or refuse to
//! re-run an attempt whose start outcome is uncertain.
//!
//! The same containers carry three labels: `flowd.run=<run-id>` (the
//! orphan sweep's handle), `flowd.instance=<instance>` (which flowd spawned
//! it) and `flowd.attempt=<attempt-id>` ([`ATTEMPT_LABEL_KEY`]); the sweep
//! in [`crate::reconcile`] reads the last one to leave adopted containers
//! alone.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use forge_flowd_protocol::{AttemptRecord, OperationId};

/// The label naming the attempt a container belongs to.
pub const ATTEMPT_LABEL_KEY: &str = "flowd.attempt";

/// The deterministic container name for `attempt` under `instance`.
/// Docker names must match `[a-zA-Z0-9][a-zA-Z0-9_.-]+`; an instance id is
/// hex (or `pid-<n>`) and an attempt id a UUID, so the result always does.
pub fn runtime_name(instance: &str, attempt: OperationId) -> String {
    format!("flowd-{instance}-{attempt}")
}

/// [`runtime_name`] for this process's own instance id.
pub fn runtime_name_here(attempt: OperationId) -> String {
    runtime_name(crate::reconcile::instance_id(), attempt)
}

/// The name of the confined builder container that prepares `attempt`'s
/// image: the attempt's runtime name with a `-build` suffix, so it can
/// never collide with the step container and is just as findable.
pub fn builder_name(instance: &str, attempt: OperationId) -> String {
    format!("{}-build", runtime_name(instance, attempt))
}

/// The `docker run` arguments that give a container `name` and the three
/// attempt labels. `run_id` is the `flowd.run` value (the attempt id).
pub fn docker_args(name: &str, attempt: OperationId) -> Vec<String> {
    vec![
        "--name".to_string(),
        name.to_string(),
        "--label".to_string(),
        format!("{}={attempt}", crate::reconcile::RUN_LABEL_KEY),
        "--label".to_string(),
        format!("{ATTEMPT_LABEL_KEY}={attempt}"),
    ]
}

/// What `docker inspect <name>` established about one named container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeInspection {
    /// A container with that name exists and is running (or being created,
    /// paused, restarting: anything but finished).
    Running,
    /// A container with that name exists and has exited with this code.
    Exited(Option<i32>),
    /// No container with that name exists.
    Absent,
    /// Docker could not be asked.
    Undeterminable,
}

impl RuntimeInspection {
    /// Collapse to the coarser probe the state machine's supervisor speaks.
    pub fn probe(self) -> crate::attempt_state::RuntimeProbe {
        use crate::attempt_state::RuntimeProbe;
        match self {
            Self::Running | Self::Exited(_) => RuntimeProbe::Found,
            Self::Absent => RuntimeProbe::Absent,
            Self::Undeterminable => RuntimeProbe::Undeterminable,
        }
    }
}

/// Parse `docker inspect --format '{{.State.Status}} {{.State.ExitCode}}'`
/// output. Pure, so the mapping is testable without docker.
pub fn parse_inspect_state(text: &str) -> RuntimeInspection {
    let mut parts = text.split_whitespace();
    let status = parts.next().unwrap_or_default();
    let code = parts.next().and_then(|c| c.parse::<i32>().ok());
    match status {
        "exited" | "dead" => RuntimeInspection::Exited(code),
        "" => RuntimeInspection::Undeterminable,
        _ => RuntimeInspection::Running,
    }
}

/// Ask Docker about the container named `name` without touching it. A
/// host with no `docker` binary at all cannot be running one, so that is
/// `Absent`; a daemon that will not answer is `Undeterminable`.
pub fn inspect_container(name: &str) -> RuntimeInspection {
    let output = match Command::new("docker")
        .args([
            "inspect",
            "--type",
            "container",
            "--format",
            "{{.State.Status}} {{.State.ExitCode}}",
            name,
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RuntimeInspection::Absent,
        Err(_) => return RuntimeInspection::Undeterminable,
    };
    if output.status.success() {
        return parse_inspect_state(&String::from_utf8_lossy(&output.stdout));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("No such") {
        RuntimeInspection::Absent
    } else {
        RuntimeInspection::Undeterminable
    }
}

/// The `flowd.attempt` label value of container `id`, if it carries one.
pub fn container_attempt(id: &str) -> Option<String> {
    let output = Command::new("docker")
        .args([
            "inspect",
            "--format",
            &format!("{{{{index .Config.Labels \"{ATTEMPT_LABEL_KEY}\"}}}}"),
            id,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// The attempt ids (as strings) of every persisted attempt that is not
/// terminal: the containers and workspaces the startup sweep must keep.
pub fn live_attempt_ids(records: &[AttemptRecord]) -> HashSet<String> {
    records
        .iter()
        .filter(|r| !r.state().is_terminal())
        .map(|r| r.execution_id.to_string())
        .collect()
}

/// [`live_attempt_ids`] read straight from the durable store under
/// `durable_dir` (what `main.rs` calls before the orphan sweep, before the
/// engine exists). A store that cannot be opened keeps nothing.
pub fn live_attempt_ids_at(durable_dir: &Path, installation: &str) -> HashSet<String> {
    forge_flowd_proto_grpc::DurableStore::create_or_open(
        durable_dir,
        installation,
        forge_flowd_proto_grpc::durable::types::DurableConfig::default(),
    )
    .ok()
    .and_then(|store| store.list_attempts().ok())
    .map(|records| live_attempt_ids(&records))
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_is_a_pure_function_of_instance_and_attempt() {
        let a = OperationId::new();
        let b = OperationId::new();
        assert_eq!(runtime_name("abc", a), runtime_name("abc", a));
        assert_ne!(runtime_name("abc", a), runtime_name("abc", b));
        assert_ne!(runtime_name("abc", a), runtime_name("def", a));
        assert_eq!(
            builder_name("abc", a),
            format!("{}-build", runtime_name("abc", a))
        );
        let name = runtime_name("0123456789abcdef", a);
        assert!(name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')));
    }

    #[test]
    fn docker_args_carry_the_name_and_both_attempt_labels() {
        let a = OperationId::new();
        let args = docker_args("n", a);
        assert_eq!(args[0..2], ["--name", "n"]);
        assert!(args.contains(&format!("flowd.run={a}")));
        assert!(args.contains(&format!("flowd.attempt={a}")));
    }

    #[test]
    fn inspect_output_maps_to_running_exited_or_undeterminable() {
        assert_eq!(
            parse_inspect_state("running 0\n"),
            RuntimeInspection::Running
        );
        assert_eq!(parse_inspect_state("created 0"), RuntimeInspection::Running);
        assert_eq!(
            parse_inspect_state("exited 3"),
            RuntimeInspection::Exited(Some(3))
        );
        assert_eq!(
            parse_inspect_state("dead 137"),
            RuntimeInspection::Exited(Some(137))
        );
        assert_eq!(parse_inspect_state(""), RuntimeInspection::Undeterminable);
        assert_eq!(
            RuntimeInspection::Exited(None).probe(),
            crate::attempt_state::RuntimeProbe::Found
        );
    }

    #[test]
    fn a_name_docker_has_never_seen_is_absent() {
        let docker = Command::new("docker").arg("version").output();
        if !docker.map(|o| o.status.success()).unwrap_or(false) {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = runtime_name("never-created", OperationId::new());
        assert_eq!(inspect_container(&name), RuntimeInspection::Absent);
        assert_eq!(container_attempt(&name), None);
    }
}
