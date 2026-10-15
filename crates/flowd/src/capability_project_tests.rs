//! `project:` on capability grants (`ci-docker-test-lane`): step ids repeat
//! across projects, so a grant that must reach one project names it.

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
    let ok = resolve_for_project("ci", "ctl", &req, &grants).expect("ctl's ci step");
    assert!(ok.docker_api());
    let err = resolve_for_project("ci", "monorepo", &req, &grants).unwrap_err();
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
    assert!(resolve_for_project("ci", "monorepo", &req, &grants).is_ok());
    assert!(resolve_for_project("ci", "ctl", &req, &grants).is_ok());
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

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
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
