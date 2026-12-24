//! `project:` on capability grants (`ci-docker-test-lane`): step ids repeat
//! across projects, so a grant that must reach one project names it.

/// The loaded config a test daemon names in its refusals.
const LOADED: &str = "/home/u/.config/flowd/config.yaml";

use crate::capability::{
    resolve_for_project, validate_grants, CapabilityGrant, ContainerCapability,
};

fn docker_api_grant(project: &str) -> CapabilityGrant {
    CapabilityGrant {
        capability: ContainerCapability::DockerApi,
        step: "ci".to_string(),
        project: project.to_string(),
        expires_at: None,
    }
}

#[test]
fn a_grant_naming_ctl_reaches_ctl_and_refuses_monorepo_by_name() {
    let grants = vec![docker_api_grant("ctl")];
    let req = vec!["docker_api".to_string()];
    let ok = resolve_for_project("ci", "ctl", &req, &grants, std::path::Path::new(LOADED))
        .expect("ctl's ci step");
    assert!(ok.docker_api());
    let err = resolve_for_project(
        "ci",
        "monorepo",
        &req,
        &grants,
        std::path::Path::new(LOADED),
    )
    .unwrap_err();
    assert!(
        err.contains("'monorepo'") && err.contains("only for project(s) ctl"),
        "{err}"
    );
}

#[test]
fn a_grant_without_a_project_keeps_its_meaning() {
    let grants = vec![CapabilityGrant::unexpiring(
        ContainerCapability::Network,
        "ci",
    )];
    let req = vec!["network".to_string()];
    assert!(resolve_for_project(
        "ci",
        "monorepo",
        &req,
        &grants,
        std::path::Path::new(LOADED)
    )
    .is_ok());
    assert!(resolve_for_project("ci", "ctl", &req, &grants, std::path::Path::new(LOADED)).is_ok());
}

#[test]
fn a_docker_api_grant_without_a_project_is_refused_at_load() {
    let err = validate_grants(&[docker_api_grant("")]).unwrap_err();
    assert!(
        err.contains("docker_api") && err.contains("names no project"),
        "{err}"
    );
    assert!(validate_grants(&[docker_api_grant("ctl")]).is_ok());
    let nested = CapabilityGrant::unexpiring(ContainerCapability::NestedContainers, "ci");
    assert!(
        validate_grants(&[nested]).is_ok(),
        "nested_containers is left as it is"
    );

    let dir = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("grant-project-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yaml");
    std::fs::write(
        &path,
        "capability_grants:\n  - capability: docker_api\n    step: ci\n",
    )
    .unwrap();
    let err = match crate::config::load_flowd_config(&path) {
        Err(e) => e,
        Ok(_) => panic!("a docker_api grant with no project must be refused at load"),
    };
    assert!(err.contains("names no project"), "{err}");
    std::fs::write(
        &path,
        "capability_grants:\n  - capability: docker_api\n    step: ci\n    project: ctl\n",
    )
    .unwrap();
    let loaded =
        crate::config::load_flowd_config(&path).expect("a docker_api grant naming ctl loads");
    assert_eq!(loaded.capability_grants[0].project, "ctl");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Test plan (`flowd-messages-name-loaded-config`): under a user layout, the
/// `docker_api` refusal names the config flowd loaded and no root `etc` path.
#[test]
fn a_docker_api_refusal_under_a_user_layout_names_the_loaded_config() {
    let refusal = resolve_for_project(
        "ci",
        "ctl",
        &["docker_api".to_string()],
        &[],
        std::path::Path::new(LOADED),
    )
    .unwrap_err();
    assert!(refusal.contains(LOADED), "{refusal}");
    assert!(!refusal.contains("/etc/flowd"), "{refusal}");
    assert!(
        refusal.contains("project: ctl"),
        "the stanza must carry the project key: {refusal}"
    );

    let dir = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("loaded-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yaml");
    std::fs::write(
        &path,
        "capability_grants:\n  - capability: docker_api\n    step: ci\n",
    )
    .unwrap();
    let load_refusal = match crate::config::load_flowd_config(&path) {
        Err(e) => e,
        Ok(_) => panic!("a docker_api grant with no project must be refused at load"),
    };
    assert!(
        load_refusal.starts_with(&format!("{}:", path.display())),
        "{load_refusal}"
    );
    assert!(
        load_refusal.contains("project: <project>"),
        "{load_refusal}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The stanza a refusal prints parses back through flowd's own loader, so an
/// operator who pastes it gets a grant that loads.
#[test]
fn the_printed_docker_api_stanza_parses_back_through_the_loader() {
    let refusal = resolve_for_project(
        "ci",
        "ctl",
        &["docker_api".to_string()],
        &[],
        std::path::Path::new(LOADED),
    )
    .unwrap_err();
    let start = refusal.find("    capability_grants:").expect("a stanza");
    let end = refusal.find("  (drop").expect("the stanza's end");
    let block: String = refusal[start..end]
        .lines()
        .map(|line| format!("{}\n", line.strip_prefix("    ").unwrap_or(line)))
        .collect();

    let dir = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("stanza-parse-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yaml");
    std::fs::write(&path, &block).unwrap();
    let loaded = crate::config::load_flowd_config(&path)
        .unwrap_or_else(|e| panic!("the printed stanza must load: {e}\n{block}"));
    assert_eq!(loaded.capability_grants.len(), 1);
    assert_eq!(loaded.capability_grants[0].project, "ctl");
    assert_eq!(
        loaded.capability_grants[0].capability,
        ContainerCapability::DockerApi
    );
    let _ = std::fs::remove_dir_all(&dir);
}
