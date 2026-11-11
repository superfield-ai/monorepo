//! Blueprint audits: an audit request runs the deterministic checks of one pinned, content-addressed Blueprint
//! release on the request's retained source snapshot (`platform/docs/architecture.md`, "Blueprint audits").
//!
//! **Rules this module keeps.**
//! - A release is a directory that `superfield-platform blueprint-release` cuts from one Blueprint commit: the
//!   evaluator bundled into one file by `bun build`, and the terms file. Its identity is the SHA-256 of its
//!   manifest, and the operator pins that digest. A directory whose manifest, file
//!   digests, or file set differ from the pin is refused at startup and again before every evaluation.
//! - Admission pins the release as the request's `tool_version` and the profile version as its `policy_version`.
//!   The executor runs only the release the request pinned. It never runs a newer one.
//! - The evaluator reads the retained snapshot, never a branch. The snapshot's manifest digest and every file's
//!   digest are checked first, and a file the manifest does not name is refused.
//! - The evaluator's output is checked before it is believed. A rule is `evaluated` by a check or listed as
//!   `not evaluated`. Any other status, such as `passed`, any extra key, and any finding not marked deterministic
//!   fails the audit and publishes nothing.
//! - Model judgments are unsupported. A `blueprint-*` profile this source does not know is refused at admission.
//! - The report holds no time, so the same pinned inputs give the same evaluation digest.
//! - The executor keeps each operation's report on disk under its operation ID. A lookup after a crash finds it,
//!   so an evaluation that finished is never repeated under another identity.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use melt_pg::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dave::{self, Answer};
use crate::executor::{Artifact, Configured, Executor, Lookup, Operation, Report, Submit};
use crate::registry::uuid_shape;
use crate::requests::{Kind, SnapshotFile, SnapshotManifest};

/// The release manifest's file name and format.
pub const MANIFEST: &str = "blueprint-release.json";
/// Format 2: the evaluator is Blueprint's bun evaluator, bundled (`blueprint-tooling-to-bun-typescript`). Format 1
/// carried the retired Python evaluator, which this source cannot run, so a format 1 release is refused.
pub const FORMAT: &str = "blueprint-release/2";
/// The Blueprint files a release carries. `evaluate_rules.js` is `blueprint/evaluate_rules.ts` and everything it
/// imports, the `yaml` package included, bundled by `bun build --target=bun`, so it imports nothing at run time.
pub const RELEASE_FILES: [&str; 2] = ["evaluate_rules.js", "retired_terms.yaml"];
const EVALUATOR: &str = "evaluate_rules.js";
const TERMS: &str = "retired_terms.yaml";
/// The bundle's entry point in `blueprint/` at the release's commit.
const EVALUATOR_SOURCE: &str = "evaluate_rules.ts";
/// A request's `tool_version` for a Blueprint audit: this prefix and the release digest.
pub const TOOL_PREFIX: &str = "blueprint-release/sha256:";
/// Every Blueprint profile name starts with this. One this source does not know is refused, never guessed.
pub const PROFILE_PREFIX: &str = "blueprint-";
/// The audit report artifact.
pub const REPORT_NAME: &str = "blueprint-audit.json";
pub const REPORT_VERSION: &str = "blueprint-audit-report/1";
/// The largest evaluator output read.
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;
/// The evaluator's address-space limit.
const MAX_MEMORY: u64 = 2 * 1024 * 1024 * 1024;
/// The longest evidence excerpt kept in a finding.
const MAX_LINE: usize = 512;

const CONFIDENCE: &str = "deterministic";
const CONFIDENCE_BASIS: &str =
    "an exact match of a machine-checkable predicate; not a calibrated probability";
const MODEL_JUDGMENTS_REASON: &str =
    "no Blueprint model track has passed its baseline and promotion gates (blueprint/docs/research-program.md)";

/// An audit profile: which release checks run, and the severity each check's findings carry. A change is a new
/// version.
pub struct Profile {
    pub id: &'static str,
    pub version: &'static str,
    /// Check ID and severity. A check the release runs that is not listed here fails the audit.
    pub severity: &'static [(&'static str, &'static str)],
}

/// The profiles this source knows. Only deterministic checks run. There is no model profile.
pub const PROFILES: &[Profile] = &[Profile {
    id: "blueprint-deterministic",
    version: "blueprint-deterministic/1",
    severity: &[("retired-terms", "low")],
}];

fn profile(id: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.id == id)
}

fn profile_by_version(version: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.version == version)
}

/// Whether a stored policy version is a Blueprint profile's.
pub fn is_blueprint_policy(policy_version: &str) -> bool {
    profile_by_version(policy_version).is_some()
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// ---- The release ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFile {
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// What a release names. The field order is fixed, so the bytes, and the digest, depend only on the values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub format: String,
    /// The revision the operator named, such as a tag. Informational: the digest is the identity.
    pub name: String,
    pub source_commit: String,
    /// The tree of `blueprint/` at that commit.
    pub source_tree: String,
    /// The last version in `rules/changelog.yaml` at that commit: the rule catalog's version.
    pub catalog_version: u64,
    pub evaluator: String,
    pub terms: String,
    /// What built the bundle. The same commit built by the same bun with the same `yaml` gives the same bytes.
    pub build: Build,
    pub files: Vec<ReleaseFile>,
}

/// The bun that bundled the evaluator and the `yaml` version bundled into it, the one `blueprint/bun.lock` pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub bun: String,
    pub yaml: String,
}

/// The runtime the evaluator runs on, as the bundle reports it (`evaluate_rules.js --runtime`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub bun: String,
    pub yaml: String,
}

/// A loaded, verified release.
pub struct Release {
    dir: PathBuf,
    pub manifest: ReleaseManifest,
    pub digest: String,
    bun: PathBuf,
    pub runtime: Runtime,
    pub timeout: Duration,
}

impl Release {
    /// The release from `PLATFORM_BLUEPRINT_RELEASE_DIR` and its pin `PLATFORM_BLUEPRINT_RELEASE_DIGEST`, or `None`
    /// when no release is configured. `PLATFORM_BLUEPRINT_BUN` (default `bun`) runs the evaluator and
    /// `PLATFORM_BLUEPRINT_TIMEOUT_SECS` (default 30) bounds it. A bad setting is an error, so the worker refuses
    /// to start.
    pub fn from_env() -> Result<Option<Arc<Release>>, String> {
        let dir = std::env::var("PLATFORM_BLUEPRINT_RELEASE_DIR").ok();
        let pin = std::env::var("PLATFORM_BLUEPRINT_RELEASE_DIGEST").ok();
        let (dir, pin) = match (dir, pin) {
            (None, None) => return Ok(None),
            (Some(d), Some(p)) => (d, p),
            _ => {
                return Err("PLATFORM_BLUEPRINT_RELEASE_DIR and PLATFORM_BLUEPRINT_RELEASE_DIGEST are set together".into())
            }
        };
        let bun = std::env::var("PLATFORM_BLUEPRINT_BUN").unwrap_or_else(|_| "bun".into());
        let timeout = match std::env::var("PLATFORM_BLUEPRINT_TIMEOUT_SECS") {
            Err(_) => 30,
            Ok(v) => match v.parse::<u64>() {
                Ok(n) if (1..=600).contains(&n) => n,
                _ => {
                    return Err(
                        "PLATFORM_BLUEPRINT_TIMEOUT_SECS must be a whole number from 1 to 600"
                            .into(),
                    )
                }
            },
        };
        let dir = melt_core::mount::host_path_env(Path::new(&dir));
        Release::load(
            &dir,
            pin.trim(),
            PathBuf::from(bun),
            Duration::from_secs(timeout),
        )
        .map(|r| Some(Arc::new(r)))
    }

    /// Load the release in `dir`, refuse it unless its manifest digest is `pin`, check every file, and ask the
    /// bundle what it runs on.
    pub fn load(dir: &Path, pin: &str, bun: PathBuf, timeout: Duration) -> Result<Release, String> {
        if !is_lower_hex(pin, 64) {
            return Err("PLATFORM_BLUEPRINT_RELEASE_DIGEST must be 64 lowercase hex digits".into());
        }
        let bytes = fs::read(dir.join(MANIFEST))
            .map_err(|e| format!("blueprint release: cannot read {MANIFEST}: {e}"))?;
        let digest = sha256_hex(&bytes);
        if digest != pin {
            return Err(format!(
                "blueprint release: manifest digest {digest} is not the pinned digest {pin}"
            ));
        }
        let manifest: ReleaseManifest = serde_json::from_slice(&bytes)
            .map_err(|e| format!("blueprint release: {MANIFEST} is malformed: {e}"))?;
        check_manifest(&manifest)?;
        let release = Release {
            dir: dir.to_path_buf(),
            manifest,
            digest,
            runtime: Runtime {
                bun: String::new(),
                yaml: String::new(),
            },
            bun,
            timeout,
        };
        release.verify()?;
        let runtime = release.probe()?;
        Ok(Release { runtime, ..release })
    }

    /// The `tool_version` a request pins for this release.
    pub fn tool_version(&self) -> String {
        format!("{TOOL_PREFIX}{}", self.digest)
    }

    /// Check the directory against the pin: the manifest bytes, exactly the named files and nothing else, each a
    /// regular file with its digest. Runs before every evaluation, so a directory changed after startup is refused.
    pub fn verify(&self) -> Result<(), String> {
        let bytes =
            fs::read(self.dir.join(MANIFEST)).map_err(|e| format!("manifest unreadable: {e}"))?;
        if sha256_hex(&bytes) != self.digest {
            return Err("manifest changed since it was pinned".into());
        }
        let mut found = BTreeSet::new();
        for entry in fs::read_dir(&self.dir).map_err(|e| format!("release unreadable: {e}"))? {
            let entry = entry.map_err(|e| format!("release unreadable: {e}"))?;
            found.insert(entry.file_name().to_string_lossy().to_string());
        }
        let mut expected: BTreeSet<String> =
            self.manifest.files.iter().map(|f| f.path.clone()).collect();
        expected.insert(MANIFEST.to_string());
        if found != expected {
            let extra: Vec<_> = found.difference(&expected).cloned().collect();
            let missing: Vec<_> = expected.difference(&found).cloned().collect();
            return Err(format!(
                "release files differ from the manifest (extra {extra:?}, missing {missing:?})"
            ));
        }
        for f in &self.manifest.files {
            let path = self.dir.join(&f.path);
            let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", f.path))?;
            if !meta.file_type().is_file() {
                return Err(format!("{} is not a regular file", f.path));
            }
            let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", f.path))?;
            if sha256_hex(&bytes) != f.sha256 || bytes.len() as u64 != f.size_bytes {
                return Err(format!("{} does not match its digest", f.path));
            }
        }
        Ok(())
    }

    fn file_digest(&self, name: &str) -> String {
        self.manifest
            .files
            .iter()
            .find(|f| f.path == name)
            .map(|f| f.sha256.clone())
            .unwrap_or_default()
    }

    /// A command for bun: no package install, no transpiler cache, a clean environment, the release as its
    /// directory, and limits on memory, file writes, and core dumps.
    fn bun(&self) -> Command {
        let mut cmd = Command::new(&self.bun);
        cmd.arg("--no-install")
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
            )
            .env("LC_ALL", "C.UTF-8")
            // The transpiler cache is a file write, which the limit below forbids. The bundle needs no transpiling.
            .env("BUN_RUNTIME_TRANSPILER_CACHE_PATH", "0")
            .current_dir(&self.dir)
            .stdin(Stdio::null());
        // SAFETY: setrlimit is async-signal-safe and touches only the child between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let limit = |resource, value: u64| {
                    let lim = libc::rlimit {
                        rlim_cur: value as libc::rlim_t,
                        rlim_max: value as libc::rlim_t,
                    };
                    if libc::setrlimit(resource, &lim) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                };
                limit(libc::RLIMIT_AS, MAX_MEMORY)?;
                limit(libc::RLIMIT_FSIZE, 0)?;
                limit(libc::RLIMIT_CORE, 0)?;
                Ok(())
            });
        }
        cmd
    }

    /// Ask the release's own bundle what it runs on. The `yaml` it reports must be the one the manifest says was
    /// bundled.
    fn probe(&self) -> Result<Runtime, String> {
        let out = self
            .bun()
            .arg(self.dir.join(EVALUATOR))
            .arg("--runtime")
            .output()
            .map_err(|e| format!("blueprint release: cannot run {}: {e}", self.bun.display()))?;
        let runtime = match serde_json::from_slice::<Runtime>(&out.stdout) {
            Ok(r) if out.status.success() && !r.bun.is_empty() && !r.yaml.is_empty() => r,
            _ => {
                return Err(format!(
                    "blueprint release: {} cannot run {EVALUATOR}: {}",
                    self.bun.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        };
        if runtime.yaml != self.manifest.build.yaml {
            return Err(format!(
                "blueprint release: {EVALUATOR} reports yaml {}, but the manifest bundled {}",
                runtime.yaml, self.manifest.build.yaml
            ));
        }
        Ok(runtime)
    }
}

fn check_manifest(m: &ReleaseManifest) -> Result<(), String> {
    if m.format != FORMAT {
        return Err(format!(
            "blueprint release: format {} is not {FORMAT}",
            m.format
        ));
    }
    if m.evaluator != EVALUATOR || m.terms != TERMS {
        return Err("blueprint release: unexpected evaluator or terms file".into());
    }
    if !is_lower_hex(&m.source_commit, 40) || !is_lower_hex(&m.source_tree, 40) {
        return Err("blueprint release: source commit and tree must be full SHAs".into());
    }
    let names: BTreeSet<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
    if names != RELEASE_FILES.iter().copied().collect::<BTreeSet<_>>()
        || names.len() != m.files.len()
    {
        return Err(format!(
            "blueprint release: files must be exactly {RELEASE_FILES:?}"
        ));
    }
    if m.files.iter().any(|f| !is_lower_hex(&f.sha256, 64)) {
        return Err("blueprint release: a file digest is malformed".into());
    }
    Ok(())
}

// ---- Admission ----

/// The `tool_version` and `policy_version` an audit request pins when its profile is a Blueprint profile, or `None`
/// for any other request. Refuses an unknown `blueprint-*` profile, and a Blueprint profile when no release is
/// configured, before admission does any expensive work.
pub fn pins(
    kind: Kind,
    param: &str,
    release: Option<&Release>,
) -> Result<Option<(String, String)>, Answer> {
    if kind != Kind::Audit || !param.starts_with(PROFILE_PREFIX) {
        return Ok(None);
    }
    let Some(p) = profile(param) else {
        return Err((
            400,
            json!({
                "error": "unsupported_audit_profile",
                "profile": param,
                "supported": PROFILES.iter().map(|p| p.id).collect::<Vec<_>>(),
                "model_judgments": "unsupported",
            }),
        ));
    };
    let Some(r) = release else {
        return Err((503, json!({ "error": "blueprint_release_unavailable" })));
    };
    Ok(Some((r.tool_version(), p.version.to_string())))
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: only the deleted caller publish/upload ops call this; delete it with them.
/// Refuse a caller's own result or artifact for a Blueprint audit. Its result comes only from the pinned release,
/// through the dispatcher. Other requests are untouched.
pub fn refuse_caller_result(c: &mut Connection, request_id: &str) -> Result<(), Answer> {
    let r = c
        .query(
            "select policy_version from service_requests where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let policy = r
        .rows
        .first()
        .and_then(|row| row[0].clone())
        .unwrap_or_default();
    if is_blueprint_policy(&policy) {
        return Err((403, json!({ "error": "result_owned_by_executor" })));
    }
    Ok(())
}

// ---- The executor ----

/// Runs Blueprint audit operations in the worker, on the retained snapshot, from the pinned release. Reports are
/// kept under `$PLATFORM_DATA_DIR/blueprint-audit/<operation_id>.json`.
pub struct BlueprintExecutor {
    root: PathBuf,
    release: Arc<Release>,
}

impl BlueprintExecutor {
    pub fn new(root: PathBuf, release: Arc<Release>) -> Self {
        Self { root, release }
    }

    fn report_path(&self, operation_id: &str) -> Result<PathBuf, String> {
        if operation_id.is_empty()
            || operation_id.len() > 64
            || !operation_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid_operation_id".into());
        }
        Ok(self
            .root
            .join("blueprint-audit")
            .join(format!("{operation_id}.json")))
    }

    fn read(&self, operation_id: &str) -> Result<Option<Report>, String> {
        let path = self.report_path(operation_id)?;
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("blueprint_report_unreadable: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("blueprint_report_unreadable: {e}")),
        }
    }

    /// Write the report whole, or not at all: a temporary file, synced, then renamed.
    fn write(&self, report: &Report) -> Result<(), String> {
        let path = self.report_path(&report.operation_id)?;
        let dir = path.parent().ok_or("no store")?;
        fs::create_dir_all(dir).map_err(|e| format!("blueprint_store: {e}"))?;
        let tmp = dir.join(format!(
            ".tmp-{}-{}",
            report.operation_id,
            uuid::Uuid::new_v4()
        ));
        let bytes = serde_json::to_vec(report).map_err(|e| format!("blueprint_store: {e}"))?;
        let mut f = fs::File::create(&tmp).map_err(|e| format!("blueprint_store: {e}"))?;
        let written = f.write_all(&bytes).and_then(|_| f.sync_all());
        if let Err(e) = written.and_then(|_| fs::rename(&tmp, &path)) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("blueprint_store: {e}"));
        }
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }

    fn report(&self, op: &Operation, profile: &Profile) -> Result<Report, Submit> {
        let mut report = Report {
            operation_id: op.operation_id.clone(),
            tool_version: Some(op.tool_version.clone()),
            policy_version: Some(op.policy_version.clone()),
            commit_sha: Some(op.commit_sha.clone()),
            manifest_digest: Some(op.manifest_digest.clone()),
            ..Report::default()
        };
        match evaluate(&self.root, &self.release, profile, op) {
            Ok(done) => {
                let bytes = done.bytes;
                report.status = "succeeded".into();
                report.summary = Some(done.summary);
                report.logs = done.logs.join("\n");
                report.artifacts = vec![Artifact {
                    name: REPORT_NAME.into(),
                    sha256: sha256_hex(&bytes),
                    content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    mime_type: Some("application/json".into()),
                }];
            }
            Err(Failure::Definite { code, detail, logs }) => {
                report.status = "failed".into();
                report.error = Some(if detail.is_empty() {
                    code
                } else {
                    format!("{code}: {detail}")
                });
                report.logs = logs.join("\n");
            }
            Err(Failure::Unavailable(detail)) => {
                return Err(Submit::Refused {
                    status: 503,
                    detail: format!("evaluator_unavailable: {detail}"),
                })
            }
        }
        Ok(report)
    }
}

impl Executor for BlueprintExecutor {
    fn name(&self) -> &'static str {
        "blueprint"
    }

    fn submit(&self, op: &Operation) -> Submit {
        match self.read(&op.operation_id) {
            Ok(Some(_)) => return Submit::Accepted,
            Ok(None) => {}
            Err(detail) => return Submit::Unknown { detail },
        }
        if op.kind != "audit" {
            return Submit::Refused {
                status: 422,
                detail: "blueprint_audit_only".into(),
            };
        }
        if op.tool_version != self.release.tool_version() {
            return Submit::Refused {
                status: 409,
                detail: "blueprint_release_mismatch".into(),
            };
        }
        let profile = match profile_by_version(&op.policy_version) {
            Some(p) if op.params["profile"].as_str() == Some(p.id) => p,
            _ => {
                return Submit::Refused {
                    status: 422,
                    detail: "blueprint_profile_mismatch".into(),
                }
            }
        };
        let report = match self.report(op, profile) {
            Ok(r) => r,
            Err(refused) => return refused,
        };
        match self.write(&report) {
            Ok(()) => Submit::Accepted,
            Err(detail) => Submit::Unknown { detail },
        }
    }

    fn query(&self, operation_id: &str) -> Result<Lookup, String> {
        Ok(match self.read(operation_id)? {
            // The evaluation ended inside its submission: no child outlives it, and it holds no credential grant.
            Some(r) => Lookup::Found(Box::new(Report {
                inventory: Some(crate::executor::Inventory::empty()),
                ..r
            })),
            None => Lookup::Absent,
        })
    }

    fn cancel(&self, _operation_id: &str) -> Result<(), String> {
        // An evaluation ends inside its submission. There is nothing running to stop.
        Ok(())
    }
}

/// The worker's executor: Blueprint audits run in the Blueprint executor, every other operation goes to the HTTP
/// executor. An operation no configured executor serves is refused, so its request fails with a named reason.
pub struct Routed {
    blueprint: Option<BlueprintExecutor>,
    http: Option<Arc<dyn Executor>>,
}

impl Executor for Routed {
    fn name(&self) -> &'static str {
        match (&self.blueprint, &self.http) {
            (Some(_), Some(_)) => "blueprint+http",
            (Some(_), None) => "blueprint",
            _ => "http",
        }
    }

    fn submit(&self, op: &Operation) -> Submit {
        if op.tool_version.starts_with(TOOL_PREFIX) {
            return match &self.blueprint {
                Some(b) => b.submit(op),
                None => Submit::Refused {
                    status: 503,
                    detail: "blueprint_release_unavailable".into(),
                },
            };
        }
        match &self.http {
            Some(h) => h.submit(op),
            None => Submit::Refused {
                status: 503,
                detail: "executor_unavailable".into(),
            },
        }
    }

    fn query(&self, operation_id: &str) -> Result<Lookup, String> {
        if let Some(b) = &self.blueprint {
            if let Lookup::Found(r) = b.query(operation_id)? {
                return Ok(Lookup::Found(r));
            }
        }
        match &self.http {
            Some(h) => h.query(operation_id),
            None => Ok(Lookup::Absent),
        }
    }

    fn cancel(&self, operation_id: &str) -> Result<(), String> {
        match &self.http {
            Some(h) => h.cancel(operation_id),
            None => Ok(()),
        }
    }
}

/// The executor the dispatcher uses: the HTTP executor alone when no release is configured, or the Blueprint
/// executor beside it when one is. The timeout the dispatcher checks its lease against is the longer of the two.
pub fn executor(
    root: PathBuf,
    release: Option<Arc<Release>>,
    http: Option<Configured>,
) -> Option<Configured> {
    let Some(release) = release else {
        return http;
    };
    let timeout = http
        .as_ref()
        .map(|(_, t)| *t)
        .unwrap_or_default()
        .max(release.timeout);
    let routed = Routed {
        blueprint: Some(BlueprintExecutor::new(root, release)),
        http: http.map(|(e, _)| e),
    };
    Some((Arc::new(routed), timeout))
}

// ---- Evaluation ----

enum Failure {
    /// The audit fails for good: a tampered release or snapshot, or evaluator output that cannot be believed.
    Definite {
        code: String,
        detail: String,
        logs: Vec<String>,
    },
    /// The evaluator cannot run at all.
    Unavailable(String),
}

fn definite(code: &str, detail: impl Into<String>, logs: &[String]) -> Failure {
    Failure::Definite {
        code: code.into(),
        detail: detail.into(),
        logs: logs.to_vec(),
    }
}

struct Evaluated {
    bytes: Vec<u8>,
    summary: String,
    logs: Vec<String>,
}

fn evaluate(
    root: &Path,
    release: &Release,
    profile: &Profile,
    op: &Operation,
) -> Result<Evaluated, Failure> {
    let mut logs = Vec::new();
    release
        .verify()
        .map_err(|e| definite("blueprint_release_tampered", e, &logs))?;
    logs.push(format!(
        "blueprint release sha256:{} verified: {} files, catalog version {}",
        release.digest,
        release.manifest.files.len(),
        release.manifest.catalog_version
    ));
    let (snap, files_dir) =
        verify_snapshot(root, op).map_err(|e| definite("retained_source_mismatch", e, &logs))?;
    logs.push(format!(
        "snapshot {} verified: commit {}, manifest {}, {} files",
        snap.snapshot_id,
        snap.commit_sha,
        snap.manifest_digest,
        snap.files.len()
    ));
    let raw = run_evaluator(release, &files_dir, &mut logs)?;
    let doc = build_report(release, profile, op, &snap, &files_dir, &raw)
        .map_err(|(code, detail)| definite(&code, detail, &logs))?;
    let summary = format!(
        "blueprint audit: {} findings from {} deterministic checks; {} rules not evaluated; model judgments unsupported",
        doc["findings"].as_array().map_or(0, Vec::len),
        doc["rules"]["evaluated"].as_array().map_or(0, Vec::len),
        doc["rules"]["not_evaluated"].as_array().map_or(0, Vec::len),
    );
    logs.push(format!(
        "evaluation sha256:{}",
        doc["evaluation_digest"].as_str().unwrap_or_default()
    ));
    let mut bytes = canonical(&doc).into_bytes();
    bytes.push(b'\n');
    Ok(Evaluated {
        bytes,
        summary,
        logs,
    })
}

/// The retained snapshot the operation pinned, checked whole: its manifest names this operation's tenant,
/// repository, commit, and digest; the digest recomputes; and the files on disk are exactly the manifest's.
pub(crate) fn verify_snapshot(
    root: &Path,
    op: &Operation,
) -> Result<(SnapshotManifest, PathBuf), String> {
    if uuid_shape(&op.tenant_id).is_none() || uuid_shape(&op.snapshot_id).is_none() {
        return Err("operation names no valid snapshot".into());
    }
    let dir = root
        .join("snapshots")
        .join(&op.tenant_id)
        .join(&op.snapshot_id);
    let bytes =
        fs::read(dir.join("manifest.json")).map_err(|_| "snapshot manifest missing".to_string())?;
    let m: SnapshotManifest =
        serde_json::from_slice(&bytes).map_err(|_| "snapshot manifest malformed".to_string())?;
    if m.snapshot_id != op.snapshot_id
        || m.tenant_id != op.tenant_id
        || m.repository != op.repository
        || m.commit_sha != op.commit_sha
        || m.manifest_digest != op.manifest_digest
    {
        return Err("snapshot manifest does not name the pinned source".into());
    }
    let mut files = m.files.clone();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut hasher = Sha256::new();
    hasher.update(format!("tree:{}\n", m.tree_sha));
    for f in &files {
        hasher.update(f.digest_line());
    }
    if hex::encode(hasher.finalize()) != op.manifest_digest {
        return Err("snapshot manifest digest does not recompute".into());
    }
    let files_dir = dir.join("files");
    let mut on_disk = BTreeSet::new();
    walk(&files_dir, &files_dir, &mut on_disk)?;
    let named: BTreeSet<String> = files.iter().map(|f| f.path.clone()).collect();
    if on_disk != named {
        return Err("snapshot files differ from the manifest".into());
    }
    for f in &files {
        let bytes =
            fs::read(files_dir.join(&f.path)).map_err(|_| format!("{} unreadable", f.path))?;
        if sha256_hex(&bytes) != f.sha256 {
            return Err(format!("{} does not match its digest", f.path));
        }
    }
    Ok((m, files_dir))
}

fn walk(base: &Path, dir: &Path, out: &mut BTreeSet<String>) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir == base => return Ok(()),
        Err(_) => return Err("snapshot files unreadable".into()),
    };
    for entry in entries {
        let entry = entry.map_err(|_| "snapshot files unreadable".to_string())?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|_| "snapshot files unreadable".to_string())?;
        if kind.is_dir() {
            walk(base, &path, out)?;
        } else if kind.is_file() {
            let rel = path
                .strip_prefix(base)
                .map_err(|_| "snapshot path escapes".to_string())?;
            out.insert(rel.to_string_lossy().to_string());
        } else {
            return Err("snapshot holds a link or special file".into());
        }
    }
    Ok(())
}

/// Run the release's evaluator on the snapshot files, bounded by the release timeout. Answers its JSON output.
fn run_evaluator(
    release: &Release,
    files_dir: &Path,
    logs: &mut Vec<String>,
) -> Result<Vec<u8>, Failure> {
    let mut child = release
        .bun()
        .arg(release.dir.join(EVALUATOR))
        .arg(files_dir)
        .arg("--json")
        .arg("--terms")
        .arg(release.dir.join(TERMS))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Failure::Unavailable(e.to_string()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Failure::Unavailable("no stdout".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| Failure::Unavailable("no stderr".into()))?;
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stdout).take(MAX_OUTPUT).read_to_end(&mut buf);
        buf
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + release.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let tail: String = String::from_utf8_lossy(&stderr)
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let Some(status) = status else {
        return Err(definite(
            "evaluator_timeout",
            format!("{}s", release.timeout.as_secs()),
            logs,
        ));
    };
    logs.push(format!(
        "evaluator exit {}",
        status.code().map_or("signal".into(), |c| c.to_string())
    ));
    // 0: no findings. 1: findings. Anything else, a crash or a refused snapshot, is not an evaluation.
    if !matches!(status.code(), Some(0 | 1)) {
        return Err(definite("evaluator_failed", tail.trim().to_string(), logs));
    }
    Ok(stdout)
}

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {key}"))
}

/// Check the evaluator's output and turn it into the report. Any status other than `evaluated` for a check or
/// `not evaluated` for a rule, any extra key, and any finding that is not deterministic or points outside the
/// snapshot is refused: an audit never reports a rule it did not check as passed.
fn build_report(
    release: &Release,
    profile: &Profile,
    op: &Operation,
    snap: &SnapshotManifest,
    files_dir: &Path,
    raw: &[u8],
) -> Result<Value, (String, String)> {
    let untrusted = |detail: String| ("evaluator_output_untrusted".to_string(), detail);
    let out: Value =
        serde_json::from_slice(raw).map_err(|_| untrusted("output is not JSON".into()))?;
    let obj = out
        .as_object()
        .ok_or_else(|| untrusted("output is not an object".into()))?;
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    let want: BTreeSet<&str> = ["checks", "findings", "not_evaluated"]
        .into_iter()
        .collect();
    if keys != want {
        return Err(untrusted(format!("output keys {keys:?} are not {want:?}")));
    }
    let severity: BTreeMap<&str, &str> = profile.severity.iter().copied().collect();
    let by_path: BTreeMap<&str, &SnapshotFile> =
        snap.files.iter().map(|f| (f.path.as_str(), f)).collect();

    // Checks: each one evaluated.
    let mut evaluated = Vec::new();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for c in obj["checks"]
        .as_array()
        .ok_or_else(|| untrusted("checks is not a list".into()))?
    {
        let id = text(c, "id").map_err(untrusted)?;
        let status = text(c, "status").map_err(untrusted)?;
        if status != "evaluated" {
            return Err(untrusted(format!("check {id} reported as {status}")));
        }
        let Some(sev) = severity.get(id) else {
            return Err(("profile_has_no_severity".into(), format!("check {id}")));
        };
        let n = c
            .get("findings")
            .and_then(Value::as_u64)
            .ok_or_else(|| untrusted(format!("check {id} has no count")))?;
        if counts.insert(id.to_string(), n).is_some() {
            return Err(untrusted(format!("check {id} listed twice")));
        }
        evaluated
            .push(json!({ "check": id, "status": "evaluated", "severity": sev, "findings": n }));
    }

    // Rules no check decides: listed as not evaluated, never as anything else.
    let mut not_evaluated = Vec::new();
    for r in obj["not_evaluated"]
        .as_array()
        .ok_or_else(|| untrusted("not_evaluated is not a list".into()))?
    {
        let rule = text(r, "rule").map_err(untrusted)?;
        let status = text(r, "status").map_err(untrusted)?;
        if status != "not evaluated" {
            return Err(untrusted(format!("rule {rule} reported as {status}")));
        }
        not_evaluated.push(json!({
            "rule": rule,
            "file": text(r, "file").map_err(untrusted)?,
            "status": "not evaluated",
            "reason": text(r, "reason").map_err(untrusted)?,
        }));
    }

    // Findings: deterministic, from a check that ran, at a line of a snapshot file.
    let mut findings = Vec::new();
    let mut seen: BTreeMap<String, u64> = BTreeMap::new();
    let mut inspected: BTreeSet<String> = not_evaluated
        .iter()
        .filter_map(|r| r["file"].as_str().map(str::to_string))
        .collect();
    for f in obj["findings"]
        .as_array()
        .ok_or_else(|| untrusted("findings is not a list".into()))?
    {
        if f.get("deterministic") != Some(&Value::Bool(true))
            || f.get("source").and_then(Value::as_str) != Some("deterministic")
        {
            return Err(untrusted("a finding is not marked deterministic".into()));
        }
        let rule_id = text(f, "rule_id").map_err(untrusted)?;
        let Some(sev) = severity
            .get(rule_id)
            .filter(|_| counts.contains_key(rule_id))
        else {
            return Err(untrusted(format!(
                "finding from check {rule_id}, which did not run"
            )));
        };
        *seen.entry(rule_id.to_string()).or_default() += 1;
        let file = text(f, "file").map_err(untrusted)?;
        let Some(entry) = by_path.get(file) else {
            return Err(untrusted(format!(
                "finding in {file}, which the snapshot does not hold"
            )));
        };
        let line = f
            .get("line")
            .and_then(Value::as_u64)
            .filter(|n| *n >= 1)
            .ok_or_else(|| untrusted("finding has no line".into()))?;
        let content =
            fs::read(files_dir.join(file)).map_err(|_| untrusted(format!("{file} unreadable")))?;
        let content = String::from_utf8_lossy(&content);
        let evidence = text(f, "evidence").map_err(untrusted)?;
        let (excerpt, last) = excerpt(&content, line as usize, evidence)
            .ok_or_else(|| untrusted(format!("{file} has no line {line}")))?;
        inspected.insert(file.to_string());
        findings.push(json!({
            "rule_id": rule_id,
            "rule_ref": text(f, "rule_ref").map_err(untrusted)?,
            "subject": text(f, "subject").map_err(untrusted)?,
            "location": { "file": file, "line": line },
            "severity": sev,
            "confidence": CONFIDENCE,
            "deterministic": true,
            "source": "deterministic",
            "evidence": {
                "match": evidence,
                "excerpt": excerpt,
                "excerpt_lines": [line, last],
                "file_sha256": entry.sha256,
            },
        }));
    }
    for (id, n) in &counts {
        if seen.get(id).copied().unwrap_or(0) != *n {
            return Err(untrusted(format!(
                "check {id} counted {n} findings but listed {}",
                seen.get(id).copied().unwrap_or(0)
            )));
        }
    }

    let model_judgments =
        json!({ "status": "unsupported", "findings": [], "reason": MODEL_JUDGMENTS_REASON });
    let rules = json!({
        "evaluated": evaluated,
        "not_evaluated": not_evaluated,
        "counts": {
            "checks_evaluated": counts.len(),
            "rules_not_evaluated": not_evaluated.len(),
            "findings": findings.len(),
        },
    });
    // The evaluation's identity: the pinned inputs and what they produced, without a request, an operation, or a
    // time. The same release, profile, and snapshot content give the same digest.
    let evaluation = json!({
        "release_digest": release.digest,
        "profile_version": profile.version,
        "manifest_digest": snap.manifest_digest,
        "runtime": release.runtime,
        "findings": findings,
        "rules": rules,
        "model_judgments": model_judgments,
    });
    let evaluation_digest = sha256_hex(canonical(&evaluation).as_bytes());
    let inspected_files: Vec<Value> = inspected
        .iter()
        .filter_map(|p| by_path.get(p.as_str()))
        .map(|f| json!({ "path": f.path, "sha256": f.sha256, "size_bytes": f.size_bytes }))
        .collect();
    Ok(json!({
        "report_version": REPORT_VERSION,
        "request_id": op.request_id,
        "operation_id": op.operation_id,
        "tenant_id": op.tenant_id,
        "source": {
            "remote": crate::requests::SOURCE_REMOTE,
            "repository": snap.repository,
            "commit_sha": snap.commit_sha,
            "tree_sha": snap.tree_sha,
            "snapshot_id": snap.snapshot_id,
            "manifest_digest": snap.manifest_digest,
            "inspected_files": inspected_files,
        },
        "blueprint": {
            "release": release.manifest.name,
            "release_digest": release.digest,
            "source_commit": release.manifest.source_commit,
            "source_tree": release.manifest.source_tree,
            "catalog_version": release.manifest.catalog_version,
            "files": release.manifest.files,
        },
        "tool": {
            "tool_version": op.tool_version,
            "evaluator": EVALUATOR,
            "evaluator_sha256": release.file_digest(EVALUATOR),
            "terms_sha256": release.file_digest(TERMS),
            "runtime": release.runtime,
        },
        "profile": {
            "id": profile.id,
            "version": profile.version,
            "severity": severity,
            "confidence": CONFIDENCE,
            "confidence_basis": CONFIDENCE_BASIS,
        },
        "policy_version": op.policy_version,
        "findings": findings,
        "rules": rules,
        "model_judgments": model_judgments,
        "evaluation_digest": evaluation_digest,
    }))
}

/// The lines of `content` from `line` on, joined by single spaces, until they hold `needle` (a term may wrap onto
/// the next line), at most five lines, scrubbed of secrets and host paths. Answers the excerpt and its last line, or
/// `None` when `line` is past the end.
fn excerpt(content: &str, line: usize, needle: &str) -> Option<(String, usize)> {
    let lines: Vec<&str> = content.lines().collect();
    let first = *lines.get(line.checked_sub(1)?)?;
    let want = needle
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let mut text = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut last = line;
    while !text.to_lowercase().contains(&want) && last < lines.len() && last < line + 4 {
        text.push(' ');
        text.push_str(&lines[last].split_whitespace().collect::<Vec<_>>().join(" "));
        last += 1;
    }
    let text: String = crate::requests::scrub_secrets_and_paths(&text)
        .chars()
        .take(MAX_LINE)
        .collect();
    Some((text, last))
}

/// JSON with every object's keys sorted, so the bytes depend only on the values, whatever map order serde_json
/// was built with.
pub fn canonical(v: &Value) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*k).clone()).to_string());
                out.push(':');
                write_canonical(&m[k.as_str()], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

// ---- Cutting a release ----

const USAGE: &str =
    "usage: superfield-platform blueprint-release --rev <rev> --out <dir> [--repo <dir>]";

/// `superfield-platform blueprint-release`: cut a release from one commit of a repository that holds Blueprint at
/// `blueprint/`. The sources come from Git's objects at that commit, never the working tree. `--out` must be absent
/// or empty. Prints the release digest an operator pins.
///
/// The evaluator is bundled with `bun build`, so the cut needs bun (`PLATFORM_BLUEPRINT_BUN`, default `bun`) and
/// the `yaml` package at the version the commit's `blueprint/bun.lock` pins. It looks for that package in the
/// repository's `blueprint/node_modules` (after `bun install --frozen-lockfile`), then in each `NODE_PATH` entry.
pub fn run_release_cli(args: &[String]) -> Result<(), String> {
    let (mut rev, mut out, mut repo) = (None, None, PathBuf::from("."));
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value. {USAGE}"))?
            .clone();
        match flag.as_str() {
            "--rev" => rev = Some(value),
            "--out" => out = Some(PathBuf::from(value)),
            "--repo" => repo = PathBuf::from(value),
            other => return Err(format!("unknown option {other}. {USAGE}")),
        }
    }
    let (Some(rev), Some(out)) = (rev, out) else {
        return Err(USAGE.into());
    };
    let digest = cut_release(&repo, &rev, &out)?;
    println!("blueprint release {rev} in {}", out.display());
    println!("sha256 {digest}");
    Ok(())
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// The `yaml` version a `bun.lock` pins: its `"yaml": ["yaml@<version>", ...]` package entry.
fn locked_yaml(lock: &str) -> Option<String> {
    let rest = &lock[lock.find("\"yaml\": [\"yaml@")? + "\"yaml\": [\"yaml@".len()..];
    let version = &rest[..rest.find('"')?];
    (!version.is_empty()).then(|| version.to_string())
}

/// The version a package directory's `package.json` names.
fn package_version(dir: &Path) -> Option<String> {
    let bytes = fs::read(dir.join("package.json")).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("version")?.as_str().map(str::to_string)
}

/// The `yaml` package directory at `version`: in `<repo>/blueprint/node_modules`, else in a `NODE_PATH` entry.
fn find_yaml(repo: &Path, version: &str) -> Result<PathBuf, String> {
    let mut places = vec![repo.join("blueprint/node_modules")];
    if let Some(paths) = std::env::var_os("NODE_PATH") {
        places.extend(std::env::split_paths(&paths));
    }
    places
        .iter()
        .map(|p| p.join("yaml"))
        .find(|p| package_version(p).as_deref() == Some(version))
        .ok_or_else(|| {
            format!(
                "blueprint release: the yaml package {version} that blueprint/bun.lock pins is not in \
                 blueprint/node_modules or on NODE_PATH; run `bun install --frozen-lockfile` in blueprint/"
            )
        })
}

/// Copy a directory tree of regular files.
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let meta = fs::metadata(&src).map_err(|e| format!("{}: {e}", src.display()))?;
        if meta.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            fs::copy(&src, &dst).map_err(|e| format!("{}: {e}", src.display()))?;
        }
    }
    Ok(())
}

/// A scratch directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A command for bun with a clean environment, so the bundle reads nothing from the caller's.
fn bun_command(bun: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(bun);
    cmd.env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        )
        .env("LC_ALL", "C.UTF-8")
        .current_dir(dir)
        .stdin(Stdio::null());
    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    cmd
}

/// Write the release for `rev` of `repo` into `out`. Answers its digest.
pub fn cut_release(repo: &Path, rev: &str, out: &Path) -> Result<String, String> {
    if rev.starts_with('-') {
        return Err("--rev must name a revision".into());
    }
    let bun =
        PathBuf::from(std::env::var("PLATFORM_BLUEPRINT_BUN").unwrap_or_else(|_| "bun".into()));
    let commit = String::from_utf8_lossy(&git(
        repo,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )?)
    .trim()
    .to_string();
    let tree = String::from_utf8_lossy(&git(
        repo,
        &["rev-parse", "--verify", &format!("{commit}:blueprint")],
    )?)
    .trim()
    .to_string();
    let blob = |name: &str| {
        git(
            repo,
            &["cat-file", "blob", &format!("{commit}:blueprint/{name}")],
        )
    };
    let changelog = blob("rules/changelog.yaml")?;
    let catalog_version = String::from_utf8_lossy(&changelog)
        .lines()
        .filter_map(|l| l.strip_prefix("- version:"))
        .filter_map(|v| v.trim().parse::<u64>().ok())
        .max()
        .ok_or("rules/changelog.yaml names no version")?;
    let lock = blob("bun.lock")?;
    let yaml_version = locked_yaml(&String::from_utf8_lossy(&lock))
        .ok_or("blueprint/bun.lock pins no yaml package")?;
    let yaml_dir = find_yaml(repo, &yaml_version)?;
    if out.exists()
        && fs::read_dir(out)
            .map_err(|e| e.to_string())?
            .next()
            .is_some()
    {
        return Err(format!("{} is not empty", out.display()));
    }
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let out = fs::canonicalize(out).map_err(|e| e.to_string())?;

    // The bundle's sources at the commit: the top-level .ts files and tooling/, in a fixed layout with the pinned
    // yaml copied to node_modules/yaml. The bundle's path comments are relative to it, so the bytes do not depend
    // on where the cut runs.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let scratch = Scratch(
        std::env::temp_dir().join(format!("blueprint-release-{}-{nanos}", std::process::id())),
    );
    let src = scratch.0.join("blueprint");
    let listing = git(
        repo,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            &commit,
            "--",
            "blueprint",
        ],
    )?;
    for path in listing.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let path = String::from_utf8_lossy(path);
        let Some(rel) = path.strip_prefix("blueprint/") else {
            continue;
        };
        if !((rel.ends_with(".ts") && !rel.contains('/')) || rel.starts_with("tooling/")) {
            continue;
        }
        let dest = src.join(rel);
        fs::create_dir_all(dest.parent().unwrap_or(&src)).map_err(|e| e.to_string())?;
        fs::write(&dest, blob(rel)?).map_err(|e| e.to_string())?;
    }
    if !src.join(EVALUATOR_SOURCE).is_file() {
        return Err(format!("blueprint/{EVALUATOR_SOURCE} is not in {commit}"));
    }
    copy_tree(&yaml_dir, &src.join("node_modules/yaml"))?;

    let version = bun_command(&bun, &src)
        .arg("--version")
        .output()
        .map_err(|e| format!("blueprint release: cannot run {}: {e}", bun.display()))?;
    let bun_version = String::from_utf8_lossy(&version.stdout).trim().to_string();
    if !version.status.success() || bun_version.is_empty() {
        return Err(format!(
            "blueprint release: {} --version failed",
            bun.display()
        ));
    }
    let built = bun_command(&bun, &src)
        .args([
            "build",
            "--no-install",
            EVALUATOR_SOURCE,
            "--target=bun",
            "--outfile",
        ])
        .arg(out.join(EVALUATOR))
        .output()
        .map_err(|e| format!("blueprint release: cannot run {}: {e}", bun.display()))?;
    if !built.status.success() {
        return Err(format!(
            "blueprint release: bun build failed: {}",
            String::from_utf8_lossy(&built.stderr).trim()
        ));
    }
    drop(scratch);
    fs::write(out.join(TERMS), blob(TERMS)?).map_err(|e| e.to_string())?;

    let mut files = Vec::new();
    for name in RELEASE_FILES {
        let bytes = fs::read(out.join(name)).map_err(|e| format!("{name}: {e}"))?;
        files.push(ReleaseFile {
            path: name.to_string(),
            sha256: sha256_hex(&bytes),
            size_bytes: bytes.len() as u64,
        });
    }
    let manifest = ReleaseManifest {
        format: FORMAT.into(),
        name: rev.to_string(),
        source_commit: commit,
        source_tree: tree,
        catalog_version,
        evaluator: EVALUATOR.into(),
        terms: TERMS.into(),
        build: Build {
            bun: bun_version,
            yaml: yaml_version,
        },
        files,
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(out.join(MANIFEST), &bytes).map_err(|e| e.to_string())?;
    Ok(sha256_hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_excerpt_follows_a_term_that_wraps_onto_the_next_line() {
        let content = "a\n  run it as a GitHub\n  Actions job\nz\n";
        assert_eq!(
            excerpt(content, 2, "GitHub Actions"),
            Some(("run it as a GitHub Actions job".into(), 3))
        );
        assert_eq!(excerpt(content, 1, "a"), Some(("a".into(), 1)));
        assert_eq!(excerpt(content, 9, "a"), None);
        assert_eq!(excerpt(content, 0, "a"), None);
    }

    #[test]
    fn the_locked_yaml_version_is_read_from_bun_lock() {
        let lock = r#"{ "packages": { "yaml": ["yaml@2.8.3", "", { "bin": { "yaml": "bin.mjs" } }, "sha512-x"], } }"#;
        assert_eq!(locked_yaml(lock).as_deref(), Some("2.8.3"));
        assert_eq!(locked_yaml(r#"{ "packages": {} }"#), None);
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_depth() {
        let v = json!({ "b": [ { "z": 1, "a": 2 } ], "a": "x" });
        assert_eq!(canonical(&v), r#"{"a":"x","b":[{"a":2,"z":1}]}"#);
    }

    #[test]
    fn only_known_blueprint_profiles_pin_and_others_are_untouched() {
        assert_eq!(pins(Kind::Audit, "default", None).unwrap(), None);
        assert_eq!(
            pins(Kind::Ci, "blueprint-deterministic", None).unwrap(),
            None
        );
        let (status, body) = pins(Kind::Audit, "blueprint-model", None).unwrap_err();
        assert_eq!(status, 400);
        assert_eq!(body["error"], "unsupported_audit_profile");
        assert_eq!(body["model_judgments"], "unsupported");
        let (status, body) = pins(Kind::Audit, "blueprint-deterministic", None).unwrap_err();
        assert_eq!(status, 503);
        assert_eq!(body["error"], "blueprint_release_unavailable");
        assert!(is_blueprint_policy("blueprint-deterministic/1"));
        assert!(!is_blueprint_policy("audit-policy/1"));
    }

    #[test]
    fn a_manifest_with_another_file_set_is_refused() {
        let mut m = ReleaseManifest {
            format: FORMAT.into(),
            name: "x".into(),
            source_commit: "a".repeat(40),
            source_tree: "b".repeat(40),
            catalog_version: 1,
            evaluator: EVALUATOR.into(),
            terms: TERMS.into(),
            build: Build {
                bun: "1".into(),
                yaml: "2".into(),
            },
            files: RELEASE_FILES
                .iter()
                .map(|n| ReleaseFile {
                    path: n.to_string(),
                    sha256: "c".repeat(64),
                    size_bytes: 1,
                })
                .collect(),
        };
        assert!(check_manifest(&m).is_ok());
        // A format 1 release carried the Python evaluator, which this source no longer runs.
        let mut old = m.clone();
        old.format = "blueprint-release/1".into();
        assert!(check_manifest(&old).is_err());
        m.files.push(ReleaseFile {
            path: "yaml.js".into(),
            sha256: "c".repeat(64),
            size_bytes: 1,
        });
        assert!(check_manifest(&m).is_err());
    }

    fn fixture() -> (Release, Operation, SnapshotManifest) {
        let release = Release {
            dir: PathBuf::from("/nonexistent"),
            manifest: ReleaseManifest {
                format: FORMAT.into(),
                name: "x".into(),
                source_commit: "a".repeat(40),
                source_tree: "b".repeat(40),
                catalog_version: 1,
                evaluator: EVALUATOR.into(),
                terms: TERMS.into(),
                build: Build {
                    bun: "1".into(),
                    yaml: "2".into(),
                },
                files: vec![],
            },
            digest: "d".repeat(64),
            bun: PathBuf::from("bun"),
            runtime: Runtime {
                bun: "1".into(),
                yaml: "2".into(),
            },
            timeout: Duration::from_secs(1),
        };
        let op = Operation {
            operation_id: "op-1".into(),
            dispatch_id: "d".into(),
            request_id: "r".into(),
            tenant_id: "t".into(),
            project_id: None,
            kind: "audit".into(),
            repository: "app".into(),
            commit_sha: "e".repeat(40),
            snapshot_id: "s".into(),
            manifest_digest: "f".repeat(64),
            tool_version: release.tool_version(),
            policy_version: PROFILES[0].version.into(),
            params: json!({ "profile": PROFILES[0].id }),
        };
        let snap = SnapshotManifest {
            snapshot_id: "s".into(),
            tenant_id: "t".into(),
            project_id: None,
            repository: "app".into(),
            commit_sha: "e".repeat(40),
            tree_sha: "0".repeat(40),
            manifest_digest: "f".repeat(64),
            pinned_ref: "refs/superfield/snapshots/s".into(),
            size_bytes: 0,
            files: vec![],
        };
        (release, op, snap)
    }

    fn built(out: Value) -> Result<Value, (String, String)> {
        let (release, op, snap) = fixture();
        build_report(
            &release,
            &PROFILES[0],
            &op,
            &snap,
            Path::new("/nonexistent"),
            out.to_string().as_bytes(),
        )
    }

    #[test]
    fn an_unevaluated_rule_is_never_reported_as_passed() {
        let honest = json!({
            "checks": [{ "id": "retired-terms", "status": "evaluated", "findings": 0 }],
            "findings": [],
            "not_evaluated": [{ "rule": "CI-T-010", "file": "rules/blueprints/ci.yaml", "status": "not evaluated", "reason": "no machine-checkable predicate" }],
        });
        let doc = built(honest.clone()).unwrap();
        assert_eq!(doc["rules"]["not_evaluated"][0]["status"], "not evaluated");
        assert_eq!(doc["model_judgments"]["status"], "unsupported");
        assert!(doc["rules"].get("passed").is_none());

        let mut passed = honest.clone();
        passed["not_evaluated"][0]["status"] = "passed".into();
        let (code, detail) = built(passed).unwrap_err();
        assert_eq!(code, "evaluator_output_untrusted");
        assert!(detail.contains("CI-T-010 reported as passed"), "{detail}");

        let mut extra = honest.clone();
        extra["passed"] = json!(["CI-T-010"]);
        assert_eq!(built(extra).unwrap_err().0, "evaluator_output_untrusted");

        let mut model = honest;
        model["findings"] = json!([{ "rule_id": "retired-terms", "file": "x", "line": 1, "rule_ref": "r",
            "subject": "s", "evidence": "e", "deterministic": false, "source": "model" }]);
        assert_eq!(built(model).unwrap_err().0, "evaluator_output_untrusted");
    }

    #[test]
    fn a_check_the_profile_gives_no_severity_fails_the_audit() {
        let out = json!({
            "checks": [{ "id": "new-check", "status": "evaluated", "findings": 0 }],
            "findings": [],
            "not_evaluated": [],
        });
        assert_eq!(built(out).unwrap_err().0, "profile_has_no_severity");
    }
}
