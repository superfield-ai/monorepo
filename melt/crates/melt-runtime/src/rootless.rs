//! Who runs the launcher process: root or an ordinary user.

use crate::sys;

/// How much privilege the runtime uses to start containers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// An ordinary user.
    Rootless,
    /// The process is root. The launcher uses the host's namespaces directly. This is the explicit opt-in.
    Root,
}

impl Mode {
    /// Root mode when the process is root, rootless mode otherwise. Running the process as root is the opt-in.
    pub fn from_euid() -> Mode {
        if sys::geteuid() == 0 {
            Mode::Root
        } else {
            Mode::Rootless
        }
    }
}
