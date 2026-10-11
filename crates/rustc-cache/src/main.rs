//! `forge-rustc-cache`: set as `RUSTC_WRAPPER`, cargo calls it as
//! `forge-rustc-cache <path-to-rustc> <rustc args...>`. `forge-rustc-cache
//! stats` prints what the store in `FORGE_RUSTC_CACHE_DIR` holds and has done.

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "stats") {
        let dir = std::env::var_os("FORGE_RUSTC_CACHE_DIR").map(std::path::PathBuf::from);
        match dir {
            Some(dir) => print!("{}", forge_rustc_cache::stats::report(&dir)),
            None => {
                eprintln!("forge-rustc-cache stats: FORGE_RUSTC_CACHE_DIR is not set");
                std::process::exit(2);
            }
        }
        return;
    }
    let Some((rustc, rest)) = args.split_first() else {
        eprintln!("forge-rustc-cache: expected the path to rustc and its arguments (it is a RUSTC_WRAPPER)");
        std::process::exit(2);
    };
    std::process::exit(forge_rustc_cache::run::wrap(rustc, rest));
}
