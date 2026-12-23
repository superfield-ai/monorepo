//! `/etc/flowd/config.yaml` and `/etc/flowd/policy.yaml`
//! (`docs/technical/daemon.md` §5.1, §5.2).
//!
//! Only the fields the corresponding feature actually acts on are typed
//! strictly; the sections owned by a later ledger feature (`push`, and all
//! of `policy.yaml`'s `gate` entries) are accepted as opaque JSON so that an
//! operator who has already written the full §5.1/§5.2 example (a later
//! feature ships no caller that reads those sections yet, but the config
//! *file* is the one artifact every flowd feature shares) does not get an
//! "unparseable config" refusal for content this crate does not act on yet.
//! `capability_grants`, `network_grants`/`egress_network`
//! (`flowd-network-egress`) and, as of `flowd-secrets`, `secret_grants` are
//! the sections actually enforced, so they alone are closed and typed
//! (`crate::capability::CapabilityGrant`, `crate::network::NetworkGrant`,
//! `crate::secrets::SecretGrant`), matching `crate::capability`'s own
//! "unknown key is an error, not a silent miss" rule for a section that
//! actually gates anything. `secret_grants` additionally gets a semantic
//! check beyond parsing (`crate::secrets::validate_grants`, called below):
//! `project: ""` is a load-time error, not merely an unusual value.

use crate::capability::CapabilityGrant;
use crate::network::NetworkGrant;
use crate::policy::PolicyEntry;
use crate::secrets::SecretGrant;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Mode for the legacy Unix socket listener.
///
/// Per `docs/flowd-transports.md` §3 and §10:
/// - In an isolated v2 deployment, the legacy UID-gated listener is disabled or routed through
///   mandatory session checks.
/// - No v2 enforcement claim can be made while a broader UID path remains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyListenerMode {
    /// The legacy listener is completely disabled. Required for isolated v2 enforcement claims.
    Disabled,
    /// The legacy listener accepts connections but requires mandatory session tokens.
    SessionRouted,
    /// Visibly legacy UID-gated mode. Explicitly bounded; cannot make v2 enforcement claims
    /// or share protected signing/push credentials.
    LegacyUid,
}

impl LegacyListenerMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            LegacyListenerMode::Disabled => "disabled",
            LegacyListenerMode::SessionRouted => "session_routed",
            LegacyListenerMode::LegacyUid => "legacy_uid",
        }
    }
}

/// Whether UID-derived authority (`SO_PEERCRED` keying `policy.yaml`) is
/// still honoured on the legacy Unix listener (`retire-v1-uid-authority`).
///
/// The default is [`UidAuthority::Allowed`] on purpose: a deployment whose
/// `policy.yaml` is keyed on the caller's uid keeps working until the
/// operator opts in to [`UidAuthority::Retired`] once every client is
/// qualified for session credentials (`docs/technical/daemon.md` §3, "Cutover").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UidAuthority {
    /// UID-gated `legacy_uid` mode may stay in effect (subject to `legacy_migration`).
    #[default]
    Allowed,
    /// UID alone never grants authority: a `legacy_uid` listener is forced to
    /// `session_routed`, so every request needs a valid session token.
    Retired,
}

/// The bounded migration period during which the UID-gated legacy listener
/// may stay in effect. After `expires_at` it is `session_routed` regardless
/// of what else is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyMigration {
    /// Unix seconds at which UID-derived authority stops being honoured.
    pub expires_at: u64,
}

/// The layout an unset root defaults to: the same-user XDG layout
/// (`flowd-xdg-default-paths`, [`forge_core::config::FlowdLayout::user`]).
/// `None` when there is no `HOME` or XDG directory at all; then an unset root
/// deserializes empty and [`load_flowd_config`] refuses by name. The system
/// tree is never a silent fallback: a config that declares
/// `profile: protected` gets it from [`load_flowd_config`].
pub fn default_layout() -> Option<forge_core::config::FlowdLayout> {
    forge_core::config::FlowdLayout::user_from_process()
}

fn default_root(pick: fn(forge_core::config::FlowdLayout) -> PathBuf) -> PathBuf {
    default_layout().map(pick).unwrap_or_default()
}

fn default_socket() -> PathBuf {
    default_root(|l| l.socket)
}

fn default_cache_root() -> PathBuf {
    default_root(|l| l.cache_root)
}

fn default_run_root() -> PathBuf {
    default_root(|l| l.run_root)
}

fn default_log_root() -> PathBuf {
    default_root(|l| l.log_root)
}

/// §3: flowd's private clone for `merge-feature`, kept in sync by fetch.
/// Configurable so a test points it at a scratch directory.
pub fn default_repos_root() -> PathBuf {
    default_root(|l| l.repos_root)
}

/// `ctx-flowd-service`: where the context service keeps each namespace's
/// store (`<root>/namespaces/<ns>`) and the context-operation runtime
/// (`<root>/operations`). Beside `repos`, configurable for the same reason.
pub fn default_context_root() -> PathBuf {
    default_root(|l| l.context_root)
}

/// `docs/technical/lazy-spawn.md` §2: "a configurable idle window ...
/// default matching sccache's 1800." `0` means the idle-exit check is
/// skipped entirely (`server::serve`) — useful for an operator who wants a
/// client-auto-spawned flowd that nonetheless never self-exits, and for
/// tests that need a stable, always-listening daemon.
fn default_idle_timeout_secs() -> u64 {
    1800
}

/// `docs/technical/daemon.md` §5.1: "`docker network create --internal
/// <name>`; ... forgectl-egress by default." Applied whether or not
/// `egress_network` is written at all — an operator who never sets it but
/// does configure `network_grants` gets this name, matching what the doc's
/// own example spells out literally.
fn default_egress_network() -> String {
    "forgectl-egress".to_string()
}

/// `/etc/flowd/config.yaml`. The socket path is read from here — never a
/// constant — matching criterion 2's requirement on the client side
/// (`crates/core/src/bound.rs`): the two ends of the same socket must not be
/// able to drift by one being configurable and the other hardcoded.
#[derive(Debug, Clone, Deserialize)]
pub struct FlowdConfig {
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    /// `docker network create --internal <name>` — the egress-only network
    /// `network`-granted steps get placed on instead of `bridge`
    /// (`flowd-network-egress`, `docs/technical/daemon.md` §5.1/§6.3).
    /// Required to actually *exist* on the host whenever `network_grants` is
    /// non-empty (`crate::selfcheck::provision_egress_network`); unused, and so
    /// not checked, on a node that grants no network access at all.
    #[serde(default = "default_egress_network")]
    pub egress_network: String,
    #[serde(default = "default_cache_root")]
    pub cache_root: PathBuf,
    #[serde(default = "default_run_root")]
    pub run_root: PathBuf,
    #[serde(default = "default_log_root")]
    pub log_root: PathBuf,
    /// `context_root:` — the context service's namespace stores and
    /// operation runtime (`ctx-flowd-service`). Its limits are the
    /// `context_*` keys of `control_plane:`.
    #[serde(default = "default_context_root")]
    pub context_root: PathBuf,
    /// `flowd-lazy-spawn`'s idle self-exit window, in seconds
    /// (`docs/technical/lazy-spawn.md` §2). `0` disables idle-exit.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// `revoke-everywhere-wiring`: opt-in `host:port` on which this node
    /// serves its revocation authority to the coordinator. Unset (the
    /// default) opens no listener. Requires `revocation_key_file`.
    #[serde(default)]
    pub revocation_listen: Option<String>,
    /// Shared key (at least 16 bytes) the revocation listener authenticates
    /// with. The key is never sent over the wire.
    #[serde(default)]
    pub revocation_key_file: Option<PathBuf>,
    #[serde(default)]
    pub capability_grants: Vec<CapabilityGrant>,
    /// What granting the `network` capability additionally requires
    /// (`flowd-network-egress`, `docs/technical/daemon.md` §5.1): step,
    /// proxy, and a documentary `allow` list. A `network` `CapabilityGrant`
    /// with no matching entry here refuses (`crate::network::resolve`) —
    /// see that module's own doc comment for why this file's own upgrade
    /// note (§5.1's "fail-closed migration") applies.
    #[serde(default)]
    pub network_grants: Vec<NetworkGrant>,
    /// Secret grants (`flowd-secrets`, `docs/technical/daemon.md` §5.1):
    /// what `secrets:` a step may actually be handed, and where its
    /// plaintext comes from. Enforced by `crate::secrets::resolve`,
    /// alongside `capability_grants`/`network_grants`, as one combined
    /// all-or-nothing set (criterion 3). `load_flowd_config` additionally
    /// runs `crate::secrets::validate_grants` over this list before
    /// returning — see that function's own doc comment for why `project` is
    /// checked beyond mere parsing.
    #[serde(default)]
    pub secret_grants: Vec<SecretGrant>,
    /// `ci-docker-test-lane`: the image allowlist and egress projects for
    /// `docker_api` runs (`docs/technical/ci-docker-proxy.md`).
    #[serde(default)]
    pub docker_api: crate::docker_api::DockerApiNodeConfig,
    /// `ci-node-oci-registry`: the optional node registry. Absent (the
    /// default) means none: nothing listens and no run gets one
    /// (`docs/technical/ci-node-oci-registry.md`).
    #[serde(default)]
    pub oci_registry: Option<crate::oci_registry::OciRegistryNodeConfig>,
    /// `forgectl-ci-image-named-build-contexts`: the node's grant of named
    /// extra build contexts for `dockerfile:` image builds, name to host
    /// directory. A registered project's `image_contexts` can name only these.
    #[serde(default)]
    pub build_contexts: std::collections::BTreeMap<String, String>,
    /// `merge-feature`'s push credential and identity (§5.1, §7.1). `None`
    /// means this node cannot perform `merge-feature` at all — `crate::gate`
    /// refuses naming that, rather than guessing at a remote.
    #[serde(default)]
    pub push: Option<PushConfig>,
    /// `/var/lib/flowd/repos` by default (§3) — this project's private
    /// clone for `merge-feature` lives at `<repos_root>/<project>`.
    #[serde(default = "default_repos_root")]
    pub repos_root: PathBuf,
    /// Dedicated Ed25519 signing key for protected execution receipts (§7.2).
    /// Distinct from TLS credentials, trunk-push SSH key, and node pairing keys.
    #[serde(default)]
    pub receipt_key: Option<PathBuf>,
    /// Flowd v2 transport address (e.g. `https://127.0.0.1:7443`).
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Server TLS certificate path for server-authenticated TLS.
    #[serde(default)]
    pub tls_cert: Option<PathBuf>,
    /// Server TLS private key path for server-authenticated TLS.
    #[serde(default)]
    pub tls_key: Option<PathBuf>,
    /// Expected installation identity (e.g. `installation-42`).
    #[serde(default)]
    pub installation: Option<String>,
    /// Root path for durable store objects.
    #[serde(default)]
    pub durable_root: Option<PathBuf>,
    /// Legacy Unix socket listener mode (`disabled`, `session_routed`, `legacy_uid`).
    #[serde(default)]
    pub legacy_listener: Option<LegacyListenerMode>,
    /// `legacy_migration: {expires_at: <unix secs>}` bounds how long
    /// `legacy_uid` may stay in effect. Absent means unbounded (the
    /// default, so existing deployments keep working until the operator opts in).
    #[serde(default)]
    pub legacy_migration: Option<LegacyMigration>,
    /// `uid_authority: retired` turns UID-derived authority off. The default
    /// is `allowed`. See [`UidAuthority`].
    #[serde(default)]
    pub uid_authority: UidAuthority,
    /// Deployment profile name (`developer`, `isolated_local`, `external_authority`).
    #[serde(default)]
    pub deployment_profile: Option<String>,
    /// The install profile the operator *intends* (`developer` or
    /// `protected`, `docs/technical/daemon.md` §9). Never trusted on its
    /// own: the active profile is what `crate::profile::qualify` proves at
    /// startup. Declaring `protected` here makes a failed qualification a
    /// refusal to start instead of a silent downgrade to `developer`.
    #[serde(default)]
    pub profile: Option<forge_flowd_protocol::InstallProfile>,
    /// `closed_account: {trusted_units: [...]}` declares the closed-account
    /// profile (`crate::closed_account`, `daemon.md` §9.5). Absent is every
    /// other profile, unchanged. Present and not proven is a refusal to start.
    #[serde(default)]
    pub closed_account: Option<crate::closed_account::ClosedAccountConfig>,
    /// Named execution profiles with enforced limits
    /// (`execution-profiles-limits`, `crate::profile_limits`). The built-in
    /// `ci-small` always exists; a larger repository names a larger profile
    /// here explicitly. Validated by `load_flowd_config`
    /// (`ExecutionProfiles::from_config`); there is no implicit unbounded
    /// profile.
    #[serde(default)]
    pub execution_profiles: Vec<crate::profile_limits::ExecutionProfile>,
    /// `step_runtime:` — what runs an attempt's steps. Absent is Docker. `kind: fastenv_exec` is PROTOTYPE ONLY
    /// (`crate::step_fastenv`): flowd refuses to start with it unless the install is `developer`.
    #[serde(default)]
    pub step_runtime: crate::step_fastenv::StepRuntimeConfig,
    /// What the authority host keeps back before computing how many
    /// attempts fit (`crate::profile_limits::concurrency_hint`).
    #[serde(default)]
    pub authority_reserve: crate::profile_limits::AuthorityReserve,
    /// `control_plane:` — RPC deadlines, message sizes, watcher and
    /// delegation counts, retention, credential overlap and control
    /// concurrency (`control-plane-budgets`, `crate::control_plane`). Every
    /// key has the spec's proposed default; `load_flowd_config` refuses a
    /// block that cannot be enforced as written
    /// (`ControlPlaneBudgets::validate`), naming the key.
    #[serde(default)]
    pub control_plane: crate::control_plane::ControlPlaneBudgets,
    /// `trust:` — TLS anchor rotation bounds and receipt key retirement
    /// (`trust-rotation`, `docs/technical/daemon.md` §9.3).
    #[serde(default)]
    pub trust: TrustConfig,
    /// `egress_enforcement: shared_proxy | policy_proxy` (default
    /// `shared_proxy`): see `crate::egress_enforcement`.
    #[serde(default)]
    pub egress_enforcement: crate::egress_enforcement::EgressEnforcement,
}

/// Longest planned TLS rotation overlap (7 days); matches the client's
/// `forge_flowd_client::trust::MAX_ROTATION_WINDOW_SECS`.
pub const MAX_TLS_ROTATION_WINDOW_SECS: u64 = 7 * 24 * 3600;

/// A receipt public key that has been retired from signing.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetiredReceiptKey {
    pub key_id: String,
    /// Unix seconds when the key stopped signing.
    pub retired_at: u64,
}

/// Explicit opt-in to keep verifying receipts signed by retired keys.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoricalReceiptPolicy {
    /// Why historical verification is wanted (audit trail; must be non-empty).
    pub reason: String,
}

/// Rotation settings for TLS anchors and receipt keys.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustConfig {
    /// Planned TLS rotation overlap, seconds. 1..=[`MAX_TLS_ROTATION_WINDOW_SECS`].
    #[serde(default = "default_tls_rotation_window_secs")]
    pub tls_rotation_window_secs: u64,
    /// A client that has not heard from the administrative channel for this
    /// long fails closed.
    #[serde(default = "default_max_offline_secs")]
    pub max_offline_secs: u64,
    /// Retired receipt public keys.
    #[serde(default)]
    pub retired_receipt_keys: Vec<RetiredReceiptKey>,
    /// Without this, retired keys are never accepted.
    #[serde(default)]
    pub historical_receipts: Option<HistoricalReceiptPolicy>,
}

fn default_tls_rotation_window_secs() -> u64 {
    24 * 3600
}

fn default_max_offline_secs() -> u64 {
    7 * 24 * 3600
}

impl Default for TrustConfig {
    fn default() -> Self {
        Self {
            tls_rotation_window_secs: default_tls_rotation_window_secs(),
            max_offline_secs: default_max_offline_secs(),
            retired_receipt_keys: Vec::new(),
            historical_receipts: None,
        }
    }
}

impl TrustConfig {
    /// Refuse a block that cannot be enforced as written.
    pub fn validate(&self) -> Result<(), String> {
        let w = self.tls_rotation_window_secs;
        if w == 0 || w > MAX_TLS_ROTATION_WINDOW_SECS {
            return Err(format!(
                "trust.tls_rotation_window_secs {w} must be between 1 and {MAX_TLS_ROTATION_WINDOW_SECS}"
            ));
        }
        if self.max_offline_secs == 0 {
            return Err("trust.max_offline_secs must be greater than 0".to_string());
        }
        if !self.retired_receipt_keys.is_empty() && self.historical_receipts.is_none() {
            return Err(
                "trust.retired_receipt_keys requires an explicit trust.historical_receipts policy"
                    .to_string(),
            );
        }
        if self
            .historical_receipts
            .as_ref()
            .is_some_and(|h| h.reason.trim().is_empty())
        {
            return Err("trust.historical_receipts.reason must not be empty".to_string());
        }
        Ok(())
    }

    /// Whether a receipt signed by `key_id` at `issued_at` may be verified
    /// against a retired key. A retired key is accepted only under the
    /// explicit historical policy and only for receipts issued before it
    /// retired. Keys not listed as retired are not this method's concern.
    pub fn retired_key_acceptable(&self, key_id: &str, issued_at: u64) -> bool {
        if self.historical_receipts.is_none() {
            return false;
        }
        self.retired_receipt_keys
            .iter()
            .any(|k| k.key_id == key_id && issued_at <= k.retired_at)
    }
}

impl FlowdConfig {
    /// Whether the legacy Unix listener is disabled.
    pub fn is_legacy_listener_disabled(&self) -> bool {
        match self.legacy_listener {
            Some(LegacyListenerMode::Disabled) => true,
            Some(_) => false,
            None => self.is_isolated_deployment() && self.endpoint.is_some(),
        }
    }

    /// Whether this configuration represents an isolated deployment.
    pub fn is_isolated_deployment(&self) -> bool {
        self.deployment_profile.as_deref().is_some_and(|p| {
            p.eq_ignore_ascii_case("isolated_local")
                || p.eq_ignore_ascii_case("isolated")
                || p.eq_ignore_ascii_case("external_authority")
                || p.eq_ignore_ascii_case("external")
        })
    }

    /// Effective legacy listener mode right now.
    pub fn effective_legacy_listener_mode(&self) -> LegacyListenerMode {
        self.effective_legacy_listener_mode_at(unix_now())
    }

    /// Effective legacy listener mode at `now` (unix seconds). The configured
    /// or defaulted mode, except that `legacy_uid` becomes `session_routed`
    /// once `uid_authority: retired` is set or the `legacy_migration` period
    /// has expired. Evaluated per request, so an expiry takes effect without
    /// a daemon restart.
    pub fn effective_legacy_listener_mode_at(&self, now: u64) -> LegacyListenerMode {
        let base = self.legacy_listener.unwrap_or_else(|| {
            if self.is_isolated_deployment() && self.endpoint.is_some() {
                LegacyListenerMode::Disabled
            } else {
                LegacyListenerMode::LegacyUid
            }
        });
        if base == LegacyListenerMode::LegacyUid && self.uid_authority_retired_at(now) {
            LegacyListenerMode::SessionRouted
        } else {
            base
        }
    }

    /// True when UID-derived authority must not be honoured at `now`.
    pub fn uid_authority_retired_at(&self, now: u64) -> bool {
        self.uid_authority == UidAuthority::Retired
            || self.legacy_migration.is_some_and(|m| now >= m.expires_at)
    }

    /// One startup line naming the legacy-authority state, or `None` when
    /// UID authority is not in play.
    pub fn legacy_authority_diagnostic(&self, now: u64) -> Option<String> {
        if self.effective_legacy_listener_mode_at(now) != LegacyListenerMode::LegacyUid {
            return None;
        }
        Some(match self.legacy_migration {
            Some(m) => format!(
                "flowd: UID-derived authority is active until unix time {} (legacy_migration.expires_at); set uid_authority: retired once clients are qualified",
                m.expires_at
            ),
            None => "flowd: UID-derived authority is active with no expiry; set legacy_migration.expires_at and uid_authority: retired to retire it".to_string(),
        })
    }
}

/// `/etc/flowd/config.yaml`'s `push:` section (§5.1) — `merge-feature`'s
/// only source of push authority; the agent's uid never sees any of these
/// three values (§2: "the push credential for the arbiter/`origin` is
/// flowd's").
#[derive(Debug, Clone, Deserialize)]
pub struct PushConfig {
    /// The remote name `merge-feature` pushes trunk to (`arbiter` or
    /// `origin`, per the doc's own example) — resolved to an actual URL at
    /// merge time by reading the caller's own repo's remote of the same
    /// name (`crate::merge`'s own doc comment explains why that is safe:
    /// the caller already has to know that URL to have pushed there itself).
    pub remote: String,
    /// SSH private key for `remote`, when it is an ssh remote.
    pub key: PathBuf,
    /// Committer identity for the merge commit `merge-feature` creates
    /// (§7.1), e.g. `"flowd <flowd@node-e691333>"`.
    pub git_identity: String,
}

/// `/etc/flowd/policy.yaml` (`flowd-gate-authority`, §5.2) — the only source
/// of gate authority; nothing in the caller's environment is consulted for it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PolicyConfig {
    #[serde(default)]
    pub gate: Vec<PolicyEntry>,
    /// Registered projects — the only source of repository, workflow, and
    /// execution-policy facts for gate-quality runs
    /// (`flowd-v2-execution-attempts-provenance`, `docs/flowd-transports.md`
    /// §7.1). A project that is not registered here cannot begin an
    /// execution at all.
    #[serde(default)]
    pub projects: Vec<RegisteredProjectYaml>,
    /// The sessions that may register a workflow by a call, per project
    /// ([`crate::workflow_versions`]). Absent, no call registers one.
    #[serde(default)]
    pub workflow_registration: Vec<crate::workflow_versions::RegistrationGrant>,
    /// The secrets a registered workflow version may be handed, per version. Absent, it gets none.
    #[serde(default)]
    pub workflow_secrets: Vec<crate::workflow_versions::WorkflowSecretGrant>,
    /// The steps whose reuse flowd predicts in shadow, per project
    /// ([`crate::check_reuse`]). Every step runs with or without it, unless
    /// the owner approved enforcement ([`crate::reuse_enforce`]).
    #[serde(default)]
    pub check_reuse: Vec<crate::check_reuse::ReuseGrant>,
    /// The sessions that may read a project's attempts without having begun
    /// them ([`crate::attempt_readers`]). Absent, only the owner reads one.
    #[serde(default)]
    pub attempt_readers: Vec<crate::attempt_readers::AttemptReaders>,
    // Plan: forge prototype plan, owner decision 21 (23 December 2026): hosted projects.
    // Intent: one operator rule connects every project a trusted host starts, with no step per project.
    // Approach: an optional section. Absent, flowd knows the projects of `projects:` only, as before.
    // Status: implemented, compile only, untested.
    /// The rule for projects admitted while flowd runs ([`crate::hosted_projects`]). Absent, there are none.
    #[serde(default)]
    pub hosted_projects: Option<crate::hosted_projects::HostedProjectsRule>,
}

/// One `projects:` entry in policy.yaml — deserialized shape of
/// [`forge_flowd_protocol::RegisteredProject`], validated by
/// [`crate::execution::validate_registered_projects`].
#[derive(Debug, Clone, Deserialize)]
pub struct RegisteredProjectYaml {
    pub project_id: String,
    pub repository: String,
    pub protected_destination: String,
    #[serde(default)]
    pub allowed_staging_refs: Vec<String>,
    /// The gate flow file, pinned by path and digest. The only source of
    /// gate steps.
    pub gate_flow: forge_flowd_protocol::GateFlowPin,
    #[serde(default = "default_execution_profile")]
    pub execution_profile: String,
    pub image: String,
    pub builder_image: String,
    #[serde(default = "default_builder_platform")]
    pub builder_platform: String,
    #[serde(default)]
    pub image_contexts: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<SecretSourceEntryYaml>,
    #[serde(default)]
    pub mounts: Vec<forge_flowd_protocol::CacheMount>,
    #[serde(default)]
    pub network_rules: Vec<String>,
    #[serde(default)]
    pub allowed_parameters: Vec<String>,
    #[serde(default = "default_manifest_defaults")]
    pub defaults: forge_flowd_protocol::ManifestDefaults,
    #[serde(default)]
    pub runtime_limits: forge_flowd_protocol::ResourceLimits,
    pub policy_version: String,
    #[serde(default)]
    pub allow_submodules: bool,
    #[serde(default)]
    pub trusted_executors: Vec<forge_flowd_protocol::TrustedExecutor>,
    #[serde(default)]
    pub revoked_keys: Vec<forge_flowd_protocol::RevokedKey>,
    #[serde(default)]
    pub receipt_freshness_seconds: Option<u64>,
    #[serde(default)]
    pub ancestry_rule: Option<forge_flowd_protocol::AncestryRule>,
    /// The trunk-pinned merge policy (`policy-pinned-manifest`), as emitted
    /// by `forge_ci::manifest::pin_policy_from_trunk`.
    #[serde(default)]
    pub pinned_policy: Option<forge_flowd_protocol::policy_pin::PinnedPolicy>,
    /// Registers `gate_flow` as an application-owned graph workflow
    /// (`ctl/docs/flowd-transports.md` 7.1.1) instead of a gate.
    #[serde(default)]
    pub application: Option<ApplicationWorkflowYaml>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApplicationWorkflowYaml {
    pub application: String,
    pub source_oids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SecretSourceEntryYaml {
    pub name: String,
    pub file: PathBuf,
}

fn default_execution_profile() -> String {
    crate::profile_limits::DEFAULT_PROFILE_NAME.to_string()
}

fn default_builder_platform() -> String {
    "linux/amd64".to_string()
}

fn default_manifest_defaults() -> forge_flowd_protocol::ManifestDefaults {
    forge_flowd_protocol::ManifestDefaults {
        max_runtime_seconds: 3600,
        lease_seconds: 600,
        max_attempt_duration_seconds: 4 * 3600,
    }
}

/// Read and parse `path` as [`FlowdConfig`]. The one error string names the
/// path — every self-check/config failure in this crate does, matching
/// `daemon.md` §3's "a failed self-check prints one line naming the path".
pub fn load_flowd_config(path: &Path) -> Result<FlowdConfig, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut config: FlowdConfig = serde_saphyr::from_str(&text)
        .map_err(|e| format!("{}: YAML parse error: {e}", path.display()))?;
    apply_unset_root_defaults(&mut config, &text, default_layout().is_some())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    crate::secrets::validate_grants(&config.secret_grants)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    crate::capability::validate_grants(&config.capability_grants)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(registry) = &config.oci_registry {
        registry
            .validate()
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    config
        .docker_api
        .resolve_registry_names(config.oci_registry.as_ref());
    config
        .docker_api
        .validate()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    crate::profile_limits::ExecutionProfiles::from_config(&config.execution_profiles)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    config
        .control_plane
        .validate()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    config
        .trust
        .validate()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    validate_flowd_config(&config, path)?;
    Ok(config)
}

/// Which path keys a config file actually wrote, so a declared
/// `profile: protected` can fill only the ones it left out.
#[derive(Deserialize, Default)]
struct WrittenRoots {
    socket: Option<PathBuf>,
    cache_root: Option<PathBuf>,
    run_root: Option<PathBuf>,
    log_root: Option<PathBuf>,
    repos_root: Option<PathBuf>,
    context_root: Option<PathBuf>,
}

/// `flowd-xdg-default-paths`: the system tree is used only by the protected
/// profile. A config that declares `profile: protected` is that opt-in, and
/// names why; every root it leaves unset resolves to
/// [`forge_core::config::FlowdLayout::system`] instead of the same-user
/// default. Any other config keeps the XDG defaults serde already filled in,
/// and is refused by name when it leaves a root unset and there is no user
/// layout to default it from.
fn apply_unset_root_defaults(
    config: &mut FlowdConfig,
    text: &str,
    user_layout_available: bool,
) -> Result<(), String> {
    let written: WrittenRoots = serde_saphyr::from_str(text).unwrap_or_default();
    if config.profile != Some(forge_flowd_protocol::InstallProfile::Protected)
        && config.closed_account.is_none()
    {
        let all_written = written.socket.is_some()
            && written.cache_root.is_some()
            && written.run_root.is_some()
            && written.log_root.is_some()
            && written.repos_root.is_some()
            && written.context_root.is_some()
            && config.durable_root.is_some();
        if !all_written && !user_layout_available {
            return Err(forge_core::config::NO_USER_LAYOUT_REFUSAL.to_string());
        }
        return Ok(());
    }
    let system = forge_core::config::FlowdLayout::system();
    if written.socket.is_none() {
        config.socket = system.socket;
    }
    if written.cache_root.is_none() {
        config.cache_root = system.cache_root;
    }
    if written.run_root.is_none() {
        config.run_root = system.run_root;
    }
    if written.log_root.is_none() {
        config.log_root = system.log_root;
    }
    if written.repos_root.is_none() {
        config.repos_root = system.repos_root;
    }
    if written.context_root.is_none() {
        config.context_root = system.context_root;
    }
    if config.durable_root.is_none() {
        config.durable_root = Some(system.durable_root);
    }
    Ok(())
}

/// Current unix time in seconds.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Validate flowd configuration against deployment profile and security invariants.
pub fn validate_flowd_config(config: &FlowdConfig, path: &Path) -> Result<(), String> {
    crate::closed_account::validate_config(config)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if config.uid_authority == UidAuthority::Retired
        && config.legacy_listener == Some(LegacyListenerMode::LegacyUid)
    {
        return Err(format!(
            "{}: uid_authority: retired contradicts legacy_listener: legacy_uid (use session_routed or disabled)",
            path.display()
        ));
    }
    if config.legacy_migration.is_some_and(|m| m.expires_at == 0) {
        return Err(format!(
            "{}: legacy_migration.expires_at must be a non-zero unix time",
            path.display()
        ));
    }
    if config.is_isolated_deployment()
        && config.legacy_listener == Some(LegacyListenerMode::LegacyUid)
    {
        return Err(format!(
            "{}: v2 enforcement claim rejected: legacy UID-gated listener cannot be enabled in an isolated deployment (must be disabled or session_routed)",
            path.display()
        ));
    }
    if config
        .deployment_profile
        .as_deref()
        .is_some_and(|p| p.eq_ignore_ascii_case("developer"))
    {
        if let Some(push) = &config.push {
            if push.remote.contains("external-authority") || push.remote.contains("upstream-auth") {
                return Err(format!(
                    "{}: developer endpoint cannot inherit external authority protected push credentials",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Read and parse `path` as [`PolicyConfig`].
///
/// A `projects:` entry is validated here as well
/// ([`crate::execution::validate_registered_projects`]), so a policy that still
/// carries a retired step-list key, or pins a gate flow with no sha256
/// digest, fails to load with an error that names the key.
pub fn load_policy_config(path: &Path) -> Result<PolicyConfig, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    refuse_retired_policy_keys(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let config: PolicyConfig = serde_saphyr::from_str(&text)
        .map_err(|e| format!("{}: YAML parse error: {e}", path.display()))?;
    crate::execution::validate_registered_projects(&config.projects)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    crate::workflow_versions::validate_grants(&config.workflow_registration, &config.projects)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    crate::workflow_versions::validate_secret_grants(&config.workflow_secrets, &config.projects)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    crate::check_reuse::validate_grants(&config.check_reuse, &config.projects)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    crate::attempt_readers::validate(&config.attempt_readers, &config.projects)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // Hosted projects (owner decision 21, `crate::hosted_projects`). Compile only, untested.
    if let Some(rule) = &config.hosted_projects {
        crate::hosted_projects::validate(rule).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(config)
}

/// The keys `flowd-gate-steps-from-pinned-flow-file` retired from a
/// `projects:` entry: a step list in the policy is a second copy of the gate
/// flow file. Each is refused by its own name, before the typed parse can
/// report a different key first.
fn refuse_retired_policy_keys(text: &str) -> Result<(), String> {
    let Ok(value) = serde_saphyr::from_str::<serde_json::Value>(text) else {
        return Ok(());
    };
    let Some(projects) = value.get("projects").and_then(|p| p.as_array()) else {
        return Ok(());
    };
    for project in projects {
        let id = project
            .get("project_id")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        if project.get("gate_workflow").is_some() {
            return Err(format!(
                "project {id}: `gate_workflow` is retired: pin the gate flow file with `gate_flow: {{name, path, digest}}` (docs/flowd-transports.md 7.1)"
            ));
        }
        if project.get("policy_adoption").is_some() {
            return Err(format!(
                "project {id}: `policy_adoption.adopt_source_workflow` is retired: a candidate never sets gate steps; pin the gate flow file with `gate_flow` (docs/flowd-transports.md 7.1)"
            ));
        }
        if let Some(pinned) = project.get("pinned_policy") {
            if pinned.get("steps").is_some() {
                return Err(format!(
                    "project {id}: `pinned_policy.steps` is retired: a pinned policy names the gate flow file with `gate_flow`, and holds no step list (docs/flowd-transports.md 7.1)"
                ));
            }
            if pinned.get("workflow").is_some() {
                return Err(format!(
                    "project {id}: `pinned_policy.workflow` is retired: use `pinned_policy.gate_flow.name` (docs/flowd-transports.md 7.1)"
                ));
            }
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_35534773() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(yaml: &str) -> FlowdConfig {
        serde_saphyr::from_str(yaml).unwrap()
    }

    #[test]
    fn default_config_keeps_uid_authority_so_existing_deployments_work() {
        let c = cfg("socket: /run/flowd/flowd.sock\n");
        assert_eq!(c.uid_authority, UidAuthority::Allowed);
        assert_eq!(
            c.effective_legacy_listener_mode_at(u64::MAX),
            LegacyListenerMode::LegacyUid
        );
    }

    #[test]
    fn migration_period_bounds_uid_authority() {
        let c = cfg("legacy_migration: {expires_at: 1000}\n");
        assert_eq!(
            c.effective_legacy_listener_mode_at(999),
            LegacyListenerMode::LegacyUid
        );
        assert_eq!(
            c.effective_legacy_listener_mode_at(1000),
            LegacyListenerMode::SessionRouted
        );
    }

    #[test]
    fn retired_switch_removes_uid_authority_immediately() {
        let c = cfg("uid_authority: retired\n");
        assert_eq!(
            c.effective_legacy_listener_mode_at(0),
            LegacyListenerMode::SessionRouted
        );
        // A disabled listener stays disabled.
        let d = cfg("uid_authority: retired\nlegacy_listener: disabled\n");
        assert_eq!(
            d.effective_legacy_listener_mode_at(0),
            LegacyListenerMode::Disabled
        );
    }

    #[test]
    fn retired_with_explicit_legacy_uid_is_refused_at_load() {
        let dir = tempdir();
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "uid_authority: retired\nlegacy_listener: legacy_uid\n",
        )
        .unwrap();
        let err = load_flowd_config(&path).unwrap_err();
        assert!(err.contains("uid_authority: retired"), "{err}");
        std::fs::write(&path, "legacy_migration: {expires_at: 0}\n").unwrap();
        assert!(load_flowd_config(&path).unwrap_err().contains("expires_at"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diagnostic_names_unbounded_and_bounded_uid_authority() {
        let c = cfg("{}");
        assert!(c
            .legacy_authority_diagnostic(0)
            .unwrap()
            .contains("no expiry"));
        let c = cfg("legacy_migration: {expires_at: 50}\n");
        assert!(c
            .legacy_authority_diagnostic(0)
            .unwrap()
            .contains("until unix time 50"));
        assert!(c.legacy_authority_diagnostic(50).is_none());
    }

    /// `docs/technical/daemon.md` §5.1's own current example
    /// (`flowd-network-egress-self-provisioned`): `network_grants` writes
    /// only `allow`, no `proxy` line at all — the self-provisioned default.
    #[test]
    fn full_section_5_1_example_parses() {
        let yaml = r#"
socket: /run/flowd/flowd.sock
egress_network: forgectl-egress
cache_root: /var/lib/flowd/cache
run_root: /run/flowd/runs
log_root: /var/log/flowd
capability_grants:
  - capability: network
    step: ""
  - capability: { image: "ci-deploy:latest" }
    step: push-image
  - capability: { docker_arg: "--ulimit=nofile=65536" }
    step: ""
network_grants:
  - step: ""
    allow: ["index.crates.io", "static.crates.io"]
secret_grants:
  - name: registry-token
    project: ctl
    step: push-image
    source: { file: /etc/flowd/secrets/registry-token }
push:
  remote: arbiter
  key: /etc/flowd/push-key
  git_identity: "flowd <flowd@node-e691333>"
"#;
        let config: FlowdConfig = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(config.socket, PathBuf::from("/run/flowd/flowd.sock"));
        assert_eq!(config.capability_grants.len(), 3);
        assert_eq!(config.egress_network, "forgectl-egress");
        assert_eq!(config.network_grants.len(), 1);
        assert_eq!(config.network_grants[0].step, "");
        assert_eq!(
            config.network_grants[0].proxy, None,
            "the doc's own current example omits `proxy:` entirely — self-provisioned"
        );
        assert_eq!(
            config.network_grants[0].allow,
            vec![
                "index.crates.io".to_string(),
                "static.crates.io".to_string()
            ]
        );
        assert_eq!(config.secret_grants.len(), 1);
        assert_eq!(config.secret_grants[0].name, "registry-token");
        assert_eq!(config.secret_grants[0].project, "ctl");
        assert_eq!(config.secret_grants[0].step, "push-image");
        assert_eq!(
            config.secret_grants[0].source,
            crate::secrets::SecretSource::File {
                file: PathBuf::from("/etc/flowd/secrets/registry-token")
            }
        );
    }

    /// Criterion 2: `load_flowd_config` (not merely `serde_saphyr::from_str`
    /// directly) refuses a `secret_grants` entry whose `project` is `""` —
    /// the same "refusing to start" path an unparseable YAML file already
    /// takes, so a self-check built on this function's `Err` catches it too.
    #[test]
    fn load_flowd_config_refuses_a_secret_grant_with_an_empty_project() {
        let dir = tempdir();
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "secret_grants:\n  - name: registry-token\n    project: \"\"\n    source: {file: /etc/flowd/secrets/registry-token}\n",
        )
        .unwrap();
        let err = load_flowd_config(&path).unwrap_err();
        assert!(err.contains("registry-token"), "{err}");
        assert!(err.contains("project"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Criterion 4: an explicit bring-your-own `proxy:` still parses,
    /// round-tripping to `Some` — the override path this feature must not
    /// break even though the doc's own example no longer shows it.
    #[test]
    fn an_explicit_proxy_override_still_parses() {
        let yaml = r#"
network_grants:
  - step: publish
    proxy: "http://forgectl-egress-proxy:3129"
    allow: ["registry.npmjs.org"]
"#;
        let config: FlowdConfig = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(config.network_grants.len(), 1);
        assert_eq!(config.network_grants[0].step, "publish");
        assert_eq!(
            config.network_grants[0].proxy,
            Some("http://forgectl-egress-proxy:3129".to_string())
        );
    }

    #[test]
    fn defaults_apply_when_only_capability_grants_is_given() {
        let config: FlowdConfig = serde_saphyr::from_str("capability_grants: []\n").unwrap();
        assert_eq!(config.socket, default_socket());
        assert_eq!(config.cache_root, default_cache_root());
        assert_eq!(config.run_root, default_run_root());
        assert_eq!(config.log_root, default_log_root());
        assert_eq!(config.idle_timeout_secs, default_idle_timeout_secs());
        assert_eq!(config.egress_network, default_egress_network());
        assert!(config.network_grants.is_empty());
    }

    /// Criterion 2/`daemon.md` §5.1: `egress_network` defaults to
    /// `forgectl-egress` even when `network_grants` is non-empty and the
    /// operator never wrote `egress_network:` at all — the default has to
    /// actually apply in the one case where it matters, not merely when
    /// nothing uses it.
    #[test]
    fn egress_network_defaults_to_forgectl_egress_when_network_grants_is_set_but_egress_network_is_not(
    ) {
        let config: FlowdConfig = serde_saphyr::from_str(
            "network_grants:\n  - step: \"\"\n    proxy: \"http://proxy:3128\"\n",
        )
        .unwrap();
        assert_eq!(config.egress_network, "forgectl-egress");
        assert_eq!(config.network_grants.len(), 1);
    }

    #[test]
    fn install_profile_is_configurable_and_defaults_to_unset() {
        let config: FlowdConfig = serde_saphyr::from_str("capability_grants: []\n").unwrap();
        assert_eq!(config.profile, None);
        let config: FlowdConfig =
            serde_saphyr::from_str("capability_grants: []\nprofile: protected\n").unwrap();
        assert_eq!(
            config.profile,
            Some(forge_flowd_protocol::InstallProfile::Protected)
        );
        assert!(serde_saphyr::from_str::<FlowdConfig>(
            "capability_grants: []\nprofile: isolated\n"
        )
        .is_err());
    }

    /// `control-plane-budgets`: an absent block is the spec's defaults; a
    /// partial block overrides only what it names.
    #[test]
    fn control_plane_block_defaults_and_overrides() {
        let config: FlowdConfig = serde_saphyr::from_str("capability_grants: []\n").unwrap();
        assert_eq!(
            config.control_plane,
            crate::control_plane::ControlPlaneBudgets::default()
        );
        let config: FlowdConfig = serde_saphyr::from_str(
            "control_plane:\n  max_watchers_per_session: 3\n  result_retention_secs: 86400\n",
        )
        .unwrap();
        assert_eq!(config.control_plane.max_watchers_per_session, 3);
        assert_eq!(config.control_plane.result_retention_secs, 86400);
        assert_eq!(config.control_plane.max_delegation_depth, 4);
    }

    /// A block that cannot be enforced as written is refused at load time
    /// by key, the same path an unparseable file takes.
    #[test]
    fn load_flowd_config_refuses_an_unenforceable_control_plane_block() {
        let dir = tempdir();
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "control_plane:\n  control_rpc_deadline_secs: 2\n  connect_timeout_secs: 3\n",
        )
        .unwrap();
        let err = load_flowd_config(&path).unwrap_err();
        assert!(err.contains("control_plane.connect_timeout_secs"), "{err}");
        std::fs::write(&path, "control_plane:\n  max_watcher: 3\n").unwrap();
        let err = load_flowd_config(&path).unwrap_err();
        assert!(err.contains("max_watcher"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn idle_timeout_secs_is_configurable() {
        let config: FlowdConfig =
            serde_saphyr::from_str("capability_grants: []\nidle_timeout_secs: 5\n").unwrap();
        assert_eq!(config.idle_timeout_secs, 5);
    }

    #[test]
    fn section_5_2_policy_example_parses() {
        let yaml = r#"
gate:
  - uid: 1000
    project: ctl
    commands: [merge-feature, set-ci]
    expires_at: 2026-09-05T18:00:00Z
    features: ["*"]
"#;
        let policy: PolicyConfig = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(policy.gate.len(), 1);
    }

    #[test]
    fn unparseable_config_is_a_named_error() {
        let dir = tempdir();
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "capability_grants: [this is not valid: yaml: at all\n",
        )
        .unwrap();
        let err = load_flowd_config(&path).unwrap_err();
        assert!(err.contains(&path.display().to_string()), "{}", err);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_config_file_is_a_named_error() {
        let path = Path::new("/nonexistent/definitely/not/here/config.yaml");
        let err = load_flowd_config(path).unwrap_err();
        assert!(err.contains(&path.display().to_string()), "{}", err);
    }

    fn trust_from(yaml: &str) -> TrustConfig {
        let c: FlowdConfig = serde_saphyr::from_str(yaml).unwrap();
        c.trust
    }

    #[test]
    fn trust_defaults_are_valid_and_accept_no_retired_key() {
        let t = trust_from("capability_grants: []\n");
        t.validate().unwrap();
        assert!(!t.retired_key_acceptable("rk-old", 0));
    }

    #[test]
    fn trust_rotation_window_is_bounded() {
        for bad in ["0", "604801"] {
            let t = trust_from(&format!("trust:\n  tls_rotation_window_secs: {bad}\n"));
            let e = t.validate().unwrap_err();
            assert!(e.contains("tls_rotation_window_secs"), "{e}");
        }
        trust_from("trust:\n  tls_rotation_window_secs: 604800\n")
            .validate()
            .unwrap();
    }

    #[test]
    fn retired_receipt_keys_need_explicit_historical_policy() {
        let t = trust_from(
            "trust:\n  retired_receipt_keys:\n    - {key_id: rk-old, retired_at: 100}\n",
        );
        let e = t.validate().unwrap_err();
        assert!(e.contains("historical_receipts"), "{e}");
        assert!(!t.retired_key_acceptable("rk-old", 50));
    }

    #[test]
    fn retired_key_accepted_only_under_policy_and_before_retirement() {
        let t = trust_from(
            "trust:\n  retired_receipt_keys:\n    - {key_id: rk-old, retired_at: 100}\n  historical_receipts: {reason: audit of 2026 receipts}\n",
        );
        t.validate().unwrap();
        assert!(t.retired_key_acceptable("rk-old", 100));
        assert!(
            !t.retired_key_acceptable("rk-old", 101),
            "issued after retirement"
        );
        assert!(!t.retired_key_acceptable("rk-other", 50));
    }

    #[test]
    fn load_flowd_config_refuses_bad_trust_block() {
        let dir = tempdir();
        let path = dir.join("config.yaml");
        std::fs::write(&path, "trust:\n  tls_rotation_window_secs: 0\n").unwrap();
        let err = load_flowd_config(&path).unwrap_err();
        assert!(err.contains("tls_rotation_window_secs"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn tempdir() -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_35534773();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `flowd-xdg-default-paths`: a config that names no path resolves every
    /// root to the same-user layout, never the system tree.
    #[test]
    fn an_empty_config_defaults_every_root_to_the_same_user_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "{}\n").unwrap();
        let config = load_flowd_config(&path).unwrap();
        let Some(user) = forge_core::config::FlowdLayout::user_from_process() else {
            panic!("the test environment has an absolute HOME");
        };
        assert_eq!(config.socket, user.socket);
        assert_eq!(config.cache_root, user.cache_root);
        assert_eq!(config.run_root, user.run_root);
        assert_eq!(config.log_root, user.log_root);
        assert_eq!(config.repos_root, user.repos_root);
        assert_eq!(config.context_root, user.context_root);
        assert_eq!(config.durable_root, None);
        let system = forge_core::config::FlowdLayout::system();
        assert_ne!(config.socket, system.socket);
        assert_ne!(config.run_root, system.run_root);
    }

    /// With no `HOME` or XDG directory, a config that leaves any root unset
    /// is refused by name — never quietly handed the system tree. A config
    /// that writes every root, or declares `profile: protected`, still loads.
    #[test]
    fn no_user_layout_refuses_an_unset_root_by_name() {
        let text = "socket: /srv/f.sock\n";
        let mut config: FlowdConfig = serde_saphyr::from_str(text).unwrap();
        let why = apply_unset_root_defaults(&mut config, text, false).unwrap_err();
        assert!(why.contains("no HOME or XDG directories"), "{why}");
        assert!(why.contains("--config"), "{why}");

        let full = "socket: /s/f.sock\ncache_root: /s/c\nrun_root: /s/r/runs\nlog_root: /s/l\n\
                    repos_root: /s/repos\ncontext_root: /s/ctx\ndurable_root: /s/d\n";
        let mut config: FlowdConfig = serde_saphyr::from_str(full).unwrap();
        assert_eq!(apply_unset_root_defaults(&mut config, full, false), Ok(()));

        let protected = "profile: protected\n";
        let mut config: FlowdConfig = serde_saphyr::from_str(protected).unwrap();
        assert_eq!(
            apply_unset_root_defaults(&mut config, protected, false),
            Ok(())
        );
        assert_eq!(
            config.socket,
            forge_core::config::FlowdLayout::system().socket
        );
    }

    /// The system tree is reached only by `profile: protected`, and only for
    /// roots the config left unset.
    #[test]
    fn a_protected_config_fills_its_unset_roots_from_the_system_tree() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "profile: protected\ncache_root: /srv/cache\n").unwrap();
        let config = load_flowd_config(&path).unwrap();
        let system = forge_core::config::FlowdLayout::system();
        assert_eq!(config.socket, system.socket);
        assert_eq!(config.run_root, system.run_root);
        assert_eq!(config.log_root, system.log_root);
        assert_eq!(config.repos_root, system.repos_root);
        assert_eq!(config.context_root, system.context_root);
        assert_eq!(config.durable_root, Some(system.durable_root));
        assert_eq!(config.cache_root, PathBuf::from("/srv/cache"));
    }

    #[test]
    fn the_context_keys_live_in_the_control_plane_block_and_the_root_has_a_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "{}\n").unwrap();
        let config = load_flowd_config(&path).unwrap();
        assert_eq!(config.context_root, default_layout().unwrap().context_root);
        assert_eq!(config.control_plane.context_max_namespaces, 16);
        std::fs::write(
            &path,
            "context_root: /srv/ctx\ncontrol_plane:\n  context_max_namespaces: 3\n  context_capture_concurrency: 2\n",
        )
        .unwrap();
        let config = load_flowd_config(&path).unwrap();
        assert_eq!(config.context_root, PathBuf::from("/srv/ctx"));
        assert_eq!(config.control_plane.context_max_namespaces, 3);
        assert_eq!(config.control_plane.context_capture_concurrency, 2);
        // A limit that cannot be enforced as written is refused by key.
        std::fs::write(&path, "control_plane:\n  context_read_concurrency: 0\n").unwrap();
        let err = load_flowd_config(&path).unwrap_err();
        assert!(
            err.contains("control_plane.context_read_concurrency"),
            "{err}"
        );
        // A typo does not silently leave a limit at its default.
        std::fs::write(&path, "control_plane:\n  context_max_namespace: 3\n").unwrap();
        assert!(load_flowd_config(&path).is_err());
    }
}
