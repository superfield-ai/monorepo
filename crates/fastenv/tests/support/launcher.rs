// The one rule every throwaway-server and native test uses to pick its fastenv-ns launcher.
//
// FASTENV_THROWAWAY_NS names a launcher and wins. Else FASTENV_HOST_GRANT=1 selects the installed
// launcher at `fastenv::grant::GRANT_PATH`, the one path the AppArmor userns profile grants. Else the
// test builds its own under the cargo target dir, which only a host without that restriction can run.
// `src/throwaway.rs` never consults `GRANT_PATH`: only this harness chooses it.

use fastenv::grant::GRANT_PATH;
use fastenv::throwaway::Launcher;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Pure choice, so a unit test can drive every branch without touching the environment.
#[allow(dead_code)]
pub fn choose(
    host_grant: Option<OsString>,
    throwaway_ns: Option<OsString>,
    workspace: PathBuf,
    target_dir: PathBuf,
) -> Launcher {
    if let Some(p) = throwaway_ns {
        return Launcher::Named(PathBuf::from(p));
    }
    if host_grant.as_deref() == Some(std::ffi::OsStr::new("1")) {
        return Launcher::Named(PathBuf::from(GRANT_PATH));
    }
    Launcher::Workspace {
        workspace,
        target_dir,
    }
}

/// The launcher for a test of this crate, read from the environment.
#[allow(dead_code)]
pub fn launcher() -> Launcher {
    choose(
        std::env::var_os("FASTENV_HOST_GRANT"),
        std::env::var_os("FASTENV_THROWAWAY_NS"),
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .ancestors()
            .nth(2)
            .unwrap()
            .to_path_buf(),
        Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join("fastenv-ns-build"),
    )
}
