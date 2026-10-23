use super::*;
use crate::cache::CacheMount;
use crate::config::CiSection;

const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn section(prefetch: Vec<PrefetchEntry>) -> CiSection {
    CiSection {
        sandbox: vec!["docker".into()],
        cache: vec![CacheMount {
            name: "deps".into(),
            key: "v1".into(),
            paths: vec!["/deps".into()],
            ..Default::default()
        }],
        prefetch,
        ..Default::default()
    }
}

fn crates() -> PrefetchEntry {
    PrefetchEntry {
        run: "cargo fetch --locked".into(),
        cache: vec!["deps".into()],
        crates: "Cargo.lock".into(),
        ..Default::default()
    }
}

#[test]
fn a_valid_prefetch_list_loads() {
    let image = PrefetchEntry {
        run: "pull".into(),
        cache: vec!["deps".into()],
        image: format!("ghcr.io/a/b@sha256:{HEX}"),
        manifest: "/deps/m.json".into(),
        ..Default::default()
    };
    let toolchain = PrefetchEntry {
        run: "get".into(),
        cache: vec!["deps".into()],
        toolchain: "/deps/tc.tar".into(),
        sha256: HEX.into(),
        ..Default::default()
    };
    validate(&section(vec![crates(), image, toolchain])).unwrap();
}

#[test]
fn prefetch_without_a_declared_backend_is_refused() {
    let mut ci = section(vec![crates()]);
    ci.sandbox.clear();
    assert!(validate(&ci).unwrap_err().contains("declared CI backend"));
}

#[test]
fn a_networked_job_is_refused_alongside_prefetch() {
    let mut ci = section(vec![crates()]);
    ci.capabilities = vec!["network".into()];
    assert!(validate(&ci).unwrap_err().contains("only networked phase"));
}

#[test]
fn an_image_tag_is_refused() {
    let entry = PrefetchEntry {
        run: "pull".into(),
        cache: vec!["deps".into()],
        image: "ghcr.io/a/b:latest".into(),
        manifest: "/deps/m.json".into(),
        ..Default::default()
    };
    assert!(validate(&section(vec![entry]))
        .unwrap_err()
        .contains("not pinned by digest"));
}

#[test]
fn crates_without_locked_and_paths_outside_a_cache_are_refused() {
    let mut loose = crates();
    loose.run = "cargo fetch".into();
    assert!(validate(&section(vec![loose]))
        .unwrap_err()
        .contains("--locked"));
    let outside = PrefetchEntry {
        run: "get".into(),
        cache: vec!["deps".into()],
        toolchain: "/opt/tc.tar".into(),
        sha256: HEX.into(),
        ..Default::default()
    };
    assert!(validate(&section(vec![outside]))
        .unwrap_err()
        .contains("not under one of its caches"));
    let mut unknown = crates();
    unknown.cache = vec!["nope".into()];
    assert!(validate(&section(vec![unknown]))
        .unwrap_err()
        .contains("does not declare"));
    let mut two = crates();
    two.toolchain = "/deps/x".into();
    assert!(validate(&section(vec![two]))
        .unwrap_err()
        .contains("exactly one"));
}

#[test]
fn a_record_without_prefetch_serializes_to_nothing() {
    let empty = serde_json::to_string(&PrefetchRecord::default()).unwrap();
    assert_eq!(empty, "{}");
    assert_eq!(
        pinned_digest(&format!("a@sha256:{}", HEX.to_uppercase())).as_deref(),
        Some(HEX)
    );
}

#[test]
fn a_committed_prefetch_list_parses_and_an_unknown_key_is_refused() {
    let yaml = |extra: &str| {
        format!(
            "ci:\n  command: cargo test\n  sandbox: [docker]\n  image: 'a@sha256:{HEX}'\n  \
             cache:\n    - {{name: deps, key: v1, paths: [/deps]}}\n  prefetch:\n    - run: \
             cargo fetch --locked\n      cache: [deps]\n      crates: Cargo.lock\n{extra}"
        )
    };
    let parsed = crate::config::ProjectConfig::parse(&yaml("")).unwrap();
    assert_eq!(parsed.ci.prefetch, vec![crates()]);
    let err = crate::config::ProjectConfig::parse(&yaml("      verify: yes\n")).unwrap_err();
    assert!(err.contains("verify"), "{err}");
}
