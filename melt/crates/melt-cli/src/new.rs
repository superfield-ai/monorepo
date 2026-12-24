//! `melt new <name>`: writes the blueprint layout for a new app (ARCH-A-001, IMPL-ARCH-RS-011).
//! M0 scope: layout, docs stubs, toolchain pin, ledger. CI is GitHub Actions by default, or forgectl with `--ci forgectl`.
//! The deploy specs for `melt deploy` (`deploy/database.yaml`, `deploy/deploy.yaml`) and the first-deploy guide
//! (`docs/deploy.md`) are written too (`docs/design/new.md`, "The deploy spec"), with the CCSD settings files that guide
//! uses (`deploy/cred.yaml`, `deploy/cred-seal.yaml`), and so are the dev run's spec and
//! relay table with the runbook that brings them up (`docs/design/new.md`, "The dev deployment runbook").

use std::fs;
use std::io;
use std::path::Path;

const LEDGER: &str = include_str!("../../../docs/blueprint/conformance.yaml");
/// Workflow files written to `.github/workflows`, in the same order as `doctor::CHECKS` plus the merge queue.
const WORKFLOWS: [(&str, &str); 13] = [
    (
        "rust-build.yml",
        include_str!("../templates/workflows/rust-build.yml"),
    ),
    (
        "rust-lint.yml",
        include_str!("../templates/workflows/rust-lint.yml"),
    ),
    (
        "rust-format.yml",
        include_str!("../templates/workflows/rust-format.yml"),
    ),
    (
        "rust-unit.yml",
        include_str!("../templates/workflows/rust-unit.yml"),
    ),
    (
        "rust-integration.yml",
        include_str!("../templates/workflows/rust-integration.yml"),
    ),
    (
        "rust-e2e.yml",
        include_str!("../templates/workflows/rust-e2e.yml"),
    ),
    (
        "rust-coverage.yml",
        include_str!("../templates/workflows/rust-coverage.yml"),
    ),
    (
        "pr-checklist.yml",
        include_str!("../templates/workflows/pr-checklist.yml"),
    ),
    (
        "pr-depends-on.yml",
        include_str!("../templates/workflows/pr-depends-on.yml"),
    ),
    (
        "pr-issue-checklist.yml",
        include_str!("../templates/workflows/pr-issue-checklist.yml"),
    ),
    (
        "pr-conflicts.yml",
        include_str!("../templates/workflows/pr-conflicts.yml"),
    ),
    (
        "pr-single-issue.yml",
        include_str!("../templates/workflows/pr-single-issue.yml"),
    ),
    (
        "merge-queue.yml",
        include_str!("../templates/workflows/merge-queue.yml"),
    ),
];
const RULESET: &str = include_str!("../templates/ruleset.json");
const PR_TEMPLATE: &str = include_str!("../templates/PULL_REQUEST_TEMPLATE.md");
/// `--ci forgectl`: forgectl's repository config and the gate script its `ci.command` runs, in place of `.github/`.
const FORGECTL_CONFIG: &str = include_str!("../templates/forgectl.yaml");
const CI_GATES: &str = include_str!("../templates/ci-gates.sh");
/// `--ci forgectl`: the app's own CI image, `ci/Dockerfile`, FROM the consumer CI image by digest, with a `cargo fetch
/// --locked` step that brings the app's own crates.io crates in (`docs/design/consumer-ci.md`, "An app's own crates").
/// `__IMAGE__` is the base image.
const CI_DOCKERFILE: &str = include_str!("../templates/ci.Dockerfile");
/// `ci.image` in a forgectl app's `.forgectl.yaml`: forgectl builds `ci/Dockerfile` with the repository root as context.
pub const CI_IMAGE_REF: &str = "dockerfile:ci/Dockerfile:.";
/// The `FROM` of `ci/Dockerfile` when no consumer CI image is recorded for the app's melt pin. It is no valid image
/// reference, so the build fails on this line until a person copies the recorded digest in.
const UNRECORDED_BASE: &str =
    "ghcr.io/superfield-ai/melt-ci@sha256:SET-FROM-melt-docs-design-consumer-ci-md";
/// The canonical record of the Melt consumer CI image per melt release tag (`docs/design/consumer-ci.md`). `melt new
/// --ci forgectl` reads its table, so the doc a consumer copies from and the scaffold never disagree.
const CONSUMER_CI_DOC: &str = include_str!("../../../docs/design/consumer-ci.md");
/// The markers around the image table in `CONSUMER_CI_DOC`. `ci/publish-consumer-image.sh` writes rows between them.
const IMAGES_BEGIN: &str = "<!-- consumer-ci-images:begin -->";
const IMAGES_END: &str = "<!-- consumer-ci-images:end -->";
/// The full deploy spec: initdb, postgres, schema, server and worker, ordered by `after`. `__NAME__` is the app name.
const DEPLOY_SPEC: &str = include_str!("../templates/deploy.yaml");
/// Step 1 of the first deploy: the database alone, with the same initdb and postgres entries as `DEPLOY_SPEC`.
const DEPLOY_DATABASE: &str = include_str!("../templates/deploy-database.yaml");
/// The app's `docs/deploy.md`: the first deploy end to end, `melt init-host` included.
const DEPLOY_GUIDE: &str = include_str!("../templates/deploy-guide.md");
/// The CCSD settings of the serving host, which `melt cred` and `melt init-host` read. A value only the host knows
/// starts with `FILL-IN-`.
const CRED: &str = include_str!("../templates/cred.yaml");
/// The CCSD settings of the control host, which runs the seal service alone.
const CRED_SEAL: &str = include_str!("../templates/cred-seal.yaml");
/// The spec of a dev run, the one `runbooks/deployment-dev.yaml` brings up with `melt dev up`. `provider: fastenv`,
/// one service, no database. `__NAME__` is the app name.
const DEPLOY_DEV: &str = include_str!("../templates/deploy-dev.yaml");
/// The relay table of that run: the api ingress, and the health endpoint the server's readiness probe needs.
const DEPLOY_DEV_RELAY: &str = include_str!("../templates/deploy-dev.relay.json");

/// Where a generated app runs its CI. `Github` writes `.github/` (workflows, ruleset, pull request template) and is the
/// default. `Forgectl` writes `.forgectl.yaml` and `scripts/ci-gates.sh` and no `.github/` path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CiMode {
    #[default]
    Github,
    Forgectl,
}

impl CiMode {
    /// The value of `--ci`. Anything other than `github` or `forgectl` is refused.
    pub fn parse(value: &str) -> Result<CiMode, String> {
        match value {
            "github" => Ok(CiMode::Github),
            "forgectl" => Ok(CiMode::Forgectl),
            other => Err(format!("--ci must be github or forgectl, not {other:?}")),
        }
    }
}
const CRATES: [(&str, &str, &str, &[&str]); 5] = [
    (
        "core",
        "Shared types and contracts. Both server and web import this. Nothing else is shared.",
        "any",
        &["melt-core"],
    ),
    (
        "server",
        "Native only. HTTP API, auth, and agent routes.",
        "native",
        &["melt-auth", "melt-http"],
    ),
    (
        "web",
        "Builds for wasm32 only. No server dependency may resolve.",
        "wasm",
        &[],
    ),
    (
        "db",
        "Pools, migrations, and queries. Never a dependency of the worker.",
        "native",
        &["melt-data", "melt-pg"],
    ),
    (
        "worker",
        "API-only worker. No database crate, no database env vars.",
        "native",
        &["melt-worker"],
    ),
];

/// Every (melt release tag, digest-pinned image) row of the image table in `doc`, in table order. A row whose cells
/// are not one backquoted tag and one backquoted image is skipped, so the header and divider rows never count.
pub fn consumer_ci_images(doc: &str) -> Vec<(String, String)> {
    let Some(start) = doc.find(IMAGES_BEGIN) else {
        return Vec::new();
    };
    let rest = &doc[start + IMAGES_BEGIN.len()..];
    let table = &rest[..rest.find(IMAGES_END).unwrap_or(rest.len())];
    table
        .lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line
                .trim()
                .strip_prefix('|')?
                .strip_suffix('|')?
                .split('|')
                .map(str::trim)
                .collect();
            let cell = |i: usize| -> Option<String> {
                let c = cells.get(i)?.strip_prefix('`')?.strip_suffix('`')?;
                (!c.is_empty()).then(|| c.to_string())
            };
            Some((cell(0)?, cell(1)?))
        })
        .collect()
}

/// Whether `image` names its content: `name@sha256:<64 hex>`, the form forgectl accepts for a pinned CI image.
pub fn is_digest_pinned(image: &str) -> bool {
    match image.rsplit_once("@sha256:") {
        Some((name, hex)) => {
            !name.is_empty() && hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())
        }
        None => false,
    }
}

/// The consumer CI image recorded for the tag `melt` pins, from `doc`'s table. A rev pin, a tag with no row, or a row
/// whose image is not pinned by digest has none: an image that can move is never written.
pub fn consumer_ci_image_in(doc: &str, melt: &MeltSource) -> Option<String> {
    let Pin::Tag(tag) = &melt.pin else {
        return None;
    };
    consumer_ci_images(doc)
        .into_iter()
        .find(|(t, _)| t == tag)
        .map(|(_, image)| image)
        .filter(|image| is_digest_pinned(image))
}

/// [`consumer_ci_image_in`] over the canonical record, `docs/design/consumer-ci.md`.
pub fn consumer_ci_image(melt: &MeltSource) -> Option<String> {
    consumer_ci_image_in(CONSUMER_CI_DOC, melt)
}

/// The images melt's test helpers pull: testpg's Postgres and pgvector pins. A CI job
/// has no egress, so these come from the node registry, which only a `docker_api` run reaches
/// (`docs/design/consumer-ci.md`, "Database tests"). The constants are the pins; nothing here copies them.
pub const TEST_SERVICE_IMAGES: &[&str] = &[
    melt_runtime::testpg::IMAGE,
    melt_runtime::testpg::PGVECTOR_IMAGE,
];

/// The node registry's name for a digest-pinned reference: the repository and tag a person reads, with the registry
/// host, docker's `library/` prefix and the digest dropped. `registry-1.docker.io/library/postgres:16@sha256:...` is
/// `postgres:16`, the key a node's flowd `oci_registry.images` maps to that pin (ctl's
/// `docs/technical/ci-node-oci-registry.md`, "How images first get in").
pub fn node_registry_name(image: &str) -> String {
    let name = image.split_once("@sha256:").map_or(image, |(n, _)| n);
    let name = match name.split_once('/') {
        Some((host, rest)) if host.contains('.') || host.contains(':') || host == "localhost" => {
            rest
        }
        _ => name,
    };
    name.strip_prefix("library/").unwrap_or(name).to_string()
}

/// The `ci:` lines that let testpg run in forgectl CI: the `docker_api` capability, so flowd starts the
/// run's registry and sets `FORGE_OCI_REGISTRY`, and `oci_registry.images`, so a node that lacks a pin refuses the run
/// by name before it starts.
fn test_service_registry_config(images: &[&str]) -> String {
    let mut out = String::from(
        "  # testpg pulls its pinned images from the node registry, which flowd starts only for a\n  # docker_api run. The node owner also grants it: capability_grants: [{capability: docker_api, step: ci,\n  # project: <this app>}] in flowd's config. See melt/docs/design/consumer-ci.md.\n  capabilities: ['docker_api']\n  oci_registry:\n    images:\n",
    );
    for image in images {
        out.push_str(&format!("      - '{}'\n", node_registry_name(image)));
    }
    out
}

/// `.forgectl.yaml` for `--ci forgectl`: the template, plus `ci.image` naming `ci/Dockerfile`, which is FROM the
/// consumer CI image of the pinned tag. With no recorded image the key is left out and a comment says where the image
/// comes from, so forgectl refuses the run by naming `ci.image` rather than running an image nobody chose.
fn forgectl_config(image: Option<&str>) -> String {
    let mut out = FORGECTL_CONFIG.to_string();
    out.push_str(&test_service_registry_config(TEST_SERVICE_IMAGES));
    match image {
        Some(_) => out.push_str(&format!(
            "  # ci/Dockerfile is FROM the Melt consumer CI image of this app's melt tag, by digest, and fetches this\n  # app's own crates.io crates. See melt/docs/design/consumer-ci.md.\n  image: '{CI_IMAGE_REF}'\n"
        )),
        None => out.push_str(&format!(
            "  # No Melt consumer CI image is recorded for this app's melt pin. Copy the one for your tag from\n  # melt/docs/design/consumer-ci.md into the FROM line of ci/Dockerfile, then set `image: '{CI_IMAGE_REF}'` here.\n"
        )),
    }
    out
}

/// `ci/Dockerfile` for `--ci forgectl`: FROM the recorded consumer CI image, or, with none, from a reference that fails
/// the build by name until the recorded digest is copied in.
fn ci_dockerfile(image: Option<&str>) -> String {
    match image {
        Some(image) => CI_DOCKERFILE.replace("__IMAGE__", image),
        None => CI_DOCKERFILE.replace(
            "FROM __IMAGE__",
            &format!("# No consumer CI image is recorded for this app's melt pin. Replace this FROM with the digest-pinned\n# image of your tag from melt/docs/design/consumer-ci.md.\nFROM {UNRECORDED_BASE}"),
        ),
    }
}

/// The melt release tag that `melt new` pins by default: the newest `melt/v*` tag, which must sit on the monorepo trunk
/// and have a section in `melt/CHANGELOG.md`. Move it to each new melt release tag (`docs/design/new.md`, Pinning).
pub const DEFAULT_MELT_TAG: &str = "melt/v0.6.0";

/// How a melt dependency line is pinned. Both forms are exact: a branch is never accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pin {
    Rev(String),
    Tag(String),
}

/// Where an app outside the monorepo finds melt: a git source pinned in every melt dependency line.
/// Melt crates inherit version, edition, license and repository from the monorepo root, so they resolve only as git
/// or path dependencies of a full checkout. They cannot be copied out or published to a registry (`docs/design/new.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeltSource {
    pub git: String,
    pub pin: Pin,
}

impl MeltSource {
    /// A git dependency with no `version` is a wildcard to `cargo deny`, so the line names the melt crate version too.
    fn dependency(&self, name: &str) -> String {
        let (key, value) = match &self.pin {
            Pin::Rev(v) => ("rev", v),
            Pin::Tag(v) => ("tag", v),
        };
        format!(
            "{name} = {{ git = \"{}\", {key} = \"{value}\", version = \"{MELT_VERSION}\" }}\n",
            self.git
        )
    }
}

/// The version every melt crate carries: melt's own version line, a literal `version` in each melt crate manifest
/// (`docs/design/new.md`, Pinning).
const MELT_VERSION: &str = "0.6.0";

impl Default for MeltSource {
    fn default() -> Self {
        MeltSource {
            git: "https://github.com/superfield-ai/monorepo".into(),
            pin: Pin::Tag(DEFAULT_MELT_TAG.into()),
        }
    }
}

/// `cargo deny check` policy for a generated app. Registry and git sources are named, never open. The app's own crates
/// are `publish = false`, so they carry no license field and `private.ignore` skips them.
const DENY: &str = "[advisories]\nversion = 2\n\n[licenses]\nversion = 2\nallow = [\"Apache-2.0\", \"MIT\", \"BSD-3-Clause\", \"ISC\", \"Unicode-3.0\", \"Zlib\", \"CC0-1.0\"]\n\n[licenses.private]\nignore = true\n\n[bans]\nmultiple-versions = \"warn\"\nwildcards = \"deny\"\n\n[sources]\nunknown-registry = \"deny\"\nunknown-git = \"deny\"\nallow-registry = [\"https://github.com/rust-lang/crates.io-index\"]\nallow-git = [\"{GIT}\"]\n";

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The longest socket path the scaffold puts under the host dir, read from the guide: the longest
/// `--admin-broker <database>=<endpoint>:<socket>` of `melt init-host` (`docs/deploy.md`, step 6).
fn longest_socket() -> String {
    include_str!("../templates/deploy-guide.md")
        .lines()
        .filter_map(|line| line.split_once("=__HOST_DIR__/"))
        .filter_map(|(_, rest)| {
            let (endpoint, socket) = rest.split_whitespace().next()?.split_once(':')?;
            Some(format!("{endpoint}/.s.PGSQL.{socket}"))
        })
        .max_by_key(String::len)
        .expect("the guide names an admin broker")
}

/// The directory every host path of the scaffold starts with (`docs/design/new.md`, "The host dir"): `--host-dir`, or
/// `$HOME/.local/state/melt/<name>`. It is refused when it is `/`, when it holds a character the specs or the guide's
/// shell commands would read as syntax, or when a generated socket path would not fit a Unix socket address.
pub fn host_dir(flag: Option<&str>, home: Option<&str>, name: &str) -> Result<String, String> {
    let dir = match (flag, home) {
        (Some(dir), _) if dir.starts_with('/') => dir.trim_end_matches('/').to_string(),
        (Some(_), _) => return Err("--host-dir must be an absolute path".into()),
        (None, Some(home)) if home.starts_with('/') => {
            format!("{}/.local/state/melt/{name}", home.trim_end_matches('/'))
        }
        (None, _) => return Err("HOME must be an absolute path; pass --host-dir".into()),
    };
    // The dir goes unquoted into YAML and into shell commands, and `--admin-broker` splits its value at `:`.
    if dir.is_empty() {
        return Err("--host-dir must name a directory below /".into());
    }
    if !dir
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+@".contains(c))
    {
        return Err(format!(
            "the host dir {dir:?} may hold only letters, digits and / . _ - + @; pass another --host-dir"
        ));
    }
    let socket = format!("{dir}/{}", longest_socket());
    if socket.len() > crate::deploy::MAX_SOCKET_PATH {
        return Err(format!(
            "the socket path {socket} is {} bytes, and a Unix socket path holds at most {}; pass a shorter --host-dir",
            socket.len(),
            crate::deploy::MAX_SOCKET_PATH
        ));
    }
    Ok(dir)
}

/// The dependency document names every melt crate the scaffold writes, once, with the crate that uses it. The
/// architecture lint reads it, so a missing line fails the generated app's own checks.
fn dependency_doc() -> String {
    let mut out = String::from(
        "# Dependencies\n\nEvery crate in `Cargo.lock` needs a line: name, used by, and why a rewrite is not worth it.\n\n| Crate | Used by | Why not rewrite |\n| --- | --- | --- |\n",
    );
    let mut named: Vec<&str> = Vec::new();
    for (c, _, _, deps) in CRATES {
        for d in deps {
            if !named.contains(d) {
                named.push(d);
                out.push_str(&format!(
                    "| {d} | crates/{c} | Buy: melt crate, pinned by git tag or rev and not rewritten |\n"
                ));
            }
        }
    }
    out
}

/// The crates the scaffold writes: all five, or all but `crates/web` with `--backend-only`.
fn crates(
    backend_only: bool,
) -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
)> {
    CRATES
        .iter()
        .filter(|(c, _, _, _)| !(backend_only && *c == "web"))
        .copied()
        .collect()
}

/// Every file the scaffold writes, as (path relative to the app root, body), in write order.
fn files(
    name: &str,
    melt: &MeltSource,
    backend_only: bool,
    ci: CiMode,
    host_dir: &str,
) -> io::Result<Vec<(String, String)>> {
    let crates = crates(backend_only);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |rel: String, body: String| out.push((rel, body));
    let members: Vec<String> = crates
        .iter()
        .map(|(c, _, _, _)| format!("\"crates/{c}\""))
        .collect();
    add(
        "Cargo.toml".into(),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n\n[workspace.package]\nedition = \"2021\"\nversion = \"0.1.0\"\npublish = false\n\n[workspace.lints.rust]\nunsafe_code = \"forbid\"\n\n[profile.release]\nlto = true\ncodegen-units = 1\n",
            members.join(", ")
        ),
    );
    // A backend-only app has no browser crate, so its toolchain carries no wasm32 target.
    let targets = if backend_only {
        ""
    } else {
        "targets = [\"wasm32-unknown-unknown\"]\n"
    };
    add(
        "rust-toolchain.toml".into(),
        format!(
            "[toolchain]\nchannel = \"stable\"\ncomponents = [\"rustfmt\", \"clippy\"]\n{targets}"
        ),
    );
    add("deny.toml".into(), DENY.replace("{GIT}", &melt.git));
    add(
        ".gitignore".into(),
        "/target\nnext-prompt.md\n.env\n.env.*\n".into(),
    );

    for (c, purpose, target, deps) in &crates {
        let pkg = format!("{name}-{c}");
        add(
            format!("crates/{c}/Cargo.toml"),
            format!(
                "[package]\nname = \"{pkg}\"\nversion.workspace = true\nedition.workspace = true\npublish.workspace = true\n\n[lints]\nworkspace = true\n\n[dependencies]\n{}",
                deps.iter().map(|d| melt.dependency(d)).collect::<String>()
            ),
        );
        let guard = match *target {
            "native" => "#![cfg(not(target_arch = \"wasm32\"))]\n",
            "wasm" => "#![cfg(target_arch = \"wasm32\")]\n",
            _ => "",
        };
        // Naming each melt dependency keeps the architecture lint's unused check true for the scaffold.
        let uses: String = deps
            .iter()
            .map(|d| format!("use {} as _;\n", d.replace('-', "_")))
            .collect();
        add(
            format!("crates/{c}/src/lib.rs"),
            format!("//! {purpose}\n{guard}{uses}"),
        );
    }

    for dir in ["unit", "integration", "e2e", "smoke", "fixtures"] {
        add(format!("tests/{dir}/.gitkeep"), String::new());
    }
    add("docs/prd.md".into(), format!("# {name} product requirements\n\nFill in from the product-owner interview. Each requirement needs a testable acceptance criterion.\n\n## Users and roles\n\n## Workflows\n\n## Integrations\n"));
    add(
        "docs/architecture.md".into(),
        format!(
            "# {name} architecture\n\nMatches the tree. Update with any change to `crates/`.\n\n{}",
            crates
                .iter()
                .map(|(c, p, _, _)| format!("- `crates/{c}`: {p}\n"))
                .collect::<String>()
        ),
    );
    add("docs/dependencies.md".into(), dependency_doc());
    add("docs/blueprint/conformance.yaml".into(), LEDGER.into());
    add(".superfield/.gitkeep".into(), String::new());
    match ci {
        CiMode::Github => {
            for (file, text) in WORKFLOWS {
                add(format!(".github/workflows/{file}"), text.into());
            }
            add(".github/ruleset.json".into(), RULESET.into());
            add(
                ".github/PULL_REQUEST_TEMPLATE.md".into(),
                PR_TEMPLATE.into(),
            );
        }
        CiMode::Forgectl => {
            let image = consumer_ci_image(melt);
            add(".forgectl.yaml".into(), forgectl_config(image.as_deref()));
            add("ci/Dockerfile".into(), ci_dockerfile(image.as_deref()));
            add("scripts/ci-gates.sh".into(), CI_GATES.into());
        }
    }
    // The name first, so the text of the host dir is never rewritten.
    let fill = |template: &str| {
        template
            .replace("__NAME__", name)
            .replace("__HOST_DIR__", host_dir)
    };
    add("deploy/database.yaml".into(), fill(DEPLOY_DATABASE));
    add("deploy/deploy.yaml".into(), fill(DEPLOY_SPEC));
    add("deploy/cred.yaml".into(), fill(CRED));
    add("deploy/cred-seal.yaml".into(), fill(CRED_SEAL));
    add("deploy/dev.yaml".into(), fill(DEPLOY_DEV));
    add("deploy/dev.relay.json".into(), DEPLOY_DEV_RELAY.into());
    add("docs/deploy.md".into(), fill(DEPLOY_GUIDE));
    let starter = crate::runbook::emit("upgrade").map_err(io::Error::other)?;
    add("runbooks/upgrade.yaml".into(), starter);
    let dev = crate::runbook::emit_deployment_dev(name, host_dir).map_err(io::Error::other)?;
    add("runbooks/deployment-dev.yaml".into(), dev);
    Ok(out)
}

/// Every path the scaffold writes, sorted. `tests/golden/scaffold-paths.txt` holds the default list. Only the tests
/// read it, so the binary leaves it out.
#[cfg(test)]
pub const TEST_HOST_DIR: &str = "/home/op/.local/state/melt/demo";

#[cfg(test)]
pub fn scaffold_paths(backend_only: bool) -> Vec<String> {
    let mut paths: Vec<String> = files(
        "demo",
        &MeltSource::default(),
        backend_only,
        CiMode::Github,
        TEST_HOST_DIR,
    )
    .expect("the starter runbook always renders")
    .into_iter()
    .map(|(rel, _)| rel)
    .collect();
    paths.sort();
    paths
}

/// Writes `body` at `rel` unless a file or directory already sits there. Returns whether it wrote. A `.sh` file is
/// written executable, so forgectl's `ci.command` can run the gate script.
fn write_missing(root: &Path, rel: &str, body: &str) -> io::Result<bool> {
    let p = root.join(rel);
    if p.symlink_metadata().is_ok() {
        return Ok(false);
    }
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&p, body)?;
    if rel.ends_with(".sh") {
        make_executable(&p)?;
    }
    Ok(true)
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> io::Result<()> {
    Ok(())
}

/// The default scaffold, which the tests call. The binary calls `generate_with`.
#[cfg(test)]
pub fn generate(root: &Path, name: &str, melt: &MeltSource) -> io::Result<()> {
    generate_with(root, name, melt, false, CiMode::Github, TEST_HOST_DIR)
}

/// `melt new <name> [--backend-only] [--ci github|forgectl] [--host-dir <dir>]`. `host_dir` is from [`host_dir`].
pub fn generate_with(
    root: &Path,
    name: &str,
    melt: &MeltSource,
    backend_only: bool,
    ci: CiMode,
    host_dir: &str,
) -> io::Result<()> {
    if root.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", root.display()),
        ));
    }
    for (rel, body) in files(name, melt, backend_only, ci, host_dir)? {
        write_missing(root, &rel, &body)?;
    }
    Ok(())
}

/// `melt new --adopt <dir>`: writes each scaffold file missing from an existing directory and leaves every existing
/// path untouched. Returns the skipped paths in write order. It never writes `Cargo.lock`.
pub fn adopt(
    root: &Path,
    name: &str,
    melt: &MeltSource,
    backend_only: bool,
    ci: CiMode,
    host_dir: &str,
) -> io::Result<Vec<String>> {
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not an existing directory", root.display()),
        ));
    }
    let mut skipped = Vec::new();
    for (rel, body) in files(name, melt, backend_only, ci, host_dir)? {
        if !write_missing(root, &rel, &body)? {
            skipped.push(rel);
        }
    }
    Ok(skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cred::settings::{self, Settings, Start};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("melt-new-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// Every rust workflow cancels a superseded pull request run, and only that: a trunk push, a merge group or a
    /// dispatch keys on its own run id. Defeat run: drop the block from one template and this fails naming it.
    #[test]
    fn every_rust_workflow_cancels_only_a_superseded_pull_request_run() {
        let rust: Vec<_> = WORKFLOWS
            .iter()
            .filter(|(f, _)| f.starts_with("rust-"))
            .collect();
        assert_eq!(rust.len(), 7, "the seven rust check workflows");
        for (file, text) in rust {
            assert!(
                text.contains("\nconcurrency:\n"),
                "{file} has no concurrency block"
            );
            assert!(
                text.contains(
                    "  group: ${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.event.pull_request.number || github.run_id }}\n"
                ),
                "{file} does not key its group by pull request number, else run id"
            );
            assert!(
                text.contains("  cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n"),
                "{file} cancels outside pull_request"
            );
        }
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("acme-billing"));
        for bad in ["", "Acme", "1app", "a b", "a/b", "../x"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn generates_layout_and_ledger() {
        let root = scratch("layout").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        for p in [
            "Cargo.toml",
            "crates/core/src/lib.rs",
            "crates/worker/Cargo.toml",
            "tests/e2e/.gitkeep",
            "docs/prd.md",
            "docs/blueprint/conformance.yaml",
            "rust-toolchain.toml",
            "runbooks/upgrade.yaml",
            "runbooks/deployment-dev.yaml",
            "deploy/dev.yaml",
            "deploy/dev.relay.json",
            ".github/ruleset.json",
            ".github/PULL_REQUEST_TEMPLATE.md",
            ".github/workflows/rust-build.yml",
            ".github/workflows/pr-conflicts.yml",
            ".github/workflows/merge-queue.yml",
        ] {
            assert!(root.join(p).exists(), "{p}");
        }
        crate::runbook::validate_file(&root.join("runbooks/deployment-dev.yaml")).unwrap();
        // The upgrade is no dev kind, so the deployment is the one runbook of a dev kind.
        let runbooks: Vec<String> = walk(&root.join("runbooks"));
        assert_eq!(runbooks, ["deployment-dev.yaml", "upgrade.yaml"]);
        let web = fs::read_to_string(root.join("crates/web/src/lib.rs")).unwrap();
        assert!(web.contains("wasm32"));
        let db = fs::read_to_string(root.join("crates/db/src/lib.rs")).unwrap();
        assert!(db.contains("use melt_data as _;\nuse melt_pg as _;\n"));
        let ledger = fs::read_to_string(root.join("docs/blueprint/conformance.yaml")).unwrap();
        assert_eq!(crate::ledger::parse(&ledger).unwrap().len(), 1372);
        crate::runbook::validate_file(&root.join("runbooks/upgrade.yaml")).unwrap();
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// The dev spec maps to the native provider as `melt dev up` renders it: the plan of `melt dev check` does not
    /// map the spec, so a field the provider refuses would show only at the deploy. The layout is one built here from
    /// a header-only static ELF, in place of the path the spec names.
    #[test]
    fn the_dev_spec_maps_to_the_native_provider() {
        let base = scratch("dev-native");
        let root = base.join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        let mut elf = vec![0u8; 64 + 56];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[0x20] = 64;
        elf[0x36] = 56;
        elf[0x38] = 1;
        elf[64] = 1;
        fs::write(base.join("demo-server"), elf).unwrap();
        let layout = base.join("layout");
        let built = crate::image::build(
            &crate::image::BuildSpec {
                binary: base.join("demo-server"),
                assets: None,
                user: crate::image::DEFAULT_USER.to_string(),
                env: Vec::new(),
                mount_dirs: Vec::new(),
                mount_files: Vec::new(),
            },
            &layout,
        )
        .unwrap();
        let text = fs::read_to_string(root.join("deploy/dev.yaml")).unwrap();
        let named = format!("{TEST_HOST_DIR}/dev/layouts/server");
        assert!(text.contains(&named), "{text}");
        let text = text
            .replace(&named, &layout.display().to_string())
            .replace(&"0".repeat(64), built.digest.hex())
            .replace("@ROOT@", "/srv/run")
            .replace(
                "deployment: \"demo\"}",
                "deployment: \"demo\", registry: \"http://127.0.0.1:1\"}",
            );
        let spec = Spec::parse(&text).unwrap_or_else(|e| panic!("deploy/dev.yaml: {e}"));
        let want = crate::native_deploy::desired(&spec).unwrap_or_else(|e| panic!("{e:?}"));
        let services: Vec<&str> = want.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(services, ["server"]);
        assert!(want.services[0].spec.readiness.is_some());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn manifests_pin_forbid_unsafe_and_never_publish() {
        let root = scratch("manifest").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        let ws = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(ws.contains("unsafe_code = \"forbid\"") && ws.contains("publish = false"));
        let core = fs::read_to_string(root.join("crates/core/Cargo.toml")).unwrap();
        assert!(core.contains(&format!("tag = \"{DEFAULT_MELT_TAG}\"")));
        assert!(core.contains("[lints]\nworkspace = true"));
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// Generated crates may inherit only the package keys the app's own root defines. A dependency line may not
    /// inherit from a workspace, because the app has none beyond its own root.
    #[test]
    fn generated_manifests_inherit_only_from_their_own_root() {
        let root = scratch("inherit").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        let ws = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        let package_keys = ["version", "edition", "publish"];
        assert!(ws.contains("[workspace.package]") && ws.contains("[workspace.lints.rust]"));
        for key in package_keys {
            assert!(
                ws.contains(&format!("{key} = ")),
                "root lacks workspace.package.{key}"
            );
        }
        let mut manifests = vec![root.join("Cargo.toml")];
        for (c, _, _, _) in CRATES {
            manifests.push(root.join(format!("crates/{c}/Cargo.toml")));
        }
        for path in manifests {
            let text = fs::read_to_string(&path).unwrap();
            for line in text.lines().filter(|l| l.contains("workspace = true")) {
                // `[lints]` inherits the app's own `[workspace.lints]`, the only table-level inheritance allowed.
                let allowed = line == "workspace = true"
                    || package_keys
                        .iter()
                        .any(|k| line == format!("{k}.workspace = true"));
                assert!(allowed, "{}: {line}", path.display());
            }
        }
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn deny_policy_names_the_source_and_skips_private_crates() {
        let root = scratch("deny").join("demo");
        let melt = MeltSource::default();
        generate(&root, "demo", &melt).unwrap();
        let deny = fs::read_to_string(root.join("deny.toml")).unwrap();
        assert!(deny.contains("[licenses.private]\nignore = true"));
        assert!(deny.contains(&format!("allow-git = [\"{}\"]", melt.git)));
        assert!(deny.contains("wildcards = \"deny\""));
        let core = fs::read_to_string(root.join("crates/core/Cargo.toml")).unwrap();
        assert!(core.contains(&format!("version = \"{MELT_VERSION}\"")));
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// The commit a section `## <tag>` of a changelog names on its `- Commit:` line, when that section is the newest.
    /// This is the pending release (`docs/design/new.md`, Pinning): its tag is pushed after the section lands.
    fn pending_release_commit(changelog: &str, tag: &str) -> Option<String> {
        let mut heads = changelog.split("\n## ").skip(1);
        let newest = heads.next()?;
        let (head, body) = newest.split_once('\n')?;
        if head.trim() != tag {
            return None;
        }
        let line = body
            .lines()
            .take_while(|l| !l.starts_with("## "))
            .find_map(|l| l.trim().strip_prefix("- Commit: `"))?;
        let sha: String = line.chars().take_while(|c| *c != '`').collect();
        (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
    }

    /// True for `melt/vX.Y.Z`: three plain decimal numbers, no leading zero, no suffix.
    fn is_semver_tag(tag: &str) -> bool {
        tag.strip_prefix("melt/v").is_some_and(|v| {
            let parts: Vec<&str> = v.split('.').collect();
            parts.len() == 3
                && parts.iter().all(|p| {
                    !p.is_empty()
                        && p.bytes().all(|b| b.is_ascii_digit())
                        && (*p == "0" || !p.starts_with('0'))
                })
        })
    }

    /// Why `tag` cannot be the default pin: it names no commit, or that commit is not an ancestor of the trunk.
    /// A tag that exists must sit on the trunk. A tag that does not exist yet passes only as the pending release: a
    /// `melt/vX.Y.Z` tag whose section is the newest in `changelog` and names a full sha on the trunk.
    /// A missing git or a checkout without the tag or its section is an error, never a pass.
    fn tag_on_the_trunk(tag: &str, changelog: &str) -> Result<(), String> {
        let here = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(here)
                .args(args)
                .output()
                .map_err(|e| format!("git is unavailable: {e}"))
        };
        if !git(&["rev-parse", "--git-dir"])?.status.success() {
            return Err(format!("{} is not in a git checkout", here.display()));
        }
        let resolved = git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{tag}^{{commit}}"),
        ])?;
        let commit = if resolved.status.success() {
            String::from_utf8_lossy(&resolved.stdout).trim().to_string()
        } else {
            match pending_release_commit(changelog, tag).filter(|_| is_semver_tag(tag)) {
                Some(c) => c,
                None => {
                    return Err(format!(
                        "tag {tag} does not resolve to a commit in this repository, and it is not the pending \
                         melt/vX.Y.Z release of melt/CHANGELOG.md"
                    ))
                }
            }
        };
        for trunk in ["origin/main", "main"] {
            if git(&["merge-base", "--is-ancestor", &commit, trunk])?
                .status
                .success()
            {
                return Ok(());
            }
        }
        Err(format!(
            "tag {tag} ({commit}) is not an ancestor of origin/main or main"
        ))
    }

    fn melt_changelog() -> String {
        fs::read_to_string(
            Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .join("../../CHANGELOG.md"),
        )
        .expect("melt/CHANGELOG.md must exist")
    }

    /// The default pin must name a release tag that is public: it exists and sits on the trunk, or it is the pending
    /// release whose section names a trunk commit and whose tag the release step pushes next.
    #[test]
    fn default_tag_exists_and_is_on_the_trunk() {
        if let Err(e) = tag_on_the_trunk(DEFAULT_MELT_TAG, &melt_changelog()) {
            panic!("default tag {DEFAULT_MELT_TAG}: {e}");
        }
    }

    /// Defeat: a tag name that does not exist is refused, so the check above cannot pass on an absent tag. The pending
    /// allowance is narrow: an older section, a date tag, or a commit off the trunk is refused too.
    #[test]
    fn default_tag_check_refuses_an_absent_tag() {
        let log = melt_changelog();
        assert!(tag_on_the_trunk("melt/v1999.01.01-absent", &log).is_err());
        assert!(tag_on_the_trunk("melt/v98.0.0", &log).is_err());
        let on_trunk = "a234bfc60de3588b7caff486f3f94583b0959935";
        let section =
            |tag: &str, sha: &str| format!("# x\n\n## {tag}\n\n- Commit: `{sha}` (merge: x)\n");
        assert!(tag_on_the_trunk("melt/v98.0.0", &section("melt/v98.0.0", on_trunk)).is_ok());
        assert!(
            tag_on_the_trunk("melt/v98.0.0", &section("melt/v98.0.0", &"0".repeat(40))).is_err()
        );
        assert!(
            tag_on_the_trunk("melt/v2098.01.01", &section("melt/v2098.01.01", on_trunk)).is_err()
        );
        let older = format!(
            "{}\n## melt/v98.0.0\n\n- Commit: `{on_trunk}`\n",
            section("melt/v99.0.0", on_trunk)
        );
        assert!(tag_on_the_trunk("melt/v98.0.0", &older).is_err());
    }

    /// `--melt-rev` and `--melt-tag` (Pin::Rev, Pin::Tag) write the pin given on every melt dependency line.
    #[test]
    fn explicit_rev_and_tag_pins_are_written() {
        for (pin, line) in [
            (Pin::Rev("0123abcd".into()), "rev = \"0123abcd\""),
            (Pin::Tag("melt/v99.0.0".into()), "tag = \"melt/v99.0.0\""),
        ] {
            let root = scratch("pin").join("demo");
            let melt = MeltSource {
                pin,
                ..MeltSource::default()
            };
            generate(&root, "demo", &melt).unwrap();
            assert_melt_lines(&root, line);
            let _ = fs::remove_dir_all(root.parent().unwrap());
        }
    }

    /// With no pin flag every melt dependency line carries `tag = "<DEFAULT_MELT_TAG>"` and no rev.
    #[test]
    fn default_scaffold_pins_the_default_tag_on_every_melt_line() {
        let root = scratch("default-tag").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        assert_melt_lines(&root, &format!("tag = \"{DEFAULT_MELT_TAG}\""));
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// Every generated melt dependency line (a line naming the melt git source) carries `pin`, and there is at least one.
    fn assert_melt_lines(root: &Path, pin: &str) {
        let git = MeltSource::default().git;
        let mut seen = 0;
        for (dir, _, _, _) in CRATES {
            let manifest =
                fs::read_to_string(root.join(format!("crates/{dir}/Cargo.toml"))).unwrap();
            for line in manifest
                .lines()
                .filter(|l| l.contains(&format!("git = \"{git}\"")))
            {
                assert!(line.contains(pin), "{dir}: {line} lacks {pin}");
                assert!(
                    !line.contains(" rev = ") || pin.starts_with("rev"),
                    "{dir}: {line} pins a rev"
                );
                seen += 1;
            }
        }
        assert!(seen > 0, "no melt dependency line was generated");
    }

    /// Every melt crate the scaffold depends on has a line in the generated dependency document.
    #[test]
    fn the_dependency_document_names_every_melt_dependency() {
        let root = scratch("deps").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        let doc = fs::read_to_string(root.join("docs/dependencies.md")).unwrap();
        for (c, _, _, deps) in CRATES {
            for d in deps {
                let line = doc.lines().find(|l| l.starts_with(&format!("| {d} |")));
                assert!(line.is_some(), "{d} has no line");
                assert!(line.unwrap().contains(&format!("crates/{c}")), "{d}");
            }
        }
        assert!(!doc.contains("None yet"));
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// Every file under `root`, as sorted paths relative to it with `/` separators.
    fn walk(root: &Path) -> Vec<String> {
        fn go(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    go(root, &p, out);
                } else {
                    let rel = p.strip_prefix(root).unwrap();
                    out.push(
                        rel.components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/"),
                    );
                }
            }
        }
        let mut out = Vec::new();
        go(root, root, &mut out);
        out.sort();
        out
    }

    const GOLDEN: &str = include_str!("../tests/golden/scaffold-paths.txt");

    #[test]
    fn scaffold_paths_match_the_golden_file_and_the_default_tree() {
        let golden: Vec<String> = GOLDEN.lines().map(String::from).collect();
        assert_eq!(scaffold_paths(false), golden);
        let root = scratch("paths-default").join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        assert_eq!(walk(&root), scaffold_paths(false));
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn backend_only_drops_exactly_the_web_crate() {
        let mut expected = scaffold_paths(false);
        expected.retain(|p| p != "crates/web/Cargo.toml" && p != "crates/web/src/lib.rs");
        assert_eq!(scaffold_paths(true), expected);
        let root = scratch("paths-backend").join("demo");
        generate_with(
            &root,
            "demo",
            &MeltSource::default(),
            true,
            CiMode::Github,
            TEST_HOST_DIR,
        )
        .unwrap();
        assert_eq!(walk(&root), scaffold_paths(true));
        let ws = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(!ws.contains("crates/web"), "{ws}");
        let tc = fs::read_to_string(root.join("rust-toolchain.toml")).unwrap();
        assert!(!tc.contains("wasm32"), "{tc}");
        let arch = fs::read_to_string(root.join("docs/architecture.md")).unwrap();
        assert!(!arch.contains("crates/web"), "{arch}");
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn adopt_skips_each_existing_path_and_records_it() {
        let root = scratch("adopt-skip").join("acme");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("Cargo.toml"), "mine\n").unwrap();
        fs::write(root.join("docs/prd.md"), "my prd\n").unwrap();
        let dev = [
            ("deploy/dev.yaml", "my spec\n"),
            ("deploy/dev.relay.json", "[]\n"),
            ("runbooks/deployment-dev.yaml", "my runbook\n"),
        ];
        for (rel, body) in dev {
            fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
            fs::write(root.join(rel), body).unwrap();
        }
        let skipped = adopt(
            &root,
            "acme",
            &MeltSource::default(),
            false,
            CiMode::Github,
            TEST_HOST_DIR,
        )
        .unwrap();
        assert_eq!(
            skipped,
            [
                "Cargo.toml",
                "docs/prd.md",
                "deploy/dev.yaml",
                "deploy/dev.relay.json",
                "runbooks/deployment-dev.yaml"
            ]
        );
        assert_eq!(
            fs::read_to_string(root.join("Cargo.toml")).unwrap(),
            "mine\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("docs/prd.md")).unwrap(),
            "my prd\n"
        );
        for (rel, body) in dev {
            assert_eq!(fs::read(root.join(rel)).unwrap(), body.as_bytes(), "{rel}");
        }
        assert_eq!(walk(&root), scaffold_paths(false));
        assert!(!root.join("Cargo.lock").exists());
        let again = adopt(
            &root,
            "acme",
            &MeltSource::default(),
            false,
            CiMode::Github,
            TEST_HOST_DIR,
        )
        .unwrap();
        let mut again_sorted = again.clone();
        again_sorted.sort();
        assert_eq!(again_sorted, scaffold_paths(false));
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn adopt_refuses_a_missing_dir_and_a_file() {
        let base = scratch("adopt-refuse");
        assert!(adopt(
            &base.join("missing"),
            "acme",
            &MeltSource::default(),
            false,
            CiMode::Github,
            TEST_HOST_DIR
        )
        .is_err());
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("file"), "x").unwrap();
        assert!(adopt(
            &base.join("file"),
            "acme",
            &MeltSource::default(),
            false,
            CiMode::Github,
            TEST_HOST_DIR
        )
        .is_err());
        assert!(!base.join("missing").exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// `--ci forgectl` writes the forgectl config and an executable gate script, and no `.github` path at all.
    #[test]
    fn forgectl_mode_writes_the_gate_and_no_github_path() {
        let root = scratch("forgectl").join("demo");
        generate_with(
            &root,
            "demo",
            &MeltSource::default(),
            false,
            CiMode::Forgectl,
            TEST_HOST_DIR,
        )
        .unwrap();
        for p in [
            ".forgectl.yaml",
            "scripts/ci-gates.sh",
            "Cargo.toml",
            "runbooks/upgrade.yaml",
            "runbooks/deployment-dev.yaml",
            "deploy/dev.yaml",
            "deploy/dev.relay.json",
        ] {
            assert!(root.join(p).exists(), "{p}");
        }
        assert!(!root.join(".github").exists());
        let config = fs::read_to_string(root.join(".forgectl.yaml")).unwrap();
        assert!(config.contains("scripts/ci-gates.sh"), "{config}");
        assert!(
            config.contains("\n  require_test_evidence: true\n"),
            "a green run with no test report must not merge: {config}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(root.join("scripts/ci-gates.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o111,
                0o111,
                "gate script is not executable: {mode:o}"
            );
        }
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// A consumer-ci.md with one recorded image, in the shape the canonical doc and the publish script use.
    const RECORD: &str = "# x\n\n<!-- consumer-ci-images:begin -->\n| Tag | Image |\n| --- | --- |\n| `melt/v99.0.0` | `ghcr.io/superfield-ai/melt-ci@sha256:00000000000000000000000000000000000000000000000000000000000000aa` |\n<!-- consumer-ci-images:end -->\n";
    const RECORDED: &str = "ghcr.io/superfield-ai/melt-ci@sha256:00000000000000000000000000000000000000000000000000000000000000aa";

    fn tag(t: &str) -> MeltSource {
        MeltSource {
            pin: Pin::Tag(t.into()),
            ..MeltSource::default()
        }
    }

    /// `consumer-melt-ci-image`: the image for the pinned tag is the one the record names; a rev pin or an unrecorded
    /// tag has none.
    #[test]
    fn the_consumer_ci_image_is_the_recorded_one_for_the_pinned_tag() {
        assert_eq!(
            consumer_ci_image_in(RECORD, &tag("melt/v99.0.0")).as_deref(),
            Some(RECORDED)
        );
        assert_eq!(consumer_ci_image_in(RECORD, &tag("melt/v99.0.1")), None);
        let rev = MeltSource {
            pin: Pin::Rev("melt/v99.0.0".into()),
            ..MeltSource::default()
        };
        assert_eq!(consumer_ci_image_in(RECORD, &rev), None);
        // A row whose image can move is never written.
        let unpinned = RECORD.replace(RECORDED, "ghcr.io/superfield-ai/melt-ci:melt-v99.0.0");
        assert_eq!(consumer_ci_image_in(&unpinned, &tag("melt/v99.0.0")), None);
        // Rows outside the markers are not records.
        assert_eq!(
            consumer_ci_images(&RECORD.replace("consumer-ci-images:begin", "x")),
            Vec::<(String, String)>::new()
        );
    }

    /// The forgectl config names `ci/Dockerfile` as `ci.image`, under `ci:`, and names none without a record.
    #[test]
    fn the_forgectl_config_writes_ci_image_for_the_pinned_tag() {
        let with = forgectl_config(Some(RECORDED));
        let after_ci = with.split("\nci:\n").nth(1).expect("a ci: section");
        assert!(
            after_ci.contains("\n  image: 'dockerfile:ci/Dockerfile:.'\n"),
            "{with}"
        );
        let without = forgectl_config(None);
        assert!(!without.contains("\n  image:"), "{without}");
        assert!(without.contains("docs/design/consumer-ci.md"), "{without}");
    }

    /// The `FROM` lines of a Dockerfile, in order.
    fn from_lines(dockerfile: &str) -> Vec<&str> {
        dockerfile
            .lines()
            .filter_map(|l| l.strip_prefix("FROM "))
            .collect()
    }

    /// `consumer-image-app-crates-offline`: `ci/Dockerfile` is FROM the recorded image by digest, copies the manifests
    /// and the lockfile, and runs `cargo fetch --locked` with the network on for that step alone. With no record its
    /// FROM is no image reference at all, so the build fails by name.
    #[test]
    fn the_ci_dockerfile_is_from_the_recorded_image_and_fetches_the_lock() {
        let with = ci_dockerfile(Some(RECORDED));
        assert_eq!(from_lines(&with), vec![RECORDED], "{with}");
        assert!(is_digest_pinned(from_lines(&with)[0]));
        assert!(
            with.contains("\nCOPY Cargo.toml Cargo.lock /opt/app-fetch/\n"),
            "{with}"
        );
        assert!(
            with.contains("\nCOPY crates /opt/app-fetch/crates\n"),
            "{with}"
        );
        assert!(
            with.contains("CARGO_NET_OFFLINE=false cargo fetch --locked"),
            "{with}"
        );
        // The fetch comes after the copies, and nothing turns the network back on after it.
        let fetch = with
            .find("&& CARGO_NET_OFFLINE=false cargo fetch --locked")
            .unwrap();
        assert!(with.find("COPY Cargo.toml").unwrap() < fetch);
        assert_eq!(with.matches("CARGO_NET_OFFLINE=false").count(), 1);
        assert!(!with.contains("__IMAGE__"));
        let without = ci_dockerfile(None);
        assert_eq!(from_lines(&without), vec![UNRECORDED_BASE], "{without}");
        assert!(!is_digest_pinned(UNRECORDED_BASE));
        assert!(without.contains("docs/design/consumer-ci.md"));
        assert!(without.contains("cargo fetch --locked"));
    }

    /// `melt new --ci forgectl` writes `ci/Dockerfile` through the real scaffold: FROM the image recorded for the tag
    /// it pins, with `.forgectl.yaml` naming it, or the unrecorded placeholder with no `ci.image`.
    #[test]
    fn forgectl_mode_scaffolds_the_recorded_image_of_its_pin() {
        let root = scratch("forgectl-image").join("demo");
        let melt = MeltSource::default();
        generate_with(&root, "demo", &melt, true, CiMode::Forgectl, TEST_HOST_DIR).unwrap();
        let config = fs::read_to_string(root.join(".forgectl.yaml")).unwrap();
        let dockerfile = fs::read_to_string(root.join("ci/Dockerfile")).unwrap();
        assert!(dockerfile.contains("cargo fetch --locked"), "{dockerfile}");
        match consumer_ci_image(&melt) {
            Some(image) => {
                assert!(
                    config.contains("  image: 'dockerfile:ci/Dockerfile:.'\n"),
                    "{config}"
                );
                assert_eq!(from_lines(&dockerfile), vec![image.as_str()]);
            }
            None => {
                assert!(!config.contains("  image:"), "{config}");
                assert_eq!(from_lines(&dockerfile), vec![UNRECORDED_BASE]);
            }
        }
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// The canonical doc names `ci/Dockerfile` with `cargo fetch --locked` as the one way to bring an app's own crates
    /// into a network-less job, and says the Melt git source needs no credential.
    #[test]
    fn the_consumer_ci_doc_names_the_app_crates_pattern() {
        for needle in [
            "## An app's own crates",
            "dockerfile:ci/Dockerfile:.",
            "cargo fetch --locked",
            "one supported way",
            "no credential",
        ] {
            assert!(CONSUMER_CI_DOC.contains(needle), "{needle}");
        }
    }

    /// `consumer-ci-db-tests-need-docker-api`: `melt new --ci forgectl` asks for `docker_api` and lists, under
    /// `ci.oci_registry.images`, the node names of exactly the images testpg pins.
    #[test]
    fn forgectl_mode_scaffolds_docker_api_and_the_test_service_images() {
        let root = scratch("forgectl-docker-api").join("demo");
        generate_with(
            &root,
            "demo",
            &MeltSource::default(),
            false,
            CiMode::Forgectl,
            TEST_HOST_DIR,
        )
        .unwrap();
        let config = fs::read_to_string(root.join(".forgectl.yaml")).unwrap();
        let after_ci = config.split("\nci:\n").nth(1).expect("a ci: section");
        assert!(
            after_ci.contains("\n  capabilities: ['docker_api']\n"),
            "{config}"
        );
        let listed: Vec<&str> = after_ci
            .split("\n  oci_registry:\n    images:\n")
            .nth(1)
            .expect("an oci_registry.images list")
            .lines()
            .map_while(|l| l.strip_prefix("      - '")?.strip_suffix('\''))
            .collect();
        let pinned: Vec<String> = [
            melt_runtime::testpg::IMAGE,
            melt_runtime::testpg::PGVECTOR_IMAGE,
        ]
        .iter()
        .map(|i| node_registry_name(i))
        .collect();
        assert_eq!(listed, pinned, "{config}");
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// The node name is read off the pin, so a moved pin moves the scaffold with it.
    #[test]
    fn the_node_registry_name_follows_the_pinned_reference() {
        let hex = "0".repeat(64);
        assert_eq!(
            node_registry_name(&format!(
                "registry-1.docker.io/library/postgres:16@sha256:{hex}"
            )),
            "postgres:16"
        );
        assert_eq!(
            node_registry_name(&format!(
                "registry-1.docker.io/library/postgres:17@sha256:{hex}"
            )),
            "postgres:17"
        );
        assert_eq!(
            node_registry_name(&format!(
                "registry-1.docker.io/example/server:2.1.3@sha256:{hex}"
            )),
            "example/server:2.1.3"
        );
        assert_eq!(
            node_registry_name("pgvector/pgvector:pg16"),
            "pgvector/pgvector:pg16"
        );
        let moved = test_service_registry_config(&[&format!(
            "registry-1.docker.io/library/postgres:17@sha256:{hex}"
        )]);
        assert!(
            moved.ends_with("    images:\n      - 'postgres:17'\n"),
            "{moved}"
        );
    }

    /// The canonical doc tells an app what its database and mail tests need in forgectl CI.
    #[test]
    fn the_consumer_ci_doc_names_docker_api_the_registry_images_and_the_grant() {
        for needle in [
            "ci.capabilities",
            "docker_api",
            "ci.oci_registry.images",
            "capability_grants",
            "step: ci",
            "project:",
            "ctl/docs/technical/ci-node-oci-registry.md",
        ] {
            assert!(CONSUMER_CI_DOC.contains(needle), "{needle}");
        }
    }

    /// Every row of the canonical record is a melt release tag with a digest-pinned image, once per tag.
    #[test]
    fn the_canonical_record_holds_digest_pinned_images_of_melt_tags() {
        assert!(CONSUMER_CI_DOC.contains(IMAGES_BEGIN) && CONSUMER_CI_DOC.contains(IMAGES_END));
        let rows = consumer_ci_images(CONSUMER_CI_DOC);
        let mut tags: Vec<&str> = rows.iter().map(|(t, _)| t.as_str()).collect();
        for (t, image) in &rows {
            assert!(t.starts_with("melt/v"), "{t}");
            assert!(is_digest_pinned(image), "{t}: {image}");
        }
        tags.sort();
        tags.dedup();
        assert_eq!(tags.len(), rows.len(), "a tag is recorded twice");
        assert!(is_digest_pinned(RECORDED));
        assert!(!is_digest_pinned(
            "ghcr.io/superfield-ai/melt-ci:melt-v99.0.0"
        ));
    }

    #[test]
    fn ci_mode_parses_two_values_only() {
        assert_eq!(CiMode::parse("github"), Ok(CiMode::Github));
        assert_eq!(CiMode::parse("forgectl"), Ok(CiMode::Forgectl));
        for bad in ["", "bogus", "GitHub", "gh"] {
            assert!(CiMode::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn refuses_to_overwrite() {
        let root = scratch("exists");
        fs::create_dir_all(&root).unwrap();
        assert!(generate(&root, "demo", &MeltSource::default()).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    // ---------------------------------------------------------------------------------------------------------------
    // The deploy spec (`docs/design/new.md`, "The deploy spec")
    // ---------------------------------------------------------------------------------------------------------------

    use crate::deploy::{looks_secret, Spec, Step, Workload};

    /// What the scaffold promises about order, as (runs first, runs later). Each pair must hold in the order
    /// `melt deploy` derives, and must be fixed by `after` edges rather than by where a workload is listed.
    const PROMISED_ORDER: [(&str, &str); 4] = [
        ("initdb", "schema"),
        ("postgres", "schema"),
        ("schema", "server"),
        ("server", "worker"),
    ];

    /// Generates `demo` and returns the app root and its parsed `deploy/deploy.yaml`.
    fn generated_spec(tag: &str) -> (std::path::PathBuf, Spec) {
        let root = scratch(tag).join("demo");
        generate(&root, "demo", &MeltSource::default()).unwrap();
        let path = root.join("deploy/deploy.yaml");
        assert!(path.is_file(), "{} was not written", path.display());
        let text = fs::read_to_string(&path).unwrap();
        let spec = Spec::parse(&text).unwrap_or_else(|e| panic!("deploy/deploy.yaml: {e}"));
        (root, spec)
    }

    fn workloads(spec: &Spec) -> impl Iterator<Item = &Workload> {
        spec.jobs.iter().chain(&spec.services)
    }

    fn step_name(spec: &Spec, step: Step) -> &str {
        match step {
            Step::Job(i) => &spec.jobs[i].name,
            Step::Service(i) => &spec.services[i].name,
        }
    }

    /// Whether `later` waits for `first` through a chain of `after` edges.
    fn waits_for(spec: &Spec, later: &str, first: &str) -> bool {
        let mut stack = vec![later.to_string()];
        let mut seen = std::collections::BTreeSet::new();
        while let Some(n) = stack.pop() {
            if !seen.insert(n.clone()) {
                continue;
            }
            let Some(w) = workloads(spec).find(|w| w.name == n) else {
                continue;
            };
            if w.after.iter().any(|a| a == first) {
                return true;
            }
            stack.extend(w.after.iter().cloned());
        }
        false
    }

    /// Every way the spec breaks `PROMISED_ORDER`: a pair out of order in the derived order, or a pair that holds
    /// only because of where the workloads are listed. Empty means the promise holds.
    fn order_violations(spec: &Spec) -> Vec<String> {
        let order: Vec<&str> = match spec.order() {
            Ok(o) => o.into_iter().map(|s| step_name(spec, s)).collect(),
            Err(e) => return vec![e],
        };
        let at = |n: &str| order.iter().position(|o| *o == n);
        let mut out = Vec::new();
        for (first, later) in PROMISED_ORDER {
            match (at(first), at(later)) {
                (Some(a), Some(b)) if a < b => {}
                _ => out.push(format!("{first} does not run before {later}: {order:?}")),
            }
            if !waits_for(spec, later, first) {
                out.push(format!("no after edge makes {later} wait for {first}"));
            }
        }
        out
    }

    #[test]
    fn the_deploy_spec_is_written_and_the_deploy_validator_accepts_it() {
        let (root, spec) = generated_spec("deploy-parse");
        assert_eq!(spec.release, "demo-1");
        let mut names: Vec<&str> = workloads(&spec).map(|w| w.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["initdb", "postgres", "schema", "server", "worker"]);
        // The app name replaces every placeholder.
        let text = fs::read_to_string(root.join("deploy/deploy.yaml")).unwrap();
        assert!(!text.contains("__NAME__"));
        let guide = fs::read_to_string(root.join("docs/deploy.md")).unwrap();
        assert!(!guide.contains("__NAME__"));
        assert!(guide.contains("melt init-host"), "{guide}");
        // The database stage parses too, and its two entries are exactly the full spec's, so the full deploy finds
        // the database unchanged and leaves it alone.
        let db = Spec::parse(&fs::read_to_string(root.join("deploy/database.yaml")).unwrap())
            .unwrap_or_else(|e| panic!("deploy/database.yaml: {e}"));
        assert_eq!(db.jobs, spec.jobs[..1]);
        assert_eq!(db.services, spec.services[..1]);
        assert_eq!((&db.root, &db.cgroup), (&spec.root, &spec.cgroup));
        // The Postgres image is the one melt's own Postgres tests pin.
        assert_eq!(spec.services[0].image, melt_runtime::testpg::IMAGE);
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn the_deploy_spec_runs_the_database_then_schema_then_server_then_worker() {
        let (root, spec) = generated_spec("deploy-order");
        assert_eq!(order_violations(&spec), Vec::<String>::new());
        let order: Vec<&str> = spec
            .order()
            .unwrap()
            .into_iter()
            .map(|s| step_name(&spec, s))
            .collect();
        assert_eq!(order, ["initdb", "postgres", "schema", "server", "worker"]);
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// Defeat run: removing any one `after` edge from the template breaks the order check, so the order is fixed by
    /// the edges and not by where the workloads happen to be listed.
    #[test]
    fn removing_any_after_edge_fails_the_order_check() {
        let text = DEPLOY_SPEC
            .replace("__NAME__", "demo")
            .replace("__HOST_DIR__", TEST_HOST_DIR);
        let edges: Vec<&str> = text
            .lines()
            .filter(|l| l.trim_start().starts_with("after:"))
            .collect();
        assert_eq!(edges.len(), 4, "{edges:?}");
        for edge in edges {
            let broken = text.replacen(&format!("{edge}\n"), "", 1);
            assert_ne!(broken, text);
            let spec = Spec::parse(&broken).unwrap_or_else(|e| panic!("without {edge:?}: {e}"));
            assert!(
                !order_violations(&spec).is_empty(),
                "the order check passed without {edge:?}"
            );
        }
    }

    #[test]
    fn the_deploy_spec_holds_no_secret_and_mounts_every_secret_from_a_host_file() {
        let (root, spec) = generated_spec("deploy-secrets");
        let mut secrets = 0;
        for w in workloads(&spec) {
            for (k, v) in &w.env {
                assert!(!looks_secret(k), "{}: env key {k} looks secret", w.name);
                assert!(
                    !looks_secret(v),
                    "{}: env value {k}={v} looks secret",
                    w.name
                );
                if k.ends_with("_FILE") {
                    let name = v
                        .strip_prefix(&format!("{}/", crate::deploy::SECRETS_TARGET))
                        .unwrap_or_else(|| panic!("{}: {k} is not a mounted secret path", w.name));
                    assert!(w.secrets.contains_key(name), "{}: {k} names {name}", w.name);
                }
            }
            for (name, source) in &w.secrets {
                let host = source.host_file().expect("a host file");
                assert!(
                    host.is_absolute(),
                    "{}: secret {name} is not a host file path",
                    w.name
                );
                assert!(host.file_name().is_some(), "{}: secret {name}", w.name);
                secrets += 1;
            }
            if let Some(h) = &w.health {
                if let Some(s) = &h.password_secret {
                    assert!(w.secrets.contains_key(s), "{}: health reads {s}", w.name);
                }
            }
        }
        assert!(secrets > 0, "the spec mounts no secret");
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// Feature melt-deploy-db-password-via-lease: every app workload that opens the database reaches it through its
    /// own CCSD broker endpoint, so no app workload holds a database password in a file, a mount or its environment.
    /// Feature ccsd-ctl-imports-admin-password: the Postgres server's own admin password is no file either. `initdb`
    /// gets a verifier of the CCSD entry `/melt/db/postgres`, and the `pg` health check logs in through the admin
    /// role's broker, so no workload of either spec mounts a password file.
    #[test]
    fn the_deploy_spec_gives_each_database_workload_its_own_broker_endpoint_and_no_password_file() {
        let (root, spec) = generated_spec("deploy-db");
        let mut endpoints = std::collections::BTreeSet::new();
        let mut with_db = Vec::new();
        for w in workloads(&spec) {
            assert!(
                !w.env.keys().any(|k| k.contains("PASSWORD")),
                "{}: {:?}",
                w.name,
                w.env
            );
            for db in &w.databases {
                with_db.push((w.name.as_str(), db.role.as_str()));
                match &db.credentials {
                    crate::deploy::DbCredentials::Broker { endpoint, .. } => {
                        assert!(endpoints.insert(endpoint.clone()), "{}: shared", w.name);
                        assert!(endpoint.ends_with(&w.name), "{}: {endpoint:?}", w.name);
                    }
                    other => panic!("{}: the default is the broker, not {other:?}", w.name),
                }
                assert_eq!(w.env["MELT_DB_CREDENTIALS"], "ccsd-broker");
                for (name, host) in &w.secrets {
                    let text = host.host_file().expect("a host file").display().to_string();
                    assert!(
                        !text.contains("pgpass") && !text.contains(".password"),
                        "{}: secret {name} is a password file {text}",
                        w.name
                    );
                }
            }
            assert!(
                w.secrets
                    .values()
                    .all(|h| !format!("{h:?}").contains("pgpass")),
                "{}: {:?}",
                w.name,
                w.secrets
            );
            if let Some(h) = &w.health {
                assert_eq!(h.password_secret, None, "{}", w.name);
            }
        }
        let db =
            Spec::parse(&fs::read_to_string(root.join("deploy/database.yaml")).unwrap()).unwrap();
        for spec in [&spec, &db] {
            let initdb = &spec.jobs[0];
            assert_eq!(initdb.name, "initdb");
            // The server is loopback, on the port the postgres service's health check names.
            let server = format!(
                "127.0.0.1:{}",
                spec.services[0].health.as_ref().unwrap().port
            );
            let v = initdb
                .scram_verifier
                .as_ref()
                .expect("initdb takes CCSD's verifier");
            assert_eq!(v.path, "/melt/db/postgres");
            assert_eq!(
                v.ccsd_socket,
                Path::new(TEST_HOST_DIR).join("ccsd/core.sock")
            );
            // The verifier's session names the server the guide's brokers reach, which the guide's policy limits both
            // of its session rules to.
            assert_eq!(v.destination.as_deref(), Some(server.as_str()));
            assert!(initdb.secrets.is_empty(), "{:?}", initdb.secrets);
            let postgres = &spec.services[0];
            let probe = format!("{:?}", postgres.health.as_ref().unwrap().probe);
            assert!(
                probe.starts_with("PostgresBroker")
                    && probe.contains(&format!("{TEST_HOST_DIR}/ccsd/pg/health")),
                "{probe}"
            );
            assert!(postgres.secrets.is_empty(), "{:?}", postgres.secrets);
        }
        assert_eq!(with_db, [("schema", "postgres"), ("server", "app_rw")]);
        let text = fs::read_to_string(root.join("deploy/deploy.yaml")).unwrap();
        assert!(!text.contains("MELT_DB_PASSWORD_FILE"), "{text}");
        let guide = fs::read_to_string(root.join("docs/deploy.md")).unwrap();
        let limit = format!(
            "\"destinations\": [\"{}\"]",
            db.jobs[0]
                .scram_verifier
                .as_ref()
                .and_then(|v| v.destination.as_deref())
                .unwrap()
        );
        assert_eq!(guide.matches(&limit).count(), 2, "{guide}");
        // `melt init-host` takes CCSD's socket from `deploy/cred.yaml`.
        assert!(!guide.contains("--ccsd-socket"), "{guide}");
        assert!(guide.contains("ccsd-env-lower-security"), "{guide}");
        // The operator steps are commands (feature `ccsd-operator-cli`): the guide applies the policy with
        // `melt cred ctl`, and binds a session and starts a broker for every workload with a `database` block.
        assert!(guide.contains("melt cred ctl policy apply"), "{guide}");
        // The admin password reaches CCSD through `vault import` (feature `ccsd-ctl-imports-admin-password`),
        // before the database deploy that asks CCSD for its verifier, and no step writes a password file.
        let at = |s: &str| {
            guide
                .find(s)
                .unwrap_or_else(|| panic!("no {s:?} in the guide"))
        };
        assert!(
            at("vault import --path /melt/db/postgres") < at("melt deploy deploy/database.yaml")
        );
        assert!(at("--workload health") < at("melt deploy deploy/database.yaml"));
        assert!(at("melt deploy deploy/database.yaml") < at("melt init-host --out"));
        assert!(!guide.contains("pgpass"), "{guide}");
        assert!(!guide.contains("Not built yet"), "{guide}");
        for (name, role) in with_db {
            assert!(
                guide.contains(&format!("session keep --workload {name} ")),
                "{name}: {guide}"
            );
            assert!(
                guide.contains(&format!("--role {role} ")),
                "{role}: {guide}"
            );
        }
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// The Limits of `docs/design/deploy.md`: every workload is on the host network, and the release runs on one host,
    /// so every address the spec names is 127.0.0.1.
    #[test]
    fn the_deploy_spec_uses_the_host_network_and_names_one_host() {
        let (root, spec) = generated_spec("deploy-host");
        let mut hosts = std::collections::BTreeSet::new();
        for w in workloads(&spec) {
            assert_eq!(format!("{:?}", w.network), "Host", "{}", w.name);
            for (k, v) in &w.env {
                let rest = v.split_once("://").map_or(v.as_str(), |(_, r)| r);
                // A CCSD broker endpoint is a local socket directory on this host, not an address.
                let socket_dir = k == "MELT_DB_HOST" && v.starts_with('/');
                if !socket_dir
                    && (k.ends_with("_HOST") || k.ends_with("_ADDR") || k.ends_with("_URL"))
                {
                    hosts.insert(rest.split([':', '/']).next().unwrap().to_string());
                }
            }
            for a in w.args.iter().flatten() {
                if let Some(h) = a.strip_prefix("listen_addresses=") {
                    hosts.insert(h.to_string());
                }
            }
        }
        assert_eq!(hosts.into_iter().collect::<Vec<_>>(), ["127.0.0.1"]);
        let text = fs::read_to_string(root.join("deploy/deploy.yaml")).unwrap();
        assert!(
            text.contains("host network") && text.contains("one host"),
            "{text}"
        );
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    /// Every CI mode and `--backend-only` writes the deploy files.
    #[test]
    fn every_mode_writes_the_deploy_files() {
        for (backend_only, ci) in [(true, CiMode::Github), (false, CiMode::Forgectl)] {
            let paths: Vec<String> = files(
                "demo",
                &MeltSource::default(),
                backend_only,
                ci,
                TEST_HOST_DIR,
            )
            .unwrap()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
            for p in [
                "deploy/database.yaml",
                "deploy/deploy.yaml",
                "deploy/cred.yaml",
                "deploy/cred-seal.yaml",
                "docs/deploy.md",
            ] {
                assert!(
                    paths.iter().any(|x| x == p),
                    "{p} with {backend_only} {ci:?}"
                );
            }
        }
    }

    /// The guide's Limits name who supervises and renews each broker, as ccsd ADR 0013 ("Broker supervision")
    /// and ADR 0035 state: the daemon's `--pg-workload` restarts a broker, and `pg_rotation` renews its session.
    #[test]
    fn the_deploy_guide_names_who_supervises_and_renews_each_broker() {
        let guide = files(
            "demo",
            &MeltSource::default(),
            false,
            CiMode::Forgectl,
            TEST_HOST_DIR,
        )
        .unwrap()
        .into_iter()
        .find(|(p, _)| p == "docs/deploy.md")
        .map(|(_, text)| text)
        .expect("docs/deploy.md is written");
        assert!(
            !guide.contains("nothing renews it until CCSD's lifecycle watcher does"),
            "{guide}"
        );
        assert!(guide.contains("--pg-workload"), "{guide}");
        assert!(guide.contains("pg_rotation"), "{guide}");
    }

    /// Every command line of every `sh` block of `guide`, with its `\` continuations joined, as words.
    fn guide_commands(guide: &str) -> Vec<Vec<String>> {
        let (mut out, mut inside, mut joined) = (Vec::new(), false, String::new());
        for line in guide.lines() {
            let t = line.trim();
            if t.starts_with("```") {
                inside = t == "```sh";
                continue;
            }
            if !inside || t.is_empty() || t.starts_with('#') {
                continue;
            }
            if let Some(head) = t.strip_suffix('\\') {
                joined.push_str(head);
                joined.push(' ');
                continue;
            }
            joined.push_str(t);
            out.push(joined.split_whitespace().map(String::from).collect());
            joined.clear();
        }
        out
    }

    /// `text`, a template, as `melt new` writes it for `demo` with the host dir `/h`.
    fn scaffolded(text: &str) -> String {
        text.replace("__NAME__", "demo")
            .replace("__HOST_DIR__", "/h")
    }

    /// The settings of `template` with every placeholder replaced, as the settings reader takes them.
    fn cred_settings(template: &str) -> Settings {
        let text = scaffolded(template)
            .replace("FILL-IN-OPERATOR-UID", "1000")
            .replace("FILL-IN-SEAL-KEY", &"ab".repeat(32))
            .replace("FILL-IN-HOME", "/home/op");
        settings::parse("cred.yaml", &text).unwrap_or_else(|e| panic!("{e}: {text}"))
    }

    fn start_of<'a>(s: &'a Settings, role: &str) -> Option<&'a Start> {
        s.start.iter().find(|e| e.role == role)
    }

    /// Every `melt cred` command of `guide`, in a block or in prose, as the words after `melt cred`. A command of a
    /// block ends with its joined line, and one of prose with its backquote.
    fn cred_commands(guide: &str) -> Vec<Vec<String>> {
        let prose = guide.lines().flat_map(|l| l.split('`').skip(1).step_by(2));
        let blocks: Vec<String> = guide_commands(guide).iter().map(|c| c.join(" ")).collect();
        let mut out = Vec::new();
        for text in blocks.iter().map(String::as_str).chain(prose) {
            for command in text.split("melt cred ").skip(1) {
                out.push(command.split_whitespace().map(String::from).collect());
            }
        }
        out
    }

    /// Why `guide` or a settings template makes the operator manage a CCSD program beside `melt`, or nothing.
    fn other_program_problems(guide: &str) -> Vec<String> {
        let mut problems: Vec<String> = guide_commands(guide)
            .iter()
            .filter(|c| c.iter().any(|w| w == "ccsd" || w.starts_with("ccsd-")))
            .map(|c| format!("a command names a CCSD program: {}", c.join(" ")))
            .collect();
        let install: Vec<&str> = guide
            .split(['\n', '.'])
            .filter(|s| s.contains("each install "))
            .collect();
        match install[..] {
            [one] if one.contains("`melt`") && one.matches('`').count() == 2 => {}
            _ => problems.push(format!("the install sentence: {install:?}")),
        }
        problems
    }

    /// Feature `melt-new-deploy-guide-uses-melt-cred`: the operator installs and starts one program, `melt`.
    #[test]
    fn the_guide_installs_only_melt() {
        let guide = scaffolded(DEPLOY_GUIDE);
        assert_eq!(other_program_problems(&guide), Vec::<String>::new());
        assert!(
            guide.contains("sha256sum \"$(command -v melt)\"\n"),
            "{guide}"
        );
        for template in [CRED, CRED_SEAL] {
            let s = cred_settings(template);
            assert!(!s.start.is_empty());
            for entry in &s.start {
                for flag in ["--audit-shipper-bin", "--create-store", "--store-id"] {
                    assert!(!entry.args.iter().any(|a| a == flag), "{flag}: {entry:?}");
                }
            }
        }
    }

    /// Defeat run: a CCSD program put back in the guide's policy step, or in its install sentence, fails the check.
    #[test]
    fn defeat_run_a_ccsd_program_in_the_guide_fails_the_one_program_check() {
        let guide = scaffolded(DEPLOY_GUIDE);
        for (now, before) in [
            (
                "   melt cred ctl policy apply",
                "   ccsd-ctl --socket \"$sock\" policy apply",
            ),
            (
                "from the build host, `melt`,",
                "from the build host, `melt` and `ccsd`,",
            ),
        ] {
            let old = guide.replacen(now, before, 1);
            assert_ne!(old, guide, "{now}");
            assert_eq!(other_program_problems(&old).len(), 1, "{before}");
        }
    }

    #[test]
    fn every_guide_cred_command_names_a_role() {
        let guide = scaffolded(DEPLOY_GUIDE);
        let commands = cred_commands(&guide);
        for role in ["ctl", "pg-broker"] {
            assert!(commands.iter().any(|c| c[0] == role), "no {role} command");
        }
        for c in &commands {
            // `ROLE` stands for the role where the guide explains the command.
            assert!(
                c[0] == "ROLE" || crate::cred::is_role(&c[0]),
                "melt cred {} names no role",
                c.join(" ")
            );
            assert!(
                c[0] != "ctl" || !c.iter().any(|w| w == "--socket"),
                "melt cred {}",
                c.join(" ")
            );
        }
    }

    /// Why the scaffold does not start CCSD on the remote operator seal (feature
    /// `melt-host-guide-uses-remote-operator-seal`, ccsd ADR 0022 profile `operator-seal-remote-ssh`), or nothing: the
    /// serving host's settings start `core` and name the seal's socket, UID and pinned key, and no local seal. The
    /// guide starts the control host's seal service and an `ssh -N -R` with `ExitOnForwardFailure=yes`.
    fn remote_seal_problems(cred: &Settings, guide: &str) -> Vec<String> {
        let commands = guide_commands(guide);
        let mut problems = Vec::new();
        match start_of(cred, "core") {
            None => problems.push("core is not in the start list".to_string()),
            Some(core) => {
                // The retired software seal's flags (feature `ccsd-software-seal-retired`).
                for flag in ["--kek-dir", "--dev-software-seal", "--test-software-seal"] {
                    if core.args.iter().any(|a| a == flag) {
                        problems.push(format!("core gets {flag}"));
                    }
                }
            }
        }
        if start_of(cred, "seal-service").is_some() || cred.seal_dir.is_some() {
            problems.push("the serving host holds the seal".to_string());
        }
        for (key, there) in [
            ("seal.socket", cred.seal_socket.is_some()),
            ("seal.uid", cred.seal_uid.is_some()),
            ("seal.key", cred.seal_key.is_some()),
        ] {
            if !there {
                problems.push(format!("the settings lack {key}"));
            }
        }
        let has = |words: &[&str]| {
            commands
                .iter()
                .any(|c| words.iter().all(|w| c.iter().any(|x| x == w)))
        };
        if !has(&["init-host", "--cred-only", "deploy/cred-seal.yaml"]) {
            problems.push("the guide starts no seal service".to_string());
        }
        if !has(&["ssh", "-N", "-R", "ExitOnForwardFailure=yes"]) {
            problems.push("no ssh -N -R with ExitOnForwardFailure=yes".to_string());
        }
        problems
    }

    /// The files `melt new` writes start CCSD only on the remote operator seal: never with the key beside the vault on
    /// the serving host.
    #[test]
    fn the_deploy_guide_starts_ccsd_only_on_the_remote_operator_seal() {
        let guide = scaffolded(DEPLOY_GUIDE);
        let cred = cred_settings(CRED);
        assert_eq!(remote_seal_problems(&cred, &guide), Vec::<String>::new());
        let seal = cred_settings(CRED_SEAL);
        assert_eq!(seal.start.len(), 1);
        assert!(start_of(&seal, "seal-service").is_some());
        // The forward joins the two files' sockets.
        let forward = format!(
            "\"{}:$HOME{}\"",
            cred.seal_socket.unwrap(),
            seal.seal_socket.unwrap().strip_prefix("/home/op").unwrap()
        );
        assert!(guide.contains(&forward), "{forward}");
        // The first start and the restart of the move both count.
        let starts = guide_commands(&guide)
            .into_iter()
            .filter(|c| c.join(" ") == "melt init-host --cred-only")
            .count();
        assert_eq!(starts, 2, "{guide}");
        for step in [
            "seal migrate",
            "seal erase-retired",
            "StreamLocalBindUnlink yes",
        ] {
            assert!(guide.contains(step), "{step}: {guide}");
        }
    }

    /// Defeat run: the settings template without `seal.socket` fails the check above.
    #[test]
    fn defeat_run_settings_without_the_seal_socket_fail_the_remote_seal_check() {
        let cut = CRED.replacen("  socket: __HOST_DIR__/ccsd/seal.sock\n", "", 1);
        assert_ne!(cut, CRED, "the template names seal.socket");
        assert_eq!(
            remote_seal_problems(&cred_settings(&cut), &scaffolded(DEPLOY_GUIDE)),
            ["the settings lack seal.socket"]
        );
    }

    /// Why the scaffold does not ship and verify CCSD's audit records so that its journal compacts (feature
    /// `ccsd-journal-compacts-on-a-melt-deployed-host`, ccsd ADR 0024), or nothing: the settings start the sink and
    /// the verifier before `core`, which gets `--audit-shipper` and `--receipt-issuer-key`. The guide makes the
    /// verifier's key, states the 60 s deadline, the off-host choice and its trade, and no longer says the journal is
    /// never compacted.
    fn audit_shipping_problems(cred: &Settings, guide: &str) -> Vec<String> {
        let mut problems = Vec::new();
        let at = |role: &str| cred.start.iter().position(|e| e.role == role);
        match (at("audit-sink"), at("audit-verifier"), at("core")) {
            (Some(sink), Some(verifier), Some(core)) if sink < verifier && verifier < core => {}
            order => problems.push(format!("the start order is {order:?}")),
        }
        let wanted: [(&str, &[&str]); 3] = [
            ("core", &["--audit-shipper", "--receipt-issuer-key"]),
            ("audit-sink", &["--dir", "--socket"]),
            (
                "audit-verifier",
                &[
                    "--serve",
                    "--sink",
                    "--core-socket",
                    "--core-uid",
                    "--seed-file",
                    "--key-id",
                ],
            ),
        ];
        for (role, flags) in wanted {
            let args = start_of(cred, role).map_or(&[][..], |e| &e.args);
            for flag in flags {
                if !args.iter().any(|a| a == flag) {
                    problems.push(format!("{role} lacks {flag}"));
                }
            }
        }
        if !guide.contains("melt cred ctl verifier-key create") {
            problems.push("no verifier-key create".to_string());
        }
        for (said, why) in [
            ("60 seconds", "the 60 s deadline"),
            ("code 22", "the refusal code of the deadline"),
            ("on the control host", "the off-host choice"),
            ("The trade:", "the trade of the off-host choice"),
            (
                "no retention guarantee against root",
                "the limit of the local sink",
            ),
        ] {
            if !guide.contains(said) {
                problems.push(format!("the guide does not state {why}"));
            }
        }
        for stale in ["never compacted", "No command compacts it"] {
            if guide.contains(stale) {
                problems.push(format!("the guide still says {stale:?}"));
            }
        }
        problems
    }

    /// Criterion 6 of `ccsd-journal-compacts-on-a-melt-deployed-host`: what `melt new` writes ships and verifies
    /// CCSD's audit records, so that its journal compacts.
    #[test]
    fn the_deploy_guide_ships_and_verifies_ccsds_audit_so_its_journal_compacts() {
        let guide = scaffolded(DEPLOY_GUIDE);
        assert_eq!(
            audit_shipping_problems(&cred_settings(CRED), &guide),
            Vec::<String>::new()
        );
    }

    /// Defeat run: the settings template without the pinned issuer key, and the guide with the old Limits line put
    /// back, each fail the check above.
    #[test]
    fn defeat_run_settings_without_the_pinned_issuer_key_fail_the_audit_shipping_check() {
        let guide = scaffolded(DEPLOY_GUIDE);
        let cut = CRED.replacen(
            ",\n      \"--receipt-issuer-key\", \"FILL-IN-RECEIPT-ISSUER-KEY\"",
            "",
            1,
        );
        assert_ne!(cut, CRED, "the template pins the issuer key");
        assert_eq!(
            audit_shipping_problems(&cred_settings(&cut), &guide),
            ["core lacks --receipt-issuer-key"]
        );
        let stale = format!("{guide}\nThe journal is never compacted.\n");
        assert!(audit_shipping_problems(&cred_settings(CRED), &stale)
            .iter()
            .any(|p| p.contains("never compacted")));
    }

    /// CCSD opens a store an unclean stop left only with a responder, so `core` gets the operator as one, and the
    /// guide names the command that confirms.
    #[test]
    fn core_gets_a_responder_and_the_guide_says_how_to_confirm() {
        let cred = cred_settings(CRED);
        let core = start_of(&cred, "core").unwrap();
        assert_eq!(core.args[..2], ["--responder", "1000"]);
        assert_eq!(cred.users_allow, [1000]);
        assert!(scaffolded(DEPLOY_GUIDE).contains("`melt cred ctl reconcile confirm`"));
    }

    /// `melt/docs/design/deploy.md`'s by-hand paragraph names the daemon's broker supervisor (ccsd ADR 0013).
    #[test]
    fn the_deploy_design_doc_names_the_daemon_broker_supervisor() {
        let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("../../docs/design/deploy.md");
        let doc = fs::read_to_string(&path).unwrap();
        assert!(
            !doc.contains("CCSD's daemon does not start or supervise a broker"),
            "{}",
            path.display()
        );
        let by_hand = doc
            .lines()
            .find(|l| l.starts_with("**What the operator still does by hand.**"))
            .expect("the by-hand paragraph");
        assert!(by_hand.contains("--pg-workload"), "{by_hand}");
        assert!(by_hand.contains("ADR 0013"), "{by_hand}");
    }

    /// A scratch dir with a name short enough that a host dir under it fits the socket limit.
    fn short_scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mn-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn words(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// Every host path of the generated specs starts with `--host-dir` (`docs/design/new.md`, "The host dir"), and the
    /// guide and the dev runbook name no root directory. Defeat run: restore the old `templates/deploy.yaml`.
    #[test]
    fn every_generated_host_path_is_under_the_host_dir() {
        let scratch = short_scratch("hp");
        let app = scratch.join("demo");
        fs::create_dir(&app).unwrap();
        let host = scratch.join("h").display().to_string();
        let args = words(&[
            "--adopt",
            app.to_str().unwrap(),
            "--name",
            "demo",
            "--host-dir",
            &host,
        ]);
        let code = crate::run_new(&args);
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", std::process::ExitCode::SUCCESS)
        );
        let read = |rel: &str| fs::read_to_string(app.join(rel)).unwrap();
        let under = |what: &str, path: &Path, prefix: &str| {
            assert!(
                path.to_str().unwrap().starts_with(prefix),
                "{what}: {} is not under {prefix}",
                path.display()
            );
        };
        let prefix = format!("{host}/");
        for rel in ["deploy/deploy.yaml", "deploy/database.yaml"] {
            let spec = Spec::parse(&read(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
            under(&format!("{rel} runtime.root"), &spec.root, &prefix);
            let mut seen = std::collections::BTreeSet::new();
            for w in workloads(&spec) {
                let at = |key: &str| format!("{rel} {} {key}", w.name);
                if let Some(layout) = &w.layout {
                    under(&at("layout"), layout, &prefix);
                    seen.insert("layout");
                }
                for (name, source) in &w.secrets {
                    let file = source.host_file().expect("a host file");
                    under(&at(&format!("secrets.{name}")), file, &prefix);
                    seen.insert("secrets");
                }
                for db in &w.databases {
                    match &db.credentials {
                        crate::deploy::DbCredentials::Broker { endpoint, .. } => {
                            under(&at("database endpoint"), endpoint, &prefix);
                            seen.insert("database");
                        }
                        other => panic!("{}: {other:?}", at("database")),
                    }
                }
                if let Some(melt_runtime::Probe::PostgresBroker { endpoint, .. }) =
                    w.health.as_ref().map(|h| &h.probe)
                {
                    under(&at("health broker"), endpoint, &prefix);
                    seen.insert("health");
                }
                if let Some(v) = &w.scram_verifier {
                    under(&at("ccsd_socket"), &v.ccsd_socket, &prefix);
                    seen.insert("ccsd_socket");
                }
            }
            // Each kind of path was there to check.
            let want: &[&str] = if rel == "deploy/deploy.yaml" {
                &["ccsd_socket", "database", "health", "layout", "secrets"]
            } else {
                &["ccsd_socket", "health"]
            };
            assert_eq!(seen.into_iter().collect::<Vec<_>>(), want, "{rel}");
        }
        // The dev spec as `melt dev` reads it, with the values it fills in.
        let dev = read("deploy/dev.yaml")
            .replace("@ROOT@", "/srv/run")
            .replace(
                "deployment: \"demo\"}",
                "deployment: \"demo\", registry: \"http://127.0.0.1:1\"}",
            )
            .replace(&"0".repeat(64), &"1".repeat(64));
        let dev = Spec::parse(&dev).unwrap_or_else(|e| panic!("deploy/dev.yaml: {e}"));
        assert_eq!(dev.services.len(), 1);
        under(
            "deploy/dev.yaml server layout",
            dev.services[0].layout.as_deref().expect("a layout"),
            &format!("{host}/dev/"),
        );
        for rel in ["docs/deploy.md", "runbooks/deployment-dev.yaml"] {
            let text = read(rel);
            for root in [
                "/etc/demo",
                "/srv/",
                "/var/lib/melt",
                "/var/lib/ccsd",
                "/var/tmp/",
            ] {
                assert!(!text.contains(root), "{rel} names {root}");
            }
            assert!(text.contains(&format!("{host}/dev")), "{rel}");
        }
        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn host_dir_refusals_name_the_reason() {
        let scratch = short_scratch("hr");
        let app = scratch.join("demo");
        fs::create_dir(&app).unwrap();
        let long = format!("/{}", "d".repeat(89));
        let socket = format!("{long}/ccsd/pg/init-superfield_analytics/.s.PGSQL.");
        let relative = host_dir(Some("rel/dir"), Some("/home/op"), "demo").unwrap_err();
        assert_eq!(relative, "--host-dir must be an absolute path");
        let too_long = host_dir(Some(&long), Some("/home/op"), "demo").unwrap_err();
        assert!(
            too_long.contains(&socket)
                && too_long.contains(&format!("is {} bytes", long.len() + 48))
                && too_long.contains("107"),
            "{too_long}"
        );
        for root in ["/", "//"] {
            assert_eq!(
                host_dir(Some(root), None, "demo").unwrap_err(),
                "--host-dir must name a directory below /"
            );
        }
        for bad in [
            " ", ":", "#", "'", "\"", "$", "`", ";", "&", "|", "*", "{", "}", ",", "\n", "\\",
        ] {
            let dir = format!("/h/a{bad}b");
            let error = host_dir(Some(&dir), None, "demo").unwrap_err();
            assert!(error.contains("may hold only"), "{dir:?}: {error}");
        }
        assert!(host_dir(None, Some("/home/a b"), "demo").is_err());
        for dir in ["rel/dir", long.as_str(), "/", "/h/a b"] {
            let fresh = format!("demo-refused-{}", std::process::id());
            for args in [
                words(&["--adopt", app.to_str().unwrap(), "--host-dir", dir]),
                words(&[&fresh, "--host-dir", dir]),
            ] {
                let code = crate::run_new(&args);
                assert_eq!(
                    format!("{code:?}"),
                    format!("{:?}", std::process::ExitCode::from(2)),
                    "{args:?}"
                );
            }
            assert_eq!(
                fs::read_dir(&app).unwrap().count(),
                0,
                "{dir}: wrote a file"
            );
            assert!(!Path::new(&fresh).exists(), "{dir}: made {fresh}");
        }
        // The longest socket path is exactly 107 bytes with a host dir of 59 bytes, and no longer.
        let fits = format!("/{}", "d".repeat(58));
        assert_eq!(host_dir(Some(&fits), None, "demo"), Ok(fits.clone()));
        assert!(host_dir(Some(&format!("{fits}d")), None, "demo").is_err());
        assert_eq!(
            host_dir(None, Some("/home/op/"), "demo"),
            Ok("/home/op/.local/state/melt/demo".into())
        );
        for home in [None, Some("op"), Some("")] {
            assert_eq!(
                host_dir(None, home, "demo").unwrap_err(),
                "HOME must be an absolute path; pass --host-dir"
            );
        }
        let _ = fs::remove_dir_all(&scratch);
    }
}
