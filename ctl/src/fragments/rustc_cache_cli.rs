// `forgectl cache` (`superfield-shared-compile-cache`): host cargo builds
// through the one content-addressed store in the user's XDG cache. The
// logic lives in `forge_rustc_cache::host`; this is the surface.

/// `forgectl cache`: route host cargo builds through forge-rustc-cache and
/// report on the store in `$XDG_CACHE_HOME/forge-rustc-cache`.
#[derive(Subcommand, Debug)]
pub enum CacheCommands {
    /// Write the managed `.cargo/config.toml` at each root, so every cargo
    /// build below it compiles through the shared store.
    Enable {
        /// A worktree folder to cover (repeatable). Default: this repo's own
        /// `$HOME/tmp/superfield-worktrees/<repo>`. A checkout is always
        /// refused.
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        /// The wrapper to name. Default: forge-rustc-cache next to forgectl.
        #[arg(long)]
        wrapper: Option<PathBuf>,
        /// Write even in a worktree folder holding something other than this
        /// repo's worktrees. Never overrides the checkout refusal.
        #[arg(long)]
        force: bool,
    },
    /// Remove the managed config at each root (a file forgectl did not write
    /// is left alone).
    Disable {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
    },
    /// The store's size, budget, hits and misses, and the recent builds.
    Status {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        /// How many recent builds to list.
        #[arg(long, default_value_t = 10)]
        builds: usize,
    },
    /// Set the store's size budget (`40G`, `512M`, bytes).
    Budget { size: String },
    /// Remove every entry with a writable output file, then evict least
    /// recently used entries until the store fits its budget.
    Evict,
}

fn cache_home() -> Result<std::path::PathBuf, String> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or_else(|| "HOME is not set to an absolute path".to_string())
}

fn cache_store(home: &std::path::Path) -> std::path::PathBuf {
    forge_rustc_cache::host::default_store(home, std::env::var_os("XDG_CACHE_HOME").as_deref())
}

/// This repo's git common dir, canonical; `None` outside a checkout.
fn cache_own_common() -> Option<std::path::PathBuf> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let p = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    p.canonicalize().ok()
}

fn cache_roots(home: &std::path::Path, roots: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    if !roots.is_empty() {
        return roots;
    }
    cache_own_common()
        .map(|c| forge_rustc_cache::host::default_roots(home, &c))
        .unwrap_or_default()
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
        CacheCommands::Enable {
            roots,
            wrapper,
            force,
        } => {
            let wrapper = wrapper.unwrap_or_else(cache_default_wrapper);
            let roots = cache_roots(&home, roots);
            if roots.is_empty() {
                eprintln!("cache enable: not inside a git checkout and no --root given");
                return CommandOutcome::failed();
            }
            let own = cache_own_common();
            match forge_rustc_cache::host::enable(
                &home,
                &wrapper,
                &store,
                &roots,
                own.as_deref(),
                force,
            ) {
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
                "evicted {} entries ({} with a writable output), freed {} bytes; kept {} bytes (budget {budget})",
                r.removed, r.removed_writable, r.freed_bytes, r.kept_bytes
            );
            CommandOutcome::ok()
        }
    }
}
