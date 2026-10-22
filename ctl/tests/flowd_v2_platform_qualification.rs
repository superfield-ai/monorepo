use forge_flowd_client::{
    ContainerBridgeProvisioner, DeploymentChecks, DeploymentProfile, DeploymentVerifier,
    EndpointError, LauncherPolicy, LauncherRefusal, LoopbackKind, LoopbackPolicy, OperatingSystem,
    PlatformCredentialLoader, PlatformPathHelper, QualificationStatus, SupportMatrix,
};
use forge_flowd_protocol::{BearerToken, Endpoint, OperationId};

#[test]
fn test_qualification_matrix_platform_roles_and_guarantees() {
    // 1. Linux Authority Combinations
    let e_linux_dev = SupportMatrix::evaluate(
        OperatingSystem::Linux,
        OperatingSystem::Linux,
        DeploymentProfile::Developer,
    );
    assert_eq!(e_linux_dev.status, QualificationStatus::Qualified);
    assert!(e_linux_dev.guarantee.contains("Portable workflow control"));

    let e_linux_iso = SupportMatrix::evaluate(
        OperatingSystem::Linux,
        OperatingSystem::Linux,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(e_linux_iso.status, QualificationStatus::Qualified);
    assert!(e_linux_iso
        .guarantee
        .contains("Enforcement against confined workers"));

    let e_linux_ext = SupportMatrix::evaluate(
        OperatingSystem::Linux,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(e_linux_ext.status, QualificationStatus::Qualified);
    assert!(e_linux_ext
        .guarantee
        .contains("Enforcement against root worker host"));

    // 2. Native macOS & Windows Clients with Linux Authority
    let e_mac_client = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(e_mac_client.status, QualificationStatus::Qualified);
    assert!(e_mac_client
        .guarantee
        .contains("Native macOS forgectl/workctl client"));

    let e_win_client = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(e_win_client.status, QualificationStatus::Qualified);
    assert!(e_win_client
        .guarantee
        .contains("Native Windows forgectl/workctl client"));

    // 3. macOS Local Authority Limitations (Docker Desktop Ownership)
    let e_mac_dev = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::MacOS,
        DeploymentProfile::Developer,
    );
    assert_eq!(e_mac_dev.status, QualificationStatus::Experimental);
    assert!(e_mac_dev
        .guarantee
        .contains("Docker Desktop VM and socket are owned by desktop user"));

    let e_mac_iso = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::MacOS,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(e_mac_iso.status, QualificationStatus::Unsupported);

    // 4. Windows Local Authority Unsupported
    let e_win_dev = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Windows,
        DeploymentProfile::Developer,
    );
    assert_eq!(e_win_dev.status, QualificationStatus::Unsupported);

    let e_win_iso = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Windows,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(e_win_iso.status, QualificationStatus::Unsupported);

    // 5. WSL Classification Invariant (Linux Support, NOT Native Windows Qualification)
    let e_wsl = SupportMatrix::evaluate(
        OperatingSystem::Wsl,
        OperatingSystem::Linux,
        DeploymentProfile::Developer,
    );
    assert_eq!(e_wsl.status, QualificationStatus::Qualified);
    assert!(e_wsl
        .guarantee
        .contains("Qualified under Linux platform support"));
    assert!(e_wsl.guarantee.contains("not claimed as native Windows"));
}

#[test]
fn test_loopback_binding_and_container_bridge_isolation() {
    // 1. Deliberate IPv4 and IPv6 loopback binding
    assert_eq!(
        LoopbackPolicy::classify_address("https://127.0.0.1:7443").unwrap(),
        LoopbackKind::Ipv4Loopback
    );
    assert_eq!(
        LoopbackPolicy::classify_address("https://[::1]:7443").unwrap(),
        LoopbackKind::Ipv6Loopback
    );
    assert_eq!(
        LoopbackPolicy::classify_address("https://localhost:7443").unwrap(),
        LoopbackKind::LocalhostDomain
    );

    // 2. Wildcard address is rejected
    assert!(matches!(
        LoopbackPolicy::classify_address("https://0.0.0.0:7443"),
        Err(EndpointError::WildcardBindingForbidden(_))
    ));
    assert!(matches!(
        LoopbackPolicy::classify_address("https://[::]:7443"),
        Err(EndpointError::WildcardBindingForbidden(_))
    ));

    // 3. Container bridge provisioning: transforms unreachable loopback to gateway endpoint
    let host_endpoint = Endpoint::loopback("installation-42", 7443);
    let container_endpoint =
        ContainerBridgeProvisioner::provision_container_endpoint(&host_endpoint, "172.17.0.1")
            .expect("provision bridge endpoint");
    assert_eq!(container_endpoint.address, "https://172.17.0.1:7443");
    assert_eq!(container_endpoint.installation, "installation-42");

    // 4. Controller credentials are never forwarded wholesale; workers get scoped child credentials
    let controller_token = BearerToken::new("controller-priv-token-root");
    let attempt_id = OperationId::new();
    let container_token = ContainerBridgeProvisioner::provision_container_credential(
        &controller_token,
        "ci-step-build",
        attempt_id,
    );
    assert_ne!(container_token.as_str(), controller_token.as_str());
    assert!(container_token
        .as_str()
        .starts_with("scoped-step-ci-step-build-"));

    // 5. Worker routes exclude administrative enrollment
    let routes = vec![
        "SubmitRun".to_string(),
        "EnrollController".to_string(),
        "CancelExecution".to_string(),
        "RevokeSession".to_string(),
    ];
    let worker_routes = ContainerBridgeProvisioner::sanitize_worker_routes(&routes);
    assert_eq!(worker_routes, vec!["SubmitRun", "CancelExecution"]);
}

#[test]
fn test_launcher_policy_service_management_and_writable_binaries() {
    let dummy_exe = std::env::current_exe().unwrap();
    let local_ep = Endpoint::loopback("local-flowd", 7443);
    let external_ep = Endpoint {
        address: "https://authority.superfield.corp:7443".to_string(),
        installation: "corp-authority".to_string(),
        trust: "ca.pem".to_string(),
        session: "session".to_string(),
    };

    // 1. External authorities are never auto-spawned locally
    let res_ext = LauncherPolicy::can_lazy_spawn(
        &external_ep,
        DeploymentProfile::Developer,
        &dummy_exe,
        false,
    );
    assert_eq!(
        res_ext,
        Err(LauncherRefusal::ExternalAuthorityNotAutoSpawned(
            "https://authority.superfield.corp:7443".to_string()
        ))
    );

    // 2. Isolated services start only through trusted service managers
    let res_iso = LauncherPolicy::can_lazy_spawn(
        &local_ep,
        DeploymentProfile::IsolatedLocal,
        &dummy_exe,
        false,
    );
    assert_eq!(
        res_iso,
        Err(LauncherRefusal::IsolatedServiceRequiresServiceManager(
            "local-flowd".to_string()
        ))
    );

    // 3. Caller-selected writable binaries are refused in protected mode
    let res_writable = LauncherPolicy::can_lazy_spawn(
        &local_ep,
        DeploymentProfile::ExternalAuthority,
        &dummy_exe,
        true,
    );
    assert_eq!(
        res_writable,
        Err(LauncherRefusal::CallerSelectedWritableBinary(
            dummy_exe.clone()
        ))
    );

    // 4. Developer local lazy start is allowed for developer loopback
    let res_dev =
        LauncherPolicy::can_lazy_spawn(&local_ep, DeploymentProfile::Developer, &dummy_exe, false);
    assert!(res_dev.is_ok());
}

#[test]
fn test_cross_platform_path_and_credential_custody() {
    // Normalization across Windows drive letters, backslashes, UNC paths, and Unix forward slashes
    assert_eq!(
        PlatformPathHelper::normalize_for_transport("C:\\repo\\target\\debug"),
        "C:/repo/target/debug"
    );
    assert_eq!(
        PlatformPathHelper::normalize_for_transport("\\\\network\\share\\ctl"),
        "//network/share/ctl"
    );
    assert_eq!(
        PlatformPathHelper::normalize_for_transport("/home/runner/work/ctl"),
        "/home/runner/work/ctl"
    );

    assert!(PlatformPathHelper::is_absolute_cross_platform("C:\\ctl"));
    assert!(PlatformPathHelper::is_absolute_cross_platform("D:/ctl"));
    assert!(PlatformPathHelper::is_absolute_cross_platform(
        "/var/run/flowd"
    ));
    assert!(PlatformPathHelper::is_absolute_cross_platform(
        "\\\\server\\share"
    ));
    assert!(!PlatformPathHelper::is_absolute_cross_platform(
        "relative/path/to/target"
    ));

    // Credential loading
    let t_direct = PlatformCredentialLoader::load_credential(
        "token://my-direct-token",
        OperatingSystem::Linux,
        true,
    )
    .unwrap();
    assert_eq!(t_direct.as_str(), "my-direct-token");

    // A variable the scratch-home constructor set before any thread existed:
    // setting one here, on a multi-threaded test process, races every other
    // thread's getenv and can corrupt the heap.
    let t_env = PlatformCredentialLoader::load_credential(
        "env://XDG_RUNTIME_DIR",
        OperatingSystem::Windows,
        true,
    )
    .unwrap();
    assert_eq!(
        t_env.as_str(),
        std::env::var("XDG_RUNTIME_DIR").unwrap().as_str()
    );
}

#[test]
fn test_deployment_verifier_enforces_all_qualification_dimensions() {
    let complete_checks = DeploymentChecks {
        runtime_access_isolated: true,
        credential_custody_verified: true,
        worktree_mapping_verified: true,
        watchdog_termination_verified: true,
        nested_containers_restricted: true,
        protected_push_bypass_impossible: true,
        authority_host_root_acknowledged: true,
    };

    let report = DeploymentVerifier::verify_deployment(
        DeploymentProfile::ExternalAuthority,
        OperatingSystem::MacOS,
        OperatingSystem::Linux,
        complete_checks.clone(),
    )
    .expect("complete verification passes");
    assert_eq!(report.status, QualificationStatus::Qualified);
    assert_eq!(report.verified_checks.len(), 7);

    // Missing authority_host_root_acknowledged fails closed
    let mut incomplete = complete_checks;
    incomplete.authority_host_root_acknowledged = false;
    let err = DeploymentVerifier::verify_deployment(
        DeploymentProfile::ExternalAuthority,
        OperatingSystem::MacOS,
        OperatingSystem::Linux,
        incomplete,
    )
    .unwrap_err();
    assert!(err.iter().any(|msg| msg.contains("root on authority host")));
}
