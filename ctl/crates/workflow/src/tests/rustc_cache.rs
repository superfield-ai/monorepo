    // `rustc-cache-provided-by-forgectl`, end to end through `run_ci`, a real
    // in-process flowd and real containers. `include!`d into the same module
    // as tests/sync.rs, whose helpers (`repo_with_worktree`, `feature`,
    // `lock_cwd`, `test_flowd_no_grants`) it uses.

    /// A static wrapper built the way `cargo release-rustc-cache` builds one
    /// (same `+crt-static` flag and `--target`), into a target directory of
    /// its own so the outer `cargo test` lock is never contended. Built once
    /// per test process.
    fn static_wrapper_dir() -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let ws = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../..");
            let target = ws.join("target/rustc-cache-static-test");
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            let out = std::process::Command::new(cargo)
                .current_dir(&ws)
                .args([
                    "build",
                    "--locked",
                    "--offline",
                    "-p",
                    "forge-rustc-cache",
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    "--config",
                    "target.x86_64-unknown-linux-gnu.rustflags=['-C', 'target-feature=+crt-static']",
                    "--target-dir",
                ])
                .arg(&target)
                .env_remove("RUSTC_WRAPPER")
                .output()
                .expect("cargo runs");
            assert!(
                out.status.success(),
                "static wrapper build failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let dir = target.join("x86_64-unknown-linux-gnu/debug");
            let bytes = std::fs::read(dir.join("forge-rustc-cache")).unwrap();
            assert_eq!(forge_ci::rustc_cache::elf_is_static(&bytes), Some(true));
            dir
        })
        .clone()
    }

    fn rustc_cache_config(
        command: &str,
        image: &str,
        bin_dir: PathBuf,
        state: &Path,
    ) -> forge_core::config::Config {
        let p = forge_core::config::Layer::Project;
        forge_core::config::Config {
            ci_command: forge_core::config::Resolved { value: command.to_string(), layer: p },
            sandbox_image: forge_core::config::Resolved { value: image.to_string(), layer: p },
            ci_rustc_cache: forge_core::config::Resolved { value: true, layer: p },
            rustc_cache_bin_dir: Some(bin_dir),
            state_dir: forge_core::config::Resolved {
                value: state.to_path_buf(),
                layer: forge_core::config::Layer::Global,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        }
    }

    /// The `rustc_cache` record the run wrote into its own log.
    fn rustc_cache_record(db: &Database) -> serde_json::Value {
        let run_id = db.features["x"].ci_run_id.clone().expect("a run id");
        let root = forge_ci::log::log_root(db.config());
        let found = forge_ci::log::grep(&root, "rustc_cache").unwrap();
        let hit = found
            .matches
            .iter()
            .find(|m| m.run_id == run_id && m.kind == "rustc_cache")
            .unwrap_or_else(|| panic!("no rustc_cache record for {run_id}: {found:?}"));
        serde_json::from_str(&hit.line).unwrap()
    }

    #[test]
    fn rustc_cache_with_no_installed_wrapper_is_refused_by_name_before_the_run() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-rustc-cache-missing");
        let root = repo.parent().unwrap().to_path_buf();
        let empty = root.join("bin");
        std::fs::create_dir_all(&empty).unwrap();
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();
        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(rustc_cache_config("touch ran", TEST_CI_IMAGE, empty, &root.join("state")));
        let result = run_ci(&mut db, "x");
        std::env::set_current_dir(&previous).unwrap();
        let err = result.unwrap_err();
        assert!(err.contains("no forge-rustc-cache is installed"), "{err}");
        assert!(!root.join("wt-x/ran").exists(), "the command ran despite the refusal");
        assert!(db.features["x"].ci_run_id.is_none(), "a refused run opened a log");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Test-plan item 2: alpine's libc is musl, the host's is glibc, so only
    /// a static wrapper runs here. It is mounted read-only.
    #[test]
    fn the_installed_wrapper_runs_read_only_in_an_image_with_a_different_libc() {
        if skip_without_docker() {
            return;
        }
        let bin = static_wrapper_dir();
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-rustc-cache-musl");
        let root = repo.parent().unwrap().to_path_buf();
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();
        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        let command = "\"$RUSTC_WRAPPER\" --version | grep -q '^forge-rustc-cache ' \
                       && test \"$FORGE_RUSTC_CACHE_DIR\" = /var/cache/forge-rustc \
                       && test -d \"$FORGE_RUSTC_CACHE_DIR\" \
                       && ! cp /etc/hostname \"$RUSTC_WRAPPER\" 2>/dev/null";
        db.set_config(rustc_cache_config(command, TEST_CI_IMAGE, bin, &root.join("state")));
        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();
        assert!(msg.contains("ci=PASS"), "{msg}\n{:?}", db.features["x"].ci_output);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Test-plan item 1: two runs of a fixture crate share the store; the
    /// second restores what the first compiled and its record says so.
    #[test]
    fn a_second_rustc_cache_run_records_hits_and_the_wrapper_version() {
        if skip_without_docker() {
            return;
        }
        let bin = static_wrapper_dir();
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-rustc-cache-hits");
        let root = repo.parent().unwrap().to_path_buf();
        let fx = root.join("wt-x/fx");
        std::fs::create_dir_all(fx.join("src")).unwrap();
        std::fs::write(
            fx.join("Cargo.toml"),
            "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(fx.join("src/lib.rs"), "pub fn n() -> u32 { 42 }\n").unwrap();
        // Committed: a CI run executes in a private clone of the branch's
        // sha (`run-ci-private-clone`), so an uncommitted fixture is absent.
        sh(&root.join("wt-x"), "git add -A && git commit -qm fixture-crate");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();
        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // A fresh target directory each run, so the second run compiles
        // again and has only the store to restore from.
        let command = "cd fx && CARGO_INCREMENTAL=0 cargo build --offline --target-dir \"$(mktemp -d)\"";
        db.set_config(rustc_cache_config(command, "rust:1.97-slim", bin, &root.join("state")));
        let first = run_ci(&mut db, "x").unwrap();
        assert!(first.contains("ci=PASS"), "{first}\n{:?}", db.features["x"].ci_output);
        let one = rustc_cache_record(&db);
        let second = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();
        assert!(second.contains("ci=PASS"), "{second}");
        let two = rustc_cache_record(&db);
        assert!(one["misses"].as_u64().unwrap() > 0, "{one}");
        assert_eq!(one["hits"].as_u64(), Some(0), "{one}");
        assert!(two["hits"].as_u64().unwrap() > 0, "{two}");
        assert_eq!(two["version"].as_str(), Some(env!("CARGO_PKG_VERSION")), "{two}");
        assert!(!two["sha"].as_str().unwrap().is_empty(), "{two}");
        let _ = std::fs::remove_dir_all(&root);
    }
