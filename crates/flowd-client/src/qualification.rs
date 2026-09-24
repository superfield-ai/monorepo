//! Platform qualification, cross-platform client abstractions, and deployment matrix.
//!
//! Per docs/flowd-transports.md §3.1, §9, and docs/technical/daemon.md:
//! - Native forgectl/workctl client binaries build and run on Linux, macOS and Windows
//!   and communicate with a Linux execution authority over TLS/TCP.
//! - WSL is classified as Linux guest execution, not native Windows qualification.
//! - Qualification covers Unix-specific process, signal, filesystem, path,
//!   credential-source and sandbox assumptions in the full client binaries.
//! - Loopback binding has deliberate IPv4/IPv6 behavior, while containers receive
//!   explicitly reachable bridge endpoints and scoped credentials.
//! - Protected service management is separated from developer lazy-start.
//! - The support matrix separately labels native client, developer local authority,
//!   isolated local authority, and external-worker combinations.
//! - macOS Docker Desktop ownership reduces local claims to developer mode.

use forge_flowd_protocol::{BearerToken, Endpoint, OperationId};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Operating system classification for platform qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OperatingSystem {
    Linux,
    MacOS,
    Windows,
    Wsl,
}

impl OperatingSystem {
    /// Detect the current operating system, identifying WSL explicitly.
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            OperatingSystem::Windows
        } else if cfg!(target_os = "macos") {
            OperatingSystem::MacOS
        } else if is_wsl_environment() {
            OperatingSystem::Wsl
        } else {
            OperatingSystem::Linux
        }
    }

    /// Whether this OS is Windows Subsystem for Linux (WSL).
    pub fn is_wsl(&self) -> bool {
        matches!(self, OperatingSystem::Wsl)
    }

    /// Whether this OS is native Windows (distinct from WSL).
    pub fn is_native_windows(&self) -> bool {
        matches!(self, OperatingSystem::Windows)
    }

    /// Whether native forgectl/workctl client binaries are qualified on this OS.
    ///
    /// Native clients on Linux, macOS, and Windows can authenticate a Linux authority,
    /// begin and observe executions, stream output, and cancel operations.
    pub fn is_qualified_native_client(&self) -> bool {
        matches!(
            self,
            OperatingSystem::Linux
                | OperatingSystem::MacOS
                | OperatingSystem::Windows
                | OperatingSystem::Wsl
        )
    }

    /// Whether this OS is qualified to host a local flowd execution authority with
    /// isolation and runtime protection.
    ///
    /// Only Linux is qualified for isolated local authority. macOS under Docker Desktop
    /// is restricted to Developer profile due to desktop user custody bypass.
    /// Windows lacks qualified native service and container runtime adapters.
    pub fn is_qualified_local_authority(&self) -> bool {
        matches!(self, OperatingSystem::Linux)
    }

    /// String representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            OperatingSystem::Linux => "linux",
            OperatingSystem::MacOS => "macos",
            OperatingSystem::Windows => "windows",
            OperatingSystem::Wsl => "wsl",
        }
    }
}

/// Detect whether the current Linux environment is running inside WSL.
fn is_wsl_environment() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some() {
        return true;
    }
    if let Ok(version_text) = std::fs::read_to_string("/proc/version") {
        let lower = version_text.to_lowercase();
        if lower.contains("microsoft") || lower.contains("wsl") {
            return true;
        }
    }
    false
}

/// Deployment profile defining authority placement and isolation boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeploymentProfile {
    /// flowd, workctl, and workers share one user's administrative reach.
    Developer,
    /// flowd and enrollment credentials run under a dedicated daemon user outside worker reach.
    IsolatedLocal,
    /// flowd runs on an independently administered remote host or VM beyond worker control.
    ExternalAuthority,
}

impl DeploymentProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            DeploymentProfile::Developer => "developer",
            DeploymentProfile::IsolatedLocal => "isolated_local",
            DeploymentProfile::ExternalAuthority => "external_authority",
        }
    }
}

/// Status of platform/profile qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QualificationStatus {
    /// Built, verified, and supported with documented guarantees.
    Qualified,
    /// Functional for development/testing but lacking full isolation or runtime guarantees.
    Experimental,
    /// Not supported; missing required OS runtime, service, or isolation adapters.
    Unsupported,
}

impl QualificationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            QualificationStatus::Qualified => "qualified",
            QualificationStatus::Experimental => "experimental",
            QualificationStatus::Unsupported => "unsupported",
        }
    }
}

/// Entry in the tested platform qualification support matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportMatrixEntry {
    pub client_os: OperatingSystem,
    pub authority_os: OperatingSystem,
    pub profile: DeploymentProfile,
    pub status: QualificationStatus,
    pub guarantee: String,
    pub runtime_access_evidence: Option<String>,
    pub credential_custody_evidence: Option<String>,
    pub watchdog_termination_evidence: Option<String>,
    pub protected_push_evidence: Option<String>,
}

/// Canonical tested deployment qualification matrix.
pub struct SupportMatrix;

impl SupportMatrix {
    /// Return all canonical entries in the support matrix.
    pub fn all_entries() -> Vec<SupportMatrixEntry> {
        vec![
            // 1. Linux native client + Linux developer authority
            SupportMatrixEntry {
                client_os: OperatingSystem::Linux,
                authority_os: OperatingSystem::Linux,
                profile: DeploymentProfile::Developer,
                status: QualificationStatus::Qualified,
                guarantee: "Portable workflow control and scoped requests for cooperating tools; no hostile same-user isolation.".to_string(),
                runtime_access_evidence: Some("Local Docker daemon shared under same UID".to_string()),
                credential_custody_evidence: Some("Process memory and user-owned filesystem paths".to_string()),
                watchdog_termination_evidence: Some("External process group signaling and Docker stop/rm".to_string()),
                protected_push_evidence: Some("Local run ledger check; push key shared with user".to_string()),
            },
            // 2. Linux native client + Linux isolated local authority
            SupportMatrixEntry {
                client_os: OperatingSystem::Linux,
                authority_os: OperatingSystem::Linux,
                profile: DeploymentProfile::IsolatedLocal,
                status: QualificationStatus::Qualified,
                guarantee: "Enforcement against confined workers via dedicated flowd user, systemd service, and socket ACLs.".to_string(),
                runtime_access_evidence: Some("Docker group restricted to flowd system user; workers removed".to_string()),
                credential_custody_evidence: Some("/etc/flowd mode 0700 owner flowd:flowd".to_string()),
                watchdog_termination_evidence: Some("Independent authority watchdog with 5s SIGTERM/SIGKILL grace period".to_string()),
                protected_push_evidence: Some("Push credential custody in flowd user; verified receipts required".to_string()),
            },
            // 3. Linux native client + Linux external authority
            SupportMatrixEntry {
                client_os: OperatingSystem::Linux,
                authority_os: OperatingSystem::Linux,
                profile: DeploymentProfile::ExternalAuthority,
                status: QualificationStatus::Qualified,
                guarantee: "Enforcement against root worker host for resources held by authority; no protection of resources worker already owns.".to_string(),
                runtime_access_evidence: Some("Authority execution environment physically distinct from worker".to_string()),
                credential_custody_evidence: Some("Worker holds only scoped attempt token; controller tokens isolated".to_string()),
                watchdog_termination_evidence: Some("Authority-side watchdog enforcing hard attempt deadlines".to_string()),
                protected_push_evidence: Some("Protected ref updates signed and verified via Ed25519 receipts".to_string()),
            },
            // 4. macOS native client + Linux external authority
            SupportMatrixEntry {
                client_os: OperatingSystem::MacOS,
                authority_os: OperatingSystem::Linux,
                profile: DeploymentProfile::ExternalAuthority,
                status: QualificationStatus::Qualified,
                guarantee: "Native macOS forgectl/workctl client connecting to Linux authority over TLS/TCP with full credential scoping and execution observation.".to_string(),
                runtime_access_evidence: Some("Execution hosted remotely on Linux authority".to_string()),
                credential_custody_evidence: Some("Client loads token from file/env with posix permission checks".to_string()),
                watchdog_termination_evidence: Some("Remote authority watchdog lifecycle".to_string()),
                protected_push_evidence: Some("Protected pushes performed remotely by Linux authority".to_string()),
            },
            // 5. Windows native client + Linux external authority
            SupportMatrixEntry {
                client_os: OperatingSystem::Windows,
                authority_os: OperatingSystem::Linux,
                profile: DeploymentProfile::ExternalAuthority,
                status: QualificationStatus::Qualified,
                guarantee: "Native Windows forgectl/workctl client connecting to Linux authority over TLS/TCP with cross-platform path and credential handling.".to_string(),
                runtime_access_evidence: Some("Execution hosted remotely on Linux authority".to_string()),
                credential_custody_evidence: Some("Client loads token from file/env with Windows path normalization".to_string()),
                watchdog_termination_evidence: Some("Remote authority watchdog lifecycle".to_string()),
                protected_push_evidence: Some("Protected pushes performed remotely by Linux authority".to_string()),
            },
            // 6. macOS native client + macOS local authority (Developer)
            SupportMatrixEntry {
                client_os: OperatingSystem::MacOS,
                authority_os: OperatingSystem::MacOS,
                profile: DeploymentProfile::Developer,
                status: QualificationStatus::Experimental,
                guarantee: "Developer mode only. Docker Desktop VM and socket are owned by desktop user; cannot provide hostile user isolation.".to_string(),
                runtime_access_evidence: Some("Docker Desktop VM user space bypass possible by desktop user".to_string()),
                credential_custody_evidence: Some("User-accessible paths under macOS home directory".to_string()),
                watchdog_termination_evidence: Some("Darwin signal delivery and Docker Desktop container stop".to_string()),
                protected_push_evidence: Some("Local ledger check; push key shared with desktop user".to_string()),
            },
            // 7. macOS native client + macOS local authority (IsolatedLocal)
            SupportMatrixEntry {
                client_os: OperatingSystem::MacOS,
                authority_os: OperatingSystem::MacOS,
                profile: DeploymentProfile::IsolatedLocal,
                status: QualificationStatus::Unsupported,
                guarantee: "Unsupported: Docker Desktop VM ownership cannot prevent desktop user bypass without an independent hypervisor runtime.".to_string(),
                runtime_access_evidence: None,
                credential_custody_evidence: None,
                watchdog_termination_evidence: None,
                protected_push_evidence: None,
            },
            // 8. Windows native client + Windows local authority (Developer)
            SupportMatrixEntry {
                client_os: OperatingSystem::Windows,
                authority_os: OperatingSystem::Windows,
                profile: DeploymentProfile::Developer,
                status: QualificationStatus::Unsupported,
                guarantee: "Unsupported: native Windows flowd service launcher and container runtime adapters not yet implemented.".to_string(),
                runtime_access_evidence: None,
                credential_custody_evidence: None,
                watchdog_termination_evidence: None,
                protected_push_evidence: None,
            },
            // 9. Windows native client + Windows local authority (IsolatedLocal)
            SupportMatrixEntry {
                client_os: OperatingSystem::Windows,
                authority_os: OperatingSystem::Windows,
                profile: DeploymentProfile::IsolatedLocal,
                status: QualificationStatus::Unsupported,
                guarantee: "Unsupported: Windows Service management, Job Object isolation, and isolated Windows container runtime not yet qualified.".to_string(),
                runtime_access_evidence: None,
                credential_custody_evidence: None,
                watchdog_termination_evidence: None,
                protected_push_evidence: None,
            },
            // 10. WSL guest client + Linux authority
            SupportMatrixEntry {
                client_os: OperatingSystem::Wsl,
                authority_os: OperatingSystem::Linux,
                profile: DeploymentProfile::Developer,
                status: QualificationStatus::Qualified,
                guarantee: "Qualified under Linux platform support; WSL guest is not claimed as native Windows qualification.".to_string(),
                runtime_access_evidence: Some("WSL2 Linux kernel namespace and container support".to_string()),
                credential_custody_evidence: Some("Linux filesystem permissions inside WSL environment".to_string()),
                watchdog_termination_evidence: Some("Standard Linux signal and container lifecycle".to_string()),
                protected_push_evidence: Some("Handled via Linux authority receipt verification".to_string()),
            },
        ]
    }

    /// Evaluate support for a given client, authority, and profile combination.
    pub fn evaluate(
        client: OperatingSystem,
        authority: OperatingSystem,
        profile: DeploymentProfile,
    ) -> SupportMatrixEntry {
        // WSL is recorded under Linux support, never as native Windows qualification.
        let effective_client = if client.is_wsl() {
            OperatingSystem::Wsl
        } else {
            client
        };

        for entry in Self::all_entries() {
            if entry.client_os == effective_client
                && entry.authority_os == authority
                && entry.profile == profile
            {
                return entry;
            }
        }

        // Default unmapped combinations are Unsupported
        SupportMatrixEntry {
            client_os: client,
            authority_os: authority,
            profile,
            status: QualificationStatus::Unsupported,
            guarantee: format!(
                "Deployment combination {:?} client with {:?} authority under {:?} is untested and unsupported.",
                client, authority, profile
            ),
            runtime_access_evidence: None,
            credential_custody_evidence: None,
            watchdog_termination_evidence: None,
            protected_push_evidence: None,
        }
    }
}

/// Errors related to endpoint discovery and loopback policy.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EndpointError {
    #[error("wildcard binding ({0}) is forbidden; loopback must be explicitly 127.0.0.1 or ::1")]
    WildcardBindingForbidden(String),
    #[error("invalid endpoint format: {0}")]
    InvalidFormat(String),
    #[error("missing port in endpoint address: {0}")]
    MissingPort(String),
}

/// Classification of loopback vs external network addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackKind {
    Ipv4Loopback,
    Ipv6Loopback,
    LocalhostDomain,
    ExternalRoute,
}

/// Loopback binding policy enforcing deliberate IPv4/IPv6 behavior.
pub struct LoopbackPolicy;

impl LoopbackPolicy {
    /// Classify an endpoint address, enforcing strict loopback rules.
    ///
    /// Per docs/flowd-transports.md §9:
    /// "Bind loopback explicitly, including deliberate IPv4/IPv6 behavior.
    /// Do not use 0.0.0.0 merely to make a container connect."
    pub fn classify_address(address: &str) -> Result<LoopbackKind, EndpointError> {
        let stripped = address
            .strip_prefix("https://")
            .or_else(|| address.strip_prefix("http://"))
            .unwrap_or(address);

        let host = if let Some(stripped_ipv6) = stripped.strip_prefix('[') {
            let end = stripped_ipv6
                .find(']')
                .ok_or_else(|| EndpointError::InvalidFormat(address.to_string()))?;
            &stripped_ipv6[..end]
        } else {
            stripped.split(':').next().unwrap_or(stripped)
        };

        if host == "0.0.0.0" || host == "::" {
            return Err(EndpointError::WildcardBindingForbidden(host.to_string()));
        }

        if host == "127.0.0.1" || host.starts_with("127.") {
            Ok(LoopbackKind::Ipv4Loopback)
        } else if host == "::1" {
            Ok(LoopbackKind::Ipv6Loopback)
        } else if host.eq_ignore_ascii_case("localhost") {
            Ok(LoopbackKind::LocalhostDomain)
        } else {
            Ok(LoopbackKind::ExternalRoute)
        }
    }

    /// Whether an address is a loopback address.
    pub fn is_loopback(address: &str) -> bool {
        matches!(
            Self::classify_address(address),
            Ok(LoopbackKind::Ipv4Loopback)
                | Ok(LoopbackKind::Ipv6Loopback)
                | Ok(LoopbackKind::LocalhostDomain)
        )
    }
}

/// Container bridge provisioning helper for containerized workers.
pub struct ContainerBridgeProvisioner;

impl ContainerBridgeProvisioner {
    /// Provision an explicitly reachable container endpoint from an authority endpoint.
    ///
    /// Containers have their own network namespace, so `127.0.0.1` names the container
    /// itself rather than the host authority. This transforms loopback endpoints to
    /// the explicit bridge address (e.g. `172.17.0.1` or `host.docker.internal`)
    /// while retaining TLS and installation verification.
    pub fn provision_container_endpoint(
        authority: &Endpoint,
        bridge_ip_or_host: &str,
    ) -> Result<Endpoint, EndpointError> {
        let port = authority
            .address
            .split(':')
            .next_back()
            .and_then(|p| p.trim_end_matches('/').parse::<u16>().ok())
            .ok_or_else(|| EndpointError::MissingPort(authority.address.clone()))?;

        let scheme = if authority.address.starts_with("http://") {
            "http"
        } else {
            "https"
        };

        let new_address = if bridge_ip_or_host.contains(':') && !bridge_ip_or_host.starts_with('[')
        {
            format!("{}://[{}]:{}", scheme, bridge_ip_or_host, port)
        } else {
            format!("{}://{}:{}", scheme, bridge_ip_or_host, port)
        };

        Ok(Endpoint {
            address: new_address,
            installation: authority.installation.clone(),
            trust: authority.trust.clone(),
            session: authority.session.clone(),
        })
    }

    /// Provision a scoped child credential for a container worker.
    ///
    /// Per acceptance criteria, controller credentials are NEVER forwarded wholesale
    /// into container workers; containers receive only scoped credentials bound to
    /// their specific assigned execution/step.
    pub fn provision_container_credential(
        parent_token: &BearerToken,
        step_id: &str,
        attempt_id: OperationId,
    ) -> BearerToken {
        let digest = forge_flowd_protocol::jcs::digest(&format!(
            "{}:{}:{}",
            parent_token.as_str(),
            attempt_id,
            step_id
        ));
        BearerToken::new(format!("scoped-step-{}-{}", step_id, &digest[..16]))
    }

    /// Sanitize worker routes to ensure administrative methods (enrollment, revocation)
    /// are completely absent from worker-facing surfaces.
    pub fn sanitize_worker_routes(routes: &[String]) -> Vec<String> {
        routes
            .iter()
            .filter(|r| {
                let lower = r.to_lowercase();
                !lower.contains("enroll")
                    && !lower.contains("revoke")
                    && !lower.contains("administrative")
            })
            .cloned()
            .collect()
    }
}

/// Refusal reasons when lazy startup is not permitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LauncherRefusal {
    ExternalAuthorityNotAutoSpawned(String),
    IsolatedServiceRequiresServiceManager(String),
    CallerSelectedWritableBinary(PathBuf),
    BinaryNotFound(PathBuf),
}

impl std::fmt::Display for LauncherRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LauncherRefusal::ExternalAuthorityNotAutoSpawned(ep) => {
                write!(
                    f,
                    "external authority endpoint '{}' cannot be auto-spawned locally",
                    ep
                )
            }
            LauncherRefusal::IsolatedServiceRequiresServiceManager(svc) => {
                write!(
                    f,
                    "isolated service '{}' starts only through trusted service management",
                    svc
                )
            }
            LauncherRefusal::CallerSelectedWritableBinary(p) => {
                write!(
                    f,
                    "caller-selected writable binary '{}' cannot be promoted into authority",
                    p.display()
                )
            }
            LauncherRefusal::BinaryNotFound(p) => {
                write!(f, "flowd binary not found at '{}'", p.display())
            }
        }
    }
}

/// Launcher and service management policy.
pub struct LauncherPolicy;

impl LauncherPolicy {
    /// Validate whether lazy spawn is allowed.
    ///
    /// Per docs/flowd-transports.md §9:
    /// - Developer profile allows lazy startup from local release binaries.
    /// - An isolated service starts ONLY through trusted service management (systemd, etc.)
    ///   from installed executables.
    /// - External endpoints are never auto-spawned locally.
    /// - Caller-selected writable binaries from checkout cannot be promoted into authority.
    pub fn can_lazy_spawn(
        endpoint: &Endpoint,
        profile: DeploymentProfile,
        binary_path: &Path,
        is_writable_by_caller: bool,
    ) -> Result<(), LauncherRefusal> {
        if !LoopbackPolicy::is_loopback(&endpoint.address) {
            return Err(LauncherRefusal::ExternalAuthorityNotAutoSpawned(
                endpoint.address.clone(),
            ));
        }

        if profile == DeploymentProfile::IsolatedLocal {
            return Err(LauncherRefusal::IsolatedServiceRequiresServiceManager(
                endpoint.installation.clone(),
            ));
        }

        if is_writable_by_caller && profile != DeploymentProfile::Developer {
            return Err(LauncherRefusal::CallerSelectedWritableBinary(
                binary_path.to_path_buf(),
            ));
        }

        if !binary_path.exists() {
            return Err(LauncherRefusal::BinaryNotFound(binary_path.to_path_buf()));
        }

        Ok(())
    }
}

/// Cross-platform path and filesystem helpers.
pub struct PlatformPathHelper;

impl PlatformPathHelper {
    /// Normalize a path for transport or cross-platform display.
    pub fn normalize_for_transport(path_str: &str) -> String {
        path_str.replace('\\', "/")
    }

    /// Check whether a path is absolute across Unix and Windows conventions.
    pub fn is_absolute_cross_platform(path_str: &str) -> bool {
        if path_str.starts_with('/') || path_str.starts_with('\\') {
            return true;
        }
        // Windows drive letter: "C:\..." or "C:/..."
        let bytes = path_str.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return bytes[2] == b'/' || bytes[2] == b'\\';
        }
        false
    }

    /// Format a path string appropriate for the target OS filesystem.
    pub fn format_for_os(path_str: &str, target_os: OperatingSystem) -> String {
        if target_os.is_native_windows() {
            path_str.replace('/', "\\")
        } else {
            path_str.replace('\\', "/")
        }
    }
}

/// Cross-platform credential loader with custody and permission checks.
pub struct PlatformCredentialLoader;

impl PlatformCredentialLoader {
    /// Load bearer token from URI or file, verifying permission boundaries.
    pub fn load_credential(
        source_uri: &str,
        target_os: OperatingSystem,
        strict_custody: bool,
    ) -> Result<BearerToken, String> {
        if let Some(token_val) = source_uri.strip_prefix("token://") {
            return Ok(BearerToken::new(token_val));
        }

        if let Some(env_var) = source_uri.strip_prefix("env://") {
            return std::env::var(env_var)
                .map(BearerToken::new)
                .map_err(|e| format!("environment credential '{}' not found: {e}", env_var));
        }

        let file_path = source_uri.strip_prefix("file://").unwrap_or(source_uri);
        let path = Path::new(file_path);

        if !path.exists() {
            return Err(format!(
                "credential file '{}' does not exist",
                path.display()
            ));
        }

        if strict_custody && !target_os.is_native_windows() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(path) {
                    let mode = meta.permissions().mode();
                    // In strict custody, refuse group or world readable/writable files
                    if mode & 0o077 != 0 {
                        return Err(format!(
                            "credential file '{}' has overly permissive mode {:04o} (expected 0600 or 0400)",
                            path.display(),
                            mode & 0o777
                        ));
                    }
                }
            }
        }

        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read credential file '{}': {e}", path.display()))?;
        Ok(BearerToken::new(content.trim()))
    }
}

/// Verification criteria checks for deployment qualification.
#[derive(Debug, Clone, Default)]
pub struct DeploymentChecks {
    pub runtime_access_isolated: bool,
    pub credential_custody_verified: bool,
    pub worktree_mapping_verified: bool,
    pub watchdog_termination_verified: bool,
    pub nested_containers_restricted: bool,
    pub protected_push_bypass_impossible: bool,
    pub authority_host_root_acknowledged: bool,
}

/// Deployment qualification report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentReport {
    pub profile: DeploymentProfile,
    pub client_os: OperatingSystem,
    pub authority_os: OperatingSystem,
    pub status: QualificationStatus,
    pub verified_checks: Vec<String>,
}

/// Deployment verifier checking that all required boundaries are enforced.
pub struct DeploymentVerifier;

impl DeploymentVerifier {
    /// Verify a deployment configuration against acceptance criteria.
    pub fn verify_deployment(
        profile: DeploymentProfile,
        client_os: OperatingSystem,
        authority_os: OperatingSystem,
        checks: DeploymentChecks,
    ) -> Result<DeploymentReport, Vec<String>> {
        let mut missing = Vec::new();
        let mut verified = Vec::new();

        if checks.runtime_access_isolated {
            verified.push("runtime_access_isolated".to_string());
        } else if profile != DeploymentProfile::Developer {
            missing.push("runtime_access must be isolated outside worker reach".to_string());
        }

        if checks.credential_custody_verified {
            verified.push("credential_custody_verified".to_string());
        } else {
            missing.push("credential custody must be verified".to_string());
        }

        if checks.worktree_mapping_verified {
            verified.push("worktree_mapping_verified".to_string());
        } else {
            missing.push("worktree mapping must isolate principal checkout".to_string());
        }

        if checks.watchdog_termination_verified {
            verified.push("watchdog_termination_verified".to_string());
        } else {
            missing.push("independent watchdog termination must be verified".to_string());
        }

        if checks.nested_containers_restricted {
            verified.push("nested_containers_restricted".to_string());
        } else {
            missing.push("nested container access must be restricted".to_string());
        }

        if checks.protected_push_bypass_impossible {
            verified.push("protected_push_bypass_impossible".to_string());
        } else {
            missing.push("workers must not be able to bypass protected pushes".to_string());
        }

        if !checks.authority_host_root_acknowledged {
            missing.push(
                "root on authority host must be acknowledged as outside guarantee".to_string(),
            );
        } else {
            verified.push("authority_host_root_acknowledged".to_string());
        }

        if !missing.is_empty() {
            return Err(missing);
        }

        let matrix_entry = SupportMatrix::evaluate(client_os, authority_os, profile);

        Ok(DeploymentReport {
            profile,
            client_os,
            authority_os,
            status: matrix_entry.status,
            verified_checks: verified,
        })
    }

    /// Verify that an isolated v2 deployment satisfies the retirement of ambient UID authority.
    ///
    /// Per acceptance criteria 2 & 6:
    /// In an isolated v2 deployment the legacy UID-gated listener is disabled or routed through
    /// the same mandatory session checks. Deployment documentation names which mode applies and
    /// makes no v2 enforcement claim while a broader UID path remains.
    pub fn verify_isolated_v2_listener(
        profile: DeploymentProfile,
        legacy_listener_mode: Option<&str>,
    ) -> Result<(), String> {
        let is_isolated = matches!(
            profile,
            DeploymentProfile::IsolatedLocal | DeploymentProfile::ExternalAuthority
        );
        if is_isolated {
            match legacy_listener_mode {
                Some("disabled") | Some("session_routed") => Ok(()),
                Some("legacy_uid") => Err(
                    "v2 enforcement claim rejected: legacy UID-gated listener cannot be active in an isolated deployment; must be disabled or session_routed".to_string(),
                ),
                None => Ok(()), // Defaults to disabled in isolated deployment
                Some(other) => Err(format!("unknown legacy listener mode: {other}")),
            }
        } else {
            Ok(())
        }
    }

    /// Verify that legacy and developer endpoints cannot inherit external authority protected credentials.
    ///
    /// Per acceptance criteria 5 & test plan:
    /// Legacy and developer endpoints cannot inherit the external authority's protected signing or push credentials.
    pub fn verify_protected_credentials_not_inherited(
        profile: DeploymentProfile,
        is_legacy_endpoint: bool,
        has_external_push_key: bool,
        has_external_receipt_key: bool,
    ) -> Result<(), String> {
        if (profile == DeploymentProfile::Developer || is_legacy_endpoint)
            && (has_external_push_key || has_external_receipt_key)
        {
            return Err("legacy and developer endpoints cannot inherit the external authority's protected signing or push credentials".to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn support_matrix_evaluates_known_combinations() {
        // Linux client + Linux external authority -> Qualified
        let e1 = SupportMatrix::evaluate(
            OperatingSystem::Linux,
            OperatingSystem::Linux,
            DeploymentProfile::ExternalAuthority,
        );
        assert_eq!(e1.status, QualificationStatus::Qualified);

        // macOS client + Linux external authority -> Qualified
        let e2 = SupportMatrix::evaluate(
            OperatingSystem::MacOS,
            OperatingSystem::Linux,
            DeploymentProfile::ExternalAuthority,
        );
        assert_eq!(e2.status, QualificationStatus::Qualified);

        // Windows client + Linux external authority -> Qualified
        let e3 = SupportMatrix::evaluate(
            OperatingSystem::Windows,
            OperatingSystem::Linux,
            DeploymentProfile::ExternalAuthority,
        );
        assert_eq!(e3.status, QualificationStatus::Qualified);

        // macOS client + macOS authority -> Experimental under Developer, Unsupported under Isolated
        let e4 = SupportMatrix::evaluate(
            OperatingSystem::MacOS,
            OperatingSystem::MacOS,
            DeploymentProfile::Developer,
        );
        assert_eq!(e4.status, QualificationStatus::Experimental);
        assert!(e4.guarantee.contains("Docker Desktop"));

        let e5 = SupportMatrix::evaluate(
            OperatingSystem::MacOS,
            OperatingSystem::MacOS,
            DeploymentProfile::IsolatedLocal,
        );
        assert_eq!(e5.status, QualificationStatus::Unsupported);

        // Windows local authority -> Unsupported
        let e6 = SupportMatrix::evaluate(
            OperatingSystem::Windows,
            OperatingSystem::Windows,
            DeploymentProfile::Developer,
        );
        assert_eq!(e6.status, QualificationStatus::Unsupported);

        // WSL client is classified under Linux support, not native Windows qualification
        let e7 = SupportMatrix::evaluate(
            OperatingSystem::Wsl,
            OperatingSystem::Linux,
            DeploymentProfile::Developer,
        );
        assert_eq!(e7.status, QualificationStatus::Qualified);
        assert!(e7.guarantee.contains("not claimed as native Windows"));
    }

    #[test]
    fn loopback_policy_enforces_ipv4_ipv6_and_forbids_wildcard() {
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
        assert_eq!(
            LoopbackPolicy::classify_address("https://remote-host.example.com:7443").unwrap(),
            LoopbackKind::ExternalRoute
        );

        // Wildcard binding forbidden
        let err = LoopbackPolicy::classify_address("https://0.0.0.0:7443");
        assert!(matches!(
            err,
            Err(EndpointError::WildcardBindingForbidden(_))
        ));

        let err_v6 = LoopbackPolicy::classify_address("https://[::]:7443");
        assert!(matches!(
            err_v6,
            Err(EndpointError::WildcardBindingForbidden(_))
        ));
    }

    #[test]
    fn container_bridge_provisioning_transforms_endpoint_and_scopes_token() {
        let authority = Endpoint::loopback("install-test", 7443);
        let container_ep =
            ContainerBridgeProvisioner::provision_container_endpoint(&authority, "172.17.0.1")
                .unwrap();
        assert_eq!(container_ep.address, "https://172.17.0.1:7443");
        assert_eq!(container_ep.installation, "install-test");

        let parent = BearerToken::new("controller-master-token");
        let op_id = OperationId::new();
        let child_token =
            ContainerBridgeProvisioner::provision_container_credential(&parent, "test-step", op_id);
        assert_ne!(child_token.as_str(), parent.as_str());
        assert!(child_token.as_str().starts_with("scoped-step-test-step-"));

        // Sanitize routes
        let routes = vec![
            "SubmitRun".to_string(),
            "EnrollController".to_string(),
            "WatchOperation".to_string(),
            "RevokeSession".to_string(),
        ];
        let safe = ContainerBridgeProvisioner::sanitize_worker_routes(&routes);
        assert_eq!(safe, vec!["SubmitRun", "WatchOperation"]);
    }

    #[test]
    fn launcher_policy_enforces_lazy_spawn_boundaries() {
        let loopback = Endpoint::loopback("inst-1", 7443);
        let external = Endpoint {
            address: "https://remote.example.com:7443".to_string(),
            installation: "inst-1".to_string(),
            trust: "trust".to_string(),
            session: "sess".to_string(),
        };

        // Existing dummy binary
        let current_exe = std::env::current_exe().unwrap();

        // 1. External authority cannot be auto-spawned locally
        let res_ext = LauncherPolicy::can_lazy_spawn(
            &external,
            DeploymentProfile::Developer,
            &current_exe,
            false,
        );
        assert!(matches!(
            res_ext,
            Err(LauncherRefusal::ExternalAuthorityNotAutoSpawned(_))
        ));

        // 2. Isolated local authority requires service manager
        let res_iso = LauncherPolicy::can_lazy_spawn(
            &loopback,
            DeploymentProfile::IsolatedLocal,
            &current_exe,
            false,
        );
        assert!(matches!(
            res_iso,
            Err(LauncherRefusal::IsolatedServiceRequiresServiceManager(_))
        ));

        // 3. Caller-selected writable binary cannot be promoted in protected mode
        let res_writable = LauncherPolicy::can_lazy_spawn(
            &loopback,
            DeploymentProfile::ExternalAuthority,
            &current_exe,
            true,
        );
        assert!(matches!(
            res_writable,
            Err(LauncherRefusal::CallerSelectedWritableBinary(_))
        ));

        // 4. Developer local lazy start is allowed
        let res_dev = LauncherPolicy::can_lazy_spawn(
            &loopback,
            DeploymentProfile::Developer,
            &current_exe,
            false,
        );
        assert!(res_dev.is_ok());
    }

    #[test]
    fn cross_platform_path_helper_normalizes_paths() {
        assert_eq!(
            PlatformPathHelper::normalize_for_transport("crates\\flowd\\src\\lib.rs"),
            "crates/flowd/src/lib.rs"
        );
        assert!(PlatformPathHelper::is_absolute_cross_platform(
            "/var/lib/flowd"
        ));
        assert!(PlatformPathHelper::is_absolute_cross_platform(
            "C:\\flowd\\config.yaml"
        ));
        assert!(PlatformPathHelper::is_absolute_cross_platform(
            "d:/flowd/trust.pem"
        ));
        assert!(!PlatformPathHelper::is_absolute_cross_platform(
            "relative/path"
        ));
    }

    #[test]
    fn deployment_verifier_reports_complete_verification() {
        let checks = DeploymentChecks {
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
            checks,
        )
        .unwrap();

        assert_eq!(report.status, QualificationStatus::Qualified);
        assert_eq!(report.verified_checks.len(), 7);
    }
}
