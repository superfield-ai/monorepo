//! Applying each layer — global file, project file, environment, flags — onto
//! a [`Config`], in the precedence order `crate::config::resolve` calls them.
//!
//! Split out of `crate::config` purely to stay under this workspace's per-file
//! navigation ceiling (`tests/source_layout.rs`) — a pure move, no behaviour
//! changed.

use std::path::{Path, PathBuf};

use crate::config::*;

pub(crate) fn set_str(slot: &mut Resolved<String>, value: &str, layer: Layer) {
    if !value.is_empty() {
        slot.value = value.to_string();
        slot.layer = layer;
    }
}

pub(crate) fn set_list<T: Clone>(slot: &mut Resolved<Vec<T>>, values: &[T], layer: Layer) {
    if !values.is_empty() {
        slot.value = values.to_vec();
        slot.layer = layer;
    }
}

pub(crate) fn apply_global(config: &mut Config, global: &GlobalConfig) {
    set_str(
        &mut config.sandbox_image,
        &global.sandbox.image,
        Layer::Global,
    );
    set_str(&mut config.node_label, &global.node.label, Layer::Global);
    set_list(&mut config.node_labels, &global.node.labels, Layer::Global);
    set_str(&mut config.agent_name, &global.agent_name, Layer::Global);
    set_str(
        &mut config.cluster_secret_env,
        &global.cluster.secret_env,
        Layer::Global,
    );
    if !global.node.key_path.is_empty() {
        config.node_key_path = Resolved {
            value: PathBuf::from(&global.node.key_path),
            layer: Layer::Global,
        };
    }
    if !global.build_contexts.is_empty() {
        config.build_context_grants = Resolved {
            value: global.build_contexts.clone(),
            layer: Layer::Global,
        };
    }
    if !global.state_dir.is_empty() {
        config.state_dir = Resolved {
            value: PathBuf::from(&global.state_dir),
            layer: Layer::Global,
        };
    }
    set_list(
        &mut config.credential_env,
        &global.credentials.env,
        Layer::Global,
    );
    if !global.flowd.socket.is_empty() {
        config.flowd_socket = Resolved {
            value: PathBuf::from(&global.flowd.socket),
            layer: Layer::Global,
        };
    }
    if !global.flowd.endpoint.is_empty() {
        config.flowd_endpoint = Resolved {
            value: global.flowd.endpoint.clone(),
            layer: Layer::Global,
        };
    }
    if !global.flowd.installation.is_empty() {
        config.flowd_installation = Resolved {
            value: global.flowd.installation.clone(),
            layer: Layer::Global,
        };
    }
    if !global.flowd.trust_file.is_empty() {
        config.flowd_trust_file = Resolved {
            value: Some(PathBuf::from(&global.flowd.trust_file)),
            layer: Layer::Global,
        };
    }
    if !global.flowd.credential_file.is_empty() {
        config.flowd_credential_file = Resolved {
            value: Some(PathBuf::from(&global.flowd.credential_file)),
            layer: Layer::Global,
        };
    }
    if !global.flowd.token.is_empty() {
        config.flowd_token = Resolved {
            value: Some(global.flowd.token.clone()),
            layer: Layer::Global,
        };
    }
    if !global.flowd.tls_domain.is_empty() {
        config.flowd_tls_domain = Resolved {
            value: Some(global.flowd.tls_domain.clone()),
            layer: Layer::Global,
        };
    }
    if global.flowd.v1_migration_expires_at != 0 {
        config.flowd_v1_migration_expires_at = Resolved {
            value: Some(global.flowd.v1_migration_expires_at),
            layer: Layer::Global,
        };
    }
    if global.flowd.v1_downgrade == "refuse" {
        config.flowd_v1_refuse = Resolved {
            value: true,
            layer: Layer::Global,
        };
    }
    // The log numbers are the one place where "set" cannot be read off the
    // value: `0` days and `false` are meaningful settings, not absence. So the
    // section is compared against its own default as a whole — a file that
    // says exactly what the default says has configured nothing, and the
    // reported layer stays `Default`.
    if global.logs != LogsSection::default() {
        config.log_retention_days = Resolved {
            value: global.logs.retention_days,
            layer: Layer::Global,
        };
        config.log_grep_horizon_days = Resolved {
            value: global.logs.grep_horizon_days,
            layer: Layer::Global,
        };
        config.log_compress_beyond_horizon = Resolved {
            value: global.logs.compress_beyond_horizon,
            layer: Layer::Global,
        };
    }
}

pub(crate) fn apply_project(config: &mut Config, project: &ProjectConfig, root: Option<&Path>) {
    set_str(&mut config.trunk, &project.trunk, Layer::Project);
    set_str(&mut config.ci_command, &project.ci.command, Layer::Project);
    set_list(
        &mut config.ci_capabilities,
        &project.ci.capabilities,
        Layer::Project,
    );
    set_list(&mut config.ci_sandbox, &project.ci.sandbox, Layer::Project);
    set_str(&mut config.ci_require, &project.ci.require, Layer::Project);
    set_list(&mut config.ci_cache, &project.ci.cache, Layer::Project);
    set_list(
        &mut config.ci_prefetch,
        &project.ci.prefetch,
        Layer::Project,
    );
    set_list(
        &mut config.ci_profiles,
        &project.ci.profiles,
        Layer::Project,
    );
    set_str(
        &mut config.ci_workflow,
        &project.ci.workflow,
        Layer::Project,
    );
    set_list(
        &mut config.required_checks,
        &project.ci.required_checks,
        Layer::Project,
    );
    set_str(&mut config.ci_image, &project.ci.image, Layer::Project);
    set_list(
        &mut config.ci_image_contexts,
        &project.ci.image_contexts,
        Layer::Project,
    );
    set_list(&mut config.ci_env, &project.ci.env, Layer::Project);
    set_list(
        &mut config.ci_docker_args,
        &project.ci.docker_args,
        Layer::Project,
    );
    // Same reasoning as `forge_protocol_version`: the serde default is
    // already `false`, so a file that declares `false` has stated the
    // default rather than overridden it.
    if project.ci.require_test_evidence {
        config.ci_require_test_evidence = Resolved {
            value: true,
            layer: Layer::Project,
        };
    }
    if let Some(registry) = &project.ci.oci_registry {
        config.ci_oci_images = Resolved {
            value: registry.images.clone(),
            layer: Layer::Project,
        };
    }
    if project.ci.rustc_cache {
        config.ci_rustc_cache = Resolved {
            value: true,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.max_concurrent {
        config.ci_max_concurrent = Resolved {
            value: Some(v),
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.cpu_headroom {
        config.ci_cpu_headroom = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if project.ci.memory_flag_basis != MemoryFlagBasis::default() {
        config.ci_memory_flag_basis = Resolved {
            value: project.ci.memory_flag_basis,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.memory_headroom {
        config.ci_memory_headroom = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.disk_headroom {
        config.ci_disk_headroom = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.cache_budget_bytes {
        config.ci_cache_budget_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.min_free_disk_bytes {
        config.ci_min_free_disk_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.cache_sweep_idle_days {
        config.ci_cache_sweep_idle_days = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.cache_sweep_keep_runs {
        config.ci_cache_sweep_keep_runs = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.pessimistic_cpu_millicores {
        config.ci_pessimistic_cpu_millicores = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.pessimistic_memory_bytes {
        config.ci_pessimistic_memory_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    if let Some(v) = project.ci.pessimistic_disk_bytes {
        config.ci_pessimistic_disk_bytes = Resolved {
            value: v,
            layer: Layer::Project,
        };
    }
    set_list(&mut config.peers, &project.peers, Layer::Project);
    set_list(
        &mut config.release_tag_patterns,
        &project.release_tag_patterns,
        Layer::Project,
    );
    set_str(&mut config.arbiter, &project.arbiter, Layer::Project);
    set_str(
        &mut config.sandbox_image,
        &project.sandbox.image,
        Layer::Project,
    );
    // Same reasoning as the log numbers: the serde default already put
    // `crate::protocol::PROTOCOL_VERSION` here, so a file that declares that
    // same value has stated the default rather than overridden it.
    if project.forge_protocol_version != crate::protocol::PROTOCOL_VERSION {
        config.forge_protocol_version = Resolved {
            value: project.forge_protocol_version,
            layer: Layer::Project,
        };
    }
    if !project.plan_path.is_empty() {
        // Relative to the file that declared it, not to the current
        // directory: the point of the key is that every clone reads the same
        // answer, and `../ctl.plan` means the same thing in every clone only
        // if it is anchored at the repo root.
        let path = PathBuf::from(&project.plan_path);
        let path = match root {
            Some(root) if path.is_relative() => root.join(path),
            _ => path,
        };
        config.plan_path = Resolved {
            value: Some(path),
            layer: Layer::Project,
        };
    }
}

pub(crate) fn apply_env(config: &mut Config, env: &Env) -> Result<(), String> {
    if let Some(value) = env.get(ENV_TRUNK) {
        set_str(&mut config.trunk, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_CI_COMMAND) {
        set_str(&mut config.ci_command, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_ARBITER) {
        set_str(&mut config.arbiter, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_SANDBOX_IMAGE) {
        set_str(&mut config.sandbox_image, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_NODE_LABEL) {
        set_str(&mut config.node_label, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_AGENT) {
        set_str(&mut config.agent_name, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_CLUSTER_SECRET_ENV) {
        set_str(&mut config.cluster_secret_env, value, Layer::Env);
    }
    if let Some(value) = env.get(ENV_NODE_KEY_PATH) {
        config.node_key_path = Resolved {
            value: PathBuf::from(value),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_STATE_DIR) {
        config.state_dir = Resolved {
            value: PathBuf::from(value),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_DB) {
        config.plan_path = Resolved {
            value: Some(PathBuf::from(value)),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_LOG_RETENTION_DAYS) {
        config.log_retention_days = Resolved {
            value: parse_days(ENV_LOG_RETENTION_DAYS, value)?,
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_LOG_GREP_HORIZON_DAYS) {
        config.log_grep_horizon_days = Resolved {
            value: parse_days(ENV_LOG_GREP_HORIZON_DAYS, value)?,
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_LOG_COMPRESS_BEYOND_HORIZON) {
        config.log_compress_beyond_horizon = Resolved {
            value: parse_flag(ENV_LOG_COMPRESS_BEYOND_HORIZON, value)?,
            layer: Layer::Env,
        };
    }
    // The caller can redirect the gate socket here (CTL-N-5). Plan-only commands no longer ask flowd, so only
    // `merge-feature` and `force-close` are affected, and the gate is advisory on a developer host.
    if let Some(value) = env.get(ENV_FLOWD_SOCKET) {
        config.flowd_socket = Resolved {
            value: PathBuf::from(value),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_ENDPOINT) {
        config.flowd_endpoint = Resolved {
            value: value.to_string(),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_INSTALLATION) {
        config.flowd_installation = Resolved {
            value: value.to_string(),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_TRUST_FILE) {
        config.flowd_trust_file = Resolved {
            value: Some(PathBuf::from(value)),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_CREDENTIAL_FILE) {
        config.flowd_credential_file = Resolved {
            value: Some(PathBuf::from(value)),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_TOKEN) {
        config.flowd_token = Resolved {
            value: Some(value.to_string()),
            layer: Layer::Env,
        };
    }
    if let Some(value) = env.get(ENV_FLOWD_TLS_DOMAIN) {
        config.flowd_tls_domain = Resolved {
            value: Some(value.to_string()),
            layer: Layer::Env,
        };
    }
    Ok(())
}

pub(crate) fn parse_days(name: &str, value: &str) -> Result<u32, String> {
    value.parse::<u32>().map_err(|_| {
        format!(
            "{} is '{}', which is not a number of days. Unset it or give it a whole \
             number.",
            name, value
        )
    })
}

pub(crate) fn parse_flag(name: &str, value: &str) -> Result<bool, String> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!(
            "{} is '{}', which is not 'true' or 'false'. Those two spellings are the \
             whole vocabulary, the same way the YAML files spell a boolean.",
            name, other
        )),
    }
}

pub(crate) fn apply_flags(config: &mut Config, flags: &Overrides) {
    if let Some(trunk) = &flags.trunk {
        set_str(&mut config.trunk, trunk, Layer::Flag);
    }
    if let Some(path) = &flags.plan_path {
        // Verbatim, relative or not, because this slot records *what the flag
        // said*, and two readers want that rather than a resolved store.
        // `forgectl`'s `flags_from` rebuilds an `Overrides` out of an
        // already-resolved `Config` by picking up whatever is stamped
        // `Layer::Flag`, so that a setter which rewrites `.forgectl.yaml` can
        // re-resolve and still have `--db` out-vote the file it just wrote —
        // a value rewritten here would go back out as a flag nobody typed.
        // `resolve_from_process` reads the same raw value to find the project
        // root near a store named from outside any working tree.
        //
        // It is emphatically not the path anything opens. That is
        // `config.store_path`, which `plan_store_path` anchors at this
        // process's working directory before any consumer sees it: a store
        // that stayed relative is resolved twice — once by the OS starting the
        // child, once by `git -C <store>` from inside where it landed — and
        // names a directory that is not there. The six subprocess hand-offs
        // inherit this process's working directory, so a relative value would
        // happen to survive *them*; it is git that it does not survive.
        config.plan_path = Resolved {
            value: Some(path.clone()),
            layer: Layer::Flag,
        };
    }
}
