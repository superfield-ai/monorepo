// `forgectl cache` (`superfield-shared-compile-cache`): host cargo builds
// through the one content-addressed store in the user's XDG cache. The
// logic lives in `forge_rustc_cache::host`; this is the surface.

fn cache_home() -> Result<std::path::PathBuf, String> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or_else(|| "HOME is not set to an absolute path".to_string())
}

fn cache_store(home: &std::path::Path) -> std::path::PathBuf {
    forge_rustc_cache::host::default_store(home, std::env::var_os("XDG_CACHE_HOME").as_deref())
}

fn cache_roots(home: &std::path::Path, roots: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    if !roots.is_empty() {
        return roots;
    }
    let repo = forge_git::git_repo_root().map(std::path::PathBuf::from);
    forge_rustc_cache::host::default_roots(home, repo.as_deref())
}

/// forge-rustc-cache next to forgectl, or where `cargo release-rustc-cache`
/// leaves it when forgectl runs from a cargo target directory.
fn cache_default_wrapper() -> std::path::PathBuf {
    let name = forge_ci::rustc_cache::WRAPPER_NAME;
    let dir = forge_ci::rustc_cache::own_dir().unwrap_or_default();
    let next_to = dir.join(name);
    if !next_to.exists() {
        if let (Some(target), Some(profile)) = (dir.parent(), dir.file_name()) {
            let built = target
                .join(forge_ci::rustc_cache::STATIC_TARGET)
                .join(profile)
                .join(name);
            if built.exists() {
                return built;
            }
        }
    }
    next_to
}

fn run_cache_command(command: CacheCommands) -> CommandOutcome {
    let home = match cache_home() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("cache: {e}");
            return CommandOutcome::failed();
        }
    };
    let store = cache_store(&home);
    match command {
        CacheCommands::Enable { roots, wrapper } => {
            let wrapper = wrapper.unwrap_or_else(cache_default_wrapper);
            let roots = cache_roots(&home, roots);
            match forge_rustc_cache::host::enable(&home, &wrapper, &store, &roots) {
                Ok(done) => {
                    for o in done {
                        match o {
                            forge_rustc_cache::host::Outcome::Written(p) => {
                                println!("wrote {}", p.display())
                            }
                            forge_rustc_cache::host::Outcome::Unchanged(p) => {
                                println!("unchanged {}", p.display())
                            }
                        }
                    }
                    println!("store {}", store.display());
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("cache enable: {e}");
                    CommandOutcome::failed()
                }
            }
        }
        CacheCommands::Disable { roots } => {
            let (removed, foreign) =
                forge_rustc_cache::host::disable(&cache_roots(&home, roots));
            for p in &removed {
                println!("removed {}", p.display());
            }
            for p in &foreign {
                println!("left {} (not written by forgectl cache enable)", p.display());
            }
            if removed.is_empty() {
                println!("no managed config to remove");
            }
            CommandOutcome::ok()
        }
        CacheCommands::Status { roots, builds } => {
            print!(
                "{}",
                forge_rustc_cache::host::status(&store, &cache_roots(&home, roots), builds)
            );
            CommandOutcome::ok()
        }
        CacheCommands::Budget { size } => {
            let Some(bytes) = forge_rustc_cache::evict::parse_size(&size) else {
                eprintln!("cache budget: {size:?} is not a size (examples: 40G, 512M, 1073741824)");
                return CommandOutcome::failed();
            };
            if let Err(e) = forge_rustc_cache::evict::set_budget(&store, bytes) {
                eprintln!("cache budget: cannot write {}: {e}", store.display());
                return CommandOutcome::failed();
            }
            println!("budget_bytes {bytes}");
            if std::env::var_os(forge_rustc_cache::evict::BUDGET_ENV).is_some() {
                println!(
                    "note: {} is set and overrides this file",
                    forge_rustc_cache::evict::BUDGET_ENV
                );
            }
            CommandOutcome::ok()
        }
        CacheCommands::Evict => {
            let budget = forge_rustc_cache::evict::budget(&store);
            let r = forge_rustc_cache::evict::evict(&store, budget);
            println!(
                "evicted {} entries, freed {} bytes; kept {} bytes (budget {budget})",
                r.removed, r.freed_bytes, r.kept_bytes
            );
            CommandOutcome::ok()
        }
    }
}
