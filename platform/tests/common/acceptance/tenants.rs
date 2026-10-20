//! The cross-tenant denial scenario: two agents in two tenants reach only their own repositories, against any
//! Platform [`Target`]. The local test and the `melt deploy` edge run the same steps. The scenario starts its own
//! CCSD daemon to enroll agents through `sf`, and reads the database only to check what the registry recorded.

use std::path::{Path, PathBuf};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::Value;

use super::super::ccsd::Ccsd;
use super::{sf_command, Reply, Target};

/// One agent: its own browser pairing, claimed by `sf pair` through CCSD.
pub struct Agent {
    pub state: PathBuf,
    pub token: String,
    pub agent_id: String,
    pub tenant: String,
}

/// A bootstrap-minted token with the repository scopes, under the subject `sub`.
pub fn mint(t: &Target, sub: &str) -> String {
    t.mint(sub, &["repo:create", "git:read", "git:write"])
}

/// A browser pairing URL for a fresh browser key. `sf pair` and `sf recover` claim it.
pub fn browser_pairing(t: &Target) -> String {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let body = serde_json::json!({ "public_key": URL_SAFE_NO_PAD.encode(raw) });
    let r = t.call("POST", "/v1/pairings", None, Some(&body));
    assert_eq!(r.status, 201, "{}", r.text());
    r.json()["pairing_url"].as_str().unwrap().to_string()
}

/// `POST /v1/repos` as `token`. `owner: None` lets the server supply the caller's tenant.
pub fn create(t: &Target, token: &str, owner: Option<&str>, name: &str) -> Reply {
    let mut doc = serde_json::json!({ "name": name });
    if let Some(o) = owner {
        doc["owner"] = o.into();
    }
    t.call("POST", "/v1/repos", Some(token), Some(&doc))
}

/// `GET /v1/me` as `token`, which must succeed.
pub fn me(t: &Target, token: &str) -> Value {
    let r = t.call("GET", "/v1/me", Some(token), None);
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

/// `sf` with the target's authority, its CCSD socket, and its state file. Returns stdout, and must succeed.
pub fn sf_ok(t: &Target, sf: &Path, socket: &Path, state: &Path, args: &[&str]) -> String {
    let out = sf_command(t, sf, socket, state)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sf {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The bearer token in an `sf` state file.
pub fn token_of(state: &Path) -> String {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    doc["token"].as_str().unwrap().to_string()
}

/// Enroll one agent through `sf pair` and `sf whoami`, with its state under `home/tag`.
pub fn enroll(t: &Target, sf: &Path, ccsd: &Ccsd, home: &Path, tag: &str) -> Agent {
    let state = home.join(tag).join("session.json");
    let pairing = browser_pairing(t);
    sf_ok(t, sf, &ccsd.socket, &state, &["pair", &pairing]);
    let token = token_of(&state);
    let who: Value =
        serde_json::from_str(sf_ok(t, sf, &ccsd.socket, &state, &["whoami"]).trim()).unwrap();
    let tenant = who["tenant_id"].as_str().expect("whoami names the tenant");
    assert!(uuid::Uuid::parse_str(tenant).is_ok(), "{tenant}");
    Agent {
        agent_id: who["agent_id"].as_str().unwrap().to_string(),
        tenant: tenant.to_string(),
        state,
        token,
    }
}

/// Make a fresh local repository in `dir` holding one commit of `README.md` with `text`, and push it to `url`.
pub fn push_new(t: &Target, token: &str, url: &str, dir: &Path, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    t.git_ok(None, dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), text).unwrap();
    t.git_ok(None, dir, &["add", "README.md"]);
    t.git_ok(None, dir, &["commit", "-qm", text]);
    t.git_ok(Some(token), dir, &["push", "-q", url, "HEAD:main"]);
}

/// Clone `url` into `dir` and return its README.
pub fn fetch(t: &Target, token: &str, url: &str, dir: &Path) -> String {
    let parent = dir.parent().unwrap();
    t.git_ok(
        Some(token),
        parent,
        &["clone", "-q", url, dir.to_str().unwrap()],
    );
    std::fs::read_to_string(dir.join("README.md")).unwrap()
}

/// Both Git advertisement routes, plus a direct pack POST, for a repository path.
fn git_probes(owner: &str, name: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "GET",
            format!("/git/{owner}/{name}.git/info/refs?service=git-upload-pack"),
        ),
        (
            "GET",
            format!("/git/{owner}/{name}.git/info/refs?service=git-receive-pack"),
        ),
        ("POST", format!("/git/{owner}/{name}.git/git-upload-pack")),
        ("POST", format!("/git/{owner}/{name}.git/git-receive-pack")),
    ]
}

/// Every probe of `owner/name` with `token` answers 404, the same status and body as a name that does not exist
/// under the same owner.
pub fn assert_hidden(t: &Target, token: &str, owner: &str, name: &str) {
    let missing = format!("missing-{}", uuid::Uuid::new_v4().simple());
    for ((method, path), (_, absent)) in git_probes(owner, name)
        .into_iter()
        .zip(git_probes(owner, &missing))
    {
        let r = t.call(method, &path, Some(token), None);
        assert_eq!(r.status, 404, "{method} {path}: {}", r.text());
        let a = t.call(method, &absent, Some(token), None);
        assert_eq!(
            a.status, r.status,
            "{method} {path} differs from a missing repository"
        );
        assert_eq!(
            a.headers, r.headers,
            "{method} {path} differs from a missing repository"
        );
        assert_eq!(
            a.body, r.body,
            "{method} {path} differs from a missing repository"
        );
    }
}

/// How many repositories `owner` holds, read from the Platform's database.
pub fn repo_count(t: &Target, owner: &str) -> usize {
    t.db()
        .connect()
        .query(
            "select count(*)::text from repos where owner = $1",
            &[Some(owner)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

/// Two agents in two tenants reach only their own repositories. Every cross-tenant create, push, and fetch
/// answers the same 404 as a repository that does not exist. `sf` state and throwaway Git repositories go under
/// `scratch`. The scenario starts its own CCSD daemon, so the caller needs only the Platform and `sf`.
pub fn cross_tenant_denial(t: &Target, sf: &Path, scratch: &Path) {
    let ccsd = Ccsd::start();
    let a = enroll(t, sf, &ccsd, scratch, "a");
    let b = enroll(t, sf, &ccsd, scratch, "b");
    assert_ne!(a.tenant, b.tenant, "each first claim makes its own tenant");
    assert_eq!(me(t, &a.token)["tenant_id"], a.tenant.as_str());

    // Each creates its own repository. The same name in two tenants is two repositories.
    let r = create(t, &a.token, None, "app");
    assert_eq!(r.status, 201, "{}", r.text());
    let doc = r.json();
    assert_eq!(doc["owner"], a.tenant.as_str());
    assert_eq!(
        doc["git_path"],
        format!("/git/{}/app.git", a.tenant).as_str()
    );
    let r = create(t, &b.token, Some(&b.tenant), "app");
    assert_eq!(r.status, 201, "{}", r.text());
    let r = create(t, &a.token, None, "app");
    assert_eq!(r.status, 409, "a name is unique within its tenant");

    // Each pushes and fetches its own repository.
    let url_a = t.git_url(&a.tenant, "app");
    let url_b = t.git_url(&b.tenant, "app");
    push_new(t, &a.token, &url_a, &scratch.join("push-a"), "from a");
    push_new(t, &b.token, &url_b, &scratch.join("push-b"), "from b");
    assert_eq!(
        fetch(t, &a.token, &url_a, &scratch.join("fetch-a")),
        "from a"
    );
    assert_eq!(
        fetch(t, &b.token, &url_b, &scratch.join("fetch-b")),
        "from b"
    );

    // Cross-tenant create: 404 whether or not the name exists there, with the same answer, and nothing made.
    let taken = create(t, &a.token, Some(&b.tenant), "app");
    assert_eq!(taken.status, 404, "{}", taken.text());
    let fresh = create(t, &a.token, Some(&b.tenant), "fresh");
    assert_eq!(fresh.status, 404, "{}", fresh.text());
    assert_eq!(
        taken.body, fresh.body,
        "a cross-tenant create reveals nothing"
    );
    assert_eq!(repo_count(t, &b.tenant), 1);
    // An owner that is no tenant at all answers the same.
    let nobody = create(t, &a.token, Some(&uuid::Uuid::new_v4().to_string()), "app");
    assert_eq!(nobody.status, 404);
    assert_eq!(nobody.body, taken.body);

    // Cross-tenant fetch and push, over raw HTTP: every route is the same 404 as a missing repository.
    assert_hidden(t, &a.token, &b.tenant, "app");
    assert_hidden(t, &b.token, &a.tenant, "app");

    // And through the real git client: clone and push both fail, and B's repository is unchanged.
    let steal = scratch.join("steal");
    let out = t.git(
        Some(&a.token),
        scratch,
        &["clone", "-q", &url_b, steal.to_str().unwrap()],
    );
    assert!(!out.status.success(), "a cross-tenant clone succeeded");
    let local_a = scratch.join("push-a");
    std::fs::write(local_a.join("README.md"), "overwritten by a").unwrap();
    t.git_ok(None, &local_a, &["commit", "-qam", "evil"]);
    let out = t.git(
        Some(&a.token),
        &local_a,
        &["push", "-q", "-f", &url_b, "HEAD:main"],
    );
    assert!(!out.status.success(), "a cross-tenant push succeeded");
    assert_eq!(
        fetch(t, &b.token, &url_b, &scratch.join("fetch-b2")),
        "from b"
    );

    // No path or name addresses another tenant's repository: case changes, dot segments, encodings, and
    // extra segments are refused too.
    let upper = b.tenant.to_ascii_uppercase();
    for path in [
        format!("/git/{upper}/app.git/info/refs?service=git-upload-pack"),
        format!(
            "/git/{}/../{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!(
            "/git/{}/%2e%2e/{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!(
            "/git/{}%2f..%2f{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!(
            "/git/{}/app.git/../../{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!("/git/{}/app/info/refs?service=git-upload-pack", b.tenant),
        format!(
            "/git//{}/app.git/info/refs?service=git-upload-pack",
            b.tenant
        ),
    ] {
        let r = t.call("GET", &path, Some(&a.token), None);
        assert_eq!(r.status, 404, "{path}: {}", r.text());
        let text = r.text();
        assert!(
            !text.contains("from b") && !text.contains("refs/heads"),
            "{text}"
        );
    }
    assert_eq!(create(t, &a.token, Some(&upper), "app").status, 404);
    assert_eq!(
        create(t, &a.token, Some(&format!("{}/x", b.tenant)), "app").status,
        400
    );

    // The development space and the tenants never meet. A bootstrap-minted token creates under a plain
    // owner, cannot name a tenant even by its agent's ID, and an agent cannot reach the development space.
    let dev = mint(t, "ops");
    let r = create(t, &dev, Some("acme"), "dev");
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(create(t, &dev, Some(&a.tenant), "dev").status, 404);
    assert_eq!(
        create(t, &dev, None, "dev").status,
        400,
        "a development token must name an owner"
    );
    assert_hidden(t, &dev, &a.tenant, "app");
    let posing = mint(t, &a.agent_id);
    assert_hidden(t, &posing, &a.tenant, "app");
    assert_hidden(t, &a.token, "acme", "dev");
    assert_eq!(create(t, &a.token, Some("acme"), "other").status, 404);
    assert_eq!(repo_count(t, &a.tenant), 1);
}
