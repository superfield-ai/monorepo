//! The CI backend declaration a run reads, and the probe it uses
//! (`flowd-ci-sandbox-without-docker`).

/// `ci.sandbox` and `ci.require` as `.forgectl.yaml` states them at `sha`.
/// No file at that commit is an undeclared project. A file that does not
/// parse is refused: its declaration cannot be known.
pub(crate) fn committed_ci_sandbox(repo: &str, sha: &str) -> Result<(Vec<String>, String), String> {
    let shown = forge_git::run_in(
        "git",
        &["show", &format!("{sha}:.forgectl.yaml")],
        Some(repo),
    );
    if !shown.exit_ok {
        return Ok((Vec::new(), String::new()));
    }
    let project = forge_core::config::ProjectConfig::parse(&shown.stdout)
        .map_err(|why| format!(".forgectl.yaml at {sha}: {why}"))?;
    Ok((project.ci.sandbox, project.ci.require))
}

/// The backend probe `crate::exec::run_confined` hands `forge_sandbox::backend::confine_ci`. Tests swap it so a
/// refusal can be proven without uninstalling docker.
#[cfg(not(test))]
pub(crate) fn backend_probe() -> fn(forge_sandbox::backend::CiBackend) -> bool {
    forge_sandbox::backend::backend_available
}

#[cfg(test)]
pub(crate) fn backend_probe() -> fn(forge_sandbox::backend::CiBackend) -> bool {
    test_probe::current()
}

#[cfg(test)]
pub(crate) mod test_probe {
    use forge_sandbox::backend::CiBackend;
    use std::cell::Cell;
    thread_local! {
        static PROBE: Cell<fn(CiBackend) -> bool> =
            const { Cell::new(forge_sandbox::backend::backend_available) };
    }
    pub(crate) fn current() -> fn(CiBackend) -> bool {
        PROBE.with(Cell::get)
    }
    pub(crate) fn set(probe: fn(CiBackend) -> bool) {
        PROBE.with(|p| p.set(probe));
    }
}
