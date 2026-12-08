//! Tests of `layer_cache` (feature `fastenv-registry-authorized-cache`).
//!
//! The authorization source here is a FIXTURE (`FixtureSource`). It copies the
//! decision order of `forge-oci` `Registry::describe` (revoked, expired,
//! authority, policy revision, repository, digest, reachability, verified
//! open). It is not ctl's code, because fastenv links no ctl crate. The live
//! source over the registry transport is `registry_source.rs`, tested by
//! `crates/fastenv/tests/registry_live_source.rs`; these tests keep the fixture
//! so the cache's own rules are tested without a socket. Evidence is
//! developer-host (advisory). No container, namespace launcher or
//! `fastenv serve` runs.

use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

// ---- scratch space -----------------------------------------------------------------

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
        let p = PathBuf::from(base).join(format!("fastenv-lc-{tag}-{}", unique()));
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = force_remove_tree(&self.0);
    }
}

// ---- archive builders -------------------------------------------------------------------

#[derive(Clone)]
enum It {
    Dir(&'static str),
    File(&'static str, &'static [u8], u32),
    Sym(&'static str, &'static str),
    Hard(&'static str, &'static str),
    /// name, type byte, link name, data
    Raw(&'static [u8], u8, &'static [u8], &'static [u8]),
}

fn raw_entry(
    b: &mut tar::Builder<Vec<u8>>,
    name: &[u8],
    ty: u8,
    link: &[u8],
    data: &[u8],
    mode: u32,
) {
    let mut h = tar::Header::new_gnu();
    {
        let o = h.as_old_mut();
        o.name[..name.len()].copy_from_slice(name);
        o.linkname[..link.len()].copy_from_slice(link);
    }
    h.set_size(data.len() as u64);
    h.set_mode(mode);
    h.set_entry_type(tar::EntryType::new(ty));
    h.set_cksum();
    b.append(&h, data).unwrap();
}

fn tar_of(items: &[It]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for it in items {
        match it {
            It::Dir(p) => raw_entry(&mut b, p.as_bytes(), b'5', b"", b"", 0o755),
            It::File(p, d, m) => raw_entry(&mut b, p.as_bytes(), b'0', b"", d, *m),
            It::Sym(p, t) => raw_entry(&mut b, p.as_bytes(), b'2', t.as_bytes(), b"", 0o777),
            It::Hard(p, t) => raw_entry(&mut b, p.as_bytes(), b'1', t.as_bytes(), b"", 0o644),
            It::Raw(n, ty, l, d) => raw_entry(&mut b, n, *ty, l, d, 0o644),
        }
    }
    b.into_inner().unwrap()
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn good_layer() -> Vec<u8> {
    gz(&tar_of(&[
        It::Dir("./"),
        It::Dir("app/"),
        It::File("app/run.sh", b"#!/bin/sh\necho hi\n", 0o755),
        It::File("app/data.txt", b"payload", 0o644),
        It::Sym("app/current", "data.txt"),
        It::Sym("app/up", "../app/data.txt"),
        It::Hard("app/data.link", "app/data.txt"),
        It::File("deep/er/file", b"x", 0o600),
    ]))
}

// ---- the fixture source --------------------------------------------------------------------------

#[derive(Default)]
struct Policy {
    revision: u64,
    revoked: BTreeSet<String>,
    authority_available: bool,
    reach: BTreeMap<String, BTreeSet<String>>,
}

struct FGrant {
    id: String,
    repos: BTreeSet<String>,
    expires_at: u64,
    offline_until: Option<u64>,
}

fn grant(id: &str, repos: &[&str]) -> FGrant {
    FGrant {
        id: id.into(),
        repos: repos.iter().map(|s| s.to_string()).collect(),
        expires_at: 1_000,
        offline_until: None,
    }
}

struct FixtureSource {
    /// The "node registry" blob store: `<dir>/blobs/sha256/<hex>`.
    dir: PathBuf,
    state: Mutex<Policy>,
    calls: AtomicUsize,
    /// digest asked -> bytes served instead (a source that lies).
    lie: Mutex<BTreeMap<String, Vec<u8>>>,
    io_error: Mutex<bool>,
    wrong_digest: Mutex<bool>,
}

impl FixtureSource {
    fn new(dir: &Path) -> Self {
        fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
        FixtureSource {
            dir: dir.to_path_buf(),
            state: Mutex::new(Policy {
                revision: 1,
                authority_available: true,
                ..Default::default()
            }),
            calls: AtomicUsize::new(0),
            lie: Mutex::new(BTreeMap::new()),
            io_error: Mutex::new(false),
            wrong_digest: Mutex::new(false),
        }
    }
    fn blob_path(&self, hex: &str) -> PathBuf {
        self.dir.join("blobs/sha256").join(hex)
    }
    fn add_blob(&self, bytes: &[u8]) -> String {
        let hex = hex::encode(Sha256::digest(bytes));
        fs::write(self.blob_path(&hex), bytes).unwrap();
        format!("sha256:{hex}")
    }
    fn reach(&self, repo: &str, digest: &str) {
        self.state
            .lock()
            .unwrap()
            .reach
            .entry(repo.into())
            .or_default()
            .insert(digest.into());
    }
    fn unreach_all(&self) {
        let mut p = self.state.lock().unwrap();
        p.reach.clear();
        p.revision += 1;
    }
    fn revision(&self) -> u64 {
        self.state.lock().unwrap().revision
    }
    fn revoke(&self, id: &str) {
        let mut p = self.state.lock().unwrap();
        p.revoked.insert(id.into());
        p.revision += 1;
    }
    fn set_authority(&self, up: bool) {
        let mut p = self.state.lock().unwrap();
        p.authority_available = up;
        p.revision += 1;
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl DescriptorSource for FixtureSource {
    type Grant = FGrant;
    fn describe(
        &self,
        g: &FGrant,
        req: &SourceRequest<'_>,
        now: u64,
    ) -> Result<Described, SourceRefusal> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if *self.io_error.lock().unwrap() {
            return Err(SourceRefusal::Other("registry transport down".into()));
        }
        let p = self.state.lock().unwrap();
        if p.revoked.contains(&g.id) {
            return Err(SourceRefusal::GrantRevoked);
        }
        if now >= g.expires_at {
            return Err(SourceRefusal::GrantExpired);
        }
        if !p.authority_available && !g.offline_until.is_some_and(|t| now < t) {
            return Err(SourceRefusal::AuthorityUnavailable);
        }
        if req.policy_revision != p.revision {
            return Err(SourceRefusal::StalePolicy {
                current: p.revision,
            });
        }
        if !g.repos.contains(req.repository) {
            return Err(SourceRefusal::RepositoryNotGranted);
        }
        let hex = parse_digest(req.digest).ok_or(SourceRefusal::MalformedDigest)?;
        let reachable = p
            .reach
            .get(req.repository)
            .is_some_and(|s| s.contains(req.digest));
        if !reachable {
            return Err(SourceRefusal::NotFound);
        }
        let digest = if *self.wrong_digest.lock().unwrap() {
            format!("sha256:{}", "0".repeat(64))
        } else {
            req.digest.to_string()
        };
        if let Some(bytes) = self.lie.lock().unwrap().get(req.digest) {
            let tmp = self.dir.join(format!("lie-{}", unique()));
            fs::write(&tmp, bytes).unwrap();
            let file = File::open(&tmp).unwrap();
            return Ok(Described {
                digest,
                size: bytes.len() as u64,
                file,
            });
        }
        let path = self.blob_path(hex);
        let bytes = fs::read(&path).map_err(|_| SourceRefusal::NotFound)?;
        if hex::encode(Sha256::digest(&bytes)) != hex {
            return Err(SourceRefusal::Corrupt);
        }
        let file = File::open(&path).map_err(|e| SourceRefusal::Other(e.to_string()))?;
        Ok(Described {
            digest,
            size: bytes.len() as u64,
            file,
        })
    }
}

// ---- the world ---------------------------------------------------------------------------------------

const REPO: &str = "acme/render";

struct World {
    tmp: Tmp,
    src: FixtureSource,
    cache: LayerCache,
}

impl World {
    fn new(tag: &str) -> World {
        let tmp = Tmp::new(tag);
        let src = FixtureSource::new(&tmp.0.join("registry"));
        let cache = LayerCache::open(tmp.0.join("cache")).unwrap();
        World { tmp, src, cache }
    }
    /// A blob stored and reachable under `REPO`.
    fn layer(&self, bytes: &[u8]) -> String {
        let d = self.src.add_blob(bytes);
        self.src.reach(REPO, &d);
        d
    }
    fn launch(&self, g: &FGrant, digest: &str) -> Res<PinnedLayer> {
        self.launch_as(g, REPO, digest, "inc-1", lim())
    }
    fn launch_as(
        &self,
        g: &FGrant,
        repo: &str,
        digest: &str,
        holder: &str,
        limits: ExpansionLimits,
    ) -> Res<PinnedLayer> {
        self.cache.launch(
            &self.src,
            g,
            &LaunchRequest {
                principal: "principal-a",
                holder,
                repository: repo,
                digest,
                policy_revision: self.src.revision(),
                limits,
            },
            10,
        )
    }
    fn cache_dir(&self, sub: &str) -> PathBuf {
        self.cache.root().join(sub)
    }
    fn count(&self, sub: &str) -> usize {
        fs::read_dir(self.cache_dir(sub)).unwrap().count()
    }
    /// Nothing published, staged, pinned or trashed.
    fn assert_untouched(&self) {
        for d in ["trees", "manifests", "pins", "staging"] {
            assert_eq!(self.count(d), 0, "{d} must be empty");
        }
    }
}

fn lim() -> ExpansionLimits {
    ExpansionLimits {
        max_bytes: 1 << 20,
        max_files: 1000,
        max_time: Duration::from_secs(20),
    }
}

fn hex_of(digest: &str) -> &str {
    digest.strip_prefix("sha256:").unwrap()
}

fn refusal(r: Res<PinnedLayer>) -> CacheRefusal {
    r.expect_err("must be refused")
}

// ---- authorized pull and warm reuse --------------------------------------------------------------------

#[test]
fn an_authorized_launch_expands_the_layer_read_only_and_pins_it() {
    let w = World::new("ok");
    let d = w.layer(&good_layer());
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    assert_eq!(p.kind(), PinKind::Live);
    assert_eq!(p.digest(), d);
    let t = p.tree();
    assert_eq!(fs::read(t.join("app/data.txt")).unwrap(), b"payload");
    assert_eq!(fs::read(t.join("app/data.link")).unwrap(), b"payload");
    assert_eq!(
        fs::read_link(t.join("app/current")).unwrap(),
        Path::new("data.txt")
    );
    assert_eq!(fs::read(t.join("app/current")).unwrap(), b"payload");
    let mode = |p: &str| {
        fs::symlink_metadata(t.join(p))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    };
    assert_eq!(mode("app/run.sh"), 0o555);
    assert_eq!(mode("app/data.txt"), 0o444);
    assert_eq!(mode("app"), 0o555);
    assert_eq!(mode(""), 0o555);
    // The tree is immutable to a plain write.
    assert!(File::create(t.join("app/new")).is_err());
    assert!(OpenOptions::new()
        .write(true)
        .open(t.join("app/data.txt"))
        .is_err());
    // The pin exists before the launch returned.
    let pins = w.cache.pins_of(&d).unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(
        (pins[0].holder.as_str(), pins[0].principal.as_str()),
        ("inc-1", "principal-a")
    );
    assert_eq!(w.count("staging"), 0);
    w.cache.recheck(&p).unwrap();
}

#[test]
fn a_warm_hit_asks_the_source_again_every_time() {
    let w = World::new("warm");
    let d = w.layer(&good_layer());
    let g = grant("g1", &[REPO]);
    w.launch(&g, &d).unwrap();
    assert_eq!(w.src.calls(), 1);
    w.launch_as(&g, REPO, &d, "inc-2", lim()).unwrap();
    w.launch_as(&g, REPO, &d, "inc-3", lim()).unwrap();
    assert_eq!(w.src.calls(), 3, "a cache hit must still be authorized");
    assert_eq!(w.cache.pins_of(&d).unwrap().len(), 3);
}

#[test]
fn a_warm_hit_by_an_ungranted_repository_or_a_changed_policy_is_refused() {
    let w = World::new("warm-deny");
    let d = w.layer(&good_layer());
    w.launch(&grant("g1", &[REPO]), &d).unwrap();
    let before = w.count("pins");
    // A grant for another repository, though the tree is cached.
    let e = refusal(w.launch(&grant("g2", &["other/repo"]), &d));
    assert_eq!(e, CacheRefusal::Source(SourceRefusal::RepositoryNotGranted));
    let g4 = grant("g4", &["fourth/repo"]);
    let e = refusal(w.launch_as(&g4, "fourth/repo", &d, "x", lim()));
    assert_eq!(e, CacheRefusal::Source(SourceRefusal::NotFound));
    // Reachability removed after the tree was cached: refused, tree stays.
    w.src.unreach_all();
    let e = refusal(w.launch(&grant("g1", &[REPO]), &d));
    assert_eq!(e, CacheRefusal::Source(SourceRefusal::NotFound));
    assert!(w.cache.tree_dir(hex_of(&d)).is_dir());
    assert_eq!(w.count("pins"), before, "a refusal must not leave a pin");
    assert_eq!(w.cache.pins_of(&d).unwrap().len(), 1);
}

#[test]
fn an_unauthorized_digest_that_is_in_the_store_is_refused_and_touches_nothing() {
    let w = World::new("unauth");
    // Present in the node store, reachable under no repository.
    let secret = w.src.add_blob(&good_layer());
    let e = refusal(w.launch(&grant("g1", &[REPO]), &secret));
    assert_eq!(e, CacheRefusal::Source(SourceRefusal::NotFound));
    assert_eq!(e.name(), "not-found");
    // Reachable only under another tenant's repository.
    w.src.reach("tenant-b/app", &secret);
    let e = refusal(w.launch(&grant("g1", &[REPO]), &secret));
    assert_eq!(e, CacheRefusal::Source(SourceRefusal::NotFound));
    w.assert_untouched();
}

#[test]
fn a_blob_path_is_never_a_digest_and_never_reaches_the_source() {
    let w = World::new("blobpath");
    let d = w.layer(&good_layer());
    let hex = hex_of(&d).to_string();
    let abs = w.src.blob_path(&hex).display().to_string();
    let attempts = vec![
        format!("sha256:../../blobs/sha256/{hex}"),
        format!("sha256:{abs}"),
        abs.clone(),
        format!("blobs/sha256/{hex}"),
        format!("/blobs/sha256/{hex}"),
        hex.clone(),
        format!("sha256:{}", hex.to_uppercase()),
        format!("sha256:{hex}/"),
        format!("sha256:{hex}\0"),
        format!("sha256:{hex}/../{hex}"),
        format!("sha256:{}", &hex[..63]),
        format!("sha256:{hex}0"),
        "sha256:%2e%2e".to_string(),
        format!("file://{abs}"),
        String::new(),
    ];
    for a in &attempts {
        let e = refusal(w.launch(&grant("g1", &[REPO]), a));
        assert_eq!(e, CacheRefusal::MalformedDigest, "{a:?}");
    }
    assert_eq!(
        w.src.calls(),
        0,
        "a malformed digest must not reach the source"
    );
    w.assert_untouched();
}

#[test]
fn the_cache_exposes_a_tree_and_never_a_path_into_the_blob_store() {
    let w = World::new("noblobpath");
    let d = w.layer(&good_layer());
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    assert!(p.tree().starts_with(w.cache.root().join("trees")));
    assert!(!p.tree().starts_with(&w.src.dir));
    // Nothing under the cache is a link, hard or soft, into the blob store.
    let blob = w.src.blob_path(hex_of(&d));
    let blob_ino = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&blob).unwrap());
    fn walk(dir: &Path, f: &mut dyn FnMut(&Path)) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            f(&p);
            if fs::symlink_metadata(&p).unwrap().is_dir() {
                walk(&p, f);
            }
        }
    }
    walk(w.cache.root(), &mut |p| {
        let m = fs::symlink_metadata(p).unwrap();
        if m.file_type().is_symlink() {
            let t = fs::read_link(p).unwrap();
            assert!(
                !t.starts_with(&w.src.dir),
                "{} -> {}",
                p.display(),
                t.display()
            );
        }
        assert_ne!(
            std::os::unix::fs::MetadataExt::ino(&m),
            blob_ino,
            "{}",
            p.display()
        );
    });
    // The pin record names no blob path either.
    let rec = serde_json::to_string(&w.cache.pins_of(&d).unwrap()).unwrap();
    assert!(!rec.contains("blobs/sha256"));
}

#[test]
fn revocation_expiry_and_stale_policy_are_refused_on_cold_and_warm() {
    let w = World::new("revoke");
    let d = w.layer(&good_layer());
    let g = grant("g1", &[REPO]);
    w.launch(&g, &d).unwrap();
    // Stale policy revision.
    let e = w.cache.launch(
        &w.src,
        &g,
        &LaunchRequest {
            principal: "p",
            holder: "h",
            repository: REPO,
            digest: &d,
            policy_revision: 999,
            limits: lim(),
        },
        10,
    );
    assert!(matches!(
        e.unwrap_err(),
        CacheRefusal::Source(SourceRefusal::StalePolicy { .. })
    ));
    // Expired.
    let e = w.cache.launch(
        &w.src,
        &g,
        &LaunchRequest {
            principal: "p",
            holder: "h",
            repository: REPO,
            digest: &d,
            policy_revision: w.src.revision(),
            limits: lim(),
        },
        1_000,
    );
    assert_eq!(
        e.unwrap_err(),
        CacheRefusal::Source(SourceRefusal::GrantExpired)
    );
    // Revoked: immediate.
    w.src.revoke("g1");
    assert_eq!(
        refusal(w.launch(&g, &d)),
        CacheRefusal::Source(SourceRefusal::GrantRevoked)
    );
    // A different grant still works.
    w.launch(&grant("g2", &[REPO]), &d).unwrap();
    assert_eq!(w.cache.pins_of(&d).unwrap().len(), 2);
}

#[test]
fn offline_reuse_needs_an_unexpired_explicit_authorization() {
    let w = World::new("offline");
    let d = w.layer(&good_layer());
    let plain = grant("plain", &[REPO]);
    let mut off = grant("off", &[REPO]);
    off.offline_until = Some(500);
    w.launch(&plain, &d).unwrap();
    w.src.set_authority(false);
    // A cached tree is not permission.
    assert_eq!(
        refusal(w.launch(&plain, &d)),
        CacheRefusal::Source(SourceRefusal::AuthorityUnavailable)
    );
    w.launch(&off, &d).unwrap();
    // Past the offline window.
    let past = w.cache.launch(
        &w.src,
        &off,
        &LaunchRequest {
            principal: "p",
            holder: "h",
            repository: REPO,
            digest: &d,
            policy_revision: w.src.revision(),
            limits: lim(),
        },
        500,
    );
    assert_eq!(
        past.unwrap_err(),
        CacheRefusal::Source(SourceRefusal::AuthorityUnavailable)
    );
    // A revocation recorded locally wins offline.
    w.src.revoke("off");
    assert_eq!(
        refusal(w.launch(&off, &d)),
        CacheRefusal::Source(SourceRefusal::GrantRevoked)
    );
}

#[test]
fn an_unavailable_source_fails_closed_and_leaves_no_pin() {
    let w = World::new("sourcedown");
    let d = w.layer(&good_layer());
    let g = grant("g1", &[REPO]);
    w.launch(&g, &d).unwrap();
    *w.src.io_error.lock().unwrap() = true;
    let e = refusal(w.launch(&g, &d));
    assert_eq!(e.name(), "source-error");
    assert_eq!(w.cache.pins_of(&d).unwrap().len(), 1);
}

#[test]
fn a_source_that_answers_for_another_digest_is_refused() {
    let w = World::new("wrongdigest");
    let d = w.layer(&good_layer());
    *w.src.wrong_digest.lock().unwrap() = true;
    assert_eq!(
        refusal(w.launch(&grant("g1", &[REPO]), &d)),
        CacheRefusal::SourceDigestMismatch
    );
    w.assert_untouched();
}

#[test]
fn a_source_that_serves_bytes_not_matching_the_digest_publishes_nothing() {
    let w = World::new("lie");
    let d = w.layer(&good_layer());
    // Same shape, other content: a valid layer under the wrong digest.
    let other = gz(&tar_of(&[It::File("evil", b"evil", 0o755)]));
    w.src.lie.lock().unwrap().insert(d.clone(), other);
    assert_eq!(
        refusal(w.launch(&grant("g1", &[REPO]), &d)),
        CacheRefusal::BlobDigestMismatch
    );
    w.assert_untouched();
    // Trailing bytes after a valid archive are part of the digest too.
    let mut padded = good_layer();
    padded.extend_from_slice(b"trailing");
    w.src.lie.lock().unwrap().insert(d.clone(), padded);
    assert_eq!(
        refusal(w.launch(&grant("g1", &[REPO]), &d)),
        CacheRefusal::BlobDigestMismatch
    );
    w.assert_untouched();
}

#[test]
fn a_plain_uncompressed_layer_expands_too() {
    let w = World::new("plain");
    let d = w.layer(&tar_of(&[It::File("a.txt", b"plain", 0o644)]));
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    assert_eq!(fs::read(p.tree().join("a.txt")).unwrap(), b"plain");
}

#[test]
fn a_pax_path_record_names_the_expanded_file() {
    // `melt image build` writes a PAX `path` record for a path a ustar header cannot hold (over 255 bytes), with a
    // placeholder in the ustar header. The expanded file must be at the record's full path.
    let mut long = String::from("app/web/docs");
    while long.len() < 280 {
        long.push_str("/Parceria");
    }
    let long = format!("{long}/{}", "z".repeat(299 - long.len()));
    assert_eq!(long.len(), 300);
    let mut b = tar::Builder::new(Vec::new());
    b.append_pax_extensions([("path", long.as_bytes())])
        .unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_path("placeholder").unwrap();
    h.set_mode(0o644);
    h.set_size(7);
    h.set_entry_type(tar::EntryType::Regular);
    h.set_cksum();
    b.append(&h, &b"payload"[..]).unwrap();
    let w = World::new("pax");
    let d = w.layer(&gz(&b.into_inner().unwrap()));
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    assert_eq!(fs::read(p.tree().join(&long)).unwrap(), b"payload");
    assert!(!p.tree().join("placeholder").exists());
}

#[test]
fn a_holder_that_is_empty_is_refused_before_the_source_is_asked() {
    let w = World::new("holder");
    let d = w.layer(&good_layer());
    let e = refusal(w.launch_as(&grant("g1", &[REPO]), REPO, &d, "", lim()));
    assert_eq!(e, CacheRefusal::HolderInvalid);
    assert_eq!(w.src.calls(), 0);
}

// ---- tampered tree --------------------------------------------------------------------------------------

fn writable(p: &Path) {
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn every_kind_of_tampering_with_a_published_tree_is_refused_on_reuse() {
    type Tamper = fn(&Path, &Path);
    let cases: Vec<(&str, Tamper)> = vec![
        ("file content", |t, _| {
            let f = t.join("app/data.txt");
            writable(&f);
            fs::write(&f, b"PAYLOAD").unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o444)).unwrap();
        }),
        ("extra file", |t, _| {
            writable(&t.join("app"));
            fs::write(t.join("app/extra"), b"x").unwrap();
            fs::set_permissions(t.join("app"), fs::Permissions::from_mode(0o555)).unwrap();
        }),
        ("deleted file", |t, _| {
            writable(&t.join("app"));
            fs::remove_file(t.join("app/data.txt")).unwrap();
            fs::set_permissions(t.join("app"), fs::Permissions::from_mode(0o555)).unwrap();
        }),
        ("file replaced by symlink", |t, _| {
            writable(&t.join("app"));
            fs::remove_file(t.join("app/data.txt")).unwrap();
            symlink("/etc/passwd", t.join("app/data.txt")).unwrap();
            fs::set_permissions(t.join("app"), fs::Permissions::from_mode(0o555)).unwrap();
        }),
        ("mode only", |t, _| {
            fs::set_permissions(t.join("app/data.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        }),
        ("exec bit added", |t, _| {
            fs::set_permissions(t.join("app/data.txt"), fs::Permissions::from_mode(0o555)).unwrap();
        }),
        ("symlink retargeted", |t, _| {
            writable(&t.join("app"));
            fs::remove_file(t.join("app/current")).unwrap();
            symlink("../deep/er/file", t.join("app/current")).unwrap();
            fs::set_permissions(t.join("app"), fs::Permissions::from_mode(0o555)).unwrap();
        }),
        ("tree root made writable", |t, _| writable(t)),
        ("manifest deleted", |_, m| fs::remove_file(m).unwrap()),
        ("manifest edited", |_, m| {
            let s = fs::read_to_string(m)
                .unwrap()
                .replacen("payload", "PAYLOAD", 1);
            let s = s.replacen("\"bytes\":", "\"bytesx\":", 1);
            fs::write(m, s).unwrap();
        }),
        ("manifest garbage", |_, m| {
            fs::write(m, b"not json").unwrap()
        }),
    ];
    for (name, tamper) in cases {
        let w = World::new("tamper");
        let d = w.layer(&good_layer());
        let g = grant("g1", &[REPO]);
        let first = w.launch(&g, &d).unwrap();
        w.cache.release(&first).unwrap();
        let hex = hex_of(&d);
        tamper(&w.cache.tree_dir(hex), &w.cache.manifest_path(hex));
        let e = refusal(w.launch(&g, &d));
        assert_eq!(e.name(), "tree-integrity", "{name}: {e:?}");
        assert!(
            w.cache.pins_of(&d).unwrap().is_empty(),
            "{name}: a refused launch must not keep a pin"
        );
    }
}

#[test]
fn recheck_catches_tampering_after_the_launch() {
    let w = World::new("recheck");
    let d = w.layer(&good_layer());
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    w.cache.recheck(&p).unwrap();
    let f = p.tree().join("app/data.txt");
    writable(&f);
    fs::write(&f, b"changed").unwrap();
    assert_eq!(w.cache.recheck(&p).unwrap_err().name(), "tree-integrity");
}

// ---- expansion bounds -------------------------------------------------------------------------------------

#[test]
fn a_decompression_bomb_is_stopped_by_the_byte_bound() {
    let w = World::new("bomb");
    let zeros = vec![0u8; 8 << 20];
    let bomb = gz(&tar_of(&[It::File(
        "big",
        Box::leak(zeros.into_boxed_slice()),
        0o644,
    )]));
    assert!(bomb.len() < 64 << 10, "the bomb must be small on the wire");
    let d = w.layer(&bomb);
    let tight = ExpansionLimits {
        max_bytes: 64 << 10,
        ..lim()
    };
    let e = refusal(w.launch_as(&grant("g1", &[REPO]), REPO, &d, "h", tight));
    assert_eq!(e, CacheRefusal::ExpansionExceeded("bytes"));
    w.assert_untouched();
}

#[test]
fn an_entry_that_claims_a_huge_size_is_stopped_before_it_is_read() {
    let w = World::new("hugeclaim");
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.as_old_mut().name[..4].copy_from_slice(b"huge");
    h.set_size(1 << 40);
    h.set_mode(0o644);
    h.set_entry_type(tar::EntryType::Regular);
    h.set_cksum();
    b.append(&h, std::io::empty()).unwrap();
    let d = w.layer(&gz(&b.into_inner().unwrap()));
    let tight = ExpansionLimits {
        max_bytes: 1 << 20,
        ..lim()
    };
    let e = refusal(w.launch_as(&grant("g1", &[REPO]), REPO, &d, "h", tight));
    assert_eq!(e, CacheRefusal::ExpansionExceeded("bytes"));
    w.assert_untouched();
}

#[test]
fn too_many_files_and_too_much_time_are_stopped() {
    let w = World::new("files");
    let mut b = tar::Builder::new(Vec::new());
    for i in 0..200 {
        let name = format!("d/f{i}");
        raw_entry(&mut b, name.as_bytes(), b'0', b"", b"x", 0o644);
    }
    let d = w.layer(&gz(&b.into_inner().unwrap()));
    let few = ExpansionLimits {
        max_files: 50,
        ..lim()
    };
    let e = refusal(w.launch_as(&grant("g1", &[REPO]), REPO, &d, "h", few));
    assert_eq!(e, CacheRefusal::ExpansionExceeded("files"));
    w.assert_untouched();

    let slow = ExpansionLimits {
        max_time: Duration::ZERO,
        ..lim()
    };
    let e = refusal(w.launch_as(&grant("g1", &[REPO]), REPO, &d, "h", slow));
    assert_eq!(e, CacheRefusal::ExpansionExceeded("time"));
    w.assert_untouched();
}

#[test]
fn the_bounds_apply_again_for_a_digest_known_elsewhere() {
    // A tree already cached from a generous run does not exempt a later
    // request: the later request is still authorized and verified. A cold
    // extraction under a tight bound is refused even though the same digest
    // was expanded earlier in a different cache.
    let w = World::new("bounds-again");
    let d = w.layer(&good_layer());
    let tight = ExpansionLimits {
        max_files: 2,
        ..lim()
    };
    let e = refusal(w.launch_as(&grant("g1", &[REPO]), REPO, &d, "h", tight));
    assert_eq!(e, CacheRefusal::ExpansionExceeded("files"));
    w.assert_untouched();
    // Under the generous bound it publishes.
    w.launch(&grant("g1", &[REPO]), &d).unwrap();
}

// ---- safe unpack ------------------------------------------------------------------------------------------------

#[test]
fn hostile_archives_are_refused_by_name_and_write_nothing() {
    let long = Box::leak("a".repeat(5000).into_boxed_str());
    let deep = Box::leak("d/".repeat(70).into_boxed_str());
    let deep_file: &'static str = Box::leak(format!("{deep}f").into_boxed_str());
    let cases: Vec<(&str, Vec<It>, &str)> = vec![
        (
            "dotdot",
            vec![It::Raw(b"../evil", b'0', b"", b"x")],
            "unsafe-path",
        ),
        (
            "nested dotdot",
            vec![It::Raw(b"a/../../evil", b'0', b"", b"x")],
            "unsafe-path",
        ),
        (
            "absolute",
            vec![It::Raw(b"/etc/evil", b'0', b"", b"x")],
            "unsafe-path",
        ),
        (
            "absolute dir",
            vec![It::Raw(b"/tmp/", b'5', b"", b"")],
            "unsafe-path",
        ),
        (
            "absolute symlink that climbs after a name",
            vec![It::Sym("x", "/etc/../..")],
            "unsafe-path",
        ),
        (
            "symlink up from root",
            vec![It::Sym("x", "../..")],
            "unsafe-path",
        ),
        (
            "symlink one up from root",
            vec![It::Sym("x", "..")],
            "unsafe-path",
        ),
        (
            "symlink up too far",
            vec![It::Dir("a/"), It::Sym("a/x", "../../y")],
            "unsafe-path",
        ),
        (
            "chained link escape",
            vec![
                It::Dir("a/"),
                It::Dir("a/b/"),
                It::Dir("c/"),
                It::Sym("a/b/X", "../../c"),
                It::Sym("L", "a/b/X/../.."),
            ],
            "unsafe-path",
        ),
        (
            "write through a symlink",
            vec![
                It::Dir("sub/"),
                It::Sym("link", "sub"),
                It::File("link/f", b"x", 0o644),
            ],
            "unsafe-path",
        ),
        (
            "mkdir through a symlink",
            vec![It::Dir("sub/"), It::Sym("link", "sub"), It::Dir("link/d/")],
            "unsafe-path",
        ),
        (
            "hardlink to an absolute path",
            vec![It::Hard("h", "/etc/passwd")],
            "unsafe-path",
        ),
        (
            "hardlink to a missing file",
            vec![It::Hard("h", "missing")],
            "unsupported-entry",
        ),
        (
            "hardlink to a symlink",
            vec![It::Sym("s", "x"), It::Hard("h", "s")],
            "unsupported-entry",
        ),
        (
            "character device",
            vec![It::Raw(b"dev", b'3', b"", b"")],
            "unsupported-entry",
        ),
        (
            "block device",
            vec![It::Raw(b"dev", b'4', b"", b"")],
            "unsupported-entry",
        ),
        (
            "fifo",
            vec![It::Raw(b"pipe", b'6', b"", b"")],
            "unsupported-entry",
        ),
        (
            "whiteout",
            vec![It::File(".wh.gone", b"", 0o644)],
            "unsupported-entry",
        ),
        (
            "opaque whiteout",
            vec![It::Dir("a/"), It::File("a/.wh..wh..opq", b"", 0o644)],
            "unsupported-entry",
        ),
        (
            "duplicate file",
            vec![It::File("f", b"1", 0o644), It::File("f", b"2", 0o644)],
            "duplicate-entry",
        ),
        (
            "directory over file",
            vec![It::File("x", b"1", 0o644), It::Dir("x/")],
            "duplicate-entry",
        ),
        (
            "file over symlink",
            vec![It::Sym("x", "y"), It::File("x", b"1", 0o644)],
            "duplicate-entry",
        ),
        (
            "path too long",
            vec![It::File(long, b"x", 0o644)],
            "unsafe-path",
        ),
        (
            "path too deep",
            vec![It::File(deep_file, b"x", 0o644)],
            "unsafe-path",
        ),
    ];
    for (name, items, want) in cases {
        let w = World::new("hostile");
        let d = w.layer(&gz(&tar_of_long(&items)));
        let e = refusal(w.launch(&grant("g1", &[REPO]), &d));
        assert_eq!(e.name(), want, "{name}: {e:?}");
        w.assert_untouched();
        // Nothing escaped the cache directory.
        let siblings: Vec<_> = fs::read_dir(&w.tmp.0)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with("lie-"))
            .collect();
        assert_eq!(siblings.len(), 2, "{name}: {siblings:?}");
        assert!(!Path::new("/etc/evil").exists() && !Path::new("/tmp/evil").exists());
    }
}

/// Like `tar_of`, but a name too long for the old header goes through the
/// GNU long-name extension.
fn tar_of_long(items: &[It]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for it in items {
        match it {
            It::File(p, d, m) if p.len() >= 100 => {
                let mut h = tar::Header::new_gnu();
                h.set_size(d.len() as u64);
                h.set_mode(*m);
                h.set_entry_type(tar::EntryType::Regular);
                b.append_data(&mut h, p, *d).unwrap();
            }
            _ => {
                let one = tar_of(std::slice::from_ref(it));
                // Strip the two trailing zero blocks and append the raw records.
                let body = &one[..one.len() - 1024];
                let inner = b.get_mut();
                inner.extend_from_slice(body);
            }
        }
    }
    b.into_inner().unwrap()
}

#[test]
fn a_safe_link_that_climbs_inside_the_tree_is_accepted() {
    let w = World::new("safelink");
    let d = w.layer(&gz(&tar_of(&[
        It::Dir("a/"),
        It::Dir("a/b/"),
        It::File("a/t", b"t", 0o644),
        It::Sym("a/b/up", "../t"),
        It::Sym("a/b/dot", "./../t"),
        It::Sym("top", "a/t"),
    ])));
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    assert_eq!(fs::read(p.tree().join("a/b/up")).unwrap(), b"t");
    assert_eq!(fs::read(p.tree().join("top")).unwrap(), b"t");
}

// ---- atomic publication and concurrency ----------------------------------------------------------------------

#[test]
fn concurrent_cold_launches_publish_one_tree_and_pin_each() {
    let w = Arc::new(World::new("race"));
    let d = w.layer(&good_layer());
    let mut hs = Vec::new();
    for i in 0..8 {
        let (w, d) = (Arc::clone(&w), d.clone());
        hs.push(std::thread::spawn(move || {
            let g = grant("g1", &[REPO]);
            w.launch_as(&g, REPO, &d, &format!("inc-{i}"), lim())
                .unwrap()
        }));
    }
    let pins: Vec<PinnedLayer> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(pins.len(), 8);
    assert_eq!(w.count("trees"), 1);
    assert_eq!(w.count("manifests"), 1);
    assert_eq!(w.count("staging"), 0);
    assert_eq!(w.cache.pins_of(&d).unwrap().len(), 8);
    w.cache.verify_tree(hex_of(&d)).unwrap();
}

#[test]
fn a_staging_directory_of_a_dead_process_is_swept_at_open() {
    let w = World::new("sweep");
    let dead = w.cache_dir("staging").join("4194999-1-deadbeef");
    fs::create_dir_all(dead.join("tree/sub")).unwrap();
    fs::write(dead.join("tree/sub/f"), b"x").unwrap();
    fs::set_permissions(dead.join("tree/sub"), fs::Permissions::from_mode(0o555)).unwrap();
    let live = w
        .cache_dir("staging")
        .join(format!("{}-9-cafe", std::process::id()));
    fs::create_dir_all(&live).unwrap();
    let _again = LayerCache::open(w.cache.root()).unwrap();
    assert!(!dead.exists(), "a dead owner's staging must be swept");
    assert!(live.exists(), "a live owner's staging must be kept");
}

#[test]
fn a_tree_without_a_manifest_is_refused_not_trusted() {
    let w = World::new("nomanifest");
    let d = w.layer(&good_layer());
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    w.cache.release(&p).unwrap();
    fs::remove_file(w.cache.manifest_path(hex_of(&d))).unwrap();
    let e = refusal(w.launch(&grant("g1", &[REPO]), &d));
    assert_eq!(e.name(), "tree-integrity");
}

// ---- pins and GC ----------------------------------------------------------------------------------------------------

#[test]
fn live_prepared_rollback_and_retained_pins_each_keep_a_layer() {
    let w = World::new("pins");
    let d = w.layer(&good_layer());
    let g = grant("g1", &[REPO]);
    let mut live = w.launch(&g, &d).unwrap();
    let rollback = w
        .cache
        .retain(&live, "rollback:shop:1", PinKind::Rollback)
        .unwrap();
    let retained = w
        .cache
        .retain(&live, "volume:data-17", PinKind::Retained)
        .unwrap();
    w.cache.promote(&mut live, PinKind::Prepared).unwrap();
    let kinds: BTreeSet<_> = w
        .cache
        .pins_of(&d)
        .unwrap()
        .into_iter()
        .map(|p| format!("{:?}", p.kind))
        .collect();
    assert_eq!(
        kinds,
        ["Prepared", "Rollback", "Retained"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    );
    // Each pin alone keeps the layer.
    let r = w.cache.gc().unwrap();
    assert!(r.removed.is_empty());
    assert_eq!(r.kept_pinned, vec![hex_of(&d).to_string()]);
    w.cache.release(&live).unwrap();
    assert!(w.cache.gc().unwrap().removed.is_empty());
    w.cache.release(&rollback).unwrap();
    assert!(
        w.cache.gc().unwrap().removed.is_empty(),
        "retained volume still pins"
    );
    assert_eq!(w.cache.release_holder("volume:data-17").unwrap(), 1);
    let _ = retained;
    // Only now is it collectable, and it is fully gone.
    let r = w.cache.gc().unwrap();
    assert_eq!(r.removed, vec![hex_of(&d).to_string()]);
    w.assert_untouched();
    assert!(!w.cache.tree_dir(hex_of(&d)).exists());
}

#[test]
fn a_released_pin_cannot_be_used_to_take_another() {
    let w = World::new("stalepin");
    let d = w.layer(&good_layer());
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    w.cache.release(&p).unwrap();
    assert_eq!(
        w.cache.retain(&p, "h", PinKind::Rollback).unwrap_err(),
        CacheRefusal::PinLost
    );
    assert_eq!(w.cache.recheck(&p).unwrap_err(), CacheRefusal::PinLost);
}

#[test]
fn gc_deletes_a_layer_whose_directories_are_read_only() {
    let w = World::new("gcro");
    let d = w.layer(&good_layer());
    let p = w.launch(&grant("g1", &[REPO]), &d).unwrap();
    w.cache.release(&p).unwrap();
    let r = w.cache.gc().unwrap();
    assert_eq!(r.removed.len(), 1);
    w.assert_untouched();
}

fn world_with_two_layers(tag: &str) -> (World, String, String, PinnedLayer) {
    let w = World::new(tag);
    let kept = w.layer(&good_layer());
    let gone = w.layer(&gz(&tar_of(&[
        It::Dir("x/"),
        It::File("x/y", b"unpinned", 0o644),
    ])));
    let g = grant("g1", &[REPO]);
    let live = w.launch(&g, &kept).unwrap();
    let tmp = w.launch(&g, &gone).unwrap();
    w.cache.release(&tmp).unwrap();
    (w, kept, gone, live)
}

#[test]
fn a_crash_at_every_gc_step_recovers_without_touching_a_pinned_layer() {
    for step in [
        GcStep::AfterIntent,
        GcStep::AfterTrash,
        GcStep::MidRemove,
        GcStep::BeforeDone,
    ] {
        let (w, kept, gone, live) = world_with_two_layers("gccrash");
        let err = w.cache.gc_with_fault(Some(step)).unwrap_err();
        assert!(
            matches!(err, CacheRefusal::Io(ref m) if m.contains("injected")),
            "{step:?}"
        );
        // After the crash the tree is whole or absent, never half there.
        let tree = w.cache.tree_dir(hex_of(&gone));
        if tree.exists() {
            w.cache.verify_tree(hex_of(&gone)).unwrap();
            assert_eq!(step, GcStep::AfterIntent);
        }
        assert!(
            w.cache.journal_path().exists(),
            "{step:?}: intent must be journaled"
        );
        w.cache.recheck(&live).unwrap();

        // Restart.
        let again = LayerCache::open(w.cache.root()).unwrap();
        assert!(!again.tree_dir(hex_of(&gone)).exists(), "{step:?}");
        assert!(!again.manifest_path(hex_of(&gone)).exists(), "{step:?}");
        assert_eq!(
            w.count("trees"),
            1,
            "{step:?}: only the pinned layer is left"
        );
        assert!(
            !again.journal_path().exists(),
            "{step:?}: journal compacted"
        );
        // The pinned layer survived untouched and still verifies.
        again.recheck(&live).unwrap();
        assert_eq!(again.pins_of(&kept).unwrap().len(), 1);
        // The collected layer can be launched again from the source.
        let p = w.launch(&grant("g1", &[REPO]), &gone).unwrap();
        again.recheck(&p).unwrap();
    }
}

#[test]
fn a_pin_taken_after_a_crashed_gc_intent_wins_at_recovery() {
    let (w, _kept, gone, _live) = world_with_two_layers("gcpin");
    w.cache
        .gc_with_fault(Some(GcStep::AfterIntent))
        .unwrap_err();
    {
        let l = w.cache.lock().unwrap();
        w.cache
            .write_pin_locked(hex_of(&gone), "inc-late", "principal-a", PinKind::Live)
            .unwrap();
        drop(l);
    }
    let again = LayerCache::open(w.cache.root()).unwrap();
    assert!(
        again.tree_dir(hex_of(&gone)).is_dir(),
        "a pinned layer must survive recovery"
    );
    again.verify_tree(hex_of(&gone)).unwrap();
}

#[test]
fn a_gc_journal_that_cannot_be_read_refuses_the_open() {
    let w = World::new("gcjournal");
    let jp = w.cache.journal_path();
    fs::write(&jp, "garbage\n{\"op\":\"done\",\"layer\":\"x\"}\n").unwrap();
    let e = LayerCache::open(w.cache.root()).err().unwrap();
    assert_eq!(e.name(), "gc-journal-corrupt");
    fs::write(&jp, "{\"op\":\"explode\",\"layer\":\"x\"}\n").unwrap();
    assert_eq!(
        LayerCache::open(w.cache.root()).err().unwrap().name(),
        "gc-journal-corrupt"
    );
    // A torn final line is a write that never finished, not corruption.
    fs::write(&jp, "{\"op\":\"inte").unwrap();
    LayerCache::open(w.cache.root()).unwrap();
    assert!(!jp.exists());
}

#[test]
fn launches_racing_gc_never_lose_a_pinned_layer() {
    let w = Arc::new(World::new("stress"));
    let digests: Vec<String> = (0..3)
        .map(|i| {
            let body: &'static [u8] =
                Box::leak(format!("layer-{i}").into_bytes().into_boxed_slice());
            w.layer(&gz(&tar_of(&[It::Dir("d/"), It::File("d/f", body, 0o644)])))
        })
        .collect();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gc = {
        let (w, stop) = (Arc::clone(&w), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut runs = 0;
            while !stop.load(Ordering::SeqCst) {
                w.cache.gc().unwrap();
                runs += 1;
            }
            runs
        })
    };
    let mut hs = Vec::new();
    for t in 0..4 {
        let (w, digests) = (Arc::clone(&w), digests.clone());
        hs.push(std::thread::spawn(move || {
            let g = grant("g1", &[REPO]);
            for i in 0..40 {
                let d = &digests[(t + i) % digests.len()];
                let p = w
                    .launch_as(&g, REPO, d, &format!("inc-{t}-{i}"), lim())
                    .unwrap();
                // While pinned the layer is whole, whatever GC does.
                w.cache.recheck(&p).unwrap();
                std::thread::yield_now();
                w.cache.recheck(&p).unwrap();
                w.cache.release(&p).unwrap();
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    stop.store(true, Ordering::SeqCst);
    assert!(gc.join().unwrap() > 0);
    w.cache.gc().unwrap();
    w.assert_untouched();
}

// ---- defeat runs ------------------------------------------------------------------------------------------------------

/// Defeat run: reuse the cached tree without asking the source. The ungranted
/// caller then launches a layer it may not have. The real path refuses it.
#[test]
fn defeat_run_warm_cache_without_authorization_launches_a_forbidden_layer() {
    let mut w = World::new("defeat-auth");
    let d = w.layer(&good_layer());
    w.launch(&grant("owner", &[REPO]), &d).unwrap();
    let intruder = grant("intruder", &["someone/else"]);

    // The real path.
    assert_eq!(
        refusal(w.launch(&intruder, &d)),
        CacheRefusal::Source(SourceRefusal::RepositoryNotGranted)
    );

    // With the warm-cache authorization removed the same request is served.
    w.cache.faults.skip_auth_on_warm = true;
    let forbidden = w.launch(&intruder, &d);
    assert!(
        forbidden.is_ok(),
        "the defeat fixture must show the bypass launches the forbidden layer"
    );
    // So the assertions of the real tests above are what stop it.
}

/// Defeat run: launch without taking a pin. GC then deletes the active layer.
/// The real path keeps it.
#[test]
fn defeat_run_without_pinning_gc_deletes_the_active_layer() {
    let mut w = World::new("defeat-pin");
    let d = w.layer(&good_layer());
    let g = grant("g1", &[REPO]);

    // The real path: pinned, so GC keeps it.
    let ok = w.launch(&g, &d).unwrap();
    w.cache.gc().unwrap();
    w.cache.recheck(&ok).unwrap();
    w.cache.release(&ok).unwrap();
    w.cache.gc().unwrap();
    w.assert_untouched();

    // Pinning bypassed: the launch succeeds, GC removes the tree under it.
    w.cache.faults.skip_pin = true;
    let active = w.launch(&g, &d).unwrap();
    assert!(active.tree().is_dir());
    w.cache.gc().unwrap();
    assert!(
        !active.tree().exists(),
        "the defeat fixture must show GC deleting an active layer"
    );
    assert_eq!(w.cache.recheck(&active).unwrap_err(), CacheRefusal::PinLost);
}

// ---- an image's layers merged into one tree ------------------------------------------------------

/// `extract_image` over the layers built from `items`, bottom first, into a fresh directory.
fn merge(layers: &[Vec<It>], max_files: u64, max_bytes: u64) -> (Tmp, Result<(), CacheRefusal>) {
    let tmp = Tmp::new("merge");
    let tree = tmp.0.join("tree");
    fs::create_dir(&tree).unwrap();
    let mut blobs = BTreeMap::new();
    let mut order = Vec::new();
    for l in layers {
        let b = gz(&tar_of(l));
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&b)));
        order.push(ImageLayer {
            digest: digest.clone(),
            size: b.len() as u64,
        });
        blobs.insert(digest, b);
    }
    let limits = ExpansionLimits {
        max_bytes,
        max_files,
        max_time: Duration::from_secs(30),
    };
    let deadline = Instant::now() + limits.max_time;
    let r = extract_image(&order, &limits, deadline, &tree, |l| {
        Ok(Box::new(io::Cursor::new(blobs[&l.digest].clone())))
    });
    (tmp, r)
}

#[test]
fn later_layers_replace_and_white_out_the_layers_below() {
    let lower = vec![
        It::Dir("a/"),
        It::File("a/keep", b"k", 0o644),
        It::File("a/gone", b"g", 0o644),
        It::Dir("opq/"),
        It::File("opq/old", b"o", 0o644),
        It::Dir("opq/sub/"),
        It::File("opq/sub/old", b"o", 0o644),
        It::Dir("d/"),
        It::File("d/inner", b"i", 0o644),
        It::File("f", b"1", 0o644),
        It::Sym("s", "f"),
    ];
    let upper = vec![
        It::File("a/.wh.gone", b"", 0o644),
        It::File("a/.wh.never-there", b"", 0o644),
        It::File("nowhere/.wh.x", b"", 0o644),
        // An opaque marker after a same-layer entry spares that entry.
        It::File("opq/sub/new", b"n", 0o644),
        It::File("opq/.wh..wh..opq", b"", 0o644),
        It::File("d", b"now a file", 0o644),
        It::Dir("f/"),
        It::File("s", b"now a file", 0o644),
    ];
    let (tmp, r) = merge(&[lower, upper], 1_000, 1 << 20);
    r.unwrap();
    let t = tmp.0.join("tree");
    assert!(t.join("a/keep").is_file());
    assert!(!t.join("a/gone").exists());
    assert!(!t.join("nowhere").exists());
    assert!(t.join("opq/sub/new").is_file());
    assert!(!t.join("opq/old").exists() && !t.join("opq/sub/old").exists());
    assert_eq!(fs::read(t.join("d")).unwrap(), b"now a file");
    assert!(t.join("f").is_dir());
    assert!(fs::symlink_metadata(t.join("s")).unwrap().is_file());
    for m in ["proc", "dev", "tmp"] {
        assert!(t.join(m).is_dir(), "{m}");
    }
}

#[test]
fn a_mount_point_the_image_holds_is_left_as_it_is() {
    let (tmp, r) = merge(
        &[vec![It::Dir("tmp/"), It::File("tmp/keep", b"k", 0o644)]],
        100,
        1 << 20,
    );
    r.unwrap();
    assert!(tmp.0.join("tree/tmp/keep").is_file());
}

#[test]
fn a_launcher_mount_point_that_is_not_a_directory_is_refused() {
    let cases: Vec<(&str, Vec<It>, &str)> = vec![
        ("proc", vec![It::Sym("proc", "/x")], "proc"),
        ("tmp", vec![It::File("tmp", b"a file", 0o644)], "tmp"),
        ("dev", vec![It::Sym("dev", "elsewhere")], "dev"),
    ];
    for (name, layer, mount) in cases {
        let (_tmp, r) = merge(&[layer], 100, 1 << 20);
        let e = r.unwrap_err();
        assert_eq!(e.name(), "unsafe-path", "{name}: {e:?}");
        assert_eq!(
            e,
            CacheRefusal::UnsafePath(format!("launcher mount point {mount} is not a directory"))
        );
    }
}

#[test]
fn a_hostile_upper_layer_is_refused_by_name() {
    let lower = || {
        vec![
            It::Dir("sub/"),
            It::File("sub/f", b"f", 0o644),
            It::Sym("l", "sub"),
        ]
    };
    let marker = |p| vec![It::File(p, b"", 0o644)];
    let cases: Vec<(&str, Vec<It>, &str)> = vec![
        ("empty whiteout", marker("sub/.wh."), "unsupported-entry"),
        ("whiteout of dot", marker("sub/.wh.."), "unsupported-entry"),
        (
            "whiteout of dotdot",
            marker("sub/.wh..."),
            "unsupported-entry",
        ),
        ("aufs metadata", marker(".wh..wh.plnk"), "unsupported-entry"),
        ("whiteout through a link", marker("l/.wh.f"), "unsafe-path"),
        (
            "opaque through a link",
            marker("l/.wh..wh..opq"),
            "unsafe-path",
        ),
        ("write through a link", marker("l/g"), "unsafe-path"),
        (
            "duplicate in one layer",
            vec![
                It::File("sub/f", b"1", 0o644),
                It::File("sub/f", b"2", 0o644),
            ],
            "duplicate-entry",
        ),
        (
            "hardlink into a lower layer",
            vec![It::Hard("h", "sub/f")],
            "unsupported-entry",
        ),
        (
            "absolute link above the root",
            vec![It::Sym("abs", "/../somewhere")],
            "unsafe-path",
        ),
    ];
    for (name, upper, want) in cases {
        let (_tmp, r) = merge(&[lower(), upper], 100, 1 << 20);
        let e = r.unwrap_err();
        assert_eq!(e.name(), want, "{name}: {e:?}");
    }
}

/// A reader that counts what was taken from it.
struct Counted(io::Cursor<Vec<u8>>, Arc<AtomicUsize>);

impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.fetch_add(n, Ordering::SeqCst);
        Ok(n)
    }
}

/// Empty gzip members decode to nothing, so no read above the decoder returns between them. The
/// time bound is checked under the decoder: the expansion stops with most of the layer unread.
#[test]
fn many_empty_gzip_members_are_stopped_by_the_time_bound() {
    let blob = gz(b"").repeat(200_000);
    let layer = ImageLayer {
        digest: format!("sha256:{}", hex::encode(Sha256::digest(&blob))),
        size: blob.len() as u64,
    };
    let tmp = Tmp::new("members");
    let limits = ExpansionLimits {
        max_bytes: 1 << 20,
        max_files: 100,
        max_time: Duration::from_millis(5),
    };
    let taken = Arc::new(AtomicUsize::new(0));
    let r = extract_image(
        &[layer],
        &limits,
        Instant::now() + limits.max_time,
        &tmp.0,
        |_| {
            Ok(Box::new(Counted(
                io::Cursor::new(blob.clone()),
                Arc::clone(&taken),
            )))
        },
    );
    assert_eq!(r.unwrap_err(), CacheRefusal::ExpansionExceeded("time"));
    let taken = taken.load(Ordering::SeqCst);
    assert!(
        taken < blob.len() / 2,
        "{taken} of {} bytes were read past the deadline",
        blob.len()
    );
}

#[test]
fn the_expansion_bounds_cover_every_layer_together() {
    const BIG: &[u8] = &[7u8; 600];
    let one = |n| vec![It::File(n, BIG, 0o644)];
    let (_t, r) = merge(&[one("a"), one("b")], 100, 1_000);
    assert_eq!(r.unwrap_err(), CacheRefusal::ExpansionExceeded("bytes"));
    let (_t, r) = merge(&[one("a"), one("b")], 1, 1 << 20);
    assert_eq!(r.unwrap_err(), CacheRefusal::ExpansionExceeded("files"));
}

/// An absolute target is written relative to the tree root, so it names the same file in the job and cannot leave
/// the tree on the host (feature `melt-deploy-imports-upstream-images-into-node-registry`).
#[test]
fn an_absolute_link_target_becomes_relative_to_the_tree_root() {
    let layer = vec![
        It::Dir("usr/"),
        It::Dir("usr/bin/"),
        It::Dir("etc/"),
        It::Dir("etc/alternatives/"),
        It::File("etc/alternatives/awk", b"the awk", 0o755),
        It::Sym("usr/bin/awk", "/etc/alternatives/awk"),
        It::Sym("top", "//etc/alternatives/awk"),
        It::Sym("usr/bin/root", "/"),
    ];
    let (tmp, r) = merge(&[layer], 100, 1 << 20);
    r.unwrap();
    let tree = tmp.0.join("tree");
    let link = |p: &str| fs::read_link(tree.join(p)).unwrap();
    assert_eq!(link("usr/bin/awk"), Path::new("../../etc/alternatives/awk"));
    assert_eq!(link("top"), Path::new("etc/alternatives/awk"));
    assert_eq!(link("usr/bin/root"), Path::new("../../"));
    assert_eq!(fs::read(tree.join("usr/bin/awk")).unwrap(), b"the awk");
    assert_eq!(fs::read(tree.join("top")).unwrap(), b"the awk");
}

#[test]
fn a_rewritten_link_keeps_every_other_archive_rule() {
    let cases: Vec<(&str, It, &str)> = vec![
        (
            "dotdot after a name",
            It::Sym("a/x", "/etc/../shadow"),
            "unsafe-path",
        ),
        ("dotdot at the root", It::Sym("a/x", "/.."), "unsafe-path"),
        (
            "dotdot above the root",
            It::Sym("a/x", "/./../etc"),
            "unsafe-path",
        ),
        ("the root from the root", It::Sym("x", "/"), "unsafe-path"),
        ("empty target", It::Sym("a/x", ""), "unsafe-path"),
        (
            "character device",
            It::Raw(b"dev/null", b'3', b"", b""),
            "unsupported-entry",
        ),
        (
            "block device",
            It::Raw(b"dev/sda", b'4', b"", b""),
            "unsupported-entry",
        ),
        (
            "fifo",
            It::Raw(b"a/pipe", b'6', b"", b""),
            "unsupported-entry",
        ),
        (
            "hardlink to an absolute path",
            It::Hard("h", "/etc/passwd"),
            "unsafe-path",
        ),
    ];
    for (name, entry, want) in cases {
        let (_tmp, r) = merge(&[vec![It::Dir("a/"), entry]], 100, 1 << 20);
        let e = r.unwrap_err();
        assert_eq!(e.name(), want, "{name}: {e:?}");
    }
}
