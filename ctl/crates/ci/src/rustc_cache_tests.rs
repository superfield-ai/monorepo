use super::*;

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "forge-rustc-provision-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A 64-bit ELF header with `phnum` program headers of type `types`.
fn elf(types: &[u32]) -> Vec<u8> {
    let mut b = vec![0u8; 64 + 56 * types.len()];
    b[..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
    b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
    b[0x38..0x3a].copy_from_slice(&(types.len() as u16).to_le_bytes());
    for (i, t) in types.iter().enumerate() {
        b[64 + i * 56..68 + i * 56].copy_from_slice(&t.to_le_bytes());
    }
    b
}

#[test]
fn an_elf_with_an_interpreter_is_dynamic_and_one_without_is_static() {
    assert_eq!(elf_is_static(&elf(&[6, 3, 1])), Some(false));
    assert_eq!(elf_is_static(&elf(&[6, 1, 2])), Some(true));
    assert_eq!(elf_is_static(b"#!/bin/sh\necho hi\n"), None);
    // This test executable is a normal dynamically linked build.
    let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(elf_is_static(&me), Some(false));
}

#[test]
fn the_version_line_splits_into_version_and_sha() {
    assert_eq!(
        parse_version("forge-rustc-cache 0.3.0 (3b3f383)\n"),
        Some(("0.3.0".to_string(), "3b3f383".to_string()))
    );
    assert_eq!(parse_version("forgectl 0.3.0 (3b3f383)"), None);
}

#[test]
fn no_installed_wrapper_is_refused_by_name() {
    let dir = scratch("missing");
    let err = resolve(&dir).unwrap_err();
    assert!(err.contains("ci.rustc_cache"), "{err}");
    assert!(err.contains("no forge-rustc-cache is installed"), "{err}");
    assert!(err.contains(&dir.display().to_string()), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dynamically_linked_wrapper_is_refused_by_name() {
    let dir = scratch("dynamic");
    std::fs::copy(std::env::current_exe().unwrap(), dir.join(WRAPPER_NAME)).unwrap();
    let err = resolve(&dir).unwrap_err();
    assert!(err.contains("dynamically linked"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn wrapper() -> Wrapper {
    Wrapper {
        path: PathBuf::from("/opt/x/forge-rustc-cache"),
        version: "0.3.0".into(),
        sha: "abc1234".into(),
    }
}

#[test]
fn provisioning_mounts_the_host_store_read_only_and_writes_to_the_ci_store() {
    let root = scratch("provision");
    let store = root.join("home-cache/forge-rustc-cache");
    std::fs::create_dir_all(&store).unwrap();
    let mut sandbox = SandboxConfig::default();
    let mut cache = Vec::new();
    let p = provision(
        &wrapper(),
        Some(&store),
        false,
        &root,
        &mut sandbox,
        &mut cache,
    )
    .unwrap();
    let a = sandbox.docker_args.join(" ");
    assert!(
        a.contains(&format!(
            "-v /opt/x/forge-rustc-cache:{CONTAINER_WRAPPER}:ro"
        )),
        "{a}"
    );
    assert!(
        a.contains(&format!(
            "-v {}:{CONTAINER_EVENTS_DIR}",
            p.events_dir.display()
        )),
        "{a}"
    );
    // The host store goes in read-only, at its own path, named to the
    // wrapper as the store it only reads.
    assert!(
        a.contains(&format!("-v {}:{HOST_STORE_PATH}:ro", store.display())),
        "{a}"
    );
    assert!(
        a.contains(&format!(
            "-e FORGE_RUSTC_CACHE_READ_ONLY_DIR={HOST_STORE_PATH}"
        )),
        "{a}"
    );
    assert_eq!(p.host_store, format!("mounted {}", store.display()));
    // Nothing writable in the container is the host store.
    let host = store.display().to_string();
    assert!(
        sandbox
            .docker_args
            .iter()
            .filter(|v| v.starts_with(&format!("{host}:")))
            .all(|v| v.ends_with(":ro")),
        "{a}"
    );
    assert!(
        a.contains(&format!("-e RUSTC_WRAPPER={CONTAINER_WRAPPER}")),
        "{a}"
    );
    assert!(
        a.contains(&format!("-e FORGE_RUSTC_CACHE_DIR={STORE_PATH}")),
        "{a}"
    );
    assert!(a.contains("-e FORGE_RUSTC_CACHE_EVENTS="), "{a}");
    // The writable store is flowd's cache mount, never a host path.
    assert_eq!(cache.len(), 1);
    assert_eq!(cache[0].name, STORE_MOUNT_NAME);
    assert_eq!(cache[0].paths, vec![STORE_PATH.to_string()]);
    assert!(!cache[0].ephemeral && !cache[0].read_only);
    // A project that already declares the CI store keeps its own entry.
    let mut cache = vec![CacheMount {
        name: "mine".into(),
        key: String::new(),
        paths: vec![STORE_PATH.into()],
        ephemeral: false,
        read_only: false,
    }];
    provision(
        &wrapper(),
        Some(&store),
        false,
        &root,
        &mut SandboxConfig::default(),
        &mut cache,
    )
    .unwrap();
    assert_eq!(cache.len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_privileged_container_never_gets_the_host_store() {
    let root = scratch("privileged");
    let store = root.join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut sandbox = SandboxConfig::default();
    let mut cache = Vec::new();
    let p = provision(
        &wrapper(),
        Some(&store),
        true,
        &root,
        &mut sandbox,
        &mut cache,
    )
    .unwrap();
    let a = sandbox.docker_args.join(" ");
    assert!(!a.contains(&store.display().to_string()), "{a}");
    assert!(!a.contains("FORGE_RUSTC_CACHE_READ_ONLY_DIR"), "{a}");
    assert!(p.host_store.starts_with("skipped: "), "{}", p.host_store);
    assert!(p.host_store.contains("privileged"), "{}", p.host_store);
    // The run still caches, into its own store.
    assert_eq!(cache.len(), 1);
    assert!(runs_privileged(&["nested_containers".into()], &[]));
    assert!(runs_privileged(&[], &["--privileged".into()]));
    assert!(!runs_privileged(&["network".into()], &["--cpus=4".into()]));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_missing_host_store_is_skipped_and_never_created() {
    let root = scratch("missing-store");
    let store = root.join("none");
    let mut sandbox = SandboxConfig::default();
    let p = provision(
        &wrapper(),
        Some(&store),
        false,
        &root,
        &mut sandbox,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(p.host_store.starts_with("skipped: "), "{}", p.host_store);
    assert!(!store.exists(), "the host store is the host's to create");
    let p = provision(
        &wrapper(),
        None,
        false,
        &root,
        &mut sandbox,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(p.host_store.starts_with("skipped: "), "{}", p.host_store);
    let _ = std::fs::remove_dir_all(&root);
}

/// No project's CI reads another user's store: one this uid does not own
/// is left out. `/` is root's, and these tests do not run as root.
#[test]
fn a_store_another_user_owns_is_not_mounted() {
    use std::os::unix::fs::MetadataExt;
    let me = std::fs::metadata("/proc/self").unwrap().uid();
    if me == 0 {
        return;
    }
    let err = host_store_mountable(Path::new("/"), false).unwrap_err();
    assert!(err.contains("owned by uid 0"), "{err}");
}

#[test]
fn a_project_cache_at_the_host_store_path_is_refused_by_name() {
    let root = scratch("provision-clash");
    let store = root.join("store");
    let mut cache = vec![CacheMount {
        name: "mine".into(),
        key: String::new(),
        paths: vec![HOST_STORE_PATH.into()],
        ephemeral: false,
        read_only: false,
    }];
    let mut sandbox = SandboxConfig::default();
    let err = provision(
        &wrapper(),
        Some(&store),
        false,
        &root,
        &mut sandbox,
        &mut cache,
    )
    .unwrap_err();
    assert!(err.contains(HOST_STORE_PATH), "{err}");
    assert!(sandbox.docker_args.is_empty(), "a refusal mounts nothing");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn collect_counts_hits_and_misses_and_removes_the_events_dir() {
    let root = scratch("collect");
    let dir = root.join("run");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(EVENTS_FILE),
        "hit\ta\t10\nmiss\tb\t3\nhit\tc\t1\t9\tread-only\npass\tquery\t-\n",
    )
    .unwrap();
    let p = Provisioned {
        events_dir: dir.clone(),
        host_store: "mounted /h".into(),
    };
    let r = collect(&wrapper(), &p);
    assert_eq!(
        r,
        Report {
            version: "0.3.0".into(),
            sha: "abc1234".into(),
            hits: 2,
            host_hits: 1,
            misses: 1,
            host_store: "mounted /h".into(),
        }
    );
    assert!(!dir.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_forgectl_in_a_cargo_target_dir_finds_the_static_build_beside_it() {
    let root = scratch("target-layout");
    let release = root.join("release");
    let built = root.join(STATIC_TARGET).join("release");
    std::fs::create_dir_all(&release).unwrap();
    std::fs::create_dir_all(&built).unwrap();
    // A dynamic stand-in: found at the static build's path, then refused
    // for being dynamic, which names the path it found.
    std::fs::copy(std::env::current_exe().unwrap(), built.join(WRAPPER_NAME)).unwrap();
    let err = resolve(&release).unwrap_err();
    assert!(err.contains("dynamically linked"), "{err}");
    assert!(err.contains(STATIC_TARGET), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}
