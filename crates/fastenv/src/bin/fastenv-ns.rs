// fastenv-ns — the fastenv namespace launcher.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 3
//
// The operator installs this binary at /usr/local/libexec/fastenv/fastenv-ns,
// root-owned and not setuid, with an AppArmor profile that allows it userns.
// It must be a static build (scripts/build-fastenv-ns.sh), so LD_PRELOAD,
// LD_AUDIT, and LD_LIBRARY_PATH have no loader to act on. A dynamic build
// refuses to set anything up. All logic lives in `fastenv::ns`.

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(fastenv::ns::launcher_main(
        &args,
        cfg!(target_feature = "crt-static"),
    ));
}
